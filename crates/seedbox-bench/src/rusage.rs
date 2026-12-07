//! Host counters of a child process (macOS `proc_pid_rusage`, RUSAGE_INFO_V6):
//! instructions, cycles and the P-core share. Counters explain; they never
//! decide a verdict (DESIGN §4). Elsewhere every read returns None.
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub struct Counters {
    pub instructions: u64,
    pub cycles: u64,
    pub p_cycles: u64,
    pub cpu_ns: u64,
}

impl Counters {
    pub fn since(&self, earlier: &Counters) -> Counters {
        Counters {
            instructions: self.instructions.saturating_sub(earlier.instructions),
            cycles: self.cycles.saturating_sub(earlier.cycles),
            p_cycles: self.p_cycles.saturating_sub(earlier.p_cycles),
            cpu_ns: self.cpu_ns.saturating_sub(earlier.cpu_ns),
        }
    }
    /// The share of cycles spent on performance cores.
    pub fn p_share(&self) -> Option<f64> {
        (self.cycles > 0).then(|| self.p_cycles as f64 / self.cycles as f64)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Counters;

    #[repr(C)]
    struct V6 {
        v4: libc::rusage_info_v4,
        flags: u64,
        user_ptime: u64,
        system_ptime: u64,
        pinstructions: u64,
        pcycles: u64,
        energy_nj: u64,
        penergy_nj: u64,
        secure_time_in_system: u64,
        secure_ptime_in_system: u64,
        reserved: [u64; 12],
    }
    const RUSAGE_INFO_V6: libc::c_int = 6;
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// Direct children of this process: the PV worker a machine spawned.
    pub fn children() -> Vec<libc::pid_t> {
        let mut pids = vec![0 as libc::pid_t; 256];
        // SAFETY: the buffer holds `pids.len()` pid_t values and outlives the call.
        let n = unsafe {
            libc::proc_listchildpids(
                libc::getpid(),
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        pids.truncate(n.max(0) as usize);
        pids.retain(|p| *p > 0);
        pids
    }

    pub fn read(pid: libc::pid_t) -> Option<Counters> {
        // SAFETY: V6 is the kernel's rusage_info_v6 layout; zeroed is a valid value.
        let mut info: V6 = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer refers to a live V6 the kernel fills for this flavor.
        let rc =
            unsafe { libc::proc_pid_rusage(pid, RUSAGE_INFO_V6, (&mut info as *mut V6).cast()) };
        if rc != 0 {
            return None;
        }
        let mut base = Timebase { numer: 1, denom: 1 };
        // SAFETY: fills a plain struct.
        unsafe { mach_timebase_info(&mut base) };
        let ticks = info.v4.ri_user_time + info.v4.ri_system_time;
        let _ = (
            info.flags,
            info.user_ptime,
            info.system_ptime,
            info.pinstructions,
        );
        Some(Counters {
            instructions: info.v4.ri_instructions,
            cycles: info.v4.ri_cycles,
            p_cycles: info.pcycles,
            cpu_ns: ticks * u64::from(base.numer) / u64::from(base.denom.max(1)),
        })
    }
}

#[cfg(target_os = "macos")]
pub use imp::children;

/// Summed counters of this process's children (the machine's worker).
pub fn workers() -> Option<Counters> {
    #[cfg(target_os = "macos")]
    {
        let mut total = Counters::default();
        let mut any = false;
        for pid in children() {
            if let Some(c) = imp::read(pid) {
                any = true;
                total.instructions += c.instructions;
                total.cycles += c.cycles;
                total.p_cycles += c.p_cycles;
                total.cpu_ns += c.cpu_ns;
            }
        }
        any.then_some(total)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_and_share() {
        let a = Counters {
            instructions: 10,
            cycles: 100,
            p_cycles: 50,
            cpu_ns: 7,
        };
        let b = Counters {
            instructions: 30,
            cycles: 300,
            p_cycles: 250,
            cpu_ns: 9,
        };
        let d = b.since(&a);
        assert_eq!(
            d,
            Counters {
                instructions: 20,
                cycles: 200,
                p_cycles: 200,
                cpu_ns: 2
            }
        );
        assert_eq!(d.p_share(), Some(1.0));
        assert_eq!(Counters::default().p_share(), None);
    }
}
