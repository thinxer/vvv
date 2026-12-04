//! Context-local object table tracking all Vulkan handles exposed to the guest.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

use crate::cs::HandleLookup;
use crate::device::{VenusCommandPool, VenusDescriptorPool, VenusDevice};
use crate::generated::vk_sys::*;
use crate::instance::VenusInstance;
use crate::memory::VenusDeviceMemory;
use crate::nvidia_quirks::NvOptimalRedirectMeta;
use crate::physical_device::VenusPhysicalDevice;
use crate::queue::VenusQueue;

const RECENT_REMOVED_CAP: usize = 512;

fn vk_object_type_name(obj_type: VkObjectType) -> &'static str {
    match obj_type {
        VK_OBJECT_TYPE_UNKNOWN => "UNKNOWN",
        VK_OBJECT_TYPE_INSTANCE => "INSTANCE",
        VK_OBJECT_TYPE_PHYSICAL_DEVICE => "PHYSICAL_DEVICE",
        VK_OBJECT_TYPE_DEVICE => "DEVICE",
        VK_OBJECT_TYPE_QUEUE => "QUEUE",
        VK_OBJECT_TYPE_SEMAPHORE => "SEMAPHORE",
        VK_OBJECT_TYPE_COMMAND_BUFFER => "COMMAND_BUFFER",
        VK_OBJECT_TYPE_FENCE => "FENCE",
        VK_OBJECT_TYPE_DEVICE_MEMORY => "DEVICE_MEMORY",
        VK_OBJECT_TYPE_BUFFER => "BUFFER",
        VK_OBJECT_TYPE_IMAGE => "IMAGE",
        VK_OBJECT_TYPE_EVENT => "EVENT",
        VK_OBJECT_TYPE_QUERY_POOL => "QUERY_POOL",
        VK_OBJECT_TYPE_BUFFER_VIEW => "BUFFER_VIEW",
        VK_OBJECT_TYPE_IMAGE_VIEW => "IMAGE_VIEW",
        VK_OBJECT_TYPE_SHADER_MODULE => "SHADER_MODULE",
        VK_OBJECT_TYPE_PIPELINE_CACHE => "PIPELINE_CACHE",
        VK_OBJECT_TYPE_PIPELINE_LAYOUT => "PIPELINE_LAYOUT",
        VK_OBJECT_TYPE_RENDER_PASS => "RENDER_PASS",
        VK_OBJECT_TYPE_PIPELINE => "PIPELINE",
        VK_OBJECT_TYPE_DESCRIPTOR_SET_LAYOUT => "DESCRIPTOR_SET_LAYOUT",
        VK_OBJECT_TYPE_SAMPLER => "SAMPLER",
        VK_OBJECT_TYPE_DESCRIPTOR_POOL => "DESCRIPTOR_POOL",
        VK_OBJECT_TYPE_DESCRIPTOR_SET => "DESCRIPTOR_SET",
        VK_OBJECT_TYPE_FRAMEBUFFER => "FRAMEBUFFER",
        VK_OBJECT_TYPE_COMMAND_POOL => "COMMAND_POOL",
        VK_OBJECT_TYPE_DESCRIPTOR_UPDATE_TEMPLATE => "DESCRIPTOR_UPDATE_TEMPLATE",
        VK_OBJECT_TYPE_SAMPLER_YCBCR_CONVERSION => "SAMPLER_YCBCR_CONVERSION",
        VK_OBJECT_TYPE_PRIVATE_DATA_SLOT => "PRIVATE_DATA_SLOT",
        VK_OBJECT_TYPE_SURFACE_KHR => "SURFACE_KHR",
        VK_OBJECT_TYPE_SWAPCHAIN_KHR => "SWAPCHAIN_KHR",
        VK_OBJECT_TYPE_VIDEO_SESSION_KHR => "VIDEO_SESSION_KHR",
        VK_OBJECT_TYPE_VIDEO_SESSION_PARAMETERS_KHR => "VIDEO_SESSION_PARAMETERS_KHR",
        VK_OBJECT_TYPE_ACCELERATION_STRUCTURE_KHR => "ACCELERATION_STRUCTURE_KHR",
        _ => "OTHER",
    }
}

#[derive(Clone)]
pub enum ObjectPayload {
    Instance(Arc<VenusInstance>),
    PhysicalDevice(Arc<VenusPhysicalDevice>),
    Device(Arc<VenusDevice>),
    Queue(Arc<VenusQueue>),
    DeviceMemory(Arc<VenusDeviceMemory>),
    Image {
        dev_id: u64,
        shifted_plane0_offset: u64,
        nv_optimal_redirect: Option<NvOptimalRedirectMeta>,
    },
    DescriptorPool(Arc<VenusDescriptorPool>),
    CommandPool(Arc<VenusCommandPool>),
    DescriptorSet { dev_id: u64, pool_id: u64 },
    CommandBuffer { dev_id: u64, pool_id: u64 },
    Simple { dev_id: u64 },
}

#[derive(Clone)]
pub struct ObjectEntry {
    pub obj_type: VkObjectType,
    pub handle: u64,
    pub payload: ObjectPayload,
}

struct ObjectTableInner {
    map: HashMap<u64, ObjectEntry>,
    recent_removed: VecDeque<(u64, VkObjectType)>,
}

impl ObjectTableInner {
    fn record_removed(&mut self, id: u64, obj_type: VkObjectType) {
        if self.recent_removed.len() >= RECENT_REMOVED_CAP {
            self.recent_removed.pop_front();
        }
        self.recent_removed.push_back((id, obj_type));
    }
}

pub struct ObjectTable {
    inner: RwLock<ObjectTableInner>,
}

impl ObjectTable {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(ObjectTableInner {
                map: HashMap::new(),
                recent_removed: VecDeque::with_capacity(RECENT_REMOVED_CAP),
            }),
        }
    }

    pub fn reserve_check(&self, id: u64) -> bool {
        if id == 0 {
            return false;
        }
        !self.inner.read().unwrap().map.contains_key(&id)
    }

    pub fn has_type(&self, id: u64, obj_type: VkObjectType) -> bool {
        if id == 0 {
            return true;
        }
        self.inner
            .read()
            .unwrap()
            .map
            .get(&id)
            .is_some_and(|e| e.obj_type == obj_type)
    }

    pub fn insert(&self, id: u64, obj_type: VkObjectType, handle: u64, payload: ObjectPayload) -> bool {
        if id == 0 {
            return false;
        }
        let mut g = self.inner.write().unwrap();
        if g.map.contains_key(&id) {
            return false;
        }
        g.map.insert(
            id,
            ObjectEntry {
                obj_type,
                handle,
                payload,
            },
        );
        true
    }

    pub fn remove_typed(&self, obj_type: VkObjectType, id: u64) -> Option<ObjectEntry> {
        let mut g = self.inner.write().unwrap();
        if g.map.get(&id).is_some_and(|e| e.obj_type == obj_type) {
            let entry = g.map.remove(&id);
            if let Some(ref e) = entry {
                g.record_removed(id, e.obj_type);
            }
            entry
        } else {
            None
        }
    }

    pub fn remove_any(&self, id: u64) -> Option<ObjectEntry> {
        let mut g = self.inner.write().unwrap();
        let entry = g.map.remove(&id);
        if let Some(ref e) = entry {
            g.record_removed(id, e.obj_type);
        }
        entry
    }

    pub fn remove_ids(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut g = self.inner.write().unwrap();
        for &id in ids {
            if let Some(e) = g.map.remove(&id) {
                g.record_removed(id, e.obj_type);
            }
        }
    }

    pub fn clear(&self) {
        let mut g = self.inner.write().unwrap();
        g.map.clear();
        g.recent_removed.clear();
    }

    pub fn get_entry(&self, id: u64) -> Option<ObjectEntry> {
        self.inner.read().unwrap().map.get(&id).cloned()
    }

    pub fn get_instance(&self, id: u64) -> Option<Arc<VenusInstance>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Instance(inst),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_INSTANCE => Some(inst.clone()),
            _ => None,
        }
    }

    pub fn get_physical_device(&self, id: u64) -> Option<Arc<VenusPhysicalDevice>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::PhysicalDevice(pd),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_PHYSICAL_DEVICE => Some(pd.clone()),
            _ => None,
        }
    }

    pub fn get_device(&self, id: u64) -> Option<Arc<VenusDevice>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Device(dev),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DEVICE => Some(dev.clone()),
            _ => None,
        }
    }

    pub fn get_queue(&self, id: u64) -> Option<Arc<VenusQueue>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Queue(q),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_QUEUE => Some(q.clone()),
            _ => None,
        }
    }

    pub fn get_device_memory(&self, id: u64) -> Option<Arc<VenusDeviceMemory>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DeviceMemory(mem),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DEVICE_MEMORY => Some(mem.clone()),
            _ => None,
        }
    }

    pub fn get_image_shifted_plane0_offset(&self, id: u64) -> u64 {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Image { shifted_plane0_offset, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_IMAGE => *shifted_plane0_offset,
            _ => 0,
        }
    }

    pub fn get_image_nv_optimal_redirect(&self, id: u64) -> Option<NvOptimalRedirectMeta> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Image { nv_optimal_redirect, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_IMAGE => *nv_optimal_redirect,
            _ => None,
        }
    }

    pub fn get_descriptor_pool(&self, id: u64) -> Option<Arc<VenusDescriptorPool>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DescriptorPool(p),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DESCRIPTOR_POOL => Some(p.clone()),
            _ => None,
        }
    }

    pub fn get_command_pool(&self, id: u64) -> Option<Arc<VenusCommandPool>> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::CommandPool(p),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_COMMAND_POOL => Some(p.clone()),
            _ => None,
        }
    }

    pub fn get_descriptor_set_pool(&self, id: u64) -> Option<u64> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DescriptorSet { pool_id, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DESCRIPTOR_SET => Some(*pool_id),
            _ => None,
        }
    }

    pub fn get_command_buffer_info(&self, id: u64) -> Option<(u64, u64)> {
        match self.inner.read().unwrap().map.get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::CommandBuffer { dev_id, pool_id },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_COMMAND_BUFFER => Some((*dev_id, *pool_id)),
            _ => None,
        }
    }
}

impl HandleLookup for ObjectTable {
    fn validate_handle(&self, id: u64, obj_type: i32) -> bool {
        self.has_type(id, obj_type)
    }

    fn resolve_handle(&self, id: u64, obj_type: i32) -> u64 {
        if id == 0 {
            return 0;
        }
        self.inner
            .read()
            .unwrap()
            .map
            .get(&id)
            .filter(|e| e.obj_type == obj_type)
            .map_or(0, |e| e.handle)
    }

    fn describe_invalid_handle(&self, id: u64, obj_type: i32) -> String {
        let g = self.inner.read().unwrap();
        let expected = vk_object_type_name(obj_type);
        if let Some(entry) = g.map.get(&id) {
            let actual = vk_object_type_name(entry.obj_type);
            return format!(
                "WRONG_TYPE id={id} expected={expected}({obj_type}) actual={actual}({})",
                entry.obj_type
            );
        }
        if let Some(&(_, was_type)) = g.recent_removed.iter().rev().find(|&&(rid, _)| rid == id) {
            let was = vk_object_type_name(was_type);
            return format!(
                "ALREADY_DESTROYED id={id} expected={expected}({obj_type}) was={was}({was_type})"
            );
        }
        format!(
            "NEVER_SEEN_OR_EVICTED id={id} expected={expected}({obj_type}) live_objects={}",
            g.map.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_table_lifecycle_and_handle_lookup() {
        let tbl = ObjectTable::new();
        assert!(!tbl.reserve_check(0));
        assert!(tbl.reserve_check(10));
        assert!(tbl.has_type(0, VK_OBJECT_TYPE_INSTANCE));
        assert_eq!(tbl.resolve_handle(0, VK_OBJECT_TYPE_INSTANCE), 0);
        assert!(!tbl.insert(0, VK_OBJECT_TYPE_INSTANCE, 0x100, ObjectPayload::Simple { dev_id: 1 }));

        let meta = NvOptimalRedirectMeta::new(1920, 1080, 4, None);
        assert!(tbl.insert(10, VK_OBJECT_TYPE_IMAGE, 0xaaa, ObjectPayload::Image {
            dev_id: 1,
            shifted_plane0_offset: 0,
            nv_optimal_redirect: Some(meta),
        }));
        assert!(!tbl.reserve_check(10));
        assert!(!tbl.insert(10, VK_OBJECT_TYPE_IMAGE, 0xbbb, ObjectPayload::Simple { dev_id: 1 }));
        assert!(tbl.has_type(10, VK_OBJECT_TYPE_IMAGE));
        assert!(!tbl.has_type(10, VK_OBJECT_TYPE_DEVICE));
        assert!(tbl.validate_handle(10, VK_OBJECT_TYPE_IMAGE));
        assert!(!tbl.validate_handle(10, VK_OBJECT_TYPE_DEVICE));
        assert_eq!(tbl.resolve_handle(10, VK_OBJECT_TYPE_IMAGE), 0xaaa);
        assert_eq!(tbl.resolve_handle(10, VK_OBJECT_TYPE_DEVICE), 0);
        assert_eq!(tbl.get_image_nv_optimal_redirect(10), Some(meta));

        // Mismatched type preserves entry.
        assert!(tbl.remove_typed(VK_OBJECT_TYPE_DEVICE, 10).is_none());
        assert!(tbl.get_entry(10).is_some());
        assert_eq!(tbl.remove_typed(VK_OBJECT_TYPE_IMAGE, 10).unwrap().handle, 0xaaa);
        assert!(tbl.get_entry(10).is_none());

        assert!(tbl.insert(20, VK_OBJECT_TYPE_COMMAND_BUFFER, 0x200, ObjectPayload::CommandBuffer {
            dev_id: 7,
            pool_id: 8,
        }));
        assert!(tbl.insert(21, VK_OBJECT_TYPE_DESCRIPTOR_SET, 0x210, ObjectPayload::DescriptorSet {
            dev_id: 7,
            pool_id: 9,
        }));
        assert_eq!(tbl.get_command_buffer_info(20), Some((7, 8)));
        assert_eq!(tbl.get_descriptor_set_pool(21), Some(9));

        tbl.remove_ids(&[20]);
        assert!(tbl.get_entry(20).is_none());
        assert!(tbl.get_entry(21).is_some());

        tbl.clear();
        assert!(tbl.get_entry(21).is_none());
    }

    #[test]
    fn describe_invalid_handle_distinguishes_wrong_type_destroyed_and_evicted() {
        let tbl = ObjectTable::new();
        assert!(tbl.insert(
            100,
            VK_OBJECT_TYPE_BUFFER,
            0x100,
            ObjectPayload::Simple { dev_id: 1 }
        ));
        assert!(tbl.describe_invalid_handle(100, VK_OBJECT_TYPE_IMAGE_VIEW).starts_with("WRONG_TYPE id=100"));

        assert!(tbl.remove_typed(VK_OBJECT_TYPE_BUFFER, 100).is_some());
        let desc = tbl.describe_invalid_handle(100, VK_OBJECT_TYPE_BUFFER);
        assert!(desc.starts_with("ALREADY_DESTROYED id=100"));
        assert!(desc.contains("was=BUFFER"));

        let missing = tbl.describe_invalid_handle(999, VK_OBJECT_TYPE_SAMPLER);
        assert!(missing.starts_with("NEVER_SEEN_OR_EVICTED id=999"));

        // Inserting and removing more than RECENT_REMOVED_CAP entries evicts the oldest tombstone.
        for i in 0..=RECENT_REMOVED_CAP {
            let id = 10_000 + i as u64;
            assert!(tbl.insert(id, VK_OBJECT_TYPE_SAMPLER, id, ObjectPayload::Simple { dev_id: 1 }));
            assert!(tbl.remove_any(id).is_some());
        }
        assert!(tbl.describe_invalid_handle(100, VK_OBJECT_TYPE_BUFFER).starts_with("NEVER_SEEN_OR_EVICTED"));
        assert!(tbl.describe_invalid_handle(10_000, VK_OBJECT_TYPE_SAMPLER).starts_with("NEVER_SEEN_OR_EVICTED"));
        assert!(tbl.describe_invalid_handle(10_000 + RECENT_REMOVED_CAP as u64, VK_OBJECT_TYPE_SAMPLER).starts_with("ALREADY_DESTROYED"));
    }
}
