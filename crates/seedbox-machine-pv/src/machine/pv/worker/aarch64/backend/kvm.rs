//! Linux arm64 KVM adapter, with forwarded PSCI, in-kernel GICv3, dirty-page
//! tracking, and full architectural snapshot/restore/reset.
use super::{Architecture, Backend, Exit, Memory, Result};
use crate::machine::pv::worker::{evidence::arm, memory::GRANULE};
use kvm_bindings::*;
use kvm_ioctls::{DeviceFd, Kvm, VcpuExit, VcpuFd, VmFd};
use std::{collections::BTreeMap, mem::offset_of, rc::Rc};

const GIC_MAGIC: &[u8; 8] = b"KVMGICV3";
const RAM_GPA: u64 = 0x4000_0000;
const PAGE_GPA: u64 = 0x0a00_0000;

pub(crate) struct Native {
    kvm: Kvm,
    cpu: VcpuFd,
    gic: DeviceFd,
    vm: VmFd,
    ram: Rc<Memory>,
    page: Rc<Memory>,
    held: bool,
    /// KVM completes MMIO reads/writes (writing `rt` and advancing `PC += 4`)
    /// lazily on the next `KVM_RUN` (`vcpu->mmio_needed`). Track whether the
    /// last completed exit was MMIO so architectural captures and stopped
    /// evidence flush it via a zero-instruction `immediate_exit` `KVM_RUN`.
    mmio_pending: bool,
    entered: bool,
    tracking: bool,
    poisoned: bool,
}

fn checked<T>(operation: &str, result: std::result::Result<T, kvm_ioctls::Error>) -> Result<T> {
    result.map_err(|e| format!("PV {operation}: {e}"))
}

const CORE: u64 = 0x6030_0000_0010_0000;
const SYSTEM: u64 = 0x6030_0000_0013_0000;

fn system_id(register: u16) -> u64 {
    match register {
        0xe208 => CORE | 68,
        0xc208 => CORE | 62,
        0xc201 => CORE | 70,
        0xc200 => CORE | 72,
        0xdf1a => SYSTEM | 0xdf02,
        0xdf02 => SYSTEM | 0xdf1a,
        value => SYSTEM | value as u64,
    }
}

fn simd_id(n: usize) -> u64 {
    let word = (offset_of!(kvm_regs, fp_regs) + offset_of!(user_fpsimd_state, vregs) + n * 16) / 4;
    (CORE & !(0xf << 52)) | KVM_REG_SIZE_U128 | word as u64
}

fn fp_ctrl_id(offset: usize) -> u64 {
    (CORE & !(0xf << 52)) | KVM_REG_SIZE_U32 | ((offset_of!(kvm_regs, fp_regs) + offset) / 4) as u64
}

/// Encoded KVM VGICv3 + banked SPSR snapshot stored in `Architecture::gic`.
struct KvmGicBlob {
    mpidr: u64,
    saved_psrs: [u64; 5],
    dist_ctlr: u32,
    dist_regs: Vec<(u32, u32)>,
    redist_waker: u32,
    redist_ctlr: u32,
    redist_regs: Vec<(u32, u32)>,
    line_levels: Vec<(u32, u32)>,
}

impl KvmGicBlob {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            64 + (self.dist_regs.len() + self.redist_regs.len() + self.line_levels.len()) * 8,
        );
        out.extend_from_slice(GIC_MAGIC);
        out.extend_from_slice(&self.mpidr.to_le_bytes());
        for psr in self.saved_psrs {
            out.extend_from_slice(&psr.to_le_bytes());
        }
        out.extend_from_slice(&self.dist_ctlr.to_le_bytes());
        out.extend_from_slice(&self.redist_waker.to_le_bytes());
        out.extend_from_slice(&self.redist_ctlr.to_le_bytes());
        for list in [&self.dist_regs, &self.redist_regs, &self.line_levels] {
            out.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for &(k, v) in list {
                out.extend_from_slice(&k.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cur = bytes;
        fn take<'a>(cur: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
            if cur.len() < n {
                return Err("PV KVM GIC snapshot truncated".into());
            }
            let (head, tail) = cur.split_at(n);
            *cur = tail;
            Ok(head)
        }
        let u32_le = |cur: &mut &[u8]| -> Result<u32> {
            Ok(u32::from_le_bytes(
                take(cur, 4)?.try_into().expect("4 bytes"),
            ))
        };
        let u64_le = |cur: &mut &[u8]| -> Result<u64> {
            Ok(u64::from_le_bytes(
                take(cur, 8)?.try_into().expect("8 bytes"),
            ))
        };
        if take(&mut cur, 8)? != GIC_MAGIC {
            return Err("PV KVM GIC snapshot bad magic".into());
        }
        let mpidr = u64_le(&mut cur)?;
        let mut saved_psrs = [0u64; 5];
        for psr in &mut saved_psrs {
            *psr = u64_le(&mut cur)?;
        }
        let dist_ctlr = u32_le(&mut cur)?;
        let redist_waker = u32_le(&mut cur)?;
        let redist_ctlr = u32_le(&mut cur)?;
        let mut lists = Vec::with_capacity(3);
        for _ in 0..3 {
            let len = u32_le(&mut cur)? as usize;
            if len > 16384 {
                return Err("PV KVM GIC snapshot list oversized".into());
            }
            let mut list = Vec::with_capacity(len);
            for _ in 0..len {
                let k = u32_le(&mut cur)?;
                let v = u32_le(&mut cur)?;
                list.push((k, v));
            }
            lists.push(list);
        }
        if !cur.is_empty() {
            return Err("PV KVM GIC snapshot trailing bytes".into());
        }
        let mut iter = lists.into_iter();
        Ok(Self {
            mpidr,
            saved_psrs,
            dist_ctlr,
            dist_regs: iter.next().expect("dist"),
            redist_waker,
            redist_ctlr,
            redist_regs: iter.next().expect("redist"),
            line_levels: iter.next().expect("levels"),
        })
    }
}

impl Native {
    fn build(
        kvm: &Kvm,
        ram: &Rc<Memory>,
        page: &Rc<Memory>,
        tracking: bool,
    ) -> Result<(VmFd, DeviceFd, VcpuFd)> {
        let vm = checked("KVM_CREATE_VM", kvm.create_vm())?;
        #[repr(C)]
        struct Filter {
            base: u32,
            count: u32,
            action: u8,
            pad: [u8; 15],
        }
        for base in [0x8400_0000, 0xc400_0000] {
            let filter = Filter {
                base,
                count: 32,
                action: 2,
                pad: [0; 15],
            };
            checked(
                "forward PSCI",
                vm.set_device_attr(&kvm_device_attr {
                    group: KVM_ARM_VM_SMCCC_CTRL,
                    attr: KVM_ARM_VM_SMCCC_FILTER as u64,
                    addr: &filter as *const _ as u64,
                    flags: 0,
                }),
            )?;
        }
        let mut device = kvm_create_device {
            type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
            fd: 0,
            flags: 0,
        };
        let gic = checked("create VGICv3", vm.create_device(&mut device))?;
        for (kind, address) in [
            (KVM_VGIC_V3_ADDR_TYPE_DIST, 0x0800_0000u64),
            (KVM_VGIC_V3_ADDR_TYPE_REDIST, 0x080a_0000u64),
        ] {
            checked(
                "VGIC address",
                gic.set_device_attr(&kvm_device_attr {
                    group: KVM_DEV_ARM_VGIC_GRP_ADDR,
                    attr: kind as u64,
                    addr: &address as *const _ as u64,
                    flags: 0,
                }),
            )?;
        }
        let count = 992u32;
        checked(
            "VGIC interrupt count",
            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
                attr: 0,
                addr: &count as *const _ as u64,
                flags: 0,
            }),
        )?;
        let ram_flags = if tracking { KVM_MEM_LOG_DIRTY_PAGES } else { 0 };
        for (slot, address, memory, flags) in [(0, RAM_GPA, ram, ram_flags), (1, PAGE_GPA, page, 0)]
        {
            unsafe {
                checked(
                    "map guest memory",
                    vm.set_user_memory_region(kvm_userspace_memory_region {
                        slot,
                        flags,
                        guest_phys_addr: address,
                        memory_size: memory.len() as u64,
                        userspace_addr: memory.ptr() as u64,
                    }),
                )?;
            }
        }
        let cpu = checked("KVM_CREATE_VCPU", vm.create_vcpu(0))?;
        let mut initial = kvm_vcpu_init::default();
        checked(
            "KVM preferred target",
            vm.get_preferred_target(&mut initial),
        )?;
        initial.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
        checked("KVM vCPU init", cpu.vcpu_init(&initial))?;
        checked(
            "VGIC init",
            gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_CTRL,
                attr: KVM_DEV_ARM_VGIC_CTRL_INIT as u64,
                ..Default::default()
            }),
        )?;
        Ok((vm, gic, cpu))
    }

    /// Complete any pending in-kernel KVM MMIO completion
    /// (`kvm_handle_mmio_return`) without executing guest instructions, so
    /// `PC` and MMIO-read target registers reflect post-instruction
    /// architectural state before capture or stopped evidence inspection.
    fn flush_mmio(&mut self) -> Result<()> {
        if self.held || !self.mmio_pending {
            return Ok(());
        }
        self.cpu.set_kvm_immediate_exit(1);
        let status = match self.cpu.run() {
            Ok(VcpuExit::Intr) => Ok(()),
            Err(e) if e.errno() == libc::EINTR => Ok(()),
            Ok(other) => Err(format!("PV KVM MMIO flush unexpected exit {other:?}")),
            Err(e) => Err(format!("PV KVM MMIO flush: {e}")),
        };
        self.cpu.set_kvm_immediate_exit(0);
        status?;
        self.mmio_pending = false;
        Ok(())
    }

    fn get(&self, id: u64) -> Result<u64> {
        let mut bytes = [0; 8];
        checked("KVM_GET_ONE_REG", self.cpu.get_one_reg(id, &mut bytes))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn set(&self, id: u64, value: u64) -> Result<()> {
        checked(
            "KVM_SET_ONE_REG",
            self.cpu.set_one_reg(id, &value.to_le_bytes()),
        )?;
        Ok(())
    }

    fn get_u32(&self, id: u64) -> Result<u32> {
        let mut bytes = [0; 4];
        checked("KVM_GET_ONE_REG(u32)", self.cpu.get_one_reg(id, &mut bytes))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn set_u32(&self, id: u64, value: u32) -> Result<()> {
        checked(
            "KVM_SET_ONE_REG(u32)",
            self.cpu.set_one_reg(id, &value.to_le_bytes()),
        )?;
        Ok(())
    }

    fn gic_word(&self, group: u32, attr: u64) -> Result<u32> {
        let mut value = 0u32;
        checked(
            "KVM VGIC get",
            // VGIC register/level groups write exactly one u32 to this live,
            // aligned stack slot; the ioctl completes before it goes out of scope.
            unsafe {
                self.gic.get_device_attr(&mut kvm_device_attr {
                    group,
                    attr,
                    addr: &mut value as *mut _ as u64,
                    flags: 0,
                })
            },
        )?;
        Ok(value)
    }

    fn set_gic_word(&self, group: u32, attr: u64, value: u32) -> Result<()> {
        let slot = value;
        checked(
            "KVM VGIC set",
            self.gic.set_device_attr(&kvm_device_attr {
                group,
                attr,
                addr: &slot as *const _ as u64,
                flags: 0,
            }),
        )
    }

    fn gic_register(&self, group: u32, mpidr: u64, offset: u32, wide: bool) -> Result<u64> {
        let low = u64::from(self.gic_word(group, mpidr | u64::from(offset))?);
        if wide {
            Ok(low | (u64::from(self.gic_word(group, mpidr | u64::from(offset + 4))?) << 32))
        } else {
            Ok(low)
        }
    }

    fn icc_register(&self, mpidr: u64, register: u16) -> Result<u64> {
        let mut value = 0u64;
        checked(
            "KVM ICC get",
            // The CPU_SYSREGS group writes exactly one u64 to this live slot.
            unsafe {
                self.gic.get_device_attr(&mut kvm_device_attr {
                    group: KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
                    attr: mpidr | u64::from(register),
                    addr: &mut value as *mut _ as u64,
                    flags: 0,
                })
            },
        )?;
        Ok(value)
    }

    fn set_icc_register(&self, mpidr: u64, register: u16, value: u64) -> Result<()> {
        let slot = value;
        checked(
            "KVM ICC set",
            self.gic.set_device_attr(&kvm_device_attr {
                group: KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
                attr: mpidr | u64::from(register),
                addr: &slot as *const _ as u64,
                flags: 0,
            }),
        )
    }

    fn mpidr_attr(&self) -> Result<u64> {
        let affinity = self.system(0xc005)?;
        Ok(((affinity & 0xff_0000_0000) >> 8 | (affinity & 0xff_ffff)) << 32)
    }

    fn icc_inventory(&self, mpidr: u64) -> Result<BTreeMap<u16, u64>> {
        let mut icc = BTreeMap::new();
        for register in arm::ICC.into_iter().filter(|r| *r != 0xc65b) {
            icc.insert(register, self.icc_register(mpidr, register)?);
        }
        let aprs = 1 << (((icc[&0xc664] >> 8) & 7).saturating_sub(4).min(2));
        for n in 1..aprs {
            for register in [0xc644 + n as u16, 0xc648 + n as u16] {
                icc.insert(register, self.icc_register(mpidr, register)?);
            }
        }
        Ok(icc)
    }

    fn reg_list(&self) -> Result<RegList> {
        let allocate = |n| {
            RegList::new(n).map_err(|e| format!("PV KVM register inventory ({n} entries): {e}"))
        };
        let mut list = allocate(0)?;
        match self.cpu.get_reg_list(&mut list) {
            Err(e) if e.errno() == libc::E2BIG => {
                let count = list.as_fam_struct_ref().n as usize;
                list = allocate(count)?;
                checked("KVM register inventory", self.cpu.get_reg_list(&mut list))?;
            }
            result => checked("KVM register inventory", result)?,
        }
        Ok(list)
    }

    fn cpu_inventory(&self) -> Result<arm::Cpu> {
        // Stopped evidence must recheck the same actual-register invariant as
        // Machine::maintenance, not infer disabled timers from boot settings.
        let virtual_timer = self.system(0xdf19)?;
        arm::virtual_timer_disabled(virtual_timer)?;
        // Offsets are UAPI u32 words in kvm_regs, not Rust/host struct bytes.
        let core = (0..31)
            .map(|n| self.get(CORE | (n * 2)))
            .chain([68, 64, 66, 62].into_iter().map(|n| self.get(CORE | n)))
            .collect::<Result<Vec<_>>>()?;
        let mut simd = Vec::with_capacity(32);
        for n in 0..32 {
            let mut bytes = [0; 16];
            checked(
                "evidence KVM SIMD",
                self.cpu.get_one_reg(simd_id(n), &mut bytes),
            )?;
            simd.push(bytes);
        }
        let list = self.reg_list()?;
        let mut system = BTreeMap::new();
        for &id in list.as_slice() {
            if id & !0xffff == SYSTEM && arm::kvm_system_field(id as u16) && id as u16 != 0xdf19 {
                system.insert(id as u16, self.get(id)?);
            }
        }
        system.insert(0xdf19, virtual_timer);
        system.insert(
            0xc201,
            self.get(CORE | (offset_of!(kvm_regs, elr_el1) / 4) as u64)?,
        );
        system.insert(
            0xc200,
            self.get(CORE | (offset_of!(kvm_regs, spsr) / 4) as u64)?,
        );
        for (register, offset) in [
            (0xda20, offset_of!(user_fpsimd_state, fpcr)),
            (0xda21, offset_of!(user_fpsimd_state, fpsr)),
        ] {
            system.insert(register, u64::from(self.get_u32(fp_ctrl_id(offset))?));
        }
        let saved_psrs = (0..5)
            .map(|n| self.get(CORE | ((offset_of!(kvm_regs, spsr) + n * 8) / 4) as u64))
            .collect::<Result<Vec<_>>>()?;
        Ok(arm::Cpu {
            core,
            system,
            simd,
            saved_psrs,
        })
    }

    /// Capture complete architectural state into [`Architecture`] using the
    /// canonical 35-word `core` layout (`x0..x30, PC, FPCR, FPSR, PSTATE`) so
    /// [`Architecture::cpu`] and [`Architecture::validate_snapshot`] work
    /// uniformly across HVF and KVM.
    fn snapshot_inventory(&self) -> Result<Architecture> {
        let cpu = self.cpu_inventory()?;
        // Build canonical 35-word core: x0..x30, PC, FPCR, FPSR, PSTATE.
        let mut core = Vec::with_capacity(35);
        core.extend_from_slice(&cpu.core[..31]);
        core.push(cpu.core[32]); // PC
        core.push(cpu.system[&0xda20]); // FPCR
        core.push(cpu.system[&0xda21]); // FPSR
        core.push(cpu.core[33]); // PSTATE

        let mut system = cpu.system;
        // Strip read-only ISTATUS (bit 2) from disabled architectural timer control
        // registers (CNTP_CTL_EL0=0xdf11, CNTV_CTL_EL0=0xdf19) so snapshot
        // readback never depends on host counter passage while ENABLE=0.
        for timer_ctl in [0xdf11u16, 0xdf19] {
            if let Some(v) = system.get_mut(&timer_ctl) {
                *v &= !0x4;
            }
        }
        // Include SP_EL1 and SP_EL0 in `system` (matching HVF / Architecture::cpu).
        system.insert(0xe208, cpu.core[31]); // SP_EL1
        system.insert(0xc208, cpu.core[34]); // SP_EL0

        let mpidr = self.mpidr_attr()?;
        let typer = self.gic_register(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 4, false)?;
        let count = arm::interrupt_count(typer)?;
        let dist_ctlr = self.gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0)?;

        // Distributor mutable registers in restore-friendly order:
        // group, priority, router, config, enable, pending, active.
        let mut dist_regs = Vec::new();
        for (base, step, irqs) in [
            (0x80u32, 4u32, 32u32), // IGROUPR
            (0x400, 4, 4),          // IPRIORITYR
            (0xc00, 4, 16),         // ICFGR (before ISPENDR/LEVEL_INFO)
            (0x100, 4, 32),         // ISENABLER
            (0x200, 4, 32),         // ISPENDR
            (0x300, 4, 32),         // ISACTIVER
        ] {
            for irq in (32..count).step_by(irqs as usize) {
                let offset = base + (irq / irqs) * step;
                let val = self.gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, u64::from(offset))?;
                dist_regs.push((offset, val));
            }
        }
        for irq in 32..count {
            let lo = 0x6000 + irq * 8;
            let hi = lo + 4;
            dist_regs.push((
                lo,
                self.gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, u64::from(lo))?,
            ));
            dist_regs.push((
                hi,
                self.gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, u64::from(hi))?,
            ));
        }

        let redist_ctlr = self.gic_word(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr)?;
        let redist_waker = self.gic_word(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr | 0x14)?;
        let mut redist_regs = Vec::new();
        for offset in [0x10080u32, 0x10c00, 0x10c04]
            .into_iter()
            .chain((0x10400..0x10420).step_by(4))
            .chain([0x10100, 0x10200, 0x10300])
        {
            let val = self.gic_word(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr | u64::from(offset))?;
            redist_regs.push((offset, val));
        }

        let mut line_levels = Vec::new();
        for irq in (0..count).step_by(32) {
            let val = self.gic_word(KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, mpidr | u64::from(irq))?;
            line_levels.push((irq, val));
        }

        let icc = self.icc_inventory(mpidr)?;
        let saved_psrs: [u64; 5] = cpu
            .saved_psrs
            .try_into()
            .map_err(|_| "PV KVM saved_psrs count")?;

        let blob = KvmGicBlob {
            mpidr,
            saved_psrs,
            dist_ctlr,
            dist_regs,
            redist_waker,
            redist_ctlr,
            redist_regs,
            line_levels,
        };

        Ok(Architecture {
            core,
            system,
            simd: cpu.simd,
            icc,
            gic: blob.encode(),
        })
    }
}

impl Backend for Native {
    fn create(ram: Rc<Memory>, page: Rc<Memory>) -> Result<Self> {
        let kvm = checked("open /dev/kvm", Kvm::new())?;
        let (vm, gic, cpu) = Self::build(&kvm, &ram, &page, false)?;
        Ok(Self {
            kvm,
            cpu,
            gic,
            vm,
            ram,
            page,
            held: false,
            mmio_pending: false,
            entered: false,
            tracking: false,
            poisoned: false,
        })
    }

    fn core(&self, register: u32) -> Result<u64> {
        if register > 33 {
            return Err("PV invalid core register".into());
        }
        self.get(
            CORE | if register == 31 {
                68
            } else {
                register as u64 * 2
            },
        )
    }

    fn set_core(&mut self, register: u32, value: u64) -> Result<()> {
        if register > 33 {
            return Err("PV invalid core register".into());
        }
        self.set(
            CORE | if register == 31 {
                68
            } else {
                register as u64 * 2
            },
            value,
        )
    }

    fn system(&self, register: u16) -> Result<u64> {
        self.get(system_id(register))
    }

    fn set_system(&mut self, register: u16, value: u64) -> Result<()> {
        self.set(system_id(register), value)
    }

    fn enter(&mut self) -> Result<Exit> {
        if self.held || self.poisoned {
            return Err("PV KVM entry before completion".into());
        }
        self.entered = true;
        let mut is_mmio = false;
        let exit = match self.cpu.run() {
            Ok(VcpuExit::MmioRead(address, bytes)) => {
                is_mmio = true;
                Exit::Mmio {
                    address,
                    width: bytes.len() as u8,
                    write: false,
                    value: 0,
                }
            }
            Ok(VcpuExit::MmioWrite(address, bytes)) => {
                is_mmio = true;
                if bytes.len() > 8 {
                    return Err("PV KVM oversized MMIO".into());
                }
                let mut value = [0; 8];
                value[..bytes.len()].copy_from_slice(bytes);
                Exit::Mmio {
                    address,
                    width: bytes.len() as u8,
                    write: true,
                    value: u64::from_le_bytes(value),
                }
            }
            Ok(VcpuExit::Hypercall(call)) => {
                if call.longmode != 0 {
                    return Err("PV KVM requires HVC64".into());
                }
                Exit::Call
            }
            Ok(VcpuExit::Intr) => {
                self.mmio_pending = false;
                return Ok(Exit::Interrupted);
            }
            Err(e) if e.errno() == libc::EINTR => {
                self.mmio_pending = false;
                return Ok(Exit::Interrupted);
            }
            Err(e) => return Err(format!("PV KVM_RUN: {e}")),
            Ok(exit) => return Err(format!("PV unexpected KVM exit {exit:?}")),
        };
        self.mmio_pending = is_mmio;
        self.held = true;
        Ok(exit)
    }

    fn canonical_pending_io(&self) -> Result<Vec<u8>> {
        if self.held {
            return Err("native witness before IO completion".into());
        }
        Ok(vec![0]) // Explicit no owed operation, not a default/unsupported witness.
    }

    fn complete(&mut self, response: Option<u64>) -> Result<()> {
        if !self.held {
            return Err("PV no held KVM exit".into());
        }
        if let Some(value) = response {
            unsafe {
                let mmio = &mut self.cpu.get_kvm_run().__bindgen_anon_1.mmio;
                let length = mmio.len as usize;
                if length > 8 {
                    return Err("PV KVM response width".into());
                }
                mmio.data[..length].copy_from_slice(&value.to_le_bytes()[..length]);
            }
        }
        self.held = false;
        Ok(())
    }

    fn irq(&mut self, number: u32, level: bool) -> Result<()> {
        checked(
            "KVM IRQ",
            self.vm.set_irq_line(
                (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | number,
                level,
            ),
        )
    }

    fn stopped_parts(&mut self) -> Result<Vec<(String, String)>> {
        if self.held {
            return Err("PV KVM evidence needs a completed stop".into());
        }
        self.flush_mmio()?;
        let cpu = self.cpu_inventory()?;
        let mpidr = self.mpidr_attr()?;
        let mut gic = arm::gic(
            |offset, wide| self.gic_register(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, offset, wide),
            |offset, wide| self.gic_register(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr, offset, wide),
        )?;
        gic.kvm_redist(
            self.gic_register(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr, 0, false)?,
            self.gic_register(KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidr, 0x14, false)?,
        );
        gic.icc = self.icc_inventory(mpidr)?;
        let count = arm::interrupt_count(self.gic_register(
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            0,
            4,
            false,
        )?)?;
        gic.line_levels = Some(
            (0..count)
                .step_by(32)
                .map(|irq| {
                    Ok((
                        irq,
                        self.gic_word(KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, mpidr | u64::from(irq))?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?,
        );
        arm::parts(&cpu, &gic)
    }

    fn capture(&mut self) -> Result<Architecture> {
        if self.held || self.poisoned {
            return Err("PV KVM capture needs healthy completed stop".into());
        }
        self.flush_mmio()?;
        self.snapshot_inventory()
    }

    fn restore(&mut self, state: &Architecture) -> Result<()> {
        if self.entered || self.held || self.poisoned {
            return Err("PV KVM restore needs fresh VM".into());
        }
        let initial = self.snapshot_inventory()?;
        if state.core.len() != 35
            || state.simd.len() != 32
            || state.system.keys().ne(initial.system.keys())
            || state.icc.keys().ne(initial.icc.keys())
            || state.gic.is_empty()
            || state.gic.len() > 4 << 20
        {
            return Err("PV KVM snapshot inventory differs".into());
        }
        let blob = KvmGicBlob::decode(&state.gic)?;
        if blob.mpidr != self.mpidr_attr()? {
            return Err("PV KVM snapshot MPIDR differs".into());
        }
        self.poisoned = true;

        // 1. Restore system registers that changed from reset (skipping constant/RO ID regs).
        // Note: `state.system` keys came from KVM's raw `get_reg_list()` (plus CORE-banked
        // SP_EL1/SP_EL0/ELR_EL1/SPSR_EL1), so write raw `SYSTEM | register` directly to avoid
        // double-swapping KVM's historical `0xdf02`/`0xdf1a` timer encoding.
        for (&register, &value) in &state.system {
            if matches!(register, 0xda20 | 0xda21) {
                continue; // FPCR/FPSR are written via 32-bit fp_ctrl_id below.
            }
            if initial.system[&register] != value {
                let id = match register {
                    0xe208 | 0xc208 | 0xc201 | 0xc200 => system_id(register),
                    _ => SYSTEM | u64::from(register),
                };
                self.set(id, value)
                    .map_err(|e| format!("{e} (sysreg {register:#06x}={value:#x})"))?;
            }
        }

        // 2. Restore banked SPSRs, SIMD vectors, FPCR/FPSR, and core registers.
        for (n, &psr) in blob.saved_psrs.iter().enumerate() {
            let id = CORE | ((offset_of!(kvm_regs, spsr) + n * 8) / 4) as u64;
            self.set(id, psr)?;
        }
        for (n, value) in state.simd.iter().enumerate() {
            checked("restore KVM SIMD", self.cpu.set_one_reg(simd_id(n), value))?;
        }
        self.set_u32(
            fp_ctrl_id(offset_of!(user_fpsimd_state, fpcr)),
            state.core[32] as u32,
        )?;
        self.set_u32(
            fp_ctrl_id(offset_of!(user_fpsimd_state, fpsr)),
            state.core[33] as u32,
        )?;
        for (n, &val) in state.core[..31].iter().enumerate() {
            self.set(CORE | (n as u64 * 2), val)?;
        }
        self.set(CORE | 64, state.core[31])?; // PC
        self.set(CORE | 66, state.core[34])?; // PSTATE

        // 3. Restore VGICv3 distributor, line levels, redistributor, and ICC sysregs.
        // Enable ARE_NS (dist_ctlr with group enables cleared) first so GICv3
        // registers accept writes cleanly, then write ICFGR before ISPENDR/LEVEL_INFO.
        self.set_gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, blob.dist_ctlr & !0x7)?;
        for &(offset, val) in &blob.dist_regs {
            // Skip ISPENDR/ISACTIVER until after LEVEL_INFO so level latches don't clobber pending.
            if (0x200..0x400).contains(&offset) {
                continue;
            }
            self.set_gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, u64::from(offset), val)?;
        }
        // Clear reset-default write-1-to-set redistributor enable/pending/active bits
        // (e.g. GICR_ISENABLER0 defaults to 0xffff for SGIs on KVM reset) before
        // applying the captured masks.
        for clear_off in [0x10180u32, 0x10280, 0x10380] {
            self.set_gic_word(
                KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                blob.mpidr | u64::from(clear_off),
                u32::MAX,
            )?;
        }
        for &(offset, val) in &blob.redist_regs {
            if matches!(offset, 0x10200 | 0x10300) {
                continue;
            }
            self.set_gic_word(
                KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                blob.mpidr | u64::from(offset),
                val,
            )?;
        }
        self.set_gic_word(
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            blob.mpidr | 0x14,
            blob.redist_waker,
        )?;
        self.set_gic_word(
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            blob.mpidr,
            blob.redist_ctlr,
        )?;
        for &(irq, val) in &blob.line_levels {
            self.set_gic_word(
                KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
                blob.mpidr | u64::from(irq),
                val,
            )?;
        }
        for &(offset, val) in &blob.dist_regs {
            if (0x200..0x400).contains(&offset) && val != 0 {
                self.set_gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, u64::from(offset), val)?;
            }
        }
        for &(offset, val) in &blob.redist_regs {
            if matches!(offset, 0x10200 | 0x10300) && val != 0 {
                self.set_gic_word(
                    KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                    blob.mpidr | u64::from(offset),
                    val,
                )?;
            }
        }
        self.set_gic_word(KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, blob.dist_ctlr)?;

        // Restore ICC_SRE_EL1 (0xc665) and ICC_CTLR_EL1 (0xc664) before remaining ICC regs.
        for priority_reg in [0xc665u16, 0xc664] {
            if let Some(&val) = state.icc.get(&priority_reg) {
                self.set_icc_register(blob.mpidr, priority_reg, val)?;
            }
        }
        for (&register, &value) in &state.icc {
            if !matches!(register, 0xc65b | 0xc665 | 0xc664) {
                self.set_icc_register(blob.mpidr, register, value)?;
            }
        }

        let readback = self.snapshot_inventory()?;
        if readback != *state {
            let mut diffs = Vec::new();
            if readback.core != state.core {
                for (i, (a, b)) in readback.core.iter().zip(state.core.iter()).enumerate() {
                    if a != b {
                        diffs.push(format!("core[{i}]: got={a:#x} want={b:#x}"));
                    }
                }
            }
            if readback.simd != state.simd {
                diffs.push("simd differs".into());
            }
            if readback.system != state.system {
                for (k, want) in &state.system {
                    let got = readback.system.get(k);
                    if got != Some(want) {
                        diffs.push(format!("sys[{k:#06x}]: got={got:?} want={want:#x}"));
                    }
                }
            }
            if readback.icc != state.icc {
                for (k, want) in &state.icc {
                    let got = readback.icc.get(k);
                    if got != Some(want) {
                        diffs.push(format!("icc[{k:#06x}]: got={got:?} want={want:#x}"));
                    }
                }
            }
            if readback.gic != state.gic {
                if let (Ok(ga), Ok(gb)) = (
                    KvmGicBlob::decode(&readback.gic),
                    KvmGicBlob::decode(&state.gic),
                ) {
                    if ga.saved_psrs != gb.saved_psrs {
                        diffs.push(format!(
                            "saved_psrs: got={:?} want={:?}",
                            ga.saved_psrs, gb.saved_psrs
                        ));
                    }
                    if ga.dist_ctlr != gb.dist_ctlr {
                        diffs.push(format!(
                            "dist_ctlr: got={:#x} want={:#x}",
                            ga.dist_ctlr, gb.dist_ctlr
                        ));
                    }
                    if ga.redist_waker != gb.redist_waker {
                        diffs.push(format!(
                            "redist_waker: got={:#x} want={:#x}",
                            ga.redist_waker, gb.redist_waker
                        ));
                    }
                    if ga.redist_ctlr != gb.redist_ctlr {
                        diffs.push(format!(
                            "redist_ctlr: got={:#x} want={:#x}",
                            ga.redist_ctlr, gb.redist_ctlr
                        ));
                    }
                    for ((k, a), (_, b)) in ga.dist_regs.iter().zip(gb.dist_regs.iter()) {
                        if a != b {
                            diffs.push(format!("dist[{k:#x}]: got={a:#x} want={b:#x}"));
                        }
                    }
                    for ((k, a), (_, b)) in ga.redist_regs.iter().zip(gb.redist_regs.iter()) {
                        if a != b {
                            diffs.push(format!("redist[{k:#x}]: got={a:#x} want={b:#x}"));
                        }
                    }
                    for ((k, a), (_, b)) in ga.line_levels.iter().zip(gb.line_levels.iter()) {
                        if a != b {
                            diffs.push(format!("level[{k}]: got={a:#x} want={b:#x}"));
                        }
                    }
                } else {
                    diffs.push("gic blob differs".into());
                }
            }
            diffs.truncate(12);
            return Err(format!(
                "PV KVM restored state readback differs: {}",
                diffs.join(", ")
            ));
        }
        self.poisoned = false;
        Ok(())
    }

    fn track(&mut self) -> Result<()> {
        if !self.tracking {
            // SAFETY: `self.ram` stays mapped for the lifetime of `self.vm`
            // (which is destroyed or replaced before `self.ram` drops).
            unsafe {
                checked(
                    "KVM track RAM writes",
                    self.vm.set_user_memory_region(kvm_userspace_memory_region {
                        slot: 0,
                        flags: KVM_MEM_LOG_DIRTY_PAGES,
                        guest_phys_addr: RAM_GPA,
                        memory_size: self.ram.len() as u64,
                        userspace_addr: self.ram.ptr() as u64,
                    }),
                )?;
            }
            self.tracking = true;
        }
        Ok(())
    }

    fn collect(&mut self) -> Result<()> {
        if !self.tracking {
            return Err("PV KVM RAM writes are not tracked".into());
        }
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions or memory side effects.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if host_page <= 0 {
            return Err("PV KVM invalid host page size".into());
        }
        let host_page = host_page as usize;
        let size = self.ram.len();
        let bitmap = checked("KVM_GET_DIRTY_LOG", self.vm.get_dirty_log(0, size))?;
        let host_pages = size / host_page;
        let granules = self.ram.pages();
        for (word_index, &word) in bitmap.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let hp = word_index * 64 + bit;
                if hp < host_pages {
                    let start = (hp * host_page) / GRANULE;
                    let end = ((hp + 1) * host_page).div_ceil(GRANULE).min(granules);
                    for g in start..end {
                        self.ram.mark_page(g);
                    }
                }
                bits &= bits - 1;
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        if self.tracking {
            self.collect()?;
        }
        let (vm, gic, cpu) = Self::build(&self.kvm, &self.ram, &self.page, self.tracking)?;
        self.cpu = cpu;
        self.gic = gic;
        self.vm = vm;
        self.held = false;
        self.mmio_pending = false;
        self.entered = false;
        self.poisoned = false;
        Ok(())
    }
}
