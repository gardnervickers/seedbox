# Branching fault search

`seedbox-search` looks for fault schedules that break a prepared Seedbox
project and can save each one as a file that reproduces it from boot. It is a
separate binary from `seedbox` because a search forks and rewinds a running
world many times, which a server session cannot do; it drives
[`seedbox-branch`](../crates/seedbox-branch) directly. It needs a host that can
run PV (Linux x86-64 or macOS on Apple Silicon), and every subcommand that runs
a world takes `--engine`, `--runtime` and a cache directory.

The code is in [`crates/seedbox-search`](../crates/seedbox-search/src):
`atlas`, `scout`, `chain`, `explore` and `crash_sweep` are the search arms, `hunt` the
campaign runner, `repro` judging and the reproducer format, `runner` the
reproducer tools and `general_oracles` the runtime oracles. The history checkers
are in [`seedbox-oracle`](../crates/seedbox-oracle/src/lib.rs), so an oracle can
also run them inside the guest.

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

## Search arms

A fault is always scheduled as a *span*: a start input paired with its recovery
(partition and heal, pause and resume, crash and reboot). Without the pairing a
search would leave clusters permanently broken and report every recovery bug as
a plain outage; with it, the shrinker can drop or shorten a fault as one unit.

Most arms begin with a *scout*: boot, wait for every service to report ready,
then advance a clean run for `--horizon-s`, taking a checkpoint every
`--checkpoint-interval-ms`. A detector reads the scout's trace for *moments*
worth aiming at (breakpoint hits, lifecycle transitions, exits, log lines
matching `--keywords`) without perturbing the run. A *probe* rewinds to around
one moment, schedules one fault span, advances `--probe-window-ms` and
looks for a failure. Run on its own, every arm but `crash-sweep` stops at its
first failure unless given `--keep-going`.

A machine held at a breakpoint
[refuses](breakpoints.md#what-the-oracle-may-do-to-a-suspended-machine) all but a
crash and network faults, so any other fault aimed at a hit starts before it.

| Arm | Where it aims |
| --- | --- |
| `plain` | No scout. From one checkpoint after boot, each probe places one fault at a uniformly random time before the horizon or the workload's end. It is the baseline the others have to beat. |
| `scout` | Each `(moment, fault kind)` pair once, `--lead-ms` before the moment, up to `--max-probes`. The seed shuffles the order. The defaults, 12 probes and 20 kinds, cannot try everything in one run, so use several seeds or a larger budget. |
| `reallocate` | The same pairs, chosen by a bandit. It shares what it learns between pairs with the same kind of moment, fault or target, so it need not try every pair, and prefers rare moments. It returns to what produced failures or [new behaviour](../crates/seedbox-search/src/signals.rs) and narrows the timing around what worked. A crash, stop, pause, freeze or dropped connection may land shortly after its moment; other faults start before it. |
| `chain` | Two faults. Stage 1 injects the first, watches its recovery for moments, and screens the branch for `--probe-window-ms` with no further faults. Stage 2 aims a second fault into the recoveries it promoted, with the same bandit. |
| `explore` | No scout. It keeps a frontier of checkpoints scored by novelty and visits, injects faults into the best one and extends it by `--step-ms`, and evicts cold ones at `--max-frontier` or when the snapshot store fills. |
| `crash-sweep` | No detector and no randomness. At times when services are active it crashes one of them under each disk-loss mode (what a power cut may leave of unsynced writes). For three of the modes it also crashes the machine again during recovery, unless `--no-double-crash`. A mode that leaves the same disk as an earlier one at the same crash is skipped and not counted; a double crash has to match after both. It refuses a workload that already fails without a crash. |
| `atlas` | Unified causal state-abstracted branching search. Walks one clean spine with full signal priming, extracts rarity-weighted breakpoints, log milestones, multi-epoch HTTP/1 links, PC bursts and dirty-disk anchors, selects `(trajectory, trigger, fault, role)` via factorized marginal PUCT with fault-physics timing and post-crash disk-digest dedup, always judges every probe in place, and promotes healthy novel trajectories (degraded-quorum and post-heal anchors) up to `--max-depth`. |
| `atlas-shared` | Deterministic multi-lane `atlas` inside `hunt`: synchronizes semantic factorized posteriors and shrunk signatures across lanes at fixed `--sync-epoch-probes` barriers, reducing deltas in canonical slot order so results never depend on thread scheduling. Tasks share in groups of three, whatever `--lanes` is; it only limits how many run at once, though a group keeps up to three worlds open. Preset `--arms atlas-portfolio` is three `atlas-shared` tasks and a `crash-sweep` for each seed. |

`chain` promotes up to `--max-stage1-roots` stage-1 branches that did not fail
and left a recovery to aim into, even if their screen reached no verdict. The
screen exists to reject a branch that is already broken; demanding a verdict
would stop promotion for any workload whose oracle does not finish inside it.

In `hunt`, `crash-sweep` tries `--probes-per-task` crashes and the disk-loss
modes that `--faults` names, or all of them when it names only `crash` or
`crash-recovery`, as the default does. It does not shrink what it finds, which
already is a single crash span.

`hunt` runs a campaign: a preflight, then `(arm, seed)` tasks across `--lanes`
threads, then deduplication. Its default arms are `reallocate`, `chain`,
`explore` and `plain`.

- **Preflight.** It runs the project without faults as a *clean control*,
  which must exit cleanly. The control's duration sizes the scout and the
  probes when those flags are omitted, and its figures are what the runtime
  oracles compare against. With `--damaged-project` it also runs a control that
  must fail, which shows the oracle can see a failure at all.
- **Deduplication.** A lane shrinks its first probe failure (`explore` shrinks
  the first with each signature). Findings are then bucketed, and each bucket's representative is
  chosen by a fixed order (shrunk before unshrunk, fewest inputs, then arm,
  seed and failure time), so lane completion order never changes the output.
  The representative is verified from a cold boot.
- **What each attempt did.** With `--out-dir`, every task also writes
  `probes-ARM-sSEED.jsonl`, one line per attempt: the faults it added and to
  which services (`detail` says what a dropped connection or a split of the
  whole cluster cut), the attempt whose state it started from (`parent`; 0 is the
  run without a fault), where it was judged, the signature of any failure, and
  how much was new by signal (`log_new`, `wire_new`, `link_new`, `code_new`),
  whether or not it guided the search. `report.json` sums these up for each task:
  `found_new` counts the attempts that showed something new, and `faults` how
  often each kind of fault was tried and how often that failed.
- **Comparing arms.** Each task in `report.json` has `first_hit_step` and
  `first_hit_wall_ms`: which attempt first found something, and the host time
  it took before any shrinking. A service that stops on an injected I/O error is
  not a hit. `--stop-on-first-failure` ends a task at its first hit,
  `--no-auto-shrink` skips shrinking, `--max-faults-per-step` limits how many
  faults `explore` makes at once, and `--faults none` runs without any.

### Guiding a search by what services tell each other

A service *says* each line it logs and, where it speaks plain HTTP/1, each
request and response it sends. A service that logs nothing is still heard.

A *link* is a pair of these that a message connects: the last thing one service
said when it sent data to another, and the next thing the receiver said within
100 ms of simulated time. A message that was lost is a link too. Links between
the same kinds of service count as one: `n1` and `n2` are one kind, as are
`s3-a` and `s3-b`. A link shows that one thing came before the other, not that
it caused it. What the oracle sends is not followed.

Every search counts new links in its attempt log, by kind of service
(`link_new`) and by member (`link_new_members`). `links` lists each one's number
in `links-ARM-sSEED.jsonl`, which has their text. With `--links` they also guide:
a new link counts as new behaviour, and `scout` and `reallocate` also aim at the
messages of the run without a fault, at the receiver just before each is sent and
at the sender once the receiver has acted on it.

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
| `--pc-triggers N` | Adds a moment wherever one service first ran `N` new blocks within a checkpoint interval, and in `chain`'s recoveries a quarter of that. This finds something to aim at in a service that logs nothing. |
| `--pc-bandit` | `explore` chooses the machine and the kind of fault with UCB1, rewarding new code and failures. In `hunt`, the arm `explore-pc-bandit` does the same, so it can run beside a plain `explore`. |
| `--cov-machines` | The services whose code counts for the three above. |
| `--coverage-out FILE`, `hunt --coverage-dumps` | Writes every block that ran, on every machine, as JSON; `hunt` writes one file per task. |

Only the file a service's process was started from counts, not its libraries.
With `--pc-bandit`, or when code guides it, `explore` first runs the world
without a fault for the simulated time a whole branch covers, so that ordinary
code earns nothing. A failure in that run is a finding like any other.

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
