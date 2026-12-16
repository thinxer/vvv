//! VMApple ARM64 KVM bring-up, PSCI 1.1 / Apple SMCCC hooks, and VGICv3 layout.
use anyhow::{Context, Result};
use base::SafeDescriptor;
use hypervisor::kvm::{Kvm, KvmVcpu, KvmVm};
use hypervisor::{DeviceKind, VcpuAArch64, VcpuFeature, VcpuRegAArch64, Vm};
use kvm_sys::*;
use vm_memory::GuestMemory;

pub const FIRMWARE: u64 = 0x0010_0000;
pub const CONFIG: u64 = 0x0040_0000;
pub const RAM: u64 = 0x1_0000_0000;
pub const BUNDLE: u64 = RAM + (512 << 20);

pub fn create_vm(memory: GuestMemory) -> Result<KvmVm> {
    let vm = KvmVm::new(
        &Kvm::new().context("open /dev/kvm")?,
        memory,
        Default::default(),
    )?;
    // XNU expects the vendor call to preserve x1..x3. KVM's default
    // NOT_SUPPORTED response clears them. Only forward this range.
    vm.enable_hypercalls(0xc100_0000, 0x100)
        .context("forward vendor SMCCC calls")?;
    Ok(vm)
}

fn init_cpu(cpu: &KvmVcpu, power_off: bool) -> Result<()> {
    if power_off {
        cpu.init(&[VcpuFeature::PsciV0_2, VcpuFeature::PowerOff])?;
    } else {
        cpu.init(&[VcpuFeature::PsciV0_2])?;
    }
    // XNU rejects the host default PSCI 1.3. Match the Apple machine's 1.1.
    let version = 0x1_0001u64;
    let reg = kvm_one_reg {
        id: hypervisor::kvm::KvmVcpuRegister::PSCI_VERSION.into(),
        addr: &raw const version as u64,
    };
    // SAFETY: firmware register PSCI_VERSION is a u64. KVM reads it
    // synchronously on this initialized vCPU before its first run.
    if unsafe { base::ioctl_with_ref(cpu, KVM_SET_ONE_REG, &reg) } != 0 {
        return Err(std::io::Error::last_os_error()).context("select PSCI 1.1");
    }
    Ok(())
}

pub fn create_cpu(vm: &KvmVm, id: usize) -> Result<KvmVcpu> {
    let cpu = vm.create_kvm_vcpu(id)?;
    init_cpu(&cpu, id != 0)?;
    Ok(cpu)
}

pub fn power_off_cpu(cpu: &KvmVcpu) -> Result<()> {
    init_cpu(cpu, true)?;
    cpu.set_mp_state(&kvm_mp_state {
        mp_state: KVM_MP_STATE_STOPPED,
    })?;
    Ok(())
}

pub fn set_entry(cpu: &KvmVcpu, entry: u64) -> Result<()> {
    cpu.set_one_reg(VcpuRegAArch64::Pc, entry)?;
    // EL1h, mask D/A/I/F until firmware installs its exception vectors.
    cpu.set_one_reg(VcpuRegAArch64::Pstate, 0x3c5)?;
    Ok(())
}

/// Configure after creating all vCPUs, before running any of them.
pub fn create_gic(vm: &KvmVm) -> Result<SafeDescriptor> {
    let gic = vm.create_device(DeviceKind::ArmVgicV3)?;
    let dist = 0x1000_0000u64;
    let redist = 0x1001_0000u64;
    let irqs = 256u32 + 32; // 256 SPIs plus the SGIs and PPIs
    for (group, attr, addr) in [
        (
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_DIST as u64,
            &raw const dist as u64,
        ),
        (
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_REDIST as u64,
            &raw const redist as u64,
        ),
        (KVM_DEV_ARM_VGIC_GRP_NR_IRQS, 0, &raw const irqs as u64),
        (
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_VGIC_CTRL_INIT as u64,
            0,
        ),
    ] {
        let p = kvm_device_attr {
            group,
            attr,
            addr,
            flags: 0,
        };
        // SAFETY: gic is a live VGICv3 descriptor. The address attributes
        // point to live u64s, NR_IRQS points to a u32, and INIT takes no data.
        if unsafe { base::ioctl_with_ref(&gic, KVM_SET_DEVICE_ATTR, &p) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("set GIC group {group} attribute {attr}"));
        }
    }
    Ok(gic)
}

pub const NR_SPIS: u32 = 256;
// MSI frame covering SPIs 128..255 (INTIDs 160..287).
pub const FIRST_MSI: u32 = 128 + 32;
pub const MSIS: u32 = 128;
pub const MSI_SETSPI_NS: u64 = 0x1fff_0040;
pub const MSI_TYPER: u32 = (1 << 31) | (FIRST_MSI << 16) | MSIS;

pub fn signal_msi(vm: &KvmVm, data: u32) -> Result<()> {
    let intid = data & 0x3ff;
    anyhow::ensure!(
        (FIRST_MSI..FIRST_MSI + MSIS).contains(&intid),
        "invalid MSI interrupt {intid}"
    );
    spi(vm, intid - 32, true)?;
    spi(vm, intid - 32, false)
}

pub fn spi(vm: &KvmVm, index: u32, level: bool) -> Result<()> {
    let line = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | (index + 32);
    vm.set_irq_line(line, level)?;
    Ok(())
}

pub const CPU_OFF: u64 = 0x8400_0002;
pub const CPU_ON: u64 = 0x8400_0003;
pub const CPU_ON64: u64 = 0xc400_0003;

/// XNU relies on the secondary inheriting the current CPU's signing keys.
pub fn start_secondary(caller: &KvmVcpu, target: &KvmVcpu, entry: u64, context: u64) -> Result<()> {
    use aarch64_sys_reg::*;
    for id in [
        APIAKeyLo_EL1,
        APIAKeyHi_EL1,
        APIBKeyLo_EL1,
        APIBKeyHi_EL1,
        APDAKeyLo_EL1,
        APDAKeyHi_EL1,
        APDBKeyLo_EL1,
        APDBKeyHi_EL1,
        APGAKeyLo_EL1,
        APGAKeyHi_EL1,
    ] {
        let value = caller.get_one_reg(VcpuRegAArch64::System(id))?;
        target.set_one_reg(VcpuRegAArch64::System(id), value)?;
    }
    set_entry(target, entry)?;
    target.set_one_reg(VcpuRegAArch64::X(0), context)?;
    target.set_mp_state(&kvm_mp_state {
        mp_state: KVM_MP_STATE_RUNNABLE,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypervisor::{IoOperation, Vcpu, VcpuExit, VcpuRegAArch64::X};
    use vm_memory::GuestAddress;

    #[test]
    #[ignore = "requires Arm KVM and SMCCC forwarding"]
    fn secondary_cpu_mmio() -> Result<()> {
        let ram = GuestMemory::new(&[
            (GuestAddress(FIRMWARE), 1 << 20),
            (GuestAddress(RAM), 2 << 20),
        ])?;
        ram.write_obj_at_addr(0xd4000002u32, GuestAddress(FIRMWARE))?; // hvc #0
        ram.write_obj_at_addr(0xb9000020u32, GuestAddress(FIRMWARE + 4))?; // str w0,[x1]
        let vm = create_vm(ram)?;
        vm.enable_hypercalls(CPU_ON64, 1)?;
        let a = create_cpu(&vm, 0)?;
        let b = create_cpu(&vm, 1)?;
        let _gic = create_gic(&vm)?;
        set_entry(&a, FIRMWARE)?;
        a.set_one_reg(X(0), CPU_ON64)?;
        a.set_one_reg(X(1), 1)?;
        a.set_one_reg(X(2), FIRMWARE + 4)?;
        a.set_one_reg(X(3), 0x1234)?;
        assert!(matches!(a.run()?, VcpuExit::Hypercall));
        assert_eq!(a.get_one_reg(X(0))?, CPU_ON64);
        assert_eq!(a.get_one_reg(X(1))?, 1);
        start_secondary(&a, &b, a.get_one_reg(X(2))?, a.get_one_reg(X(3))?)?;
        b.set_one_reg(X(1), 0x30200000)?;
        assert!(matches!(b.run()?, VcpuExit::Mmio));
        b.handle_mmio(&mut |io| {
            assert_eq!(io.address, 0x30200000);
            let IoOperation::Write(bytes) = io.operation else {
                panic!("expected write")
            };
            assert_eq!(bytes, &0x1234u32.to_le_bytes());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    #[ignore = "requires Arm KVM and SMCCC forwarding"]
    fn secondary_cpu_power_off_and_re_online() -> Result<()> {
        let ram = GuestMemory::new(&[
            (GuestAddress(FIRMWARE), 1 << 20),
            (GuestAddress(RAM), 2 << 20),
        ])?;
        ram.write_obj_at_addr(0xb9000020u32, GuestAddress(FIRMWARE + 4))?; // str w0, [x1]
        ram.write_obj_at_addr(0x52800040u32, GuestAddress(FIRMWARE + 8))?; // mov w0, #0x0002
        ram.write_obj_at_addr(0x72b08000u32, GuestAddress(FIRMWARE + 12))?; // movk w0, #0x8400, lsl #16
        ram.write_obj_at_addr(0xd4000002u32, GuestAddress(FIRMWARE + 16))?; // hvc #0

        let vm = create_vm(ram)?;
        vm.enable_hypercalls(CPU_ON64, 1)?;
        vm.enable_hypercalls(CPU_OFF, 1)?;
        let a = create_cpu(&vm, 0)?;
        let b = create_cpu(&vm, 1)?;
        let _gic = create_gic(&vm)?;

        start_secondary(&a, &b, FIRMWARE + 4, 0x1111)?;
        b.set_one_reg(X(1), 0x3020_0000)?;
        assert!(matches!(b.run()?, VcpuExit::Mmio));
        b.handle_mmio(&mut |io| {
            assert_eq!(io.address, 0x3020_0000);
            let IoOperation::Write(bytes) = io.operation else {
                panic!("expected write")
            };
            assert_eq!(bytes, &0x1111u32.to_le_bytes());
            Ok(())
        })?;

        assert!(matches!(b.run()?, VcpuExit::Hypercall));
        assert_eq!(b.get_one_reg(X(0))? & 0xffff_ffff, CPU_OFF);
        power_off_cpu(&b)?;

        start_secondary(&a, &b, FIRMWARE + 4, 0x2222)?;
        b.set_one_reg(X(1), 0x3020_0000)?;
        assert!(matches!(b.run()?, VcpuExit::Mmio));
        b.handle_mmio(&mut |io| {
            assert_eq!(io.address, 0x3020_0000);
            let IoOperation::Write(bytes) = io.operation else {
                panic!("expected write")
            };
            assert_eq!(bytes, &0x2222u32.to_le_bytes());
            Ok(())
        })?;
        Ok(())
    }
}
