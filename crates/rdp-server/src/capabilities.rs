use ironrdp_pdu::rdp::capability_sets::{
    self, CapabilitySet, CmdFlags, GeneralExtraFlags, LargePointerSupportFlags,
};

use crate::acceptor::DesktopSize;

/// Default MultifragmentUpdate reassembly limit (8 MiB; larger values cause mstsc to reject).
pub const DEFAULT_MAX_REQUEST_SIZE: u32 = 8 * 1024 * 1024;

const MIN_REQUEST_SIZE_FOR_96X96: u32 = 38_055;
const MIN_REQUEST_SIZE_FOR_384X384: u32 = 608_299;

/// Build standard server capability sets advertised in `DemandActive`.
pub fn server_capabilities(size: DesktopSize, max_request_size: u32) -> Vec<CapabilitySet> {
    let mut caps = vec![
        CapabilitySet::General(capability_sets::General {
            extra_flags: GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED,
            refresh_rect_support: true,
            suppress_output_support: true,
            ..Default::default()
        }),
        CapabilitySet::Bitmap(capability_sets::Bitmap {
            pref_bits_per_pix: 32,
            desktop_width: size.width,
            desktop_height: size.height,
            desktop_resize_flag: true,
            drawing_flags: capability_sets::BitmapDrawingFlags::empty(),
        }),
        CapabilitySet::Order(capability_sets::Order::new(
            capability_sets::OrderFlags::empty(),
            capability_sets::OrderSupportExFlags::empty(),
            2048,
            224,
        )),
        CapabilitySet::SurfaceCommands(capability_sets::SurfaceCommands {
            flags: CmdFlags::all(),
        }),
        CapabilitySet::Pointer(capability_sets::Pointer {
            color_pointer_cache_size: 2048,
            pointer_cache_size: 2048,
        }),
        CapabilitySet::Input(capability_sets::Input {
            input_flags: capability_sets::InputFlags::SCANCODES
                | capability_sets::InputFlags::MOUSE_RELATIVE
                | capability_sets::InputFlags::MOUSEX
                | capability_sets::InputFlags::FASTPATH_INPUT
                | capability_sets::InputFlags::UNICODE
                | capability_sets::InputFlags::FASTPATH_INPUT_2,
            keyboard_layout: 0,
            keyboard_type: None,
            keyboard_subtype: 0,
            keyboard_function_key: 128,
            keyboard_ime_filename: String::new(),
        }),
        CapabilitySet::VirtualChannel(capability_sets::VirtualChannel {
            flags: capability_sets::VirtualChannelFlags::NO_COMPRESSION,
            chunk_size: None,
        }),
        CapabilitySet::MultiFragmentUpdate(capability_sets::MultifragmentUpdate { max_request_size }),
        CapabilitySet::BitmapCodecs(capability_sets::BitmapCodecs(Vec::new())),
    ];

    let mut large_pointer = LargePointerSupportFlags::empty();
    if max_request_size >= MIN_REQUEST_SIZE_FOR_96X96 {
        large_pointer |= LargePointerSupportFlags::UP_TO_96X96_PIXELS;
    }
    if max_request_size >= MIN_REQUEST_SIZE_FOR_384X384 {
        large_pointer |= LargePointerSupportFlags::UP_TO_384X384_PIXELS;
    }
    if !large_pointer.is_empty() {
        caps.push(CapabilitySet::LargePointer(capability_sets::LargePointer {
            flags: large_pointer,
        }));
    }

    caps
}
