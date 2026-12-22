//! One process owns one Hypervisor.framework VM. GIC state requires macOS 15.
use super::{Architecture, Backend, Exit, Memory, Result};
use crate::machine::pv::worker::{
    boot::RAM_BASE as RAM,
    evidence::arm,
    memory::{PageSet, GRANULE},
};
use std::{
    collections::BTreeMap,
    ffi::{c_void, CStr},
    rc::Rc,
    sync::{Mutex, MutexGuard, Once, OnceLock},
    time::Duration,
};
#[repr(C)]
#[derive(Clone, Copy)]
struct Exception {
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Landing {
    reason: u32,
    exception: Exception,
}
#[repr(C, align(16))]
struct Vector([u8; 16]);
#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *mut c_void) -> i32;
    fn hv_vm_destroy() -> i32;
    fn hv_vm_map(pointer: *const c_void, address: u64, length: usize, flags: u64) -> i32;
    fn hv_vm_protect(address: u64, length: usize, flags: u64) -> i32;
    fn hv_vcpu_create(cpu: *mut u64, exit: *mut *const Landing, config: *mut c_void) -> i32;
    fn hv_vcpu_destroy(cpu: u64) -> i32;
    fn hv_vcpu_run(cpu: u64) -> i32;
    fn hv_vcpus_exit(cpus: *const u64, count: u32) -> i32;
    fn hv_vcpu_get_reg(cpu: u64, register: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_reg(cpu: u64, register: u32, value: u64) -> i32;
    fn hv_vcpu_get_sys_reg(cpu: u64, register: u16, value: *mut u64) -> i32;
    fn hv_vcpu_set_sys_reg(cpu: u64, register: u16, value: u64) -> i32;
    fn hv_vcpu_get_simd_fp_reg(cpu: u64, register: u32, value: *mut Vector) -> i32;

    fn hv_vcpu_set_vtimer_mask(cpu: u64, masked: bool) -> i32;
    fn os_release(pointer: *mut c_void);
}
#[link(name = "seedbox_pv_vector", kind = "static")]
unsafe extern "C" {
    fn seedbox_pv_set_vector(cpu: u64, register: u32, value: *const u8) -> i32;
}
// Stage-2 access: read, write and execute are bits 0, 1 and 2.
const ALL: u64 = 7;
const NO_WRITE: u64 = 5;
const READ: u64 = 1;
fn checked(operation: &str, status: i32) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(failure(operation, status as u32))
    }
}
/// `HV_NO_RESOURCES` (hv_kern_types.h): what a host holding all the VMs it
/// can returns for the next one.
const NO_RESOURCES: u32 = 0xfae9_4005;
fn failure(operation: &str, status: u32) -> String {
    let cause = match status {
        NO_RESOURCES => "the host is out of hypervisor resources, usually too many VMs at once",
        _ => "signed hypervisor entitlement and macOS 15 GIC required",
    };
    format!("{operation}: HVF {status:#x}; {cause}")
}
unsafe fn api(name: &CStr) -> Result<*mut c_void> {
    let pointer = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
    if pointer.is_null() {
        Err(format!("HVF API {} unavailable", name.to_string_lossy()))
    } else {
        Ok(pointer)
    }
}
/// This process's vCPU, while it has one that may be interrupted. The lock is
/// held across the interruption, so none names a vCPU that is gone.
static INTERRUPTIBLE: Mutex<Option<u64>> = Mutex::new(None);
fn interruptible() -> MutexGuard<'static, Option<u64>> {
    INTERRUPTIBLE.lock().expect("no holder panics")
}
/// How often the vCPU is interrupted for the run loop to look at the guest's
/// clock (`worker/stall.rs`).
const INTERRUPT_EVERY: Duration = Duration::from_secs(1);
/// Interrupt this process's vCPU from now on, whichever it is at the time.
fn interrupt_periodically() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(INTERRUPT_EVERY);
            if let Some(cpu) = *interruptible() {
                // SAFETY: any thread may make this call, and the lock keeps
                // the vCPU from being destroyed during it. A vCPU that is not
                // running returns from its next run at once.
                unsafe { hv_vcpus_exit(&cpu, 1) };
            }
        });
    });
}
struct Held {
    pc: u64,
    destination: Option<u8>,
    width: u8,
    signed: bool,
    wide: bool,
    call: bool,
}
// The native HVF core bank is x0..x30, PC, FPCR, FPSR, CPSR. Keep that
// existing snapshot layout separate from the architectural evidence projection.
struct Registers {
    core: Vec<u64>,
    system: BTreeMap<u16, u64>,
    simd: Vec<[u8; 16]>,
}
pub(crate) struct Native {
    /// This process's one VM exists.
    created: bool,
    cpu: Option<u64>,
    landing: *const Landing,
    held: Option<Held>,
    entered: bool,
    poisoned: bool,
    /// Guest entries so far, interrupted ones included.
    #[cfg(test)]
    entries: u64,
    /// Once writes are tracked, the RAM pages the guest can write without a
    /// fault. RAM is otherwise mapped without write access, and each of
    /// these pages is already in the mapping's dirty set.
    writable: Option<PageSet>,
    // The VM is destroyed in Drop before the last RAM mapping references die.
    ram: Rc<Memory>,
    page: Rc<Memory>,
    /// Pages the guest reads device registers from, and where.
    views: Vec<(u64, Rc<Memory>)>,
}
impl Native {
    /// Create the VM, its GIC, both mappings and the vCPU.
    unsafe fn build(&mut self) -> Result<()> {
        checked("HVF VM create", hv_vm_create(std::ptr::null_mut()))?;
        self.created = true;
        Self::create_gic()?;
        let access = if self.writable.is_some() {
            NO_WRITE
        } else {
            ALL
        };
        checked(
            "HVF map RAM",
            hv_vm_map(self.ram.ptr().cast(), RAM, self.ram.len(), access),
        )?;
        checked(
            "HVF map PV page",
            hv_vm_map(self.page.ptr().cast(), 0x0a00_0000, self.page.len(), ALL),
        )?;
        for (address, view) in &self.views {
            checked(
                "HVF map device view",
                hv_vm_map(view.ptr().cast(), *address, view.len(), READ),
            )?;
        }
        self.create_cpu()?;
        interrupt_periodically();
        Ok(())
    }
    unsafe fn create_cpu(&mut self) -> Result<()> {
        let mut cpu = 0;
        checked(
            "HVF vCPU create",
            hv_vcpu_create(&mut cpu, &mut self.landing, std::ptr::null_mut()),
        )?;
        self.cpu = Some(cpu);
        *interruptible() = Some(cpu);
        checked(
            "HVF virtual timer mask",
            hv_vcpu_set_vtimer_mask(cpu, false),
        )
    }
    unsafe fn destroy_cpu(&mut self) -> Result<()> {
        let Some(cpu) = self.cpu.take() else {
            return Ok(());
        };
        *interruptible() = None;
        checked("HVF vCPU destroy", hv_vcpu_destroy(cpu))
    }
    /// Destroy the vCPU and the VM, whichever exist.
    fn destroy(&mut self) -> Result<()> {
        unsafe {
            let cpu = self.destroy_cpu();
            let vm = match std::mem::take(&mut self.created) {
                true => checked("HVF VM destroy", hv_vm_destroy()),
                false => Ok(()),
            };
            cpu.and(vm)
        }
    }
    /// Whether this exception is the guest's first write to a RAM page since
    /// its writes were last collected. If so the page is recorded and made
    /// writable; the faulting instruction has not run, so entering the guest
    /// again repeats it with nothing for the guest to observe.
    fn admit_write(&mut self, exception: &Exception) -> Result<bool> {
        let Some(writable) = &mut self.writable else {
            return Ok(false);
        };
        // A data abort, or an instruction abort whose stage-1 walk had to
        // write a translation table. Unmapped addresses stay MMIO.
        // Any data abort into RAM counts, whatever its status code or
        // direction: tracked RAM is mapped to read and execute, so a write
        // is all stage 2 refuses there, and taking some other abort for one
        // only records a page that was not written.
        // No guest here makes the walker write a table: the test guests
        // leave TCR_EL1.HA and HD clear, and whether HVF offers hardware
        // table updates at all is ID_AA64MMFR1_EL1.HAFDBS as the guest sees
        // it. Only constructed exceptions test the walk case.
        let class = exception.syndrome >> 26;
        let walk = exception.syndrome & (1 << 7) != 0;
        let offset = exception.physical_address.wrapping_sub(RAM);
        if !(class == 0x24 || class == 0x20 && walk) || offset >= self.ram.len() as u64 {
            return Ok(false);
        }
        let page = offset as usize / GRANULE;
        // A second fault on a writable page is not a write we withheld;
        // entering again would repeat it forever.
        if !writable.insert(page) {
            return Err(format!(
                "PV HVF fault {:#x} on writable RAM at {:#x}",
                exception.syndrome, exception.physical_address
            ));
        }
        self.ram.mark_page(page);
        unsafe {
            checked(
                "HVF admit RAM write",
                hv_vm_protect(RAM + (page * GRANULE) as u64, GRANULE, ALL),
            )?;
        }
        Ok(true)
    }
    fn cpu(&self) -> Result<u64> {
        self.cpu.ok_or("PV vCPU absent".into())
    }
    fn raw_core(&self, register: u32) -> Result<u64> {
        let mut value = 0;
        unsafe {
            checked(
                "read HVF core",
                hv_vcpu_get_reg(self.cpu()?, register, &mut value),
            )?;
        }
        Ok(value)
    }
    fn raw_set(&self, register: u32, value: u64) -> Result<()> {
        unsafe {
            checked(
                "write HVF core",
                hv_vcpu_set_reg(self.cpu()?, register, value),
            )
        }
    }
    unsafe fn create_gic() -> Result<()> {
        let create: unsafe extern "C" fn() -> *mut c_void =
            std::mem::transmute(api(c"hv_gic_config_create")?);
        let dist: unsafe extern "C" fn(*mut c_void, u64) -> i32 =
            std::mem::transmute(api(c"hv_gic_config_set_distributor_base")?);
        let redist: unsafe extern "C" fn(*mut c_void, u64) -> i32 =
            std::mem::transmute(api(c"hv_gic_config_set_redistributor_base")?);
        let apply: unsafe extern "C" fn(*mut c_void) -> i32 =
            std::mem::transmute(api(c"hv_gic_create")?);
        let config = create();
        if config.is_null() {
            return Err("HVF GIC config absent".into());
        }
        let result = (|| {
            checked("HVF GIC distributor", dist(config, 0x0800_0000))?;
            checked("HVF GIC redistributor", redist(config, 0x080a_0000))?;
            checked("HVF GIC create", apply(config))
        })();
        os_release(config);
        result
    }
    fn cpu_inventory(&self) -> Result<Registers> {
        let mut core = Vec::new();
        for register in 0..35 {
            core.push(self.raw_core(register)?);
        }
        let mut simd = Vec::new();
        for register in 0..32 {
            let mut value = Vector([0; 16]);
            unsafe {
                checked(
                    "capture HVF vector",
                    hv_vcpu_get_simd_fp_reg(self.cpu()?, register, &mut value),
                )?;
            }
            simd.push(value.0);
        }
        let mut system = BTreeMap::new();
        // Public HVF EL0/EL1 register inventory. Counter TVAL is host-derived;
        // architectural timer execution is prohibited by the PV guest profile.
        for register in [
            0x8010, 0x8012, 0xc000, 0xc005, 0xc020, 0xc021, 0xc028, 0xc029, 0xc030, 0xc031, 0xc038,
            0xc039, 0xc03a, 0xc080, 0xc081, 0xc082, 0xc100, 0xc101, 0xc102, 0xc108, 0xc109, 0xc10a,
            0xc10b, 0xc110, 0xc111, 0xc112, 0xc113, 0xc118, 0xc119, 0xc200, 0xc201, 0xc208, 0xc288,
            0xc289, 0xc290, 0xc300, 0xc3a0, 0xc510, 0xc518, 0xc600, 0xc681, 0xc684, 0xc708, 0xd000,
            0xde82, 0xde83, 0xdf19, 0xdf1a, 0xe208, 0xdf11, 0xdf12,
        ] {
            system.insert(register, self.system(register)?);
        }
        for (shift, base) in [(12, 0x8004), (20, 0x8006)] {
            for index in 0..=((system[&0xc028] >> shift) & 15) {
                for register in [base + index as u16 * 8, base + index as u16 * 8 + 1] {
                    system.insert(register, self.system(register)?);
                }
            }
        }
        Ok(Registers { core, system, simd })
    }
    fn icc_inventory(&self) -> Result<BTreeMap<u16, u64>> {
        unsafe {
            let get: unsafe extern "C" fn(u64, u16, *mut u64) -> i32 =
                std::mem::transmute(api(c"hv_gic_get_icc_reg")?);
            let mut icc = BTreeMap::new();
            for register in arm::ICC {
                let mut value = 0;
                checked("capture HVF ICC", get(self.cpu()?, register, &mut value))?;
                icc.insert(register, value);
            }
            Ok(icc)
        }
    }
    fn inventory(&self) -> Result<Architecture> {
        let Registers { core, system, simd } = self.cpu_inventory()?;
        let icc = self.icc_inventory()?;
        unsafe {
            let create: unsafe extern "C" fn() -> *mut c_void =
                std::mem::transmute(api(c"hv_gic_state_create")?);
            let size: unsafe extern "C" fn(*mut c_void, *mut usize) -> i32 =
                std::mem::transmute(api(c"hv_gic_state_get_size")?);
            let read: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(api(c"hv_gic_state_get_data")?);
            let state = create();
            if state.is_null() {
                return Err("HVF GIC state absent".into());
            }
            let result = (|| {
                let mut length = 0;
                checked("capture HVF GIC size", size(state, &mut length))?;
                if length == 0 || length > 4 << 20 {
                    return Err("HVF GIC state size".into());
                }
                let mut gic = vec![0; length];
                checked("capture HVF GIC", read(state, gic.as_mut_ptr().cast()))?;
                Ok(Architecture {
                    core,
                    system,
                    simd,
                    icc,
                    gic,
                })
            })();
            os_release(state);
            result
        }
    }
}
impl Backend for Native {
    fn create(ram: Rc<Memory>, page: Rc<Memory>) -> Result<Self> {
        let mut native = Self {
            created: false,
            cpu: None,
            landing: std::ptr::null(),
            held: None,
            entered: false,
            #[cfg(test)]
            entries: 0,
            poisoned: false,
            writable: None,
            ram,
            page,
            views: Vec::new(),
        };
        unsafe { native.build()? };
        Ok(native)
    }
    fn core(&self, register: u32) -> Result<u64> {
        match register {
            0..=30 => self.raw_core(register),
            31 => self.system(0xe208),
            32 => self.raw_core(31),
            33 => self.raw_core(34),
            _ => Err("invalid PV core register".into()),
        }
    }
    fn set_core(&mut self, register: u32, value: u64) -> Result<()> {
        match register {
            0..=30 => self.raw_set(register, value),
            31 => self.set_system(0xe208, value),
            32 => self.raw_set(31, value),
            33 => self.raw_set(34, value),
            _ => Err("invalid PV core register".into()),
        }
    }
    fn system(&self, register: u16) -> Result<u64> {
        let mut value = 0;
        unsafe {
            checked(
                "read HVF system",
                hv_vcpu_get_sys_reg(self.cpu()?, register, &mut value),
            )?;
        }
        Ok(value)
    }
    fn set_system(&mut self, register: u16, value: u64) -> Result<()> {
        unsafe {
            checked(
                "write HVF system",
                hv_vcpu_set_sys_reg(self.cpu()?, register, value),
            )
        }
    }
    fn enter(&mut self) -> Result<Exit> {
        if self.poisoned || self.held.is_some() {
            return Err("HVF entry with poisoned or incomplete state".into());
        }
        self.entered = true;
        #[cfg(test)]
        {
            self.entries += 1;
        }
        let landing = loop {
            unsafe {
                checked("HVF run", hv_vcpu_run(self.cpu()?))?;
            }
            let landing = unsafe { *self.landing };
            if landing.reason != 1 || !self.admit_write(&landing.exception)? {
                break landing;
            }
        };
        if landing.reason == 0 {
            return Ok(Exit::Interrupted);
        }
        if landing.reason != 1 {
            return Err(format!(
                "PV unexpected HVF landing {} (hardware timer forbidden)",
                landing.reason
            ));
        }
        let syndrome = landing.exception.syndrome;
        let pc = self.core(32)?;
        let mut held = Held {
            pc,
            destination: None,
            width: 8,
            signed: false,
            wide: true,
            call: false,
        };
        let exit = match syndrome >> 26 {
            0x24 if syndrome & (1 << 24) != 0 => {
                let register = ((syndrome >> 16) & 31) as u8;
                let write = syndrome & (1 << 6) != 0;
                held.width = 1 << ((syndrome >> 22) & 3);
                held.signed = syndrome & (1 << 21) != 0;
                held.wide = syndrome & (1 << 15) != 0;
                if !write && register != 31 {
                    held.destination = Some(register);
                }
                let value = if write && register != 31 {
                    self.core(register as u32)? & (u64::MAX >> (64 - held.width as u32 * 8))
                } else {
                    0
                };
                Exit::Mmio {
                    address: landing.exception.physical_address,
                    width: held.width,
                    write,
                    value,
                }
            }
            0x16 => {
                held.call = true;
                Exit::Call
            }
            1 => Exit::Wait {
                event: syndrome & 1 != 0,
            },
            0x18 => {
                let rt = ((syndrome >> 5) & 31) as u8;
                let write = syndrome & 1 == 0;
                let register = (((syndrome >> 20) & 3) << 14
                    | ((syndrome >> 14) & 7) << 11
                    | ((syndrome >> 10) & 15) << 7
                    | ((syndrome >> 1) & 15) << 3
                    | ((syndrome >> 17) & 7)) as u16;
                if !write && rt != 31 {
                    held.destination = Some(rt);
                }
                Exit::System {
                    register,
                    write,
                    value: if write && rt != 31 {
                        self.core(rt as u32)?
                    } else {
                        0
                    },
                }
            }
            _ => {
                return Err(format!(
                    "PV unsupported HVF exception {syndrome:#x} at {pc:#x}"
                ))
            }
        };
        self.held = Some(held);
        Ok(exit)
    }
    fn canonical_pending_io(&self) -> Result<Vec<u8>> {
        if self.held.is_some() {
            return Err("native witness before IO completion".into());
        }
        Ok(vec![0]) // Explicit no owed operation, not a default/unsupported witness.
    }
    fn complete(&mut self, response: Option<u64>) -> Result<()> {
        let held = self.held.take().ok_or("no held HVF instruction")?;
        if let Some(register) = held.destination {
            let mut value = response.ok_or("missing HVF read response")?;
            if held.signed {
                let shift = 64 - held.width as u32 * 8;
                value = ((value << shift) as i64 >> shift) as u64;
            }
            if !held.wide {
                value &= u32::MAX as u64;
            }
            self.set_core(register as u32, value)?;
        }
        if !held.call {
            self.set_core(32, held.pc.checked_add(4).ok_or("PV PC overflow")?)?;
        }
        Ok(())
    }
    fn irq(&mut self, number: u32, level: bool) -> Result<()> {
        type SetSpi = unsafe extern "C" fn(u32, bool) -> i32;
        // Hypervisor.framework stays loaded for the process lifetime. Resolve
        // this optional API lazily, preserving its unavailable-symbol error.
        static SET_SPI: OnceLock<Result<SetSpi>> = OnceLock::new();
        let set = SET_SPI
            .get_or_init(|| unsafe {
                Ok(std::mem::transmute::<*mut c_void, SetSpi>(api(
                    c"hv_gic_set_spi",
                )?))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        unsafe { checked("HVF SPI", set(number, level)) }
    }
    // Stage 2 maps the page to read only: a read is an ordinary load, and a
    // write faults with the same syndrome an unmapped address gives, so it
    // arrives as the MMIO write it was before.
    fn view(&mut self, address: u64, page: Rc<Memory>) -> Result<bool> {
        if !self.created || self.entered {
            return Err("HVF device view needs a new VM".into());
        }
        unsafe {
            checked(
                "HVF map device view",
                hv_vm_map(page.ptr().cast(), address, page.len(), READ),
            )?;
        }
        self.views.push((address, page));
        Ok(true)
    }
    fn stopped_parts(&mut self) -> Result<Vec<(String, String)>> {
        if self.held.is_some() || self.poisoned {
            return Err("HVF evidence needs healthy completed stop".into());
        }
        let Registers { core, system, simd } = self.cpu_inventory()?;
        let cpu = arm::hvf_cpu(core, system, simd)?;
        let mut gic = unsafe {
            let dist: unsafe extern "C" fn(u16, *mut u64) -> i32 =
                std::mem::transmute(api(c"hv_gic_get_distributor_reg")?);
            // Unlike distributor offsets, redistributor offsets exceed u16.
            let redist: unsafe extern "C" fn(u64, u32, *mut u64) -> i32 =
                std::mem::transmute(api(c"hv_gic_get_redistributor_reg")?);
            arm::gic(
                |offset, _wide| {
                    let mut value = 0;
                    checked(
                        "evidence HVF GIC distributor",
                        dist(offset as u16, &mut value),
                    )?;
                    Ok(value)
                },
                |offset, _wide| {
                    let mut value = 0;
                    checked(
                        "evidence HVF GIC redistributor",
                        redist(self.cpu()?, offset, &mut value),
                    )?;
                    Ok(value)
                },
            )?
        };
        gic.icc = self.icc_inventory()?;
        arm::parts(&cpu, &gic)
    }
    fn capture(&self) -> Result<Architecture> {
        if self.held.is_some() || self.poisoned {
            return Err("HVF capture needs healthy completed stop".into());
        }
        self.inventory()
    }
    fn restore(&mut self, state: &Architecture) -> Result<()> {
        if self.entered || self.held.is_some() || self.poisoned {
            return Err("HVF restore needs fresh VM".into());
        }
        let initial = self.inventory()?;
        if state.core.len() != 35
            || state.simd.len() != 32
            || state.system.keys().ne(initial.system.keys())
            || state.icc.keys().ne(initial.icc.keys())
            || state.gic.is_empty()
            || state.gic.len() > 4 << 20
        {
            return Err("PV HVF snapshot inventory differs".into());
        }
        let immutable = |register: u16| register == 0xc000 || (0xc020..=0xc03a).contains(&register);
        for (&register, &value) in &state.system {
            if immutable(register) && initial.system[&register] != value {
                return Err("PV HVF snapshot architecture differs".into());
            }
        }
        self.poisoned = true;
        unsafe {
            let set: unsafe extern "C" fn(*const c_void, usize) -> i32 =
                std::mem::transmute(api(c"hv_gic_set_state")?);
            checked(
                "restore HVF GIC",
                set(state.gic.as_ptr().cast(), state.gic.len()),
            )?;
            for (&register, &value) in &state.system {
                if !immutable(register) && initial.system[&register] != value {
                    self.set_system(register, value)?;
                }
            }
            for (register, value) in state.simd.iter().enumerate() {
                checked(
                    "restore HVF vector",
                    seedbox_pv_set_vector(self.cpu()?, register as u32, value.as_ptr()),
                )?;
            }
            for (register, &value) in state.core.iter().enumerate() {
                self.raw_set(register as u32, value)?;
            }
            let set_icc: unsafe extern "C" fn(u64, u16, u64) -> i32 =
                std::mem::transmute(api(c"hv_gic_set_icc_reg")?);
            for (&register, &value) in &state.icc {
                if register != 0xc65b {
                    checked("restore HVF ICC", set_icc(self.cpu()?, register, value))?;
                }
            }
        }
        if self.inventory()? != *state {
            return Err("PV HVF restored state readback differs".into());
        }
        self.poisoned = false;
        Ok(())
    }
    fn track(&mut self) -> Result<()> {
        if self.writable.is_none() {
            unsafe {
                checked(
                    "HVF track RAM writes",
                    hv_vm_protect(RAM, self.ram.len(), NO_WRITE),
                )?;
            }
            self.writable = Some(PageSet::new(self.ram.pages()));
        }
        Ok(())
    }
    // Each write was recorded as it was admitted; what remains is to withhold
    // the next one, a run of adjacent pages at a time.
    fn collect(&mut self) -> Result<()> {
        let writable = self
            .writable
            .as_mut()
            .ok_or("PV HVF RAM writes are not tracked")?;
        let mut pages = writable.take();
        pages.sort_unstable();
        // A page left writable but no longer listed would lose its writes.
        self.poisoned = true;
        for run in pages.chunk_by(|a, b| a + 1 == *b) {
            unsafe {
                checked(
                    "HVF track RAM writes",
                    hv_vm_protect(
                        RAM + run[0] as u64 * GRANULE as u64,
                        run.len() * GRANULE,
                        NO_WRITE,
                    ),
                )?;
            }
        }
        self.poisoned = false;
        Ok(())
    }
    // Keep the VM and its Stage-2 RAM mappings alive across rewinds: re-protect
    // only the pages dirtied since the last collection, reset the GIC in place,
    // and recreate only the vCPU for a clean register and Stage-1 TLB state.
    fn reset(&mut self) -> Result<()> {
        if !self.created {
            return Err("HVF reset without VM".into());
        }
        if self.writable.is_some() {
            self.collect()?;
        }
        // A successful collection clears the flag, so set it afterwards: a
        // failure below leaves the VM without a usable vCPU.
        self.poisoned = true;
        unsafe {
            self.destroy_cpu()?;
            let reset_gic: unsafe extern "C" fn() -> i32 =
                std::mem::transmute(api(c"hv_gic_reset")?);
            checked("HVF GIC reset", reset_gic())?;
            self.create_cpu()?;
        }
        self.held = None;
        self.entered = false;
        self.poisoned = false;
        Ok(())
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Err(error) = self.destroy() {
            eprintln!("PV {error}");
        }
    }
}

#[cfg(test)]
mod guest_tests;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_host_is_not_reported_as_a_missing_entitlement() {
        assert_eq!(
            failure("HVF VM create", 0xfae9_4005),
            "HVF VM create: HVF 0xfae94005; the host is out of hypervisor resources, \
             usually too many VMs at once"
        );
        // HV_DENIED, as every other status, keeps the setup hint.
        assert_eq!(
            failure("HVF VM create", 0xfae9_4007),
            "HVF VM create: HVF 0xfae94007; signed hypervisor entitlement and macOS 15 GIC required"
        );
    }

    fn native() -> Native {
        Native::create(
            Rc::new(Memory::new(2 << 20).unwrap()),
            Rc::new(Memory::new(1 << 16).unwrap()),
        )
        .unwrap()
    }

    /// Feeds constructed exceptions to the write tracker; no guest runs.
    #[test]
    #[ignore = "requires HVF and a test executable signed with the hypervisor entitlement"]
    fn only_aborts_that_write_ram_are_admitted_once_each() {
        const DATA_WRITE: u64 = 0x24 << 26 | 1 << 6;
        const TABLE_WALK: u64 = 0x20 << 26 | 1 << 7;
        const FETCH: u64 = 0x20 << 26;
        let abort = |syndrome, physical_address| Exception {
            syndrome,
            virtual_address: 0,
            physical_address,
        };
        let page = |n: usize| RAM + (n * GRANULE) as u64;
        let mut vm = native();
        // Untracked, every abort is the caller's.
        assert!(!vm.admit_write(&abort(DATA_WRITE, page(3))).unwrap());
        vm.track().unwrap();
        vm.ram.track();
        assert!(vm.admit_write(&abort(DATA_WRITE, page(3) + 8)).unwrap());
        assert!(vm.admit_write(&abort(TABLE_WALK, page(5))).unwrap());
        assert!(!vm.admit_write(&abort(FETCH, page(7))).unwrap());
        assert!(!vm.admit_write(&abort(DATA_WRITE, 0x0a01_0020)).unwrap());
        let end = RAM + vm.ram.len() as u64;
        assert!(!vm.admit_write(&abort(DATA_WRITE, end)).unwrap());
        assert_eq!(vm.ram.take_dirty(), [3, 5]);
        // An admitted page is writable, so a fault there is not one to repeat.
        assert!(vm.admit_write(&abort(DATA_WRITE, page(3))).is_err());
        // Once collected, its next write is withheld again.
        vm.collect().unwrap();
        assert!(vm.admit_write(&abort(DATA_WRITE, page(3))).unwrap());
        assert_eq!(vm.ram.take_dirty(), [3]);
    }

    #[test]
    #[ignore = "requires HVF and a test executable signed with the hypervisor entitlement"]
    fn native_spi_levels_are_initially_low_idempotent_and_restored() {
        for number in [33, 40, 42, 43, 44] {
            let mut vm = native();
            let initial = vm.capture().unwrap();
            vm.irq(number, false).unwrap();
            assert_eq!(vm.capture().unwrap(), initial, "initial SPI {number}");
            vm.irq(number, true).unwrap();
            let high = vm.capture().unwrap();
            vm.irq(number, false).unwrap();
            let low = vm.capture().unwrap();
            assert_ne!(high, low, "SPI {number} level must be native state");
            vm.irq(number, false).unwrap();
            assert_eq!(vm.capture().unwrap(), low, "repeated low SPI {number}");
            drop(vm);

            let mut restored = native();
            restored.restore(&high).unwrap();
            assert_eq!(restored.capture().unwrap(), high);
            restored.irq(number, false).unwrap();
            assert_eq!(restored.capture().unwrap(), low, "restored SPI {number}");
            restored.irq(number, false).unwrap();
            assert_eq!(restored.capture().unwrap(), low);
            assert!(restored.irq(0, false).is_err());
        }
    }

    /// The worker pulses virtio lines, which the device tree makes
    /// edge-triggered: the pulse leaves the interrupt pending, as the level
    /// line it replaces does not, and a capture taken then restores it so.
    #[test]
    #[ignore = "requires HVF and a test executable signed with the hypervisor entitlement"]
    fn a_pulsed_edge_stays_pending_and_is_restored_pending() {
        type Get = unsafe extern "C" fn(u16, *mut u64) -> i32;
        type Set = unsafe extern "C" fn(u16, u64) -> i32;
        let (get, set) = unsafe {
            (
                std::mem::transmute::<*mut c_void, Get>(
                    api(c"hv_gic_get_distributor_reg").unwrap(),
                ),
                std::mem::transmute::<*mut c_void, Set>(
                    api(c"hv_gic_set_distributor_reg").unwrap(),
                ),
            )
        };
        let read = |offset: u16| {
            let mut value = 0;
            checked("GICD read", unsafe { get(offset, &mut value) }).unwrap();
            value
        };
        for number in [42u32, 43, 44] {
            // GICD_ICFGR<n/16>: bit 1 of the line's field selects edge.
            let config = 0x0c00 + 4 * (number / 16) as u16;
            let edge = 2 << (2 * (number % 16));
            let pending = || read(0x0200 + 4 * (number / 32) as u16) >> (number % 32) & 1 == 1;
            let pulse = |vm: &mut Native| {
                vm.irq(number, true).unwrap();
                vm.irq(number, false).unwrap();
            };
            let mut vm = native();
            pulse(&mut vm);
            assert!(!pending(), "a level line {number} pulsed is not pending");
            drop(vm);
            let mut vm = native();
            checked("GICD edge", unsafe { set(config, read(config) | edge) }).unwrap();
            pulse(&mut vm);
            assert!(pending(), "a pulsed edge {number} is pending");
            let pulsed = vm.capture().unwrap();
            drop(vm);
            let mut restored = native();
            assert!(!pending());
            restored.restore(&pulsed).unwrap();
            assert!(pending(), "a restored edge {number} is pending");
            assert_eq!(restored.capture().unwrap(), pulsed);
        }
    }
}
