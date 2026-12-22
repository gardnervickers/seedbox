//! Fails a run whose guest no longer advances its clock.
//!
//! Guest time moves only on the guest kernel's charges. A guest that waits in a
//! loop without one never reaches the run's bound, and may never leave the
//! hypervisor. The HVF backend interrupts its vCPU about once a second, as the
//! host may at any point without a trace, and the run loop looks here at
//! whether the clock has moved since the last interruption.
//!
//! The limit is on the vCPU thread's CPU time, which includes the guest's
//! execution: a suspended or busy host does not use it up. It decides nothing
//! about a run that ends.
use super::{arch, Backend, Machine, Result, LAST};

/// Far longer than the guest works between charges. The longest such work is
/// one system call's copying, the kernel unpacking its root at boot, or
/// application code that runs untranslated, as only tests have.
const LIMIT_NS: u64 = 20_000_000_000;

pub(super) struct Stall {
    pub(super) limit_ns: u64,
    /// The guest's clock at an interruption of this run, and the vCPU
    /// thread's CPU time when it was first seen there.
    since: Option<(u64, u64)>,
}
impl Stall {
    pub(super) fn new() -> Self {
        Self {
            limit_ns: LIMIT_NS,
            since: None,
        }
    }
    /// A run begins: what the thread did between runs is not the guest's.
    pub(super) fn begin(&mut self) {
        self.since = None;
    }
    /// The CPU time spent with the clock at `clock` since an interruption
    /// first saw it there, or none if this one does.
    fn stood(&mut self, clock: u64) -> Option<u64> {
        let cpu = thread_cpu_ns();
        match self.since {
            Some((at, start)) if at == clock => Some(cpu - start),
            _ => {
                self.since = Some((clock, cpu));
                None
            }
        }
    }
}
fn thread_cpu_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec for the call to fill.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(status, 0, "thread CPU clock");
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}
impl<B: Backend> Machine<B> {
    /// The host interrupted the guest: fail the run if its clock has stood
    /// still for the limit.
    pub(super) fn check_stall(&mut self) -> Result<()> {
        let clock = self.page.word(LAST);
        let Some(spent) = self.stall.stood(clock) else {
            return Ok(());
        };
        if spent < self.stall.limit_ns {
            return Ok(());
        }
        Err(format!(
            "PV guest stopped advancing its clock: {} ms of CPU time at {clock} ns, now at {}",
            spent / 1_000_000,
            arch::place(&self.native)?,
        ))
    }
}
