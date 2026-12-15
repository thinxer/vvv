//! VMApple VGICv3 + GICv2m `IrqChip` and `vm_control` tube loop.
//!
//! Ambrosia advertises a GICv2m MSI frame at `0x1fff_0000` (`MSI_SETSPI_NS` at `0x1fff_0040`,
//! INTIDs `160..287` / SPIs `128..255`) rather than a GICv3 ITS. Translating `AddMsiRoute`
//! requests targeting `0x1fff_0040` directly into `KVM_IRQ_ROUTING_IRQCHIP` VGICv3 SPI routes
//! enables kernel `KVM_IRQFD` and `KVM_IOEVENTFD` across all crosvm `VirtioPciDevice` and
//! `VhostUserFrontend` devices without vCPU userspace exits.
use crate::kvm::{self, FIRST_MSI, MSI_SETSPI_NS, MSI_TYPER, MSIS, NR_SPIS};
use anyhow::{Context, Result};
use base::{
    Error as SysError, Event, EventToken, Result as SysResult, SafeDescriptor, Tube, VmEventType,
    WaitContext,
};
use devices::{
    Bus, BusAccessInfo, BusDevice, IrqChip, IrqChipAArch64, IrqChipCap, IrqEdgeEvent,
    IrqEventIndex, IrqEventSource, IrqLevelEvent, Suspendable, VcpuRunState,
};
use hypervisor::{
    DeviceKind, IrqRoute, IrqSource, IrqSourceChip, MPState, VcpuArch,
    kvm::{KvmVcpu, KvmVm},
};
use kvm_sys::kvm_mp_state;
use resources::SystemAllocator;
use std::sync::{Arc, Mutex as StdMutex};
use sync::Mutex;
use vm_control::{
    DeviceId, IrqSetup, PlatformDeviceId, VmIrqRequest, VmMemoryRegionState, VmMemoryRequest,
};

pub const GICV2M_BASE: u64 = 0x1fff_0000;
pub const GICV2M_SIZE: u64 = 0x1000;

pub struct GicV2mIrqChip {
    vm: Arc<KvmVm>,
    _vgic: SafeDescriptor,
    vcpus: Mutex<Vec<Option<Arc<KvmVcpu>>>>,
    routes: Mutex<Vec<IrqRoute>>,
}

impl GicV2mIrqChip {
    pub fn new(vm: Arc<KvmVm>, num_vcpus: usize) -> Result<Self> {
        let vgic = kvm::create_gic(&vm)?;
        let routes: Vec<IrqRoute> = (0..NR_SPIS).map(IrqRoute::gic_irq_route).collect();
        vm.set_gsi_routing(&routes)
            .context("initialize VGICv3 GSI routing")?;
        let mut vcpus = Vec::with_capacity(num_vcpus);
        vcpus.resize_with(num_vcpus, || None);
        Ok(Self {
            vm,
            _vgic: vgic,
            vcpus: Mutex::new(vcpus),
            routes: Mutex::new(routes),
        })
    }

    pub fn translate_route(route: IrqRoute) -> SysResult<IrqRoute> {
        match route.source {
            IrqSource::Msi { address, data, .. } => {
                let intid = data & 0x3ff;
                if address != MSI_SETSPI_NS || !(FIRST_MSI..FIRST_MSI + MSIS).contains(&intid) {
                    return Err(SysError::new(libc::EINVAL));
                }
                Ok(IrqRoute {
                    gsi: route.gsi,
                    source: IrqSource::Irqchip {
                        chip: IrqSourceChip::Gic,
                        pin: intid - 32,
                    },
                })
            }
            _ => Ok(route),
        }
    }
}

impl IrqChip for GicV2mIrqChip {
    fn add_vcpu(&self, vcpu_id: usize, vcpu: Arc<dyn VcpuArch>) -> SysResult<()> {
        let vcpu = Arc::downcast::<KvmVcpu>(vcpu).map_err(|_| SysError::new(libc::EINVAL))?;
        self.vcpus.lock()[vcpu_id] = Some(vcpu);
        Ok(())
    }

    fn register_edge_irq_event(
        &self,
        irq: u32,
        irq_event: &IrqEdgeEvent,
        _source: IrqEventSource,
    ) -> SysResult<Option<IrqEventIndex>> {
        self.vm.register_irqfd(irq, irq_event.get_trigger(), None)?;
        Ok(None)
    }

    fn unregister_edge_irq_event(&self, irq: u32, irq_event: &IrqEdgeEvent) -> SysResult<()> {
        self.vm.unregister_irqfd(irq, irq_event.get_trigger())
    }

    fn register_level_irq_event(
        &self,
        irq: u32,
        irq_event: &IrqLevelEvent,
        _source: IrqEventSource,
    ) -> SysResult<Option<IrqEventIndex>> {
        self.vm
            .register_irqfd(irq, irq_event.get_trigger(), Some(irq_event.get_resample()))?;
        Ok(None)
    }

    fn unregister_level_irq_event(&self, irq: u32, irq_event: &IrqLevelEvent) -> SysResult<()> {
        self.vm.unregister_irqfd(irq, irq_event.get_trigger())
    }

    fn route_irq(&self, route: IrqRoute) -> SysResult<()> {
        let route = Self::translate_route(route)?;
        let mut routes = self.routes.lock();
        routes.retain(|r| r.gsi != route.gsi);
        routes.push(route);
        self.vm.set_gsi_routing(&routes)
    }

    fn set_irq_routes(&self, routes: &[IrqRoute]) -> SysResult<()> {
        let translated = routes
            .iter()
            .cloned()
            .map(Self::translate_route)
            .collect::<SysResult<Vec<_>>>()?;
        let mut current = self.routes.lock();
        *current = translated;
        self.vm.set_gsi_routing(&current)
    }

    fn irq_event_tokens(&self) -> SysResult<Vec<(IrqEventIndex, IrqEventSource, Event)>> {
        Ok(Vec::new())
    }

    fn service_irq(&self, irq: u32, level: bool) -> SysResult<()> {
        kvm::spi(&self.vm, irq, level).map_err(|_| SysError::new(libc::EIO))
    }

    fn service_irq_event(&self, _event_index: IrqEventIndex) -> SysResult<()> {
        Ok(())
    }

    fn broadcast_eoi(&self, _vector: u8) -> SysResult<()> {
        Ok(())
    }

    fn inject_interrupts(&self, _vcpu: &dyn VcpuArch) -> SysResult<()> {
        Ok(())
    }

    fn halted(&self, _vcpu_id: usize) {}

    fn wait_until_runnable(&self, _vcpu: &dyn VcpuArch) -> SysResult<VcpuRunState> {
        Ok(VcpuRunState::Runnable)
    }

    fn kick_halted_vcpus(&self) {}

    fn get_mp_state(&self, vcpu_id: usize) -> SysResult<MPState> {
        match self.vcpus.lock().get(vcpu_id) {
            Some(Some(vcpu)) => Ok(MPState::from(&vcpu.get_mp_state()?)),
            _ => Err(SysError::new(libc::ENOENT)),
        }
    }

    fn set_mp_state(&self, vcpu_id: usize, state: &MPState) -> SysResult<()> {
        match self.vcpus.lock().get(vcpu_id) {
            Some(Some(vcpu)) => vcpu.set_mp_state(&kvm_mp_state::from(state)),
            _ => Err(SysError::new(libc::ENOENT)),
        }
    }

    fn finalize_devices(
        self: Arc<Self>,
        _resources: &mut SystemAllocator,
        _io_bus: &Bus,
        _mmio_bus: &Bus,
    ) -> SysResult<()> {
        Ok(())
    }

    fn process_delayed_irq_events(&self) -> SysResult<()> {
        Ok(())
    }

    fn irq_delayed_event_token(&self) -> SysResult<Option<Event>> {
        Ok(None)
    }

    fn check_capability(&self, c: IrqChipCap) -> bool {
        match c {
            IrqChipCap::MpStateGetSet => true,
        }
    }
}

impl IrqChipAArch64 for GicV2mIrqChip {
    fn get_vgic_version(&self) -> DeviceKind {
        DeviceKind::ArmVgicV3
    }

    fn has_vgic_its(&self) -> bool {
        false
    }

    fn finalize(&self) -> SysResult<()> {
        Ok(())
    }
}

/// GICv2m MMIO frame at `0x1fff_0000` (`MSI_TYPER` + fallback CPU `MSI_SETSPI_NS` doorbell).
pub struct GicV2mFrame {
    vm: Arc<KvmVm>,
}

impl GicV2mFrame {
    pub fn new(vm: Arc<KvmVm>) -> Self {
        Self { vm }
    }
}

impl Suspendable for GicV2mFrame {}

impl BusDevice for GicV2mFrame {
    fn debug_label(&self) -> String {
        "gicv2m".into()
    }

    fn device_id(&self) -> DeviceId {
        PlatformDeviceId::DirectGsi.into()
    }

    fn read(&mut self, info: BusAccessInfo, data: &mut [u8]) {
        match info.offset {
            0x008 if data.len() == 4 => data.copy_from_slice(&MSI_TYPER.to_le_bytes()),
            0xfcc..=0xfff => data.fill(0),
            _ => data.fill(0),
        }
    }

    fn write(&mut self, info: BusAccessInfo, data: &[u8]) {
        if info.offset == 0x040
            && let Ok(bytes) = <[u8; 4]>::try_from(data)
            && let Err(e) = kvm::signal_msi(&self.vm, u32::from_le_bytes(bytes))
        {
            eprintln!("gicv2m MSI error: {e:#}");
        }
    }
}

#[derive(EventToken)]
enum ControlToken {
    Exit,
    VmEvent,
    Irq(usize),
    Memory(usize),
    Device(usize),
}

pub struct ControlServer {
    stop: Event,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = self.stop.signal();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_control_server(
    vm: Arc<KvmVm>,
    irq_chip: Arc<GicV2mIrqChip>,
    allocator: Arc<StdMutex<SystemAllocator>>,
    vm_evt_rdtube: base::RecvTube,
    irq_tubes: Vec<Tube>,
    memory_tubes: Vec<Tube>,
    device_tubes: Vec<Tube>,
    exit_tx: std::sync::mpsc::Sender<Result<std::process::ExitCode>>,
) -> Result<ControlServer> {
    let stop = Event::new().context("create control stop event")?;
    let wait_ctx = WaitContext::build_with(&[
        (&stop, ControlToken::Exit),
        (&vm_evt_rdtube, ControlToken::VmEvent),
    ])
    .context("create control WaitContext")?;
    for (i, tube) in irq_tubes.iter().enumerate() {
        wait_ctx
            .add(tube, ControlToken::Irq(i))
            .context("watch irq tube")?;
    }
    for (i, tube) in memory_tubes.iter().enumerate() {
        wait_ctx
            .add(tube, ControlToken::Memory(i))
            .context("watch memory tube")?;
    }
    for (i, tube) in device_tubes.iter().enumerate() {
        wait_ctx
            .add(tube, ControlToken::Device(i))
            .context("watch device tube")?;
    }

    let handle = std::thread::Builder::new()
        .name("vm-control".into())
        .spawn(move || {
            let mut region_state = VmMemoryRegionState::default();
            while let Ok(events) = wait_ctx.wait() {
                for event in events {
                    if event.is_hungup && !event.is_readable {
                        match event.token {
                            ControlToken::Irq(i) => {
                                let _ = wait_ctx.delete(&irq_tubes[i]);
                            }
                            ControlToken::Memory(i) => {
                                let _ = wait_ctx.delete(&memory_tubes[i]);
                            }
                            ControlToken::Device(i) => {
                                let _ = wait_ctx.delete(&device_tubes[i]);
                            }
                            ControlToken::VmEvent => {
                                let _ = wait_ctx.delete(&vm_evt_rdtube);
                            }
                            ControlToken::Exit => return,
                        }
                        continue;
                    }
                    match event.token {
                        ControlToken::Exit => return,
                        ControlToken::VmEvent => match vm_evt_rdtube.recv::<VmEventType>() {
                            Ok(VmEventType::Exit) => {
                                let _ = exit_tx.send(Ok(std::process::ExitCode::SUCCESS));
                                return;
                            }
                            Ok(VmEventType::Reset) => {
                                let _ = exit_tx.send(Ok(std::process::ExitCode::from(32)));
                                return;
                            }
                            Ok(
                                VmEventType::Crash
                                | VmEventType::DeviceCrashed
                                | VmEventType::GuestPanic,
                            )
                            | Ok(VmEventType::Panic(_)) => {
                                let _ = exit_tx.send(Err(anyhow::anyhow!("virtio device crashed")));
                                return;
                            }
                            Ok(VmEventType::WatchdogReset) => {
                                let _ = exit_tx.send(Ok(std::process::ExitCode::from(36)));
                                return;
                            }
                            Err(_) => {
                                let _ = wait_ctx.delete(&vm_evt_rdtube);
                            }
                        },
                        ControlToken::Irq(i) => {
                            let tube = &irq_tubes[i];
                            match tube.recv::<VmIrqRequest>() {
                                Ok(req) => {
                                    let mut sys_alloc = allocator.lock().unwrap();
                                    let resp = req.execute(
                                        |setup| match setup {
                                            IrqSetup::Event(irq, ev, dev_id, queue_id, name) => {
                                                let edge =
                                                    IrqEdgeEvent::from_event(ev.try_clone()?);
                                                irq_chip.register_edge_irq_event(
                                                    irq,
                                                    &edge,
                                                    IrqEventSource {
                                                        device_id: dev_id,
                                                        queue_id,
                                                        device_name: name,
                                                    },
                                                )?;
                                                Ok(())
                                            }
                                            IrqSetup::Route(route) => irq_chip.route_irq(route),
                                            IrqSetup::UnRegister(irq, ev) => {
                                                let edge =
                                                    IrqEdgeEvent::from_event(ev.try_clone()?);
                                                irq_chip.unregister_edge_irq_event(irq, &edge)
                                            }
                                        },
                                        &mut sys_alloc,
                                    );
                                    if tube.send(&resp).is_err() {
                                        let _ = wait_ctx.delete(tube);
                                    }
                                }
                                Err(_) => {
                                    let _ = wait_ctx.delete(tube);
                                }
                            }
                        }
                        ControlToken::Memory(i) => {
                            let tube = &memory_tubes[i];
                            match tube.recv::<VmMemoryRequest>() {
                                Ok(req) => {
                                    let mut sys_alloc = allocator.lock().unwrap();
                                    let resp = req.execute(
                                        tube,
                                        &*vm,
                                        &mut sys_alloc,
                                        None,
                                        &mut region_state,
                                        false,
                                    );
                                    if tube.send(&resp).is_err() {
                                        let _ = wait_ctx.delete(tube);
                                    }
                                }
                                Err(_) => {
                                    let _ = wait_ctx.delete(tube);
                                }
                            }
                        }
                        ControlToken::Device(i) => {
                            let _ = wait_ctx.delete(&device_tubes[i]);
                        }
                    }
                }
            }
        })
        .context("spawn vm-control thread")?;

    Ok(ControlServer {
        stop,
        thread: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use resources::PciAddress;

    #[test]
    fn gicv2m_msi_routes_translate_to_vgic_spi_pins() {
        for intid in FIRST_MSI..FIRST_MSI + MSIS {
            let route = IrqRoute {
                gsi: 256 + (intid - FIRST_MSI),
                source: IrqSource::Msi {
                    address: MSI_SETSPI_NS,
                    data: intid,
                    pci_address: PciAddress::new(0, 0, 2, 0).unwrap(),
                },
            };
            let translated = GicV2mIrqChip::translate_route(route).unwrap();
            assert_eq!(translated.gsi, 256 + (intid - FIRST_MSI));
            assert_eq!(
                translated.source,
                IrqSource::Irqchip {
                    chip: IrqSourceChip::Gic,
                    pin: intid - 32,
                }
            );
        }
    }

    #[test]
    fn gicv2m_rejects_wrong_doorbell_or_out_of_range_spi() {
        let pci_address = PciAddress::new(0, 0, 2, 0).unwrap();
        for (address, data) in [
            (0x1fff_0000, FIRST_MSI),
            (MSI_SETSPI_NS, FIRST_MSI - 1),
            (MSI_SETSPI_NS, FIRST_MSI + MSIS),
        ] {
            let route = IrqRoute {
                gsi: 300,
                source: IrqSource::Msi {
                    address,
                    data,
                    pci_address,
                },
            };
            assert!(GicV2mIrqChip::translate_route(route).is_err());
        }
    }
}
