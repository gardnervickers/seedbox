//! TEMPORARY measurement counters for the simulation-speed investigation.
//! Not for merge. Prints cumulative counters to stderr (the simulation
//! worker's `vmm.stderr`) at most every two seconds and when the Driver drops.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Instant;

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        pub struct Counters { $(pub $name: AtomicU64,)* }
        pub static C: Counters = Counters { $($name: AtomicU64::new(0),)* };
        fn dump(label: &str) {
            let mut line = format!("SEEDBOX-PERF driver {label} pid={}", std::process::id());
            $(line.push_str(&format!(" {}={}", stringify!($name), C.$name.load(Relaxed)));)*
            eprintln!("{line}");
        }
    };
}

counters!(
    steps,
    step_ns,
    commits,
    batches,
    batch_machines,
    zero_batches,
    zero_batch_machines,
    timer_wake_batches,
    frame_batches,
    execute_ns,
    zero_execute_ns,
    run_ns_sum,
    run_ns_max_sum,
    commit_ns,
    flush_ns,
    sim_ns,
    frames_routed,
    outputs,
    rounds,
    round_batches,
    round_distinct,
    multi_batch_rounds,
    round_actual_ns,
    round_ideal_ns,
    round_machine_runs,
    deferred_frame_machines,
    deferred_timer_machines,
    defer_mode,
);

/// TEMPORARY experiment (not for merge): skip zero-budget admission runs for
/// frame arrivals and due timers when this file exists at Driver start.
pub fn defer_wakes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::path::Path::new(
            "out/defer-wake.on",
        )
        .exists();
        C.defer_mode.store(u64::from(on), Relaxed);
        on
    })
}

pub fn add(counter: &AtomicU64, value: u64) {
    counter.fetch_add(value, Relaxed);
}

pub fn since(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

static LAST: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn maybe_dump() {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match *last {
        Some(at) if now.duration_since(at).as_millis() < 200 => {}
        _ => {
            *last = Some(now);
            dump("periodic");
            dump_keyed("driver");
        }
    }
}

pub(crate) fn final_dump() {
    dump("final");
    dump_keyed("driver-final");
}

/// TEMPORARY experiment (not for merge): round frame arrivals and blocked
/// timer wakeups up to this grid in nanoseconds, set at build time with
/// SEEDBOX_PERF_GRID_NS. Unset or 0 leaves timing unchanged.
pub fn grid_ns() -> u64 {
    option_env!("SEEDBOX_PERF_GRID_NS")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn grid(at: u64) -> u64 {
    match grid_ns() {
        g if g > 1 => at.div_ceil(g).saturating_mul(g),
        _ => at,
    }
}

/// Per-round accumulation of each machine's run time (temporary).
pub static ROUND: Mutex<Vec<u64>> = Mutex::new(Vec::new());
pub fn round_add(id: usize, ns: u64) {
    let mut r = ROUND.lock().unwrap_or_else(|e| e.into_inner());
    if r.len() <= id { r.resize(id + 1, 0); }
    r[id] = r[id].saturating_add(ns.max(1));
}
pub fn round_end(batches: u64, actual: u64) {
    let mut r = ROUND.lock().unwrap_or_else(|e| e.into_inner());
    if batches > 0 {
        add(&C.rounds, 1);
        add(&C.round_batches, batches);
        let distinct = r.iter().filter(|&&v| v > 0).count() as u64;
        add(&C.round_distinct, distinct);
        if batches > 1 { add(&C.multi_batch_rounds, 1); }
        add(&C.round_actual_ns, actual);
        add(&C.round_ideal_ns, r.iter().copied().max().unwrap_or(0));
    }
    r.iter_mut().for_each(|v| *v = 0);
}

/// TEMPORARY: the service's zero-time dispatch path keeps admission runs.
pub static DEFER_HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn defer_held() -> bool {
    DEFER_HOLD.load(Relaxed)
}

/// TEMPORARY keyed counters (simulation-speed investigation).
pub static KEYED: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
pub fn kadd(key: String, value: u64) {
    *KEYED.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default() += value;
}
fn dump_keyed(kind: &str) {
    let map = KEYED.lock().unwrap_or_else(|e| e.into_inner());
    let mut line = format!("SEEDBOX-PERF keyed-{kind} pid={}", std::process::id());
    for (k, v) in map.iter() {
        line.push_str(&format!(" {k}={v}"));
    }
    eprintln!("{line}");
}

/// TEMPORARY: classify one delivered Ethernet frame by protocol and TCP payload.
pub fn classify_frame(from: usize, to: usize, b: &[u8]) {
    let size = match b.len() { 0..=64 => "le64", 65..=128 => "le128", 129..=512 => "le512", 513..=1514 => "le1514", _ => "gt1514" };
    kadd(format!("fsize_{size}"), 1);
    kadd("fbytes".into(), b.len() as u64);
    let class = (|| {
        if b.len() < 14 { return "short".to_string(); }
        let ethertype = u16::from_be_bytes([b[12], b[13]]);
        if ethertype == 0x0806 { return "arp".into(); }
        if ethertype == 0x86dd { return "ipv6".into(); }
        if ethertype != 0x0800 || b.len() < 34 { return format!("eth{ethertype:04x}"); }
        let ip = &b[14..];
        let ihl = ((ip[0] & 15) as usize) * 4;
        let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
        if ip[9] != 6 { return format!("ipproto{}", ip[9]); }
        if ip.len() < ihl + 20 { return "tcpshort".into(); }
        let tcp = &ip[ihl..];
        let doff = ((tcp[12] >> 4) as usize) * 4;
        let flags = tcp[13];
        let payload = total.saturating_sub(ihl + doff);
        let sport = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dport = u16::from_be_bytes([tcp[2], tcp[3]]);
        let service = sport.min(dport);
        let port = if matches!(service, 2379 | 2380) { service.to_string() } else { "other".into() };
        kadd(format!("flow_{from}to{to}_p{port}_{}", if payload == 0 { "nodata" } else { "data" }), 1);
        if flags & 0x07 != 0 { return format!("tcp_synfinrst_p{port}"); }
        if payload == 0 { return format!("tcp_pureack_p{port}"); }
        kadd(format!("tcppayload_p{port}"), payload as u64);
        format!("tcp_data_p{port}")
    })();
    kadd(class, 1);
}
