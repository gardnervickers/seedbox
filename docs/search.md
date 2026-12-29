# Branching fault search

`seedbox-search` looks for fault schedules that break a prepared Seedbox
project and can save each one as a file that reproduces it from boot. It is a
separate binary from `seedbox` because a search forks and rewinds a running
world many times, which a server session cannot do; it drives
[`seedbox-branch`](../crates/seedbox-branch) directly. It needs a host that can
run PV (Linux x86-64 or macOS on Apple Silicon), and every subcommand that runs
a world takes `--engine`, `--runtime` and a cache directory.

The code is in [`crates/seedbox-search`](../crates/seedbox-search/src):
`causal_tree`, `crash_sweep` and `plain` are the search emitters, `wave` and
`effort` drive the deterministic wave curriculum, `hunt` is the campaign
runner, `repro` owns judging and the reproducer format, `runner` the reproducer
tools and `general_oracles` the runtime oracles. The history checkers are in
[`seedbox-oracle`](../crates/seedbox-oracle/src/lib.rs), so an oracle can also
run them inside the guest.

## Worlds, checkpoints and rewinding

A project is prepared once. Each lane then boots its own cluster in its own
temporary directory, so lanes share only read-only preparation and run in
parallel.

Two properties of `seedbox-branch` make a search cheap and its findings
reproducible:

- **Inputs live outside the world.** A fault schedule is a program of
  timestamped inputs that the search holds and delivers only when each is due.
  A checkpoint therefore contains no future inputs, and the inputs scheduled on
  the way to a failure are enough to reproduce it from a cold boot, however
  many checkpoints deep it was found.
- **A checkpoint restores the whole world**: guest RAM and CPU state, the
  disks' copy-on-write layers, the network and the Driver's bookkeeping. When
  no live run occupies the PV workers they rewind in place, which is the fast
  path; otherwise the state is copied into fresh workers. Searches therefore
  drop a run before restoring.

To put a world at simulated time T, a search restores the nearest checkpoint at
or before T and replays the recorded inputs forward, checking that the trace
agrees. This document calls that *rewinding to T*.

Every decision a search makes comes from its seed and from simulated time. No
host clock enters a decision; host durations appear only in reports.

## Search emitters and effort scaling

A fault is always scheduled as a *span*: a start input paired with its recovery
(partition and heal, pause and resume, crash and reboot). Without the pairing a
search would leave clusters permanently broken and report every recovery bug as
a plain outage; with it, the shrinker can drop or shorten a fault as one unit.

| Emitter / subcommand | How it explores |
| --- | --- |
| `causal-tree` (`explore`) | Primes a step-windowed clean spine (`B_d`, `W^clean`, L4 causal HB graph, dirty disk epochs), then runs state-abstracted PUCT tree search over a role-canonical Go-Explore residual-state archive (`ResidualCellKey`), hierarchical Thompson Sampling (`HierTS`), 2D log-space timing GP-TS, causal anchoring, two-stage no-op pruning, and empty-suffix recovery promotion. Standalone supports `--effort` or `--budget`. |
| `crash-sweep` | Targets pre-`Flush` dirty disk epochs via `What::BlockRequest`, previews LBA- and chronological write-order crash modes (`WriteOrderPrefixPermille`, `WriteOrderSuffixPermille`, `KeepLastWriteRequest`, `Tear4k`, etc.) on the host to skip duplicate surviving digests before booting recovery VMs, and escalates to 2-stage block-I/O double-crashes and correlated 2-node PACE crashes. Refuses a workload that already fails without a crash. |
| `plain` | Unguided uniform-random baseline from one post-ready checkpoint, placing single fault spans across the active workload window. Used standalone and as the unbiased hedge emitter inside `hunt`. |

`hunt` runs a deterministic, wave-synchronized campaign: preflight, then waves
of fixed logical width `W_r` executed across `--lanes` parallel threads and
merged in canonical `slot_id` order at each wave barrier, so `--lanes` never
changes search decisions, discovered buckets, or saved reproducers. Its default
portfolio is `--arms portfolio` (`causal-tree,crash-sweep,plain`).

- **Effort curriculum (`--effort`, `--waves`, `--time-budget`, `--wave-size`).**
  `--effort` selects a strict prefix horizon along a monotonically escalating
  curriculum (`low` = 6 waves / 24 probes, `medium` = 13 waves / 80 probes,
  `high` = 33 waves / 240 probes, `max` = 73 waves / 720 probes), escalating
  archive width, tree depth, compound fault arity, fault menu (`--faults auto`
  stays zero-EIO across all tiers; pass `--faults disk` or `--faults all` to
  opt into EIO/corruption), and simulation seed diversity. `--waves <N>` pins an
  exact deterministic wave count (mutually exclusive with `--effort`).
  `--time-budget <DURATION>` sets a soft wall-clock ceiling checked strictly
  between committed waves; replaying with `--waves <waves_completed>` reproduces
  the run bit-for-bit.
- **Preflight.** Runs the project without faults as a *clean control*, which
  must exit cleanly. The control's duration sizes the horizon and probe window
  when omitted, and its counters are what the runtime oracles compare against.
  With `--damaged-project` it also runs a control that must fail.
- **Deferred deduplicated shrinking.** First-seen non-EIO failure buckets
  schedule a single `ShrinkAndVerify` auxiliary job in the next wave (never
  re-shrinking duplicate hits), verify cold-boot replay, and feed back
  counterfactual bystander blame to `HierTS`. `report.json` records per-wave
  and per-emitter summaries alongside deduplicated `bucket-NN.json` reproducers.

### Guiding a search by what services tell each other

A service *says* each line it logs and, where it speaks plain HTTP/1, each
request and response it sends. A service that logs nothing is still heard.

A *link* is a pair of these that a message connects: the last thing one service
said when it sent data to another, and the next thing the receiver said within
100 ms of simulated time. A message that was lost is a link too. Links between
the same kinds of service count as one: `n1` and `n2` are one kind, as are
`s3-a` and `s3-b`. A link shows that one thing came before the other, not that
it caused it. What the oracle sends is not followed.

To see one run's messages, use `replay --messages`. It prints every HTTP/1
request and response with when it was sent and when it arrived, or that it was
lost or still on its way when the run ended. It reads only the start of each
frame: a first line that does not fit ends in `...`, and a request behind
another in the same frame is not shown.

### Guiding a search by application code

On an ARM64 host the guest can report each block of application code the first
time it compiles it, named by file and offset so that it is the same on every
machine and in every run. Recording moves nothing in the run, but it costs a
guest exit for every block, so machines record only when one of these flags needs it.
On other hosts the flags are refused.

| Flag | Effect |
| --- | --- |
| `--guidance` | What counts as new behaviour: `log+wire` (the default: log lines, metrics and network frames), `pc` (application code), `log+pc` or `all`. |
| `--cov-machines` | The services whose code counts for coverage guidance and dumps. |
| `--coverage-out FILE` | Writes every block that ran, on every machine, as JSON. |

Only the file a service's process was started from counts, not its libraries.
Clean-spine priming records fault-free code before searching so ordinary code
earns no counterfactual novelty reward.

## How a failure is decided

The first of these that applies:

1. a violated guest property or, once the run has finished, an unmet
   requirement ([scenarios](scenarios.md));
2. the guest oracle crashed or exited non-zero, except 3, which means
   incomplete;
3. an enabled runtime oracle (below).

An evaluation is *decided* when it found a failure or the workload exited
cleanly. Anything else is undecided, and undecided is never a pass.

Many oracles only reach a verdict when asked to finish. With
`--finish-break NAME`, a run that is still going is given the *finish-break
judge*: heal outstanding faults, let the cluster settle, fire the host
breakpoint `NAME`, and wait up to the judge's patience for the oracle to exit.

A guest oracle can name what it saw by printing `RESULT fail <CLASS>`.
Findings are bucketed by failure kind, that class and the service's normalized
alert line; the reproducer tools match on kind and class. A service that stops
with an I/O error after an injected disk error is behaving correctly: it is
triaged as an expected fail-stop and earns the bandit no failure reward.

### Runtime oracles

These are off unless asked for, except in `check-oracles`, which enables all
three. They catch what a guest oracle that exits 0 can miss.

| Flag | Fails when | Clean control |
| --- | --- | --- |
| `--check-service-health` | a service other than the oracle exits non-zero without being asked to stop, or logs a panic, assertion or sanitizer report | not needed |
| `--check-idle` | a service stays busy when it should have parked | needed |
| `--check-storms` | the cluster or one service sends far more packets than in the clean control, or a service exceeds `--quiet-max-pps` when idle | needed |

*Busy* is the simulated machine time a service advanced, counted only together
with the execution slices it used up completely. It is not CPU utilisation.

Only `hunt`'s preflight and `check-oracles` measure a clean control, so the
other subcommands, and `hunt --skip-preflight`, refuse the two checks that need
one. Those checks come in two forms:

- **Run-wide**, on every probe and every reproducer evaluation, at no extra
  simulation cost. A service fails the idle check when it has been busy for at
  least half a second since ready and its busy fraction reaches both
  `--idle-threshold` and five times its fraction in the control. A service
  already busy for a fifth of the control has no headroom for that factor and
  is exempt. The storm check fails when the cluster's packets since ready, or
  one service's, exceed `--storm-multiplier` times the control's count. That
  count is floored at 200 for the cluster and 100 per service, and scaled up by
  at most two for a longer run. Services are matched by name.
- **Quiet window**, on the clean control only. It forks the control, pauses the
  guest oracle so client load stops, waits `--quiet-drain-ms` and measures
  `--quiet-window-ms` against absolute ceilings (`--idle-threshold`,
  `--quiet-max-pps`). It shows whether the unfaulted project parks when idle.
  It never runs on a faulted probe or a reproducer.

**Ready marks.** Run-wide figures count from the moment every service reported
ready, so boot cost is excluded. Each run subtracts its own *ready mark*, the
time and per-service counters at readiness, and never the control's: two boots
differ, and borrowing another run's mark manufactures a storm or hides one. A
mark is therefore taken in exactly one way, by the readiness wait running from
boot in the world being measured. It is never stored in a reproducer and never
taken after a restore.

## Reproducers

A finding can be saved as one JSON file: `bucket-NN.json` per bucket under
`hunt --out-dir`, `crash-sweep-NN.json` under `crash-sweep --out-dir`, or
wherever `--reproducer` or `shrink --out` points. It holds what is needed to
ask the same question again: the seed and `--torn-writes`, the scheduled inputs
with their simulated timestamps, the *observation point* (the simulated time
the search had reached before any finish-break judge, and whether that judge
then ran), the judge's settings, the readiness timeout, the runtime-oracle
settings with the clean control's figures, and the failure. A file from another
format version is refused. The file does not pin the project: `seedbox.yaml` is
loaded with the current environment.

Each tool boots a fresh cluster, delivers the saved inputs, observes at the
saved observation point, and compares what it sees with the saved finding.

| Tool | Question | How |
| --- | --- | --- |
| `replay` | Does it still reproduce? | One cold run to the observation point. Prints `reproduced` and `matched_kind`. |
| `shrink` | What is the smallest schedule that still fails this way? | Delta debugging over fault spans, never splitting a pair, then shortening durations. |
| `sweep` | How wide is the trigger window? | Moves one parameter of one fault (offset, duration or latency) across a range. |
| `bisect` | From what time is the failure unavoidable? | At a cut, heal every active fault, drop every later one and run on, with the finish-break judge if one is configured. A cut is safe if the cluster finishes cleanly and broken if it fails. A binary search between the two bounds the point of no return. |
| `verify-fix` | Does `--candidate` fix it? | Confirms the original project still reproduces the finding, then runs the candidate at the saved timing and across neighbouring offsets, so a patch that only moves the race by a few milliseconds is not accepted. |

**Verdicts.** `sweep` and `verify-fix` label each point, and `bisect` each cut
(its names in parentheses):

| Label | The evaluation |
| --- | --- |
| `FAIL` (`BROKEN`) | failed with the saved finding |
| `FAIL_OTHER` (`BROKEN_OTHER`) | failed some other way |
| `PASS` (`SAFE`) | exited cleanly with every required measurement made |
| `UNMEASURED` | lacked a measurement it needed, finished or not: the services never all reported ready, or a service has no counterpart in the control |
| `UNDECIDED` | neither failed nor exited cleanly |

- `verify-fix`: any candidate failure is `NOT_FIXED`. Otherwise it is `FIXED`
  only if the original reproduced the saved finding, fully measured, and every
  candidate point is `PASS`; anything less is `INDETERMINATE`.
  `--skip-baseline` takes your word that the original reproduces.
- `bisect`: `INDETERMINATE` when a bound of the window is `UNDECIDED` or
  `UNMEASURED`, and `NO_SAFE_LOWER_BOUND` when even the earliest cut failed.

**Completion allowance.** A failing run often stops earlier than a healthy one
finishes, so at the saved observation point a `verify-fix` candidate or a
healed `bisect` cut may simply still be running. Those two kinds of evaluation,
and no others, then drop their remaining inputs and continue for up to the
judge's patience. They are checked again at the end, so a late failure or a
clean exit counts. A measurement missing at the saved point stays missing.

**Reusing work.** `shrink`, `sweep` and `verify-fix`'s candidate points restore
one checkpoint taken just before the earliest input they will deliver, instead
of booting for every evaluation; `bisect` takes checkpoints along its first
replay and rewinds each cut from the nearest. When a run-wide oracle is
enabled, a checkpoint must sit at or after the ready mark. If the first fault
then lands during startup, `sweep` and `verify-fix` boot every point from
scratch, `bisect` starts cutting at readiness, and `shrink` refuses.

## Checking a recorded history

`check-history` verifies a history file an oracle wrote; no world is involved.

- `--mode linearizability` checks a register history of reads, writes and
  compare-and-swaps, key by key. A write or compare-and-swap whose outcome is
  unknown may take effect at any time after it was invoked, or never. A key
  whose search exhausts its state budget is inconclusive, but a definite
  violation on another key still decides the history.
- `--mode elle` checks a list-append history for Adya anomalies (aborted or
  intermediate reads, diverging list prefixes, and cycles in the dependency
  graph between transactions) at the `--isolation` level.

A history with nothing to check is inconclusive, not satisfied.

## Exit codes

| Code | Meaning | Returned by |
| --- | --- | --- |
| `0` | satisfied, or the command ran and reported | every subcommand |
| `1` | violated | `check-history`, `check-oracles`, `verify-fix` (`NOT_FIXED`) |
| `2` | bad invocation, unreadable input, refused evaluation, failed preflight or a runtime error | every subcommand |
| `3` | inconclusive | `check-history`, `check-oracles`, `bisect` (`INDETERMINATE`, `NO_SAFE_LOWER_BOUND`), `verify-fix` (`INDETERMINATE`) |

The search arms, `hunt`, `bench-rewind`, `replay`, `shrink` and `sweep` report
what they found and return `0`.
