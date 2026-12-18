use core::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use venus_renderer::cs::{CsDecoder, CsEncoder, HandleLookup, NoopHandleLookup};
use venus_renderer::generated::vk_sys::*;
use venus_renderer::generated::wire_commands::{
    vn_dispatch_command, Cmd_vkEnumeratePhysicalDevices, Cmd_vkGetPipelineCacheData,
    PartialDispatchAdapter, PartialVenusDispatch, VK_COMMAND_GENERATE_REPLY_BIT_EXT,
};
use venus_renderer::generated::wire_structs::*;

fn make_encoder_decoder() -> (Arc<AtomicBool>, CsEncoder, CsDecoder) {
    let fatal = Arc::new(AtomicBool::new(false));
    let enc = CsEncoder::new(fatal.clone());
    let dec = CsDecoder::new(fatal.clone());
    (fatal, enc, dec)
}

#[test]
fn temp_pool_growth_reset_gc_and_saved_state() {
    let (_fatal, _enc, mut dec) = make_encoder_decoder();

    // Small allocs inside initial 4 KiB chunk.
    let p1 = dec.alloc_raw(64);
    assert!(!p1.is_null());
    assert_eq!(p1 as usize % 8, 0);

    // Save state before simulating nested vkExecuteCommandStreamsMESA.
    let outer_stream = [1u8; 16];
    unsafe { dec.set_stream(outer_stream.as_ptr(), outer_stream.len()) };
    assert_eq!(dec.remaining(), 16);
    assert!(!dec.has_saved_state());
    dec.save_state();
    assert!(dec.has_saved_state());

    let inner_stream = [2u8; 8];
    unsafe { dec.set_stream(inner_stream.as_ptr(), inner_stream.len()) };
    assert_eq!(dec.remaining(), 8);

    // Grow across >4 KiB chunks.
    let big1 = dec.alloc_raw(3000);
    let big2 = dec.alloc_raw(6000);
    let big3 = dec.alloc_blob(0);
    assert!(!big1.is_null());
    assert!(!big2.is_null());
    assert!(!big3.is_null());

    // Zero-initialized by TempPool.
    unsafe {
        assert_eq!(*big2, 0);
        *big2.add(100) = 0x5a;
    }

    dec.reset_temp_pool();
    dec.restore_state();
    assert!(!dec.has_saved_state());
    assert_eq!(dec.remaining(), 16);

    dec.reset();
    assert_eq!(dec.remaining(), 0);
    let after_gc = dec.alloc_raw(4096);
    assert!(!after_gc.is_null());
    assert!(!dec.get_fatal());
}

#[test]
fn command_stream_rejects_truncated_and_unrepresentable_lengths() {
    let (_, _, mut dec) = make_encoder_decoder();
    let input = [1, 2, 3];
    let mut output = [0xff; 3];
    // SAFETY: The input and destination arrays are live and disjoint.
    unsafe {
        dec.set_stream(input.as_ptr(), input.len());
        dec.read_u8_array(output.as_mut_ptr(), output.len());
    }
    assert!(dec.get_fatal());
    assert_eq!(dec.remaining(), input.len());
    assert_eq!(output, [0; 3]);

    let (_, _, mut dec) = make_encoder_decoder();
    let length = u64::MAX.to_le_bytes();
    // SAFETY: The byte array stays readable while the decoder uses it.
    unsafe { dec.set_stream(length.as_ptr(), length.len()) };
    assert!(dec.read_cstr_temp().is_null());
    assert!(dec.get_fatal());

    let (_, _, mut dec) = make_encoder_decoder();
    assert!(dec.alloc_raw(usize::MAX).is_null());
    assert!(dec.get_fatal());
}

#[test]
fn scalar_padding_packed_arrays_size_t_strings_and_c_arrays() {
    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut buf = vec![0u8; 4096];
    unsafe { enc.set_stream(1, buf.as_mut_ptr(), buf.len(), 0, buf.len()) };

    {
        let mut g = enc.acquire().unwrap();
        // u8 / u16 scalars occupy 4 bytes on the wire.
        g.write_u8(0xab);
        g.write_u16(0xcdef);
        // Packed u8 array: 5 bytes -> 8 bytes aligned.
        let bytes = [1u8, 2, 3, 4, 5];
        unsafe { g.write_u8_array(bytes.as_ptr(), bytes.len()); }
        // Packed u16 array: 3 * 2 = 6 bytes -> 8 bytes aligned.
        let shorts = [0x1111u16, 0x2222, 0x3333];
        unsafe { g.write_u16_array(shorts.as_ptr(), shorts.len()); }
        // size_t on wire is u64.
        g.write_u64(0x1234_5678_9abc_def0);
    }

    unsafe { dec.set_stream(buf.as_ptr(), 4 + 4 + 8 + 8 + 8) };
    assert_eq!(dec.read_u8(), 0xab);
    assert_eq!(dec.read_u16(), 0xcdef);
    let mut out_b = [0u8; 5];
    unsafe { dec.read_u8_array(out_b.as_mut_ptr(), 5); }
    assert_eq!(out_b, [1, 2, 3, 4, 5]);
    let mut out_s = [0u16; 3];
    unsafe { dec.read_u16_array(out_s.as_mut_ptr(), 3); }
    assert_eq!(out_s, [0x1111, 0x2222, 0x3333]);
    assert_eq!(dec.read_u64(), 0x1234_5678_9abc_def0);
    assert_eq!(dec.remaining(), 0);
    assert!(!dec.get_fatal());

    // VkInstanceCreateInfo: strings (`const char*`), string arrays (`const char* const*`), `VkApplicationInfo`.
    enc.seek_stream(0);
    let app_name = c"vvv-app";
    let engine_name = c"zink";
    let ext0 = c"VK_EXT_command_serialization";
    let ext1 = c"VK_MESA_venus_protocol";
    let ext_ptrs = [ext0.as_ptr(), ext1.as_ptr()];
    let app = VkApplicationInfo {
        sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        pNext: ptr::null(),
        pApplicationName: app_name.as_ptr(),
        applicationVersion: 1,
        pEngineName: engine_name.as_ptr(),
        engineVersion: 2,
        apiVersion: VK_API_VERSION_1_3,
    };
    let ci = VkInstanceCreateInfo {
        sType: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        pNext: ptr::null(),
        flags: 0,
        pApplicationInfo: &app,
        enabledLayerCount: 0,
        ppEnabledLayerNames: ptr::null(),
        enabledExtensionCount: 2,
        ppEnabledExtensionNames: ext_ptrs.as_ptr(),
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkInstanceCreateInfo(&mut g, &ci) };
    }

    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out_ci = VkInstanceCreateInfo::default();
    unsafe { vn_decode_VkInstanceCreateInfo_temp(&mut dec, &NoopHandleLookup, &mut out_ci) };
    assert!(!dec.get_fatal());
    assert!(!out_ci.pApplicationInfo.is_null());
    unsafe {
        let ai = &*out_ci.pApplicationInfo;
        assert_eq!(CStr::from_ptr(ai.pApplicationName), app_name);
        assert_eq!(CStr::from_ptr(ai.pEngineName), engine_name);
        assert_eq!(ai.apiVersion, VK_API_VERSION_1_3);
        assert_eq!(out_ci.enabledExtensionCount, 2);
        let e0 = *out_ci.ppEnabledExtensionNames.add(0);
        let e1 = *out_ci.ppEnabledExtensionNames.add(1);
        assert_eq!(CStr::from_ptr(e0), ext0);
        assert_eq!(CStr::from_ptr(e1), ext1);
    }

    // Fixed char[N] via VkExtensionProperties (static size VK_MAX_EXTENSION_NAME_SIZE).
    enc.seek_stream(0);
    let mut ep = VkExtensionProperties::default();
    let msg = b"VK_KHR_timeline_semaphore\0";
    for (i, &b) in msg.iter().enumerate() {
        ep.extensionName[i] = b as c_char;
    }
    ep.specVersion = 2;
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkExtensionProperties(&mut g, &ep) };
    }
    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out_ep = VkExtensionProperties::default();
    unsafe { vn_decode_VkExtensionProperties_temp(&mut dec, &NoopHandleLookup, &mut out_ep) };
    assert!(!dec.get_fatal());
    assert_eq!(out_ep.specVersion, 2);
    unsafe {
        assert_eq!(
            CStr::from_ptr(out_ep.extensionName.as_ptr()),
            c"VK_KHR_timeline_semaphore"
        );
    }
}

#[test]
fn pnext_chain_preorder_and_postorder_roundtrip() {
    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut buf = vec![0u8; 8192];
    unsafe { enc.set_stream(1, buf.as_mut_ptr(), buf.len(), 0, buf.len()) };

    let mut id_props = VkPhysicalDeviceIDProperties {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
        pNext: ptr::null_mut(),
        deviceUUID: [0x11; 16],
        driverUUID: [0x22; 16],
        deviceLUID: [0x33; 8],
        deviceNodeMask: 0x04,
        deviceLUIDValid: VK_TRUE,
    };
    let mut props2 = VkPhysicalDeviceProperties2 {
        sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
        pNext: (&mut id_props as *mut VkPhysicalDeviceIDProperties).cast::<c_void>(),
        properties: VkPhysicalDeviceProperties::default(),
    };
    props2.properties.vendorID = 0x1af4;
    props2.properties.deviceID = 0x1050;

    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkPhysicalDeviceProperties2(&mut g, &props2) };
    }

    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out = VkPhysicalDeviceProperties2::default();
    unsafe { vn_decode_VkPhysicalDeviceProperties2_temp(&mut dec, &NoopHandleLookup, &mut out) };
    assert!(!dec.get_fatal());
    assert_eq!(out.properties.vendorID, 0x1af4);
    assert_eq!(out.properties.deviceID, 0x1050);
    assert!(!out.pNext.is_null());
    unsafe {
        let out_id = &*out.pNext.cast::<VkPhysicalDeviceIDProperties>();
        assert_eq!(out_id.sType, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES);
        assert!(out_id.pNext.is_null());
        assert_eq!(out_id.deviceUUID, [0x11; 16]);
        assert_eq!(out_id.driverUUID, [0x22; 16]);
        assert_eq!(out_id.deviceLUID, [0x33; 8]);
        assert_eq!(out_id.deviceNodeMask, 0x04);
        assert_eq!(out_id.deviceLUIDValid, VK_TRUE);
    }
}

#[test]
fn partial_structs_and_host_address_range_order() {
    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut buf = vec![0u8; 4096];
    unsafe { enc.set_stream(1, buf.as_mut_ptr(), buf.len(), 0, buf.len()) };

    // 1. VkPhysicalDeviceMemoryProperties partial wire writes 32u64 + 16u64 array prefixes.
    {
        let mut g = enc.acquire().unwrap();
        g.write_array_size(VK_MAX_MEMORY_TYPES as u64);
        g.write_array_size(VK_MAX_MEMORY_HEAPS as u64);
    }
    unsafe { dec.set_stream(buf.as_ptr(), 16) };
    let mut mem_props = VkPhysicalDeviceMemoryProperties::default();
    unsafe {
        vn_decode_VkPhysicalDeviceMemoryProperties_partial_temp(
            &mut dec,
            &NoopHandleLookup,
            &mut mem_props,
        )
    };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);

    // 2. VkPhysicalDeviceGroupProperties partial wire: sType, pNext=null, array_size(32), 32 u64s.
    enc.seek_stream(0);
    {
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_GROUP_PROPERTIES);
        g.write_simple_pointer(false);
        g.write_array_size(VK_MAX_DEVICE_GROUP_SIZE as u64);
        for i in 0..(VK_MAX_DEVICE_GROUP_SIZE as u64) {
            g.write_u64(100 + i);
        }
    }
    unsafe { dec.set_stream(buf.as_ptr(), 4 + 8 + 8 + 32 * 8) };
    let mut grp = VkPhysicalDeviceGroupProperties::default();
    unsafe {
        vn_decode_VkPhysicalDeviceGroupProperties_partial_temp(&mut dec, &NoopHandleLookup, &mut grp)
    };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    assert_eq!(grp.physicalDevices[0] as usize as u64, 100);
    assert_eq!(grp.physicalDevices[31] as usize as u64, 131);

    // 3. VkDrmFormatModifierPropertiesListEXT full & partial roundtrip.
    enc.seek_stream(0);
    let mut mods = [
        VkDrmFormatModifierPropertiesEXT {
            drmFormatModifier: 0,
            drmFormatModifierPlaneCount: 1,
            drmFormatModifierTilingFeatures: 0x0f,
        },
        VkDrmFormatModifierPropertiesEXT {
            drmFormatModifier: 0x0300_0000_00e0_8014,
            drmFormatModifierPlaneCount: 2,
            drmFormatModifierTilingFeatures: 0xff,
        },
    ];
    let list = VkDrmFormatModifierPropertiesListEXT {
        sType: VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
        pNext: ptr::null_mut(),
        drmFormatModifierCount: 2,
        pDrmFormatModifierProperties: mods.as_mut_ptr(),
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkDrmFormatModifierPropertiesListEXT(&mut g, &list) };
    }
    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out_list = VkDrmFormatModifierPropertiesListEXT::default();
    unsafe {
        vn_decode_VkDrmFormatModifierPropertiesListEXT_temp(
            &mut dec,
            &NoopHandleLookup,
            &mut out_list,
        )
    };
    assert!(!dec.get_fatal());
    assert_eq!(out_list.drmFormatModifierCount, 2);
    unsafe {
        assert_eq!((*out_list.pDrmFormatModifierProperties.add(1)).drmFormatModifier, 0x0300_0000_00e0_8014);
        assert_eq!((*out_list.pDrmFormatModifierProperties.add(1)).drmFormatModifierPlaneCount, 2);
    }

    // 4. VkHostAddressRangeEXT: C struct is (address, size), wire is (size, blob).
    enc.seek_stream(0);
    let mut payload = [0xdeu8, 0xad, 0xbe, 0xef, 0x42];
    let range = VkHostAddressRangeEXT {
        address: payload.as_mut_ptr().cast::<c_void>(),
        size: payload.len(),
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkHostAddressRangeEXT(&mut g, &range) };
    }
    // Check wire order explicitly: first 8 bytes = size (5), next 8 bytes = array_size (5), next 8 bytes = padded payload.
    assert_eq!(u64::from_le_bytes(buf[0..8].try_into().unwrap()), 5);
    assert_eq!(u64::from_le_bytes(buf[8..16].try_into().unwrap()), 5);
    assert_eq!(&buf[16..24], &[0xde, 0xad, 0xbe, 0xef, 0x42, 0, 0, 0]);

    unsafe { dec.set_stream(buf.as_ptr(), 24) };
    let mut out_range = VkHostAddressRangeEXT::default();
    unsafe { vn_decode_VkHostAddressRangeEXT_temp(&mut dec, &NoopHandleLookup, &mut out_range) };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    assert_eq!(out_range.size, 5);
    unsafe {
        let s = std::slice::from_raw_parts(out_range.address.cast::<u8>(), 5);
        assert_eq!(s, &[0xde, 0xad, 0xbe, 0xef, 0x42]);
    }
}

#[test]
fn unions_clear_value_and_clear_color_value() {
    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut buf = vec![0u8; 256];
    unsafe { enc.set_stream(1, buf.as_mut_ptr(), buf.len(), 0, buf.len()) };

    // VkClearColorValue wire = 4B tag + 8B array_size(4) + 16B = 28 bytes.
    let color = VkClearColorValue {
        uint32: [10, 20, 30, 40],
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkClearColorValue(&mut g, &color) };
    }
    unsafe { dec.set_stream(buf.as_ptr(), 28) };
    let mut out_color = VkClearColorValue::default();
    unsafe { vn_decode_VkClearColorValue_temp(&mut dec, &NoopHandleLookup, &mut out_color) };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    unsafe { assert_eq!(out_color.uint32, [10, 20, 30, 40]) };

    // VkClearValue wire = 4B tag + 28B VkClearColorValue = 32 bytes.
    enc.seek_stream(0);
    let val = VkClearValue { color };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkClearValue(&mut g, &val) };
    }
    unsafe { dec.set_stream(buf.as_ptr(), 32) };
    let mut out_val = VkClearValue::default();
    unsafe { vn_decode_VkClearValue_temp(&mut dec, &NoopHandleLookup, &mut out_val) };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    unsafe { assert_eq!(out_val.color.uint32, [10, 20, 30, 40]) };
}

struct MockDispatch {
    fatal: Arc<AtomicBool>,
    lookup: MockLookup,
    cache_bytes: Vec<u8>,
}

struct MockLookup;

impl HandleLookup for MockLookup {
    fn validate_handle(&self, id: u64, _obj_type: i32) -> bool {
        id != 0
    }
    fn resolve_handle(&self, id: u64, _obj_type: i32) -> u64 {
        id
    }
}

impl PartialVenusDispatch for MockDispatch {
    fn handle_lookup(&self) -> &dyn HandleLookup {
        &self.lookup
    }
    fn set_fatal(&self) {
        self.fatal.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    fn dispatch_vkEnumeratePhysicalDevices(&mut self, args: &mut Cmd_vkEnumeratePhysicalDevices) {
        assert_eq!(args.instance as usize as u64, 10);
        if args.pPhysicalDevices.is_null() {
            unsafe { *args.pPhysicalDeviceCount = 2 };
            args.ret = VK_SUCCESS;
        } else {
            // Confirm guest-provided physical device object IDs arrived before we return handles/IDs.
            unsafe {
                let cnt = (*args.pPhysicalDeviceCount).min(2);
                assert_eq!(cnt, 2);
                assert_eq!(*args.pPhysicalDevices.add(0) as usize as u64, 101);
                assert_eq!(*args.pPhysicalDevices.add(1) as usize as u64, 102);
                *args.pPhysicalDeviceCount = 2;
            }
            args.ret = VK_SUCCESS;
        }
    }
    fn dispatch_vkGetPipelineCacheData(&mut self, args: &mut Cmd_vkGetPipelineCacheData) {
        assert_eq!(args.device as usize as u64, 20);
        assert_eq!(args.pipelineCache, 30);
        assert!(!args.pData.is_null());
        unsafe {
            let cap = *args.pDataSize;
            assert_eq!(cap, self.cache_bytes.len());
            ptr::copy_nonoverlapping(self.cache_bytes.as_ptr(), args.pData.cast::<u8>(), cap);
            *args.pDataSize = cap;
        }
        args.ret = VK_SUCCESS;
    }
}

#[test]
fn in_out_count_array_query_and_zero_copy_reply_blob() {
    let fatal = Arc::new(AtomicBool::new(false));
    let enc = CsEncoder::new(fatal.clone());
    let mut dec = CsDecoder::new(fatal.clone());

    let mut req = vec![0u8; 1024];
    let mut rep = vec![0u8; 1024];

    // 1. vkEnumeratePhysicalDevices count-only query through vn_dispatch_command.
    unsafe { enc.set_stream(1, req.as_mut_ptr(), req.len(), 0, req.len()) };
    {
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_COMMAND_TYPE_vkEnumeratePhysicalDevices_EXT);
        g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
        g.write_u64(10); // instance
        g.write_simple_pointer(true);
        g.write_u32(0); // count = 0
        g.write_array_size(0); // pPhysicalDevices = null
    }
    unsafe {
        dec.set_stream(req.as_ptr(), 4 + 4 + 8 + 8 + 4 + 8);
        enc.set_stream(2, rep.as_mut_ptr(), rep.len(), 0, rep.len());
    }
    let mut ctx = MockDispatch {
        fatal: fatal.clone(),
        lookup: MockLookup,
        cache_bytes: b"PIPELINE-BLOB-OK!".to_vec(),
    };
    unsafe { vn_dispatch_command(&mut PartialDispatchAdapter(&mut ctx), &mut dec, &enc) };
    assert!(!fatal.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(dec.remaining(), 0);
    // Reply: cmd(4), ret(4), ptr(8)=1, count(4)=2, array_size(8)=0.
    assert_eq!(i32::from_le_bytes(rep[0..4].try_into().unwrap()), VK_COMMAND_TYPE_vkEnumeratePhysicalDevices_EXT);
    assert_eq!(i32::from_le_bytes(rep[4..8].try_into().unwrap()), VK_SUCCESS);
    assert_eq!(u64::from_le_bytes(rep[8..16].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(rep[16..20].try_into().unwrap()), 2);
    assert_eq!(u64::from_le_bytes(rep[20..28].try_into().unwrap()), 0);

    // 2. vkEnumeratePhysicalDevices array query.
    unsafe { enc.set_stream(1, req.as_mut_ptr(), req.len(), 0, req.len()) };
    {
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_COMMAND_TYPE_vkEnumeratePhysicalDevices_EXT);
        g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
        g.write_u64(10);
        g.write_simple_pointer(true);
        g.write_u32(2);
        g.write_array_size(2);
        g.write_u64(101);
        g.write_u64(102);
    }
    rep.fill(0);
    unsafe {
        dec.set_stream(req.as_ptr(), 4 + 4 + 8 + 8 + 4 + 8 + 16);
        enc.set_stream(2, rep.as_mut_ptr(), rep.len(), 0, rep.len());
    }
    unsafe { vn_dispatch_command(&mut PartialDispatchAdapter(&mut ctx), &mut dec, &enc) };
    assert!(!fatal.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(u32::from_le_bytes(rep[16..20].try_into().unwrap()), 2);
    assert_eq!(u64::from_le_bytes(rep[20..28].try_into().unwrap()), 2);
    assert_eq!(u64::from_le_bytes(rep[28..36].try_into().unwrap()), 101);
    assert_eq!(u64::from_le_bytes(rep[36..44].try_into().unwrap()), 102);

    // 3. vkGetPipelineCacheData zero-copy blob storage check:
    // Verify reply header + pDataSize + pData array offset matches vn_decode_vkGetPipelineCacheData_args_temp's offset calculation (offset = 4+4+8+8+8 = 32 bytes).
    let n = ctx.cache_bytes.len();
    unsafe { enc.set_stream(1, req.as_mut_ptr(), req.len(), 0, req.len()) };
    {
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_COMMAND_TYPE_vkGetPipelineCacheData_EXT);
        g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
        g.write_u64(20); // device
        g.write_u64(30); // pipelineCache
        g.write_simple_pointer(true);
        g.write_u64(n as u64);
        g.write_array_size(n as u64);
    }
    rep.fill(0);
    unsafe {
        dec.set_stream(req.as_ptr(), 4 + 4 + 8 + 8 + 8 + 8 + 8);
        enc.set_stream(2, rep.as_mut_ptr(), rep.len(), 0, rep.len());
    }
    unsafe { vn_dispatch_command(&mut PartialDispatchAdapter(&mut ctx), &mut dec, &enc) };
    assert!(!fatal.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(dec.remaining(), 0);
    // Reply framing: [0..4]=cmd, [4..8]=ret, [8..16]=ptr(1), [16..24]=pDataSize(n), [24..32]=array_size(n), [32..32+n]=payload.
    assert_eq!(i32::from_le_bytes(rep[0..4].try_into().unwrap()), VK_COMMAND_TYPE_vkGetPipelineCacheData_EXT);
    assert_eq!(i32::from_le_bytes(rep[4..8].try_into().unwrap()), VK_SUCCESS);
    assert_eq!(u64::from_le_bytes(rep[8..16].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(rep[16..24].try_into().unwrap()) as usize, n);
    assert_eq!(u64::from_le_bytes(rep[24..32].try_into().unwrap()) as usize, n);
    assert_eq!(&rep[32..32 + n], ctx.cache_bytes.as_slice());
}

#[test]
fn c_array_params_decay_to_pointers_in_passthrough() {
    use std::sync::Mutex;
    use venus_renderer::generated::passthrough::{
        pass_vkCmdSetBlendConstants, pass_vkCmdSetFragmentShadingRateKHR, PassthroughHost,
    };
    use venus_renderer::generated::wire_commands::{
        vn_decode_vkCmdSetBlendConstants_args_temp,
        vn_decode_vkCmdSetFragmentShadingRateKHR_args_temp, Cmd_vkCmdSetBlendConstants,
        Cmd_vkCmdSetFragmentShadingRateKHR,
    };
    use venus_renderer::object::ObjectTable;

    static RECORDED_BLEND: Mutex<Option<(usize, [f32; 4])>> = Mutex::new(None);
    static RECORDED_FSR: Mutex<
        Option<(usize, u32, u32, [VkFragmentShadingRateCombinerOpKHR; 2])>,
    > = Mutex::new(None);

    unsafe extern "C" fn mock_set_blend_constants(
        command_buffer: VkCommandBuffer,
        blend_constants: *const f32,
    ) {
        let vals = unsafe { std::slice::from_raw_parts(blend_constants, 4) };
        *RECORDED_BLEND.lock().unwrap() =
            Some((command_buffer as usize, [vals[0], vals[1], vals[2], vals[3]]));
    }

    unsafe extern "C" fn mock_set_fsr(
        command_buffer: VkCommandBuffer,
        p_fragment_size: *const VkExtent2D,
        combiner_ops: *const VkFragmentShadingRateCombinerOpKHR,
    ) {
        let ext = unsafe { *p_fragment_size };
        let ops = unsafe { std::slice::from_raw_parts(combiner_ops, 2) };
        *RECORDED_FSR.lock().unwrap() = Some((
            command_buffer as usize,
            ext.width,
            ext.height,
            [ops[0], ops[1]],
        ));
    }

    // Compile-time enforcement that C array parameters decayed to raw pointers in PFN_* typedefs.
    let _: PFN_vkCmdSetBlendConstants = Some(mock_set_blend_constants);
    let _: PFN_vkCmdSetFragmentShadingRateKHR = Some(mock_set_fsr);

    struct TestLookup;
    impl HandleLookup for TestLookup {
        fn validate_handle(&self, id: u64, obj_type: i32) -> bool {
            id == 42 && obj_type == VK_OBJECT_TYPE_COMMAND_BUFFER
        }
        fn resolve_handle(&self, id: u64, obj_type: i32) -> u64 {
            assert_eq!((id, obj_type), (42, VK_OBJECT_TYPE_COMMAND_BUFFER));
            0x4200
        }
    }

    struct TestHost {
        objects: ObjectTable,
        fatal: AtomicBool,
        dev_procs: DeviceProcTable,
    }
    impl PassthroughHost for TestHost {
        fn object_table(&self) -> &ObjectTable {
            &self.objects
        }
        fn phys_procs_for_id(&self, _phys_id: u64) -> Option<PhysicalDeviceProcTable> {
            None
        }
        fn dev_procs_for_device_id(&self, _dev_id: u64) -> Option<(u64, DeviceProcTable)> {
            None
        }
        fn dev_procs_for_queue_id(&self, _queue_id: u64) -> Option<DeviceProcTable> {
            None
        }
        fn dev_procs_for_cmdbuf_id(&self, cb_id: u64) -> Option<DeviceProcTable> {
            (cb_id == 42).then_some(self.dev_procs)
        }
        fn alloc_simple_object(
            &self,
            _obj_type: VkObjectType,
            _id: u64,
            _handle: u64,
            _dev_id: u64,
        ) -> bool {
            false
        }
        fn destroy_simple_object(
            &self,
            _obj_type: VkObjectType,
            _id: u64,
        ) -> Option<(u64, u64)> {
            None
        }
        fn set_fatal(&self) {
            self.fatal.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    let mut dev_procs = DeviceProcTable::default();
    dev_procs.CmdSetBlendConstants = Some(mock_set_blend_constants);
    dev_procs.CmdSetFragmentShadingRateKHR = Some(mock_set_fsr);
    let host = TestHost {
        objects: ObjectTable::new(),
        fatal: AtomicBool::new(false),
        dev_procs,
    };
    let lookup = TestLookup;

    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut wire = vec![0u8; 256];

    // 1. vkCmdSetBlendConstants: commandBuffer(8) + array_size(8) + 4*f32(16) = 32 bytes.
    let blend = [0.125f32, 0.25, 0.5, 0.75];
    unsafe { enc.set_stream(1, wire.as_mut_ptr(), wire.len(), 0, wire.len()) };
    {
        let mut g = enc.acquire().unwrap();
        g.write_u64(42);
        g.write_array_size(4);
        unsafe { g.write_f32_array(blend.as_ptr(), blend.len()); }
    }
    unsafe { dec.set_stream(wire.as_ptr(), 8 + 8 + 16) };
    let mut blend_args = Cmd_vkCmdSetBlendConstants::default();
    unsafe { vn_decode_vkCmdSetBlendConstants_args_temp(&mut dec, &lookup, &mut blend_args) };
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    pass_vkCmdSetBlendConstants(&host, &lookup, &mut blend_args);
    assert!(!host.fatal.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(*RECORDED_BLEND.lock().unwrap(), Some((0x4200, blend)));

    // 2. vkCmdSetFragmentShadingRateKHR: commandBuffer(8) + ptr(8) + VkExtent2D(8) + array_size(8) + 2*i32(8) = 40 bytes.
    let ops = [
        VK_FRAGMENT_SHADING_RATE_COMBINER_OP_REPLACE_KHR,
        VK_FRAGMENT_SHADING_RATE_COMBINER_OP_MAX_KHR,
    ];
    enc.seek_stream(0);
    {
        let mut g = enc.acquire().unwrap();
        g.write_u64(42);
        g.write_simple_pointer(true);
        g.write_u32(2);
        g.write_u32(4);
        g.write_array_size(2);
        unsafe { g.write_i32_array(ops.as_ptr(), ops.len()); }
    }
    dec.reset();
    unsafe { dec.set_stream(wire.as_ptr(), 8 + 8 + 8 + 8 + 8) };
    let mut fsr_args = Cmd_vkCmdSetFragmentShadingRateKHR::default();
    unsafe {
        vn_decode_vkCmdSetFragmentShadingRateKHR_args_temp(&mut dec, &lookup, &mut fsr_args);
    }
    assert!(!dec.get_fatal());
    assert_eq!(dec.remaining(), 0);
    pass_vkCmdSetFragmentShadingRateKHR(&host, &lookup, &mut fsr_args);
    assert!(!host.fatal.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(*RECORDED_FSR.lock().unwrap(), Some((0x4200, 2, 4, ops)));
}

#[test]
fn video_decode_std_structs_and_nested_handle_translation() {
    use venus_renderer::generated::wire_structs::{
        vn_decode_VkVideoDecodeInfoKHR_temp, vn_decode_VkVideoSessionParametersCreateInfoKHR_temp,
        vn_encode_VkVideoDecodeInfoKHR, vn_encode_VkVideoSessionParametersCreateInfoKHR,
        vn_replace_VkVideoDecodeInfoKHR_handle,
    };

    struct MapLookup;
    impl HandleLookup for MapLookup {
        fn validate_handle(&self, id: u64, _obj_type: i32) -> bool {
            id == 0 || id >= 10
        }
        fn resolve_handle(&self, id: u64, _obj_type: i32) -> u64 {
            if id == 0 { 0 } else { id * 0x100 }
        }
    }

    let (_fatal, enc, mut dec) = make_encoder_decoder();
    let mut buf = vec![0u8; 65536];
    unsafe { enc.set_stream(1, buf.as_mut_ptr(), buf.len(), 0, buf.len()) };

    // 1. H.264 SessionParametersCreateInfo with nested SPS/PPS + pOffsetForRefFrame + 2D ScalingLists + VUI + HRD.
    let ref_offsets = [-4i32, 8i32, -12i32];
    let mut scaling = StdVideoH264ScalingLists::default();
    scaling.scaling_list_present_mask = 0x3f;
    scaling.ScalingList4x4[0][0] = 16;
    scaling.ScalingList4x4[5][15] = 99;
    scaling.ScalingList8x8[1][63] = 200;
    let hrd = StdVideoH264HrdParameters {
        cpb_cnt_minus1: 1,
        bit_rate_scale: 4,
        ..Default::default()
    };
    let vui = StdVideoH264SequenceParameterSetVui {
        flags: StdVideoH264SpsVuiFlags { _bitfield_0: 0b101 },
        num_units_in_tick: 1001,
        time_scale: 60000,
        pHrdParameters: &hrd,
        ..Default::default()
    };
    let sps = StdVideoH264SequenceParameterSet {
        flags: StdVideoH264SpsFlags { _bitfield_0: 0x0000_c100 },
        profile_idc: STD_VIDEO_H264_PROFILE_IDC_HIGH,
        level_idc: STD_VIDEO_H264_LEVEL_IDC_5_1,
        seq_parameter_set_id: 2,
        num_ref_frames_in_pic_order_cnt_cycle: ref_offsets.len() as u8,
        pic_width_in_mbs_minus1: 119,
        pic_height_in_map_units_minus1: 67,
        pOffsetForRefFrame: ref_offsets.as_ptr(),
        pScalingLists: &scaling,
        pSequenceParameterSetVui: &vui,
        ..Default::default()
    };
    let pps = StdVideoH264PictureParameterSet {
        flags: StdVideoH264PpsFlags { _bitfield_0: 0x41 },
        seq_parameter_set_id: 2,
        pic_parameter_set_id: 1,
        pic_init_qp_minus26: -6,
        chroma_qp_index_offset: -2,
        pScalingLists: &scaling,
        ..Default::default()
    };
    let h264_add = VkVideoDecodeH264SessionParametersAddInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_SESSION_PARAMETERS_ADD_INFO_KHR,
        pNext: ptr::null(),
        stdSPSCount: 1,
        pStdSPSs: &sps,
        stdPPSCount: 1,
        pStdPPSs: &pps,
    };
    let h264_ci = VkVideoDecodeH264SessionParametersCreateInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_SESSION_PARAMETERS_CREATE_INFO_KHR,
        pNext: ptr::null(),
        maxStdSPSCount: 4,
        maxStdPPSCount: 4,
        pParametersAddInfo: &h264_add,
    };
    let params_ci = VkVideoSessionParametersCreateInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
        pNext: (&h264_ci as *const VkVideoDecodeH264SessionParametersCreateInfoKHR).cast(),
        flags: 0,
        videoSessionParametersTemplate: 0,
        videoSession: 20,
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkVideoSessionParametersCreateInfoKHR(&mut g, &params_ci) };
        g.write_u32(0xdead_beef);
    }
    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out_params_ci = VkVideoSessionParametersCreateInfoKHR::default();
    unsafe {
        vn_decode_VkVideoSessionParametersCreateInfoKHR_temp(&mut dec, &MapLookup, &mut out_params_ci);
    }
    assert!(!dec.get_fatal());
    assert_eq!(dec.read_u32(), 0xdead_beef);
    assert_eq!(out_params_ci.videoSession, 20);
    unsafe {
        let out_h264_ci = &*(out_params_ci.pNext as *const VkVideoDecodeH264SessionParametersCreateInfoKHR);
        assert_eq!(out_h264_ci.maxStdSPSCount, 4);
        let out_add = &*out_h264_ci.pParametersAddInfo;
        assert_eq!(out_add.stdSPSCount, 1);
        let out_sps = &*out_add.pStdSPSs;
        assert_eq!(out_sps.flags._bitfield_0, 0x0000_c100);
        assert_eq!(out_sps.pic_width_in_mbs_minus1, 119);
        assert_eq!(
            std::slice::from_raw_parts(out_sps.pOffsetForRefFrame, 3),
            &ref_offsets
        );
        let out_sc = &*out_sps.pScalingLists;
        assert_eq!(out_sc.ScalingList4x4[5][15], 99);
        assert_eq!(out_sc.ScalingList8x8[1][63], 200);
        let out_vui = &*out_sps.pSequenceParameterSetVui;
        assert_eq!(out_vui.time_scale, 60000);
        assert_eq!((*out_vui.pHrdParameters).bit_rate_scale, 4);
        let out_pps = &*out_add.pStdPPSs;
        assert_eq!(out_pps.pic_init_qp_minus26, -6);
        assert_eq!(out_pps.chroma_qp_index_offset, -2);
    }

    // 2. AV1 VkVideoDecodeInfoKHR with TileInfo arrays, inline query handle, and DPB reference ImageView handles.
    enc.seek_stream(0);
    dec.reset();
    let mi_cols = [0u16, 16u16];
    let mi_rows = [0u16, 8u16, 16u16];
    let tile_info = StdVideoAV1TileInfo {
        flags: StdVideoAV1TileInfoFlags { _bitfield_0: 1 },
        TileCols: 2,
        TileRows: 3,
        context_update_tile_id: 1,
        tile_size_bytes_minus_1: 3,
        pMiColStarts: mi_cols.as_ptr(),
        pMiRowStarts: mi_rows.as_ptr(),
        pWidthInSbsMinus1: mi_cols.as_ptr(),
        pHeightInSbsMinus1: mi_rows.as_ptr(),
        ..Default::default()
    };
    let std_av1_pic = StdVideoDecodeAV1PictureInfo {
        flags: StdVideoDecodeAV1PictureInfoFlags { _bitfield_0: 0x15 },
        frame_type: STD_VIDEO_AV1_FRAME_TYPE_INTER,
        OrderHint: 7,
        pTileInfo: &tile_info,
        ..Default::default()
    };
    let tile_offsets = [128u32, 512u32];
    let tile_sizes = [384u32, 256u32];
    let inline_query = VkVideoInlineQueryInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_INLINE_QUERY_INFO_KHR,
        pNext: ptr::null(),
        queryPool: 55,
        firstQuery: 0,
        queryCount: 1,
    };
    let av1_pic = VkVideoDecodeAV1PictureInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_PICTURE_INFO_KHR,
        pNext: (&inline_query as *const VkVideoInlineQueryInfoKHR).cast(),
        pStdPictureInfo: &std_av1_pic,
        referenceNameSlotIndices: [0, 1, -1, -1, -1, -1, -1],
        frameHeaderOffset: 16,
        tileCount: 2,
        pTileOffsets: tile_offsets.as_ptr(),
        pTileSizes: tile_sizes.as_ptr(),
    };
    let std_ref = StdVideoDecodeAV1ReferenceInfo {
        flags: StdVideoDecodeAV1ReferenceInfoFlags { _bitfield_0: 3 },
        frame_type: 1,
        OrderHint: 6,
        ..Default::default()
    };
    let dpb_slot_ext = VkVideoDecodeAV1DpbSlotInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_DPB_SLOT_INFO_KHR,
        pNext: ptr::null(),
        pStdReferenceInfo: &std_ref,
    };
    let setup_pic = VkVideoPictureResourceInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        pNext: ptr::null(),
        codedOffset: VkOffset2D { x: 0, y: 0 },
        codedExtent: VkExtent2D { width: 1920, height: 1080 },
        baseArrayLayer: 0,
        imageViewBinding: 31,
    };
    let ref_pic = VkVideoPictureResourceInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        pNext: ptr::null(),
        codedOffset: VkOffset2D { x: 0, y: 0 },
        codedExtent: VkExtent2D { width: 1920, height: 1080 },
        baseArrayLayer: 1,
        imageViewBinding: 32,
    };
    let setup_slot = VkVideoReferenceSlotInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        pNext: ptr::null(),
        slotIndex: 0,
        pPictureResource: &setup_pic,
    };
    let ref_slot = VkVideoReferenceSlotInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        pNext: (&dpb_slot_ext as *const VkVideoDecodeAV1DpbSlotInfoKHR).cast(),
        slotIndex: 1,
        pPictureResource: &ref_pic,
    };
    let decode_info = VkVideoDecodeInfoKHR {
        sType: VK_STRUCTURE_TYPE_VIDEO_DECODE_INFO_KHR,
        pNext: (&av1_pic as *const VkVideoDecodeAV1PictureInfoKHR).cast(),
        flags: 0,
        srcBuffer: 40,
        srcBufferOffset: 256,
        srcBufferRange: 4096,
        dstPictureResource: VkVideoPictureResourceInfoKHR {
            sType: VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
            pNext: ptr::null(),
            codedOffset: VkOffset2D { x: 0, y: 0 },
            codedExtent: VkExtent2D { width: 1920, height: 1080 },
            baseArrayLayer: 0,
            imageViewBinding: 30,
        },
        pSetupReferenceSlot: &setup_slot,
        referenceSlotCount: 1,
        pReferenceSlots: &ref_slot,
    };
    {
        let mut g = enc.acquire().unwrap();
        unsafe { vn_encode_VkVideoDecodeInfoKHR(&mut g, &decode_info) };
        g.write_u32(0xcafe_babe);
    }
    unsafe { dec.set_stream(buf.as_ptr(), buf.len()) };
    let mut out_decode = VkVideoDecodeInfoKHR::default();
    unsafe {
        vn_decode_VkVideoDecodeInfoKHR_temp(&mut dec, &MapLookup, &mut out_decode);
    }
    assert!(!dec.get_fatal());
    assert_eq!(dec.read_u32(), 0xcafe_babe);
    unsafe {
        vn_replace_VkVideoDecodeInfoKHR_handle(&mut out_decode, &MapLookup);
        assert_eq!(out_decode.srcBuffer, 0x2800);
        assert_eq!(out_decode.dstPictureResource.imageViewBinding, 0x1e00);
        assert_eq!((*(*out_decode.pSetupReferenceSlot).pPictureResource).imageViewBinding, 0x1f00);
        let rs0 = &*out_decode.pReferenceSlots;
        assert_eq!((*rs0.pPictureResource).imageViewBinding, 0x2000);
        let rs0_av1 = &*(rs0.pNext as *const VkVideoDecodeAV1DpbSlotInfoKHR);
        assert_eq!((*rs0_av1.pStdReferenceInfo).OrderHint, 6);
        let out_av1 = &*(out_decode.pNext as *const VkVideoDecodeAV1PictureInfoKHR);
        assert_eq!(out_av1.tileCount, 2);
        assert_eq!(std::slice::from_raw_parts(out_av1.pTileSizes, 2), &tile_sizes);
        let out_ti = &*(*out_av1.pStdPictureInfo).pTileInfo;
        assert_eq!(std::slice::from_raw_parts(out_ti.pMiColStarts, 2), &mi_cols);
        assert_eq!(std::slice::from_raw_parts(out_ti.pMiRowStarts, 3), &mi_rows);
        let out_iq = &*(out_av1.pNext as *const VkVideoInlineQueryInfoKHR);
        assert_eq!(out_iq.queryPool, 0x3700);
    }
}

#[test]
fn encoded_parameters_follow_optional_codec_feedback() {
    use venus_renderer::generated::wire_commands::{
        Cmd_vkGetEncodedVideoSessionParametersKHR,
        vn_decode_vkGetEncodedVideoSessionParametersKHR_args_temp,
        vn_encode_vkGetEncodedVideoSessionParametersKHR_reply,
    };

    const DATA: &[u8] = &[0, 0, 0, 1, 0x40, 1, 0x0c];
    const INFO: i32 = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_FEEDBACK_INFO_KHR;
    const HEVC: i32 = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_SESSION_PARAMETERS_FEEDBACK_INFO_KHR;
    for (feedback, fetch) in [(false, false), (false, true), (true, true)] {
        let (_, enc, mut dec) = make_encoder_decoder();
        let mut request = [0u8; 128];
        let mut reply = [0u8; 128];
        unsafe { enc.set_stream(1, request.as_mut_ptr(), request.len(), 0, request.len()) };
        {
            let mut g = enc.acquire().unwrap();
            g.write_u64(20); // device
            g.write_simple_pointer(true);
            g.write_i32(VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_GET_INFO_KHR);
            g.write_simple_pointer(false);
            g.write_u64(30); // session parameters
            if g.write_simple_pointer(feedback) {
                g.write_i32(INFO);
                g.write_simple_pointer(true);
                g.write_i32(HEVC);
                g.write_simple_pointer(false);
            }
            g.write_simple_pointer(true);
            let capacity = if fetch { 32 } else { 0 };
            g.write_u64(capacity);
            g.write_array_size(capacity);
            g.write_u32(0xfeed_beef); // next command must remain unread
        }
        let mut args = Cmd_vkGetEncodedVideoSessionParametersKHR::default();
        // SAFETY: request and reply are disjoint and live throughout this iteration.
        // The decoder owns the output pointers until the reply is serialized.
        unsafe {
            dec.set_stream(request.as_ptr(), request.len());
            vn_decode_vkGetEncodedVideoSessionParametersKHR_args_temp(&mut dec, &MockLookup, &mut args);
            assert!(!dec.get_fatal());
            assert_eq!(dec.read_u32(), 0xfeed_beef);
            assert_eq!((*args.pVideoSessionParametersInfo).videoSessionParameters, 30);
            assert_eq!(args.pFeedbackInfo.is_null(), !feedback);
            if feedback {
                let out = &mut *args.pFeedbackInfo;
                out.hasOverrides = 1;
                let codec = &mut *out.pNext.cast::<VkVideoEncodeH265SessionParametersFeedbackInfoKHR>();
                codec.hasStdPPSOverrides = 1;
            }
            assert_eq!(args.pData.is_null(), !fetch);
            if fetch {
                assert_eq!(*args.pDataSize, 32);
                ptr::copy_nonoverlapping(DATA.as_ptr(), args.pData.cast(), DATA.len());
            }
            *args.pDataSize = DATA.len();
            args.ret = VK_SUCCESS;
            enc.set_stream(2, reply.as_mut_ptr(), reply.len(), 0, reply.len());
            vn_encode_vkGetEncodedVideoSessionParametersKHR_reply(&mut enc.acquire().unwrap(), &args);
            dec.set_stream(reply.as_ptr(), reply.len());
        }
        assert_eq!(dec.read_i32(), VK_COMMAND_TYPE_vkGetEncodedVideoSessionParametersKHR_EXT);
        assert_eq!(dec.read_i32(), VK_SUCCESS);
        assert_eq!(dec.read_simple_pointer(), feedback);
        if feedback {
            assert_eq!(dec.read_i32(), INFO);
            assert!(dec.read_simple_pointer());
            assert_eq!(dec.read_i32(), HEVC);
            assert!(!dec.read_simple_pointer());
            assert_eq!([dec.read_u32(), dec.read_u32(), dec.read_u32()], [0, 0, 1]);
            assert_eq!(dec.read_u32(), 1);
        }
        assert!(dec.read_simple_pointer());
        assert_eq!(dec.read_u64(), DATA.len() as u64);
        if fetch {
            assert_eq!(dec.read_array_size_unchecked(), DATA.len() as u64);
            let offset = reply.len() - dec.remaining();
            assert_eq!(&reply[offset..offset + DATA.len()], DATA);
        } else {
            assert_eq!(dec.read_array_size_unchecked(), 0);
        }
        assert!(!dec.get_fatal());
    }
}
