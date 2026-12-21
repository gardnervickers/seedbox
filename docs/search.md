# Branching fault search

`seedbox-search` is a standalone binary that looks for faults that break a
prepared Seedbox project, and a library of the pieces it is built from. It is
not part of `seedbox`: it drives [`seedbox-branch`](../crates/seedbox-branch)
directly, because a search rewinds and forks worlds, which a server session does
not.

## Prepared worlds and lanes

A *prepared world* is one project's OCI preparation, done once: images exported
into a content store, runtime files selected for the host's PV backend, and the
guest inputs retained. From it, each lane materializes its own session in its own
temporary directory and boots its own cluster, so lanes share only read-only
preparation. `--cache` (or `SEEDBOX_SEARCH_CACHE`, else an absolute
`XDG_CACHE_HOME` or `HOME`) names the content store that survives between runs;
everything else a run writes is temporary except what `--out-dir`,
`--reproducer` or `--out` ask for.

PV branching needs a Driver host. `bench-rewind` measures boot, snapshot and
rewind on a prepared world without searching.

## Scouting and rewinding

A rewind restores the whole world: guest RAM and CPU state through the parked PV
worker, the disks' copy-on-write layers, the network, and the Driver's own
bookkeeping. The run being rewound is dropped first so the worker rewinds in
place rather than booting again. What is *not* rewound is the host: wall-clock
timings in a report describe the host that produced them and nothing else.

`scout`, `reallocate`, `chain` and `crash-sweep` start from a *scout*: boot the
cluster, wait for each service to report ready, and advance a clean run, taking
a checkpoint every `--checkpoint-interval-ms` of simulated time. For the
look-back arms a detector then reads the scout's trace for interesting moments —
breakpoint hits, lifecycle transitions, exits and log lines matching
`--keywords` — and each probe restores the nearest earlier checkpoint, rewinds to
`--lead-ms` before one of those moments, schedules a fault, advances
`--probe-window-ms`, and judges the result.

`scout`, `plain` and `chain` judge their clean walk as they go, count it as one
of their attempts, and report what it finds once however many checkpoints
re-detect it. `crash-sweep`'s scout only looks for write activity to sample: it
is not judged and is not an attempt. A campaign counts attempts, how many of
them failed, and how many distinct findings came out, because one evaluated
world can produce more than one finding.

The arms differ in where they aim:

- `plain` takes a single post-boot checkpoint and places one fault uniformly in
  the horizon; it has no detector and no look-back.
- `scout` walks the detected moments in order.
- `reallocate` shuffles the `(moment, fault)` cells, samples each once, then
  selects by UCB1 and narrows the look-back offset around cells that paid off.
- `chain` injects fault #1 and screens the branch with an empty suffix, so a
  depth-1 root that has already failed is never inherited. A root is promoted
  when it did not fail *and* it left both a post-fault checkpoint and a recovery
  event to look back into — including a root whose screen reached no verdict,
  because the screen's job is to reject a broken root, and demanding a decided
  screen would stop promotion for any workload whose oracle does not conclude
  inside the screen window. Stage 2 looks for recovery events from the moment
  fault #1 actually healed and then rewinds `--lead-ms` before one of them, so
  fault #2 can land while that recovery is still in progress.
- `explore` keeps a bounded frontier of branches scored by novelty, visit count
  and a seeded jitter, extending the most promising one by `--step-ms` of
  simulated time and evicting cold branches when the snapshot store fills. It
  has no scout, no checkpoint interval and no detector; a step is judged every
  `--judge-every` steps and whenever it reaches `--max-depth`.
- `crash-sweep` forks every structured crash-disk mode at each sampled
  timestamp, optionally crashing again during recovery.
- `hunt` runs a portfolio: preflight, then `(arm, seed)` tasks across `--lanes`
  threads, then deduplication and verification of what they found.

`hunt`'s preflight runs a clean control that must reach a clean exit — a control
that failed, exited nonzero or never concluded stops the campaign rather than
calibrating it — and, with `--damaged-project`, a damaged control that must
fail. Both go through one evaluation: its own readiness, its own `ready` mark,
its window, and the finish-break judge wherever one is configured, so an oracle
that only reaches its verdict at that breakpoint is not mistaken for a blind one.
The damaged control is judged against the clean control's measurements. Where a
check that measures from readiness is enabled, the clean control has to have
reached it, and a requested quiet window has to have been measured for as long
as it asked for over at least one running service; otherwise the campaign stops
rather than calibrating from a measurement nobody took. The clean control also
measures the workload's duration, which sizes `--horizon-s` and
`--probe-window-ms` when they are omitted, and the baseline the runtime oracles
compare against.

## Reproducers

A finding is saved as one JSON file: `bucket-NN.json` per deduplicated bucket
under `hunt --out-dir`, `crash-sweep-NN.json` per unique crash-sweep hit, or
wherever `--reproducer` points. The file carries everything needed to ask the
same question again — the seed, `--torn-writes`, the typed inputs with their
simulated timestamps, the horizon the finding was observed at and whether the
finish-break judge was invoked there, that judge's settle and patience, how long
to wait for the services to report ready, the runtime oracle configuration, the
clean control those oracles compared against, and the failure, its oracle class
and its triage. Its `version` is read before the
rest of the document and a file from another version is refused; there is no
migration. What it cannot pin is the project itself: `seedbox.yaml` is loaded
with the current environment substituted, as the CLI does, so replaying under a
different environment can load a different project.

Every tool that consumes a reproducer boots a fresh cluster from time zero,
replays those inputs, stops where the search stopped, judges only where the
search judged, and compares what fails against the saved finding — the same kind
and the same oracle class. An evaluation that already stands past the horizon it
has to be judged at is refused rather than run on, so:

- `replay` answers whether the finding reproduces, and `--dump-logs` prints one
  machine's output (or `all`). `--until-ms` overrides the horizon.
- `shrink` minimizes the program with pair-aware delta debugging and duration
  tightening, keeping each fault paired with its recovery so minimizing cannot
  turn a recovery bug into an unhealed outage, and writes the result to `--out`.
  It refuses to start if the first replay produces a different failure.
- `bisect` searches backward for the point of no return: it replays to the saved
  observation point, confirms the saved finding is what fails there, and then at
  each cut heals every active fault, drops every later one, and runs on. A cut is
  safe only if that healed run reaches a clean exit; any failure makes it broken,
  because a cluster that fails some other way has not recovered either, and each
  cut records whether what failed there is the saved finding. A cut that neither
  fails nor finishes is undecided and bounds nothing. A window bounded by one is
  reported as indeterminate, and a window whose earliest cut was already broken
  is reported as having no safe lower bound — the finding does not depend on
  anything the search could move. A recovery check asks for a verdict, so it
  judges wherever a breakpoint is configured, whether or not the saved finding
  needed the judge.
- `sweep` moves one parameter (`offset`, `duration` or `latency`) across a range
  by rewinding from a single anchor, which maps how wide the trigger window is.
- `verify-fix` replays the reproducer against `--candidate` at the saved timing
  first and then across an offset neighbourhood around it, so a patch that merely
  shifts the race by a few milliseconds does not read as a fix. A reproducer
  whose failure needed no faults is checked at the saved timing alone.

Those tools anchor just before the earliest input they are going to deliver, and
never past the saved horizon. A run-wide runtime oracle measures each run from
that run's own `ready` mark, and there is one way to obtain such a mark: the
readiness routine, running from a boot of the world being measured. A tool boots
once, takes the mark there, and may then share a checkpoint taken at or after it
with every evaluation. If the world is still starting up at the anchor — one
service ready, another not — there is no checkpoint to share, and every
evaluation runs from boot instead, through the same routine, so they all measure
the same window. A mark is never taken, retaken or completed after a restore.
`bisect` takes its mark in the same way during its checkpoint walk, and starts
cutting at readiness when the first fault falls inside startup.

No reproducer carries a `ready` mark: a candidate project can start up
differently, and measuring it against the baseline's boot is how a storm or a
spin disappears.

A measurement that was required but could not be made is never a pass. If the
world never reported every service ready, or the control has no counterpart for
a service that has to be compared, or a quiet window did not complete, the
evaluation is undecided, and the tool says what was missing: `sweep` and
`verify-fix` print `UNMEASURED` for such a point, `bisect` marks such a cut
`UNMEASURED` and never treats it as safe, `shrink` refuses to minimize against a
finding it cannot measure, and an arm whose boot never came up, and that nothing
else decided, fails rather than checking nothing. Positive failure evidence
always decides first: a boot whose oracle already failed is a finding however
little could be measured around it, and a candidate that failed is not fixed
whether or not everything else could be measured.

`replay`, `shrink`, the baseline confirmation and a `bisect` target
confirmation use the saved horizon exactly. A candidate point and a healed cut
get one bounded extension of it: if such an evaluation is still running with
nothing decided at the horizon, it may run on for the judge's patience, and no
further faults are delivered. That extension is part of the execution the
candidate is certified by, so it ends in the same detection as everything else:
a property broken there, an oracle that exits non-zero, a service that panics on
its way to the exit all count, and the point is decided clean only if the
workload completes cleanly with every required measurement in hand. The extended
horizon is reported as the point's `ran_to`, and a failure first seen there is
recorded where it happened. The saved-horizon evaluation stands whatever the
extension shows — it can only add a finding — so a busy or storm comparison is
never diluted by a longer window.

## How a failure is decided

In order: a violated guest property or an unmet requirement, then the oracle's
exit status (nonzero, except 3, which means incomplete), then the opt-in runtime
oracles. A probe is *decided* when it either failed or reached a clean exit;
anything else is undecided and reported as such — `sweep` and `verify-fix` print
`UNDECIDED` for such a point rather than `PASS`, and `FAIL_OTHER` for a point
that failed with something other than the saved finding.

The runtime oracles are off unless asked for, and apply to any project:

- `--check-service-health`: a non-oracle service exited nonzero without a
  requested shutdown, or logged a panic, assertion or sanitizer marker. This one
  needs no control run.
- `--check-idle`: a service stayed busy when it should have parked. "Busy" is the
  Driver's machine time advanced together with the execution slices it saturated
  — not CPU utilization. Measured two ways: over a quiet window with the oracle
  paused and drained, and run-wide against the clean control, where a service
  that was quiet in the control has to reach both `--idle-threshold` and five
  times its clean busy fraction. A control already busy for a fifth of its own
  window has no headroom for that factor, so the run-wide half does not apply to
  it; its idle behaviour is the quiet window's business.
- `--check-storms`: run-wide, packets sent since ready above `--storm-multiplier`
  times what the clean control sent — never below a floor of 100 packets per
  service and 200 for the cluster, and scaled for a window up to twice the
  control's — and, during a quiet window, a packet rate above the absolute
  `--quiet-max-pps` ceiling, which is what the quiet branch checks.

Both run-wide halves measure each run from its own `ready` mark and compare each
service against the control's own figures for the service of that name; a service
the control never ran is reported as uncompared rather than compared against
whichever service shared its position.

The run-wide halves need a clean control run, which only `hunt` (via its
preflight) and `check-oracles` measure, so a subcommand that measures none
refuses those flags, as does `hunt --skip-preflight`. Tuning that no enabled
check would read is refused too — the quiet packet ceiling belongs to the storm
check, not to the busy one — and a threshold outside its domain is an error
rather than a quietly disabled check. The quiet-window probe forks a branch,
pauses the oracle so client load stops, waits `--quiet-drain-ms`, and measures
`--quiet-window-ms`; the run-wide variants need no extra simulation.
`check-oracles` runs one clean pass plus that probe, enables every check when
none was asked for, and reports the per-service figures; since it is itself the
control, it applies the quiet ceilings and not the run-wide comparisons.

## Checking a recorded history

`check-history` verifies a history an oracle wrote, with no world involved.
`--mode linearizability` checks a multi-key register history of reads, writes
and compare-and-swaps, including operations whose outcome is unknown, which it
may place anywhere or nowhere. A key whose search exhausts its state budget is
inconclusive, but a definite violation on any other key still decides the
history. `--mode elle` checks a list-append history for Adya anomalies at the
`--isolation` level (`read-committed`, `snapshot` or `serializable`).

## Exit codes

`0` satisfied, `1` violated, `2` bad invocation, an unreadable input, a refused
evaluation or a failed write, `3` inconclusive. `check-history` returns all four.
`check-oracles` returns `1` for a violation and `3` when the workload or a
requested measurement did not complete. `bisect` returns `3` for a window that is
not a measurement, whether because a bounding cut never reached a verdict or
because its earliest cut was already broken. `verify-fix` decides in one order: any
candidate hit is `NOT_FIXED`, then a baseline that did not reproduce the saved
finding, or could not be measured, is `INDETERMINATE`, then any undecided or
unmeasured point is `INDETERMINATE`, and only a baseline that reproduced the
finding, with no hits and every point decided, is `FIXED`. `--skip-baseline`
takes your word for that confirmation instead of making one, so a `FIXED` under
it rests on a check made elsewhere. `NOT_FIXED` returns `1` and `INDETERMINATE`
returns `3`. A
failed preflight, like any other refused invocation, returns `2`. The remaining
subcommands report their findings and return `0`.

## Determinism

Every decision a search makes — which cell to pull, which target, which fault,
which offset, every shuffle and every tie-break — comes from a seeded PRNG, so
an `(arm, seed)` pair determines the whole trajectory, and a rerun of the same
command emits the same reproducer for the same bucket. Every budget is a count
of probes or evaluations and every window is simulated time; no host clock
enters a decision. Host durations appear in reports only.
