//! The Linux operations the restart cases need, each behind a safe function.
//!
//! Every system call under test goes through one instruction whose address is
//! known, so a signal frame can be compared with it exactly.
use std::{
    arch::global_asm,
    ffi::c_int,
    io::{PipeReader, PipeWriter},
    marker::PhantomData,
    os::fd::AsRawFd,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst},
};

pub const EINTR: isize = 4;
const EINVAL: isize = 22;

pub const SIGUSR1: c_int = 10;
pub const SIGUSR2: c_int = 12;
pub const SIGCONT: c_int = 18;
pub const SIGSTOP: c_int = 19;

macro_rules! per_architecture {
    ($($name:ident $arm64:literal $amd64:literal)*) => {
        $(#[cfg(target_arch = "aarch64")] const $name: usize = $arm64;)*
        $(#[cfg(target_arch = "x86_64")] const $name: usize = $amd64;)*
    };
}
per_architecture! {
    // System call numbers.
    READ              63 0
    WRITE             64 1
    FCNTL             25 72
    MOUNT             40 165
    PPOLL             73 271
    FUTEX             98 202
    NANOSLEEP         101 35
    CLOCK_GETTIME     113 228
    CLOCK_NANOSLEEP   115 230
    RESTART           128 219
    KILL              129 62
    TGKILL            131 234
    RT_SIGSUSPEND     133 130
    RT_SIGPROCMASK    135 14
    RT_SIGTIMEDWAIT   137 128
    PRCTL             167 157
    GETTID            178 186
    RT_TGSIGQUEUEINFO 240 297
    WAIT4             260 61
    // Byte offsets in `struct ucontext`: the PC, the register that returns a
    // system call's result and uc_sigmask.
    FRAME_PC          440 168
    FRAME_RESULT      184 144
    FRAME_MASK        40 296
    // The statistics prctl of dynamic.h and amd64.h, how many counters it
    // writes and which of them are compiled blocks and debits.
    STATS             0x53420101 0x53420201
    COUNTERS          16 8
    COMPILED          2 1
    DEBITS            14 7
}
/// Continues a call that has a timeout after a stop.
pub const RESTART_SYSCALL: usize = RESTART;

#[cfg(target_arch = "aarch64")]
macro_rules! enter_linux {
    () => {
        "mov x9, x0; ldp x8, x0, [x9]; ldp x1, x2, [x9, 16]; ldp x3, x4, [x9, 32]
        restart_at: svc 0"
    };
}
#[cfg(target_arch = "x86_64")]
macro_rules! enter_linux {
    () => {
        "mov rax, [rdi]; mov rsi, [rdi + 16]; mov rdx, [rdi + 24]
        mov r10, [rdi + 32]; mov r8, [rdi + 40]; mov rdi, [rdi + 8]
        restart_at: syscall"
    };
}
// `restart_site(words)` loads a system call number and five arguments from
// `words` and enters Linux at `restart_at`. `restart_after` is the successor.
global_asm!(
    ".text",
    ".p2align 4",
    ".globl restart_site, restart_at, restart_after",
    ".type restart_site, %function",
    "restart_site:",
    enter_linux!(),
    "restart_after: ret",
    ".size restart_site, . - restart_site",
);

/// glibc's `struct sigaction`, the same on both architectures.
#[repr(C)]
struct SigAction {
    handler: extern "C" fn(c_int, usize, *mut u8),
    mask: [u64; 16],
    flags: c_int,
    restorer: usize,
}

extern "C" {
    fn restart_site(words: *const [usize; 6]) -> isize;
    static restart_at: u8;
    static restart_after: u8;

    fn sigaction(signal: c_int, new: *const SigAction, old: *mut SigAction) -> c_int;
    fn mmap(at: usize, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut u8;
    #[cfg(target_arch = "aarch64")]
    fn __clear_cache(start: *mut u8, end: *mut u8);
}

/// The system call instruction every [`Request`] uses.
pub fn call_address() -> usize {
    &raw const restart_at as usize
}

/// The instruction after it.
pub fn successor_address() -> usize {
    &raw const restart_after as usize
}

/// One system call. Whoever constructs it, here only, borrows for `'a` all
/// memory Linux reads or writes, or passes no pointer. That is what makes
/// [`Request::issue`] safe.
pub struct Request<'a> {
    words: [usize; 6],
    memory: PhantomData<&'a mut ()>,
}

/// `struct timespec`: seconds and nanoseconds, which compare in this order.
pub type Timespec = [i64; 2];

/// `struct pollfd`.
#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub ready: i16,
}
pub const POLLIN: i16 = 1;

/// `siginfo_t` as words: the signal, errno, the code, and from byte 16 the
/// sender's process, its user and the value.
pub type SigInfo = [c_int; 32];
pub const INFO_SIGNAL: usize = 0;
pub const INFO_VALUE: usize = 6;

const FUTEX_WAIT_PRIVATE: usize = 128;
const FUTEX_WAKE_PRIVATE: usize = 129;
const CLOCK_MONOTONIC: usize = 1;
const TIMER_ABSTIME: usize = 1;
/// The kernel's signal set, one bit per signal from bit zero.
const SET_BYTES: usize = 8;

impl<'a> Request<'a> {
    fn new(number: usize, arguments: [usize; 5]) -> Self {
        let [a, b, c, d, e] = arguments;
        Self {
            words: [number, a, b, c, d, e],
            memory: PhantomData,
        }
    }

    pub fn read(pipe: &'a PipeReader, into: &'a mut [u8]) -> Self {
        let (at, len) = (into.as_mut_ptr() as usize, into.len());
        Self::new(READ, [pipe.as_raw_fd() as usize, at, len, 0, 0])
    }

    pub fn write(pipe: &'a PipeWriter, from: &'a [u8]) -> Self {
        let (at, len) = (from.as_ptr() as usize, from.len());
        Self::new(WRITE, [pipe.as_raw_fd() as usize, at, len, 0, 0])
    }

    pub fn nanosleep(length: &'a Timespec, left: &'a mut Timespec) -> Self {
        let (length, left) = (&raw const *length as usize, &raw mut *left as usize);
        Self::new(NANOSLEEP, [length, left, 0, 0, 0])
    }

    /// Sleeps until `deadline` on the monotonic clock.
    pub fn sleep_until(deadline: &'a Timespec) -> Self {
        let at = &raw const *deadline as usize;
        Self::new(CLOCK_NANOSLEEP, [CLOCK_MONOTONIC, TIMER_ABSTIME, at, 0, 0])
    }

    pub fn futex_wait(word: &'a AtomicU32, value: u32, timeout: Option<&'a Timespec>) -> Self {
        let timeout = timeout.map_or(0, |t| &raw const *t as usize);
        let (at, value) = (word.as_ptr() as usize, value as usize);
        Self::new(FUTEX, [at, FUTEX_WAIT_PRIVATE, value, timeout, 0])
    }

    /// Polls without a timeout, under `mask` when there is one.
    pub fn ppoll(files: &'a mut [PollFd], mask: Option<&'a u64>) -> Self {
        let (at, len) = (files.as_mut_ptr() as usize, files.len());
        let mask = mask.map_or(0, |m| &raw const *m as usize);
        Self::new(PPOLL, [at, len, 0, mask, SET_BYTES])
    }

    pub fn sigtimedwait(set: &'a u64, info: &'a mut SigInfo) -> Self {
        let (set, info) = (&raw const *set as usize, &raw mut *info as usize);
        Self::new(RT_SIGTIMEDWAIT, [set, info, 0, SET_BYTES, 0])
    }

    pub fn sigsuspend(mask: &'a u64) -> Self {
        let mask = &raw const *mask as usize;
        Self::new(RT_SIGSUSPEND, [mask, SET_BYTES, 0, 0, 0])
    }

    /// The system call number and first argument, which procfs shows.
    pub fn identity(&self) -> [usize; 2] {
        [self.words[0], self.words[1]]
    }

    /// Makes the call; an error is a negative errno.
    pub fn issue(&mut self) -> isize {
        // SAFETY: the memory these words name is borrowed, as the type says.
        unsafe { restart_site(&self.words) }
    }
}

/// Makes a call that has to succeed, on memory the caller holds.
fn succeed(number: usize, arguments: [usize; 5]) -> usize {
    let result = Request::new(number, arguments).issue();
    assert!(result >= 0, "system call {number} returned {result}");
    result as usize
}

pub fn thread_id() -> usize {
    succeed(GETTID, [0; 5])
}

/// Sends `signal` to one thread of this process.
pub fn send(thread: usize, signal: c_int) {
    let process = std::process::id() as usize;
    succeed(TGKILL, [process, thread, signal as usize, 0, 0]);
}

/// Queues `signal` with `value` to one thread of this process.
pub fn queue(thread: usize, signal: c_int, value: c_int) {
    const SI_QUEUE: c_int = -1;
    let process = std::process::id() as usize;
    let mut info: SigInfo = [0; 32];
    info[..3].copy_from_slice(&[signal, 0, SI_QUEUE]);
    info[INFO_VALUE] = value;
    let at = &raw const info as usize;
    succeed(RT_TGSIGQUEUEINFO, [process, thread, signal as usize, at, 0]);
}

/// Sends `signal`, which stops, continues or kills it, to a child process and
/// returns the wait status that reports it.
pub fn change_child(pid: u32, signal: c_int) -> c_int {
    const WUNTRACED_WCONTINUED: usize = 2 | 8;
    let (pid, mut status) = (pid as usize, 0);
    succeed(KILL, [pid, signal as usize, 0, 0, 0]);
    let at = &raw mut status as usize;
    succeed(WAIT4, [pid, at, WUNTRACED_WCONTINUED, 0, 0]);
    status
}
pub const STOPPED: c_int = (SIGSTOP << 8) | 0x7f;
pub const CONTINUED: c_int = 0xffff;

/// Wakes at most one waiter and returns how many there were.
pub fn futex_wake(word: &AtomicU32) -> usize {
    succeed(FUTEX, [word.as_ptr() as usize, FUTEX_WAKE_PRIVATE, 1, 0, 0])
}

/// The monotonic clock.
pub fn now() -> Timespec {
    let mut now = [0; 2];
    let at = &raw mut now as usize;
    succeed(CLOCK_GETTIME, [CLOCK_MONOTONIC, at, 0, 0, 0]);
    now
}

/// Reduces a pipe to its smallest capacity, which is returned.
pub fn shrink(pipe: &PipeWriter) -> usize {
    const F_SETPIPE_SZ: usize = 1031;
    succeed(FCNTL, [pipe.as_raw_fd() as usize, F_SETPIPE_SZ, 1, 0, 0])
}

/// Mounts procfs on `/proc`, which must exist.
pub fn mount_proc() {
    let (kind, target) = (c"proc".as_ptr() as usize, c"/proc".as_ptr() as usize);
    succeed(MOUNT, [kind, target, kind, 0, 0]);
}

/// The set holding only `signal`.
pub const fn bit(signal: c_int) -> u64 {
    1 << (signal - 1)
}

/// Changes this thread's signal mask and returns the previous one.
pub fn change_mask(how: MaskChange, set: u64) -> u64 {
    let mut old = 0u64;
    let (set, was) = (&raw const set as usize, &raw mut old as usize);
    succeed(RT_SIGPROCMASK, [how as usize, set, was, SET_BYTES, 0]);
    old
}
pub enum MaskChange {
    Block = 0,
    Set = 2,
}

pub fn mask() -> u64 {
    change_mask(MaskChange::Block, 0)
}

/// What the handlers of SIGUSR1 and SIGUSR2 last saw. The words are atomics
/// because a handler and its judge are different threads.
static FRAMES: [[AtomicUsize; 4]; 2] = [const { [const { AtomicUsize::new(0) }; 4] }; 2];
/// Whether SIGUSR1's handler raises SIGUSR2, and whether it is doing so.
static NEST: AtomicBool = AtomicBool::new(false);
static RAISING: AtomicBool = AtomicBool::new(false);

/// How many times the handler has finished, then the PC, result register and
/// signal mask of its last frame.
pub fn frame(signal: c_int) -> [usize; 4] {
    let words = &FRAMES[usize::from(signal == SIGUSR2)];
    words.each_ref().map(|word| word.load(SeqCst))
}

/// Forgets all frames and chooses whether SIGUSR1's handler raises SIGUSR2.
pub fn reset_frames(nest: bool) {
    for word in FRAMES.as_flattened() {
        word.store(0, SeqCst);
    }
    NEST.store(nest, SeqCst);
}

/// Records the interrupted context. It uses only atomics and raw system
/// calls, so it is safe wherever the signal lands. A SIGUSR2 that arrives
/// outside SIGUSR1's handler is not nested and is not counted.
extern "C" fn on_signal(signal: c_int, _info: usize, context: *mut u8) {
    let [count, words @ ..] = &FRAMES[usize::from(signal == SIGUSR2)];
    for (word, offset) in words.iter().zip([FRAME_PC, FRAME_RESULT, FRAME_MASK]) {
        // SAFETY: Linux passes a `struct ucontext` that lives until the
        // handler returns, and these are aligned fields of its fixed layout.
        word.store(
            unsafe { context.add(offset).cast::<usize>().read() },
            SeqCst,
        );
    }
    if signal == SIGUSR1 && NEST.load(SeqCst) {
        RAISING.store(true, SeqCst);
        send(thread_id(), SIGUSR2);
        RAISING.store(false, SeqCst);
    }
    if signal == SIGUSR1 || RAISING.load(SeqCst) {
        count.fetch_add(1, SeqCst);
    }
}

/// Installs the recording handler, with or without `SA_RESTART`.
pub fn catch(signal: c_int, restart: bool) {
    const SA_SIGINFO: c_int = 4;
    const SA_RESTART: c_int = 0x1000_0000;
    let action = SigAction {
        handler: on_signal,
        mask: [0; 16],
        flags: SA_SIGINFO | if restart { SA_RESTART } else { 0 },
        restorer: 0,
    };
    // SAFETY: `action` has glibc's layout and the handler takes the three
    // SA_SIGINFO arguments and is async-signal-safe.
    let result = unsafe { sigaction(signal, &action, null_mut()) };
    assert_eq!(result, 0, "sigaction");
}

/// One page of code that is rewritten before every call, so each call makes a
/// translator compile a new block.
pub struct FreshCode(*mut u8);

impl FreshCode {
    pub fn new() -> Self {
        const RWX: c_int = 7;
        const PRIVATE_ANONYMOUS: c_int = 0x22;
        // SAFETY: a new anonymous mapping overlaps nothing. It is never
        // unmapped.
        let page = unsafe { mmap(0, 4096, RWX, PRIVATE_ANONYMOUS, -1, 0) };
        assert_ne!(page as isize, -1, "mmap");
        Self(page)
    }

    /// Writes a function that returns `value`, and calls it.
    pub fn call(&mut self, value: u16) -> u32 {
        #[cfg(target_arch = "aarch64")]
        let code = {
            let movz_w0 = 0x5280_0000 | u32::from(value) << 5;
            let ret = 0xd65f_03c0u32;
            (u64::from(ret) << 32 | u64::from(movz_w0)).to_le_bytes()
        };
        #[cfg(target_arch = "x86_64")]
        let code = {
            let [low, high] = value.to_le_bytes();
            [0xb8, low, high, 0, 0, 0xc3, 0xcc, 0xcc] // mov eax, value; ret
        };
        // SAFETY: the page is writable, executable and used only through this
        // exclusive borrow. The bytes are a complete function of this type,
        // and the instruction cache is made coherent before the call.
        unsafe {
            self.0.cast::<[u8; 8]>().write_volatile(code);
            #[cfg(target_arch = "aarch64")]
            __clear_cache(self.0, self.0.add(code.len()));
            std::mem::transmute::<*mut u8, extern "C" fn() -> u32>(self.0)()
        }
    }
}

/// Reads this process's counts of compiled blocks and debits. The prctl must
/// refuse exactly the processes that `/settings` gives no translation period.
pub fn counters() -> Option<[u64; 2]> {
    let translated = std::fs::read("/settings").unwrap()[..4] != [0; 4];
    let mut all = [0u64; COUNTERS];
    let (at, size) = (&raw mut all as usize, size_of_val(&all));
    let result = Request::new(PRCTL, [STATS, at, size, 0, 0]).issue();
    let expected = if translated { 0 } else { -EINVAL };
    assert_eq!(result, expected, "statistics");
    translated.then(|| [all[COMPILED], all[DEBITS]])
}
