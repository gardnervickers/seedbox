//! The interrupted calls and what Linux defines for each.
//!
//! Nothing is judged by timing. A thread counts as blocked once
//! `/proc/self/task/<tid>/syscall` shows it asleep in its own call, which
//! also distinguishes a restarted call from one that never stopped.
use crate::linux::{self, bit, MaskChange::*, Request, Timespec, EINTR};
use std::{
    fs,
    io::{pipe, stdin, stdout, PipeReader, PipeWriter, Read as _, Write as _},
    os::fd::AsRawFd,
    path::Path,
    process::{exit, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst},
    thread::{scope, yield_now},
};

/// Interrupts a call; its handler raises the inner signal in nested cells.
const OUTER: i32 = linux::SIGUSR1;
const INNER: i32 = linux::SIGUSR2;
/// What `rt_sigtimedwait` waits for; always blocked there, so never handled.
const AWAITED: i32 = 40;

static CHECKS: AtomicU32 = AtomicU32::new(0);
static FAILURES: AtomicU32 = AtomicU32::new(0);

fn check(what: &str, ok: bool) {
    CHECKS.fetch_add(1, SeqCst);
    if !ok {
        eprintln!("RESTART FAIL {what}");
        FAILURES.fetch_add(1, SeqCst);
    }
}

/// Reports failed checks and returns the exit code.
fn verdict() -> i32 {
    let (checks, failures) = (CHECKS.load(SeqCst), FAILURES.load(SeqCst));
    if failures == 0 {
        return 0;
    }
    eprintln!("RESTART failures={failures} of {checks}");
    86
}

/// Checks that a translated process compiled at least `blocks` blocks since
/// `entry`, and paid for them.
fn worked_since(entry: Option<[u64; 2]>, blocks: u64) {
    if let (Some(entry), Some(now)) = (entry, linux::counters()) {
        assert!(now[0] - entry[0] >= blocks && now[1] > entry[1], "{now:?}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Call {
    Read,
    Write,
    Nanosleep,
    ClockSleep,
    Futex,
    Ppoll,
    SigWait,
    SigSuspend,
    /// A futex wait with a timeout, which Linux continues after a stop with
    /// `restart_syscall` instead of the original call.
    TimedFutex,
}
use Call::*;

/// The columns of the report.
const MATRIX: [Call; 8] = [
    Read, Write, Nanosleep, ClockSleep, Futex, Ppoll, SigWait, SigSuspend,
];

impl Call {
    /// Whether `SA_RESTART` restarts the call (signal(7)).
    fn restarts(self) -> bool {
        matches!(self, Read | Write | Futex)
    }

    /// Whether `EINTR` is how the call finishes in the matrix. The others are
    /// made again until another thread releases them.
    fn ends_interrupted(self) -> bool {
        matches!(self, Nanosleep | ClockSleep | SigSuspend)
    }
}

const PAYLOAD: [u8; 64] = *b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-+";
const VALUE: i32 = 0x5eed_0b0e;

/// Bound of the sleeps that a signal always cuts short, and of the timed
/// futex that is always woken. None of them runs out unless a check fails.
const LONG: Timespec = [60, 0];
/// The time left of [`LONG`] can include the default 50 us of timer slack.
const LONG_WITH_SLACK: Timespec = [60, 50_000];

/// One blocking call, shared by the thread that makes it and its judge.
struct Wait {
    call: Call,
    reader: PipeReader,
    writer: PipeWriter,
    capacity: usize,
    word: AtomicU32,
    /// The waiting thread, published after what procfs shows while it is
    /// blocked: the call's number and first argument.
    thread: AtomicUsize,
    identity: [AtomicUsize; 2],
    finished: AtomicBool,
}

impl Wait {
    fn new(call: Call) -> Self {
        let (reader, mut writer) = pipe().unwrap();
        let capacity = linux::shrink(&writer);
        if call == Write {
            writer.write_all(&vec![0; capacity]).unwrap();
        }
        Self {
            call,
            reader,
            writer,
            capacity,
            word: AtomicU32::new(0),
            thread: AtomicUsize::new(0),
            identity: [const { AtomicUsize::new(0) }; 2],
            finished: AtomicBool::new(false),
        }
    }

    /// Makes the call on the current thread until it is over. Returns how often
    /// it was interrupted, and whether its final result and everything it
    /// delivered were right.
    fn run(&self) -> (u32, bool) {
        let (length, mut buffer) = (PAYLOAD.len() as isize, [0; PAYLOAD.len()]);
        let read_payload = || {
            let mut buffer = [0; PAYLOAD.len()];
            (&self.reader).read_exact(&mut buffer).is_ok() && buffer == PAYLOAD
        };
        match self.call {
            Read => {
                let (count, result) = self.issue(Request::read(&self.reader, &mut buffer));
                (count, result == length && buffer == PAYLOAD)
            }
            Write => {
                // The release takes exactly the bytes that filled the pipe.
                let (count, result) = self.issue(Request::write(&self.writer, &PAYLOAD));
                (count, result == length && read_payload())
            }
            Nanosleep => {
                let mut left = [0; 2];
                let (count, result) = self.issue(Request::nanosleep(&LONG, &mut left));
                (
                    count,
                    result == -EINTR && left > [0; 2] && left <= LONG_WITH_SLACK,
                )
            }
            ClockSleep => {
                let deadline = after(LONG);
                let (count, result) = self.issue(Request::sleep_until(&deadline));
                (count, result == -EINTR && linux::now() < deadline)
            }
            Futex | TimedFutex => {
                let timeout = (self.call == TimedFutex).then_some(&LONG);
                let (count, result) = self.issue(Request::futex_wait(&self.word, 0, timeout));
                (count, result == 0 && self.word.load(SeqCst) == 1)
            }
            Ppoll => {
                let mut files = [linux::PollFd {
                    fd: self.reader.as_raw_fd(),
                    events: linux::POLLIN,
                    ready: 0,
                }];
                let (count, result) = self.issue(Request::ppoll(&mut files, None));
                let ready = result == 1 && files[0].ready == linux::POLLIN;
                (count, ready && read_payload())
            }
            SigWait => {
                linux::change_mask(Block, bit(AWAITED));
                let mut info = [0; 32];
                let (count, result) = self.issue(Request::sigtimedwait(&bit(AWAITED), &mut info));
                let queued = [info[linux::INFO_SIGNAL], info[linux::INFO_VALUE]];
                let right = result == AWAITED as isize && queued == [AWAITED, VALUE];
                (count, right)
            }
            SigSuspend => {
                linux::change_mask(Block, bit(OUTER) | bit(INNER));
                let mask = linux::mask();
                let (count, result) = self.issue(Request::sigsuspend(&0));
                (count, result == -EINTR && linux::mask() == mask)
            }
        }
    }

    /// Publishes the request, then makes it, again after `EINTR` where that
    /// does not end the call. Returns how often that was and the last result.
    fn issue(&self, mut request: Request) -> (u32, isize) {
        for (word, value) in self.identity.iter().zip(request.identity()) {
            word.store(value, SeqCst);
        }
        self.thread.store(linux::thread_id(), SeqCst);
        let mut interrupted = 0;
        let result = loop {
            let result = request.issue();
            interrupted += u32::from(result == -EINTR);
            if result != -EINTR || self.call.ends_interrupted() {
                break result;
            }
        };
        self.finished.store(true, SeqCst);
        (interrupted, result)
    }

    /// Waits until procfs shows the thread asleep in its call, or in the
    /// `restart_syscall` that continues it. False if the call ended instead.
    fn blocked(&self, continued: bool) -> bool {
        while !self.finished.load(SeqCst) {
            let thread = self.thread.load(SeqCst);
            let [mut number, argument] = self.identity.each_ref().map(|word| word.load(SeqCst));
            if continued && self.call == TimedFutex {
                number = linux::RESTART_SYSCALL;
            }
            // Either "running" or the number, the arguments and more.
            let path = format!("/proc/self/task/{thread}/syscall");
            let shown = fs::read_to_string(path).unwrap_or_default();
            if shown.starts_with(&format!("{number} {argument:#x} ")) {
                return true;
            }
            yield_now();
        }
        false
    }

    /// Lets the call finish. One that already ended, which some check reports,
    /// has nobody left to release.
    fn release(&self) {
        if self.finished.load(SeqCst) {
            return;
        }
        match self.call {
            Read | Ppoll => (&self.writer).write_all(&PAYLOAD).unwrap(),
            Write => {
                let mut filler = vec![0; self.capacity];
                (&self.reader).read_exact(&mut filler).unwrap();
            }
            Futex | TimedFutex => {
                self.word.store(1, SeqCst);
                assert_eq!(linux::futex_wake(&self.word), 1, "futex waiters");
            }
            SigWait => linux::queue(self.thread.load(SeqCst), AWAITED, VALUE),
            SigSuspend => self.interrupt(),
            Nanosleep | ClockSleep => unreachable!("only a signal ends the long sleeps"),
        }
    }

    fn interrupt(&self) {
        linux::send(self.thread.load(SeqCst), OUTER);
    }
}

/// `length` from now on the monotonic clock.
fn after(length: Timespec) -> Timespec {
    let now = linux::now();
    let nanoseconds = now[1] + length[1];
    [
        now[0] + length[0] + nanoseconds / 1_000_000_000,
        nanoseconds % 1_000_000_000,
    ]
}

/// Whether the handler of `signal` ran once, on a frame that continues at `pc`
/// with `result` in the result register.
fn framed(signal: i32, pc: usize, result: usize) -> bool {
    linux::frame(signal)[..3] == [1, pc, result]
}

/// Whether the outer frame leaves the call with `EINTR`.
fn left_with_eintr() -> bool {
    framed(OUTER, linux::successor_address(), -EINTR as usize)
}

/// Whether the outer frame makes `wait`'s call again. Linux puts back what the
/// result register held before the call: X0's argument or RAX's number.
fn left_to_restart(wait: &Wait) -> bool {
    let register = usize::from(cfg!(target_arch = "aarch64"));
    let held = wait.identity[register].load(SeqCst);
    framed(OUTER, linux::call_address(), held)
}

/// Interrupts one blocked call and returns its letter of the report.
fn interrupt(mode: &str, call: Call, restart: bool, nest: bool) -> char {
    let check = |what: &str, ok| check(&format!("{mode} {call:?}: {what}"), ok);
    linux::catch(OUTER, restart);
    // Without SA_RESTART, which must not affect the outer signal's frame.
    linux::catch(INNER, false);
    linux::reset_frames(nest);
    let wait = Wait::new(call);
    let (interrupted, right) = scope(|threads| {
        let subject = threads.spawn(|| wait.run());
        check("blocked before the signal", wait.blocked(false));
        wait.interrupt();
        while linux::frame(OUTER)[0] == 0 {
            yield_now();
        }
        if !call.ends_interrupted() {
            check("blocked again after it", wait.blocked(false));
            wait.release();
        }
        subject.join().unwrap()
    });
    let restarts = restart && call.restarts();
    let resumes = match restarts {
        true => left_to_restart(&wait),
        false => left_with_eintr(),
    };
    check("the frame's successor", resumes);
    check("EINTR", interrupted == u32::from(!restarts));
    check("result and payload", right);
    // The nested frame follows the handler's own completed system call.
    let inner = [1, linux::successor_address(), 0];
    let expected = if nest { inner } else { [0; 3] };
    check("nesting", linux::frame(INNER)[..3] == expected);
    ['R', 'E'][usize::from(interrupted > 0)]
}

/// Sleeps as the subject, which nobody interrupts. Each is bounded by 2 ms of
/// guest time; it must not return early or touch the time left.
fn bounded_sleeps() {
    let length = [0, 2_000_000];
    linux::reset_frames(false);
    let slept = |mut request: Request, deadline| {
        request.issue() == 0 && linux::now() >= deadline && linux::frame(OUTER)[0] == 0
    };
    let mut left = LONG;
    let relative = slept(Request::nanosleep(&length, &mut left), after(length));
    check("a bounded nanosleep", relative && left == LONG);
    let deadline = after(length);
    let absolute = slept(Request::sleep_until(&deadline), deadline);
    check("a bounded clock_nanosleep", absolute);
}

/// A signal that is already pending when a call unblocks it: the call must
/// return at once, and the frame must return to the mask from before it.
fn pending_signals() {
    for restart in [false, true] {
        linux::catch(OUTER, restart);
        let old = linux::change_mask(Block, bit(OUTER));
        let blocked = linux::mask();
        for (name, mut request) in [
            ("ppoll", Request::ppoll(&mut [], Some(&0))),
            ("rt_sigsuspend", Request::sigsuspend(&0)),
        ] {
            linux::reset_frames(false);
            linux::send(linux::thread_id(), OUTER);
            let held = linux::frame(OUTER)[0] == 0;
            let result = request.issue();
            let ok = held
                && result == -EINTR
                && left_with_eintr()
                && linux::frame(OUTER)[3] as u64 == blocked
                && linux::mask() == blocked;
            check(&format!("{name} with a pending signal"), ok);
        }
        linux::change_mask(Set, old);
    }
}

/// How often the process with the blocked threads is stopped, and the calls
/// they are blocked in.
const STOPS: u32 = 3;
const STOPPED_IN: [Call; 7] = [Read, Write, Futex, TimedFutex, Ppoll, SigWait, SigSuspend];
/// Blocks compiled before the first stop and after each one.
const FRESH: u32 = 64;

/// Runs this program again as [`stopped_process`], and stops and continues it
/// whenever it writes a byte. Only its parent can observe that every thread
/// has stopped.
#[allow(
    clippy::disallowed_methods,
    reason = "a guest fixture; nothing here writes an executable"
)]
fn stop_and_continue() {
    let mut child = Command::new("/proc/self/exe")
        .arg("stopped")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut go, mut ready) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let mut stops = 0;
    while ready.read_exact(&mut [0]).is_ok() {
        for (signal, status) in [
            (linux::SIGSTOP, linux::STOPPED),
            (linux::SIGCONT, linux::CONTINUED),
        ] {
            assert_eq!(linux::change_child(child.id(), signal), status);
        }
        go.write_all(&[0]).unwrap();
        stops += 1;
    }
    let passed = child.wait().unwrap().success();
    check("stopping and continuing", passed && stops == STOPS);
}

/// Blocks threads in every call of [`STOPPED_IN`], beside one that compiles
/// fresh code, and judges them across the stops.
fn stopped_process() {
    linux::catch(OUTER, false);
    linux::reset_frames(false);
    let entry = linux::counters();
    let (rounds, enough) = (AtomicU32::new(0), AtomicBool::new(false));
    let waits = STOPPED_IN.map(Wait::new);
    let judge = |wait: &Wait, what, ok| check(&format!("{:?} {what}", wait.call), ok);
    scope(|threads| {
        let compiler = threads.spawn(|| {
            let mut code = linux::FreshCode::new();
            let mut right = true;
            while !enough.load(SeqCst) {
                let value = rounds.fetch_add(1, SeqCst) as u16;
                right &= code.call(value) == u32::from(value);
                yield_now();
            }
            right
        });
        let compiled_more = || {
            let target = rounds.load(SeqCst) + FRESH;
            while rounds.load(SeqCst) < target {
                yield_now();
            }
        };
        let subjects = waits.each_ref().map(|wait| threads.spawn(|| wait.run()));
        for wait in &waits {
            judge(wait, "blocked before a stop", wait.blocked(false));
        }
        for _ in 0..STOPS {
            compiled_more();
            stdout().write_all(&[0]).unwrap();
            stdout().flush().unwrap();
            stdin().read_exact(&mut [0]).unwrap();
            // Every thread had left its wait to stop, so one that sleeps in
            // it now has entered it again.
            for wait in &waits {
                judge(wait, "blocked after a stop", wait.blocked(true));
            }
        }
        compiled_more();
        check("no handler ran for a stop", linux::frame(OUTER)[0] == 0);
        for (wait, subject) in waits.iter().zip(subjects) {
            wait.release();
            let (times, right) = subject.join().unwrap();
            // Linux restarts all but rt_sigtimedwait, even without a handler
            // (signal(7)); rt_sigsuspend's EINTR is its release.
            let interrupted = match wait.call {
                SigWait => STOPS,
                SigSuspend => 1,
                _ => 0,
            };
            judge(wait, "after the stops", right && times == interrupted);
        }
        check("the released rt_sigsuspend's frame", left_with_eintr());
        enough.store(true, SeqCst);
        check("code compiled across stops", compiler.join().unwrap());
    });
    worked_since(entry, u64::from(rounds.load(SeqCst)));
}

pub fn main() {
    if !Path::new("/proc/self/task").exists() {
        fs::create_dir_all("/proc").unwrap();
        linux::mount_proc();
    }
    if std::env::args().len() > 1 {
        stopped_process();
        exit(verdict());
    }
    let entry = linux::counters();
    assert!(entry.is_none_or(|counts| !counts.contains(&0)));
    println!("DYNAMIC READY");

    for (mode, restart, nest) in [
        ("EINTR", false, false),
        ("RESTART", true, false),
        ("NESTED", true, true),
    ] {
        let letters: String = MATRIX
            .iter()
            .map(|&call| interrupt(mode, call, restart, nest))
            .collect();
        println!("DYNAMIC RESTART {mode} {letters}");
    }
    bounded_sleeps();
    pending_signals();
    stop_and_continue();

    worked_since(entry, 1);
    let code = verdict();
    if code == 0 {
        println!("DYNAMIC RESTART {} checks", CHECKS.load(SeqCst));
    }
    exit(code);
}
