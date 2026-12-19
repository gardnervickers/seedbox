//! The P adapter: one PV machine through `Factory`, no server or images.
//! A fixture writes `bench.start` and `bench.end` to `/dev/seedbox/break`;
//! the host times the window between the two hits (DESIGN §4, "work windows").
use crate::{
    bench::Bench,
    measure::{elapsed_ns, Measure},
    rusage,
    variant::Variant,
};
use seedbox_machine::{
    application::{
        boot_archive_configured, boot_derived_configured, with_runtime, GuestBootstrap,
        GuestEnvironment, Kernel,
    },
    clock::Clock,
    definition::{FilesystemArchive, Launch, MachineDefinition, PreparedApplication, Resources},
    execution::ExecutionConfig,
    machine::{assets, Machine, RunContext, StopReason, Timestamp},
    pv::{Inbox, Input, Outbox, Request, Response, Stream},
    rng::RngStream,
};
use seedbox_machine_pv::machine::pv::Factory;
use std::{collections::VecDeque, path::Path, time::Instant};

const START: &str = "bench.start";
const END: &str = "bench.end";
/// Simulated time per run call: long enough that a CPU-bound window costs few
/// round trips; a breakpoint or exit ends a run early anyway.
const STEP_NS: u64 = 10_000_000_000;

struct ZeroClock(u64);
impl Clock for ZeroClock {
    fn now(&self) -> u64 {
        self.0
    }
}
/// Boot entropy from a fixed seed: launches of one bench boot identically.
struct SeededRng(crate::plan::Rng);
impl RngStream for SeededRng {
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let word = self.0.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

pub struct Pv {
    factory: Factory,
    factor: u32,
    /// Set when the variant adds translator options: the boot archive is then
    /// assembled here with the longer prefix, after checking that this
    /// replica of Factory's prefix gives Factory's bytes without them.
    custom: Option<Custom>,
    fixtures: std::path::PathBuf,
    /// Simulated-time limit of one launch.
    pub sim_limit_ns: u64,
}
struct Custom {
    bootstrap: GuestBootstrap,
    runtime: Option<FilesystemArchive>,
    formatter: Option<Vec<u8>>,
    prefix: Vec<String>,
    checked: bool,
}

/// seedbox-machine-pv's AArch64 `TRANSLATOR_OPTIONS`.
const AARCH64_TRANSLATOR_OPTIONS: &[&str] = &[
    "-ldstex2cas",
    "-no_hw_cache_consistency",
    "-fake_ctr_dic",
    "-shared_ignorable_syscall_bbs",
];

/// The production prefix (seedbox-machine-pv `runtime_prefix`), with extra
/// options before the client. `Pv` verifies it against Factory's archive.
fn prefix(budget: u32, extra: &[String]) -> Vec<String> {
    let mut p: Vec<String> = ["/seedbox/progress/bin64/drrun"]
        .map(str::to_owned)
        .to_vec();
    if cfg!(target_arch = "x86_64") {
        p.push("-quiet".into());
    }
    p.extend(["-opt_speed", "-disable_traces"].map(str::to_owned));
    if cfg!(target_arch = "aarch64") {
        p.extend(AARCH64_TRANSLATOR_OPTIONS.iter().map(|o| o.to_string()));
    }
    p.extend(extra.iter().cloned());
    p.extend(["-c", "/seedbox/progress/libseedbox_progress.so"].map(str::to_owned));
    let budget = seedbox_spec::progress::ProgressBudget::from(
        std::num::NonZeroU32::new(budget).unwrap_or(std::num::NonZeroU32::MIN),
    );
    p.extend(budget.translator_arguments());
    p
}

impl Pv {
    /// `extra` are the variant's translator options plus any attribution
    /// options (an attribution launch is never part of a timed pair).
    pub fn new(variant: &Variant, extra: &[String], fixtures: &Path) -> Result<Self, String> {
        Self::with_mode(variant, extra, fixtures, false)
    }

    /// The same machine with the application run natively: no translator
    /// prefix, the runtime still in the filesystem, so boot is unchanged.
    pub fn native(variant: &Variant, fixtures: &Path) -> Result<Self, String> {
        Self::with_mode(variant, &[], fixtures, true)
    }

    fn with_mode(
        variant: &Variant,
        extra: &[String],
        fixtures: &Path,
        native: bool,
    ) -> Result<Self, String> {
        let worker = variant.require(&variant.worker, "worker")?;
        let dir = variant.require(&variant.pv_assets, "pv-assets")?;
        let budget = std::num::NonZeroU32::new(variant.budget).ok_or("budget must be positive")?;
        let factory = Factory::new(worker, dir, variant.epoch)
            .map_err(|e| format!("variant {}: {e}", variant.name))?
            .with_progress_budget(budget);
        let custom = if extra.is_empty() && !native {
            None
        } else {
            let read = |name| assets::read(dir, name).map_err(|e| e.to_string());
            let runtime = if native {
                None
            } else {
                Some(FilesystemArchive::new(read("progress.tar")?).map_err(|e| e.to_string())?)
            };
            Some(Custom {
                bootstrap: GuestBootstrap {
                    kernel: Kernel {
                        image: read("kernel")?,
                        command_line: assets::arguments(dir, 2048).map_err(|e| e.to_string())?,
                    },
                    init: read("init")?,
                    base_initramfs: vec![],
                    epoch_seconds: variant.epoch,
                },
                runtime,
                formatter: std::fs::read(dir.join("mke2fs")).ok(),
                prefix: if native {
                    Vec::new()
                } else {
                    prefix(variant.budget, extra)
                },
                // A native launch has no prefix to compare with Factory's.
                checked: native,
            })
        };
        Ok(Self {
            factory,
            factor: variant.factor,
            custom,
            fixtures: fixtures.to_owned(),
            sim_limit_ns: 600_000_000_000,
        })
    }

    fn definition(&self, bench: &Bench) -> Result<MachineDefinition, String> {
        let mut tar = tar::Builder::new(Vec::new());
        let mut dir = |path: &str, mode| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_mode(mode);
            h.set_size(0);
            h.set_mtime(0);
            h.set_uid(0);
            h.set_gid(0);
            tar.append_data(&mut h, path, std::io::empty())
        };
        dir("bench/", 0o755)
            .and_then(|_| dir("tmp/", 0o1777))
            .map_err(|e| e.to_string())?;
        let mut names: Vec<_> = std::fs::read_dir(&self.fixtures)
            .map_err(|e| format!("{}: {e}", self.fixtures.display()))?
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .collect();
        names.sort_by_key(|e| e.file_name());
        for entry in names {
            let bytes = std::fs::read(entry.path()).map_err(|e| e.to_string())?;
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o755);
            h.set_size(bytes.len() as u64);
            h.set_mtime(0);
            h.set_uid(0);
            h.set_gid(0);
            let name = format!("bench/{}", entry.file_name().to_string_lossy());
            tar.append_data(&mut h, name, bytes.as_slice())
                .map_err(|e| e.to_string())?;
        }
        let mut argv = vec![format!("/bench/{}", bench.program)];
        argv.extend(bench.args.iter().map(|a| a.to_string()));
        Ok(MachineDefinition {
            name: "bench".into(),
            resources: Resources {
                memory_bytes: 1 << 30,
            },
            application: PreparedApplication {
                filesystem: FilesystemArchive::new(tar.into_inner().map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?,
                launch: Launch {
                    argv,
                    environment: bench
                        .env
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    working_directory: "/".into(),
                    user: "0:0".into(),
                },
            },
            disk: None,
            network: None,
        })
    }

    /// Run one launch to the application's exit. Returns the measure and
    /// the stderr bytes (the attribution output, for stats launches).
    pub fn launch(&mut self, bench: &Bench) -> Result<(Measure, Vec<u8>), String> {
        let definition = self.definition(bench)?;
        let environment = GuestEnvironment::new("bench", "127.0.0.1 localhost\n", false);
        let mut machine = match self.custom.as_mut() {
            None => self.factory.create_configured(&definition, &environment),
            Some(custom) => {
                let bytes = match &custom.runtime {
                    None => boot_archive_configured(
                        &definition.application,
                        &custom.bootstrap,
                        &environment,
                        custom.formatter.as_deref(),
                    )
                    .map(|segments| segments.concat())
                    .map_err(|e| e.to_string())?,
                    Some(runtime) => {
                        let archive = |prefix: &[String]| {
                            let derived = with_runtime(&definition.application, runtime, prefix)
                                .map_err(|e| e.to_string())?;
                            boot_derived_configured(
                                &derived,
                                &custom.bootstrap,
                                &environment,
                                custom.formatter.as_deref(),
                            )
                            .map(|segments| segments.concat())
                            .map_err(|e| e.to_string())
                        };
                        if !custom.checked {
                            let base = prefix_without_extra(&custom.prefix);
                            let expected = self
                                .factory
                                .boot_archive_configured(&definition, &environment)
                                .map_err(|e| e.to_string())?
                                .concat();
                            if archive(&base)? != expected {
                                return Err(
                                    "the bench's copy of the production translator prefix no longer \
                                            matches Factory's; update seedbox-bench pv.rs"
                                        .into(),
                                );
                            }
                            custom.checked = true;
                        }
                        archive(&custom.prefix)?
                    }
                };
                self.factory.create_boot_archive(&definition, bytes)
            }
        }
        .map_err(|e| format!("create: {e}"))?;
        let mut clock = ZeroClock(0);
        let mut rng = SeededRng(crate::plan::Rng::new(1));
        let mut inbox = VecDeque::new();
        inbox.push_back(Input {
            at: Timestamp::from_nanos(0),
            payload: Request::DeclareBreaks {
                names: vec![END.into(), START.into()],
            },
        });
        let mut outputs = Vec::new();
        let mut seen = 0;
        let begin = Instant::now();
        let before = rusage::workers();
        let mut start: Option<(Instant, u64, Option<rusage::Counters>)> = None;
        let mut end: Option<(Instant, u64, Option<rusage::Counters>)> = None;
        let execution = ExecutionConfig::new(self.factor).map_err(|e| format!("{e:?}"))?;
        let code = loop {
            if clock.0 > self.sim_limit_ns {
                return Err(format!(
                    "simulated limit {} ns passed without an exit",
                    self.sim_limit_ns
                ));
            }
            let now = Timestamp::from_nanos(clock.0);
            let upto = Timestamp::from_nanos(clock.0 + STEP_NS);
            let stop = machine
                .run(
                    &mut RunContext {
                        execution,
                        worker: &mut (),
                        clock: &clock,
                        rng: &mut rng,
                        inbox: Inbox::new(&mut inbox, now),
                        outbox: Outbox::new(&mut outputs, now, upto),
                    },
                    upto,
                )
                .map_err(|e| format!("run: {e}"))?;
            let mut outcome = None;
            for output in &outputs[seen..] {
                match &output.payload {
                    Response::Break { name } => {
                        let mark = (Instant::now(), output.at.as_nanos(), rusage::workers());
                        if name == START {
                            start = Some(mark);
                        } else {
                            end = Some(mark);
                        }
                        inbox.push_back(Input {
                            at: output.at,
                            payload: Request::ResumeBreak,
                        });
                    }
                    Response::ApplicationOutcome { code } => outcome = Some(*code),
                    _ => {}
                }
            }
            seen = outputs.len();
            clock.0 = match stop {
                StopReason::BoundaryReached => upto.as_nanos(),
                StopReason::Blocked { reached, deadline } => {
                    let reached = reached.as_nanos().max(clock.0);
                    match deadline {
                        Some(d) => d.as_nanos().max(reached),
                        None if outcome.is_some() || !inbox.is_empty() => reached,
                        None => return Err("guest blocked with nothing due and no exit".into()),
                    }
                }
                StopReason::Exited { reason, .. } if outcome.is_none() => {
                    return Err(format!(
                        "machine exited ({reason:?}) before the application did"
                    ))
                }
                StopReason::Exited { reached, .. } => reached.as_nanos(),
            };
            if let Some(code) = outcome {
                break code;
            }
        };
        let whole_ns = elapsed_ns(begin);
        let after = rusage::workers();
        drop(machine);
        let stream = |selected| -> Vec<u8> {
            outputs
                .iter()
                .filter_map(|o| match &o.payload {
                    Response::ApplicationOutput { stream, bytes } if *stream == selected => {
                        Some(bytes.as_slice())
                    }
                    _ => None,
                })
                .flatten()
                .copied()
                .collect()
        };
        let stdout = String::from_utf8_lossy(&stream(Stream::Stdout)).into_owned();
        let stderr = stream(Stream::Stderr);
        if code != 0 {
            return Err(format!(
                "exit code {code}; stderr: {}",
                String::from_utf8_lossy(&stderr[stderr.len().saturating_sub(400)..])
            ));
        }
        let (fixture_ns, check) = crate::bench::parse_work_line(&stdout)
            .map(|(w, c)| (Some(w), c))
            .unwrap_or((None, stdout.trim().to_owned()));
        let mut m = Measure {
            value_ns: whole_ns,
            whole_ns,
            fixture_ns,
            sim_total_ns: Some(clock.0),
            check,
            whole_counters: after.zip(before).map(|(a, b)| a.since(&b)),
            ..Default::default()
        };
        match (start, end) {
            (Some((t0, s0, c0)), Some((t1, s1, c1))) => {
                m.value_ns = (t1 - t0).as_nanos().try_into().unwrap_or(u64::MAX);
                m.start_ns = Some((t0 - begin).as_nanos().try_into().unwrap_or(u64::MAX));
                m.sim_ns = Some(s1.saturating_sub(s0));
                m.window_counters = c1.zip(c0).map(|(a, b)| a.since(&b));
            }
            (None, None) => {}
            _ => return Err("only one of the two window markers was hit".into()),
        }
        Ok((m, stderr))
    }
}

fn prefix_without_extra(full: &[String]) -> Vec<String> {
    // The replica's own default: production options, then the client.
    let budget = full
        .iter()
        .position(|a| a == "--blocks-per-progress-call")
        .and_then(|i| full.get(i + 1))
        .and_then(|b| b.parse().ok())
        .unwrap_or(1);
    prefix(budget, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_options_go_after_the_production_options_and_before_the_client() {
        let p = prefix(97, &["-vr".into()]);
        let vr = p.iter().position(|a| a == "-vr").unwrap();
        let client = p.iter().position(|a| a == "-c").unwrap();
        assert!(p.iter().position(|a| a == "-disable_traces").unwrap() < vr && vr < client);
        assert_eq!(
            &p[p.len() - 3..],
            ["--blocks-per-progress-call", "97", "--"]
        );
        assert_eq!(prefix_without_extra(&p), prefix(97, &[]));
    }
}
