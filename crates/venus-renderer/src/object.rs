//! Context-local object table tracking all Vulkan handles exposed to the guest.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::cs::HandleLookup;
use crate::device::{VenusCommandPool, VenusDescriptorPool, VenusDevice};
use crate::generated::vk_sys::{
    VkObjectType, VK_OBJECT_TYPE_COMMAND_BUFFER, VK_OBJECT_TYPE_COMMAND_POOL,
    VK_OBJECT_TYPE_DESCRIPTOR_POOL, VK_OBJECT_TYPE_DESCRIPTOR_SET, VK_OBJECT_TYPE_DEVICE,
    VK_OBJECT_TYPE_DEVICE_MEMORY, VK_OBJECT_TYPE_IMAGE, VK_OBJECT_TYPE_INSTANCE,
    VK_OBJECT_TYPE_PHYSICAL_DEVICE, VK_OBJECT_TYPE_QUEUE,
};
use crate::instance::VenusInstance;
use crate::memory::VenusDeviceMemory;
use crate::nvidia_quirks::NvOptimalRedirectMeta;
use crate::physical_device::VenusPhysicalDevice;
use crate::queue::VenusQueue;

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

pub struct ObjectTable {
    map: RwLock<HashMap<u64, ObjectEntry>>,
}

impl ObjectTable {
    pub fn new() -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
        }
    }

    pub fn reserve_check(&self, id: u64) -> bool {
        if id == 0 {
            return false;
        }
        !self.map.read().unwrap().contains_key(&id)
    }

    pub fn has_type(&self, id: u64, obj_type: VkObjectType) -> bool {
        if id == 0 {
            return true;
        }
        self.map
            .read()
            .unwrap()
            .get(&id)
            .is_some_and(|e| e.obj_type == obj_type)
    }

    pub fn insert(&self, id: u64, obj_type: VkObjectType, handle: u64, payload: ObjectPayload) -> bool {
        if id == 0 {
            return false;
        }
        let mut g = self.map.write().unwrap();
        if g.contains_key(&id) {
            return false;
        }
        g.insert(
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
        let mut g = self.map.write().unwrap();
        if g.get(&id).is_some_and(|e| e.obj_type == obj_type) {
            g.remove(&id)
        } else {
            None
        }
    }

    pub fn remove_any(&self, id: u64) -> Option<ObjectEntry> {
        self.map.write().unwrap().remove(&id)
    }

    pub fn remove_ids(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut g = self.map.write().unwrap();
        for &id in ids {
            g.remove(&id);
        }
    }

    pub fn clear(&self) {
        self.map.write().unwrap().clear();
    }

    pub fn get_entry(&self, id: u64) -> Option<ObjectEntry> {
        self.map.read().unwrap().get(&id).cloned()
    }

    pub fn get_instance(&self, id: u64) -> Option<Arc<VenusInstance>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Instance(inst),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_INSTANCE => Some(inst.clone()),
            _ => None,
        }
    }

    pub fn get_physical_device(&self, id: u64) -> Option<Arc<VenusPhysicalDevice>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::PhysicalDevice(pd),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_PHYSICAL_DEVICE => Some(pd.clone()),
            _ => None,
        }
    }

    pub fn get_device(&self, id: u64) -> Option<Arc<VenusDevice>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Device(dev),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DEVICE => Some(dev.clone()),
            _ => None,
        }
    }

    pub fn get_queue(&self, id: u64) -> Option<Arc<VenusQueue>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Queue(q),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_QUEUE => Some(q.clone()),
            _ => None,
        }
    }

    pub fn get_device_memory(&self, id: u64) -> Option<Arc<VenusDeviceMemory>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DeviceMemory(mem),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DEVICE_MEMORY => Some(mem.clone()),
            _ => None,
        }
    }

    pub fn get_image_shifted_plane0_offset(&self, id: u64) -> u64 {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Image { shifted_plane0_offset, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_IMAGE => *shifted_plane0_offset,
            _ => 0,
        }
    }

    pub fn get_image_nv_optimal_redirect(&self, id: u64) -> Option<NvOptimalRedirectMeta> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::Image { nv_optimal_redirect, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_IMAGE => *nv_optimal_redirect,
            _ => None,
        }
    }

    pub fn get_descriptor_pool(&self, id: u64) -> Option<Arc<VenusDescriptorPool>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DescriptorPool(p),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DESCRIPTOR_POOL => Some(p.clone()),
            _ => None,
        }
    }

    pub fn get_command_pool(&self, id: u64) -> Option<Arc<VenusCommandPool>> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::CommandPool(p),
                ..
            }) if *obj_type == VK_OBJECT_TYPE_COMMAND_POOL => Some(p.clone()),
            _ => None,
        }
    }

    pub fn get_descriptor_set_pool(&self, id: u64) -> Option<u64> {
        match self.map.read().unwrap().get(&id) {
            Some(ObjectEntry {
                obj_type,
                payload: ObjectPayload::DescriptorSet { pool_id, .. },
                ..
            }) if *obj_type == VK_OBJECT_TYPE_DESCRIPTOR_SET => Some(*pool_id),
            _ => None,
        }
    }

    pub fn get_command_buffer_info(&self, id: u64) -> Option<(u64, u64)> {
        match self.map.read().unwrap().get(&id) {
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
        self.map
            .read()
            .unwrap()
            .get(&id)
            .filter(|e| e.obj_type == obj_type)
            .map_or(0, |e| e.handle)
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
}
