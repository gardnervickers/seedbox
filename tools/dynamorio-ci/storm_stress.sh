#!/usr/bin/env bash
# TEMPORARY (storm-flake investigation): repeat only the signal storm fixture
# (storm 1 1 0 1, plain-release, options [] and [-disable_traces]) for a fixed
# time per option, LANES at a time, and report pass/fail/hang counts.
# usage: storm_stress.sh OUT MINUTES_PER_OPTION LANES
set -u
OUT=$1 MINUTES=$2 LANES=$3
F=${SEEDBOX_DYNAMORIO_FIXTURES:?}
mkdir -p "$OUT"
run_option() {
  local tag=$1; shift
  local end=$(( $(date +%s) + MINUTES * 60 ))
  lane() {
    local l=$1; shift
    while [ "$(date +%s)" -lt "$end" ]; do
      local d; d=$(mktemp -d)
      ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" "$F/runtime/bin64/drrun" \
          -use_dll "$F/runtime/lib64/release/libdynamorio.so" "$@" -- \
          "$F/bin/unix-signal-models-storm" 1 1 0 1 >out 2>err ) &
      local p=$! t=0
      while kill -0 $p 2>/dev/null && [ $t -lt 600 ]; do sleep 0.1; t=$((t+1)); done
      if kill -0 $p 2>/dev/null; then
        { echo "HANG lane=$l rounds=$(grep -c '^round=' "$d/out")"
          grep -E "^(SigPnd|ShdPnd|SigBlk)" /proc/$p/task/$p/status | tr '\n' ' '; echo
          tail -n 3 "$d/err"; } >> "$OUT/$tag.hangs"
        pkill -KILL -P $p 2>/dev/null; kill -KILL $p 2>/dev/null; wait $p 2>/dev/null
        echo hang >> "$OUT/$tag.results"
      else
        wait $p; local rc=$?
        echo "rc=$rc" >> "$OUT/$tag.results"
        if [ $rc != 0 ]; then { echo "FAIL lane=$l rc=$rc"; tail -n 3 "$d/out"; tail -n 5 "$d/err"; } >> "$OUT/$tag.fails"; fi
      fi
      rm -rf "$d"
    done
  }
  for l in $(seq 1 "$LANES"); do lane "$l" "$@" & done
  wait
  echo "$tag: $(sort "$OUT/$tag.results" | uniq -c | tr '\n' ' ')" | tee -a "$OUT/summary.txt"
}
nproc; uname -m
if [ -x "$F/bin/unix-pending_restart_order" ]; then
  # The focused regression case: natively once, then under plain-release DR.
  "$F/bin/unix-pending_restart_order" 2000 > "$OUT/pro-native.txt" 2>&1; echo "pro native rc=$?" | tee -a "$OUT/summary.txt"
  for k in 1 2 3 4 5; do
    d=$(mktemp -d)
    ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" timeout -s KILL 300 "$F/runtime/bin64/drrun" \
        -use_dll "$F/runtime/lib64/release/libdynamorio.so" -- "$F/bin/unix-pending_restart_order" 2000 ) \
      >> "$OUT/pro-dr.txt" 2>&1
    echo "pro dr run $k rc=$?" | tee -a "$OUT/summary.txt"; rm -rf "$d"
  done
fi
# The storm-lost regression cases, natively once and under plain-release DR.
for c in "timer_thread_directed 2000" "exit_during_clone 50"; do
  set -- $c
  [ -x "$F/bin/unix-$1" ] || continue
  "$F/bin/unix-$1" "$2" > "$OUT/$1-native.txt" 2>&1; echo "$1 native rc=$?" | tee -a "$OUT/summary.txt"
  for k in 1 2 3 4 5; do
    d=$(mktemp -d)
    ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" timeout -s KILL 300 "$F/runtime/bin64/drrun" \
        -use_dll "$F/runtime/lib64/release/libdynamorio.so" -- "$F/bin/unix-$1" "$2" ) \
      >> "$OUT/$1-dr.txt" 2>&1
    echo "$1 dr run $k rc=$?" | tee -a "$OUT/summary.txt"; rm -rf "$d"
  done
done
# exit_during_clone hung once in 5 runs on x86-64 (run 47740172938): repeat it,
# and on a hang (alive after 120 s) record every thread's state and backtrace.
edc_runs=${EDC_RUNS:-200}
if [ -x "$F/bin/unix-exit_during_clone" ]; then
  command -v gdb >/dev/null || sudo apt-get install -y -qq gdb >/dev/null 2>&1 || true
  for k in $(seq 1 "$edc_runs"); do
    d=$(mktemp -d)
    ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" "$F/runtime/bin64/drrun" \
        -use_dll "$F/runtime/lib64/release/libdynamorio.so" -- "$F/bin/unix-exit_during_clone" 50 ) \
      > "$d/out" 2>&1 &
    p=$! t=0
    while kill -0 $p 2>/dev/null && [ $t -lt 1200 ]; do sleep 0.1; t=$((t+1)); done
    if kill -0 $p 2>/dev/null; then
      h="$OUT/edc-hang-$k"; mkdir -p "$h"
      for q in $p $(pgrep -P $p); do
        for tk in /proc/$q/task/*; do
          echo "$tk $(grep -E '^(State|SigPnd|ShdPnd|SigBlk)' $tk/status | tr '\n' ' ') wchan=$(cat $tk/wchan 2>/dev/null) syscall=$(cat $tk/syscall 2>/dev/null)"
        done >> "$h/proc.txt"
        sudo timeout -s KILL 120 gdb -p $q -batch -ex 'info threads' -ex 'thread apply all bt 30' > "$h/gdb-$q.txt" 2>&1
        sudo cat /proc/$q/task/*/stack > "$h/kstack-$q.txt" 2>&1
        sudo cat /proc/$q/maps > "$h/maps-$q.txt" 2>&1
        sudo timeout -s KILL 180 gcore -o "$h/core" $q > /dev/null 2>&1 && sudo chmod a+r "$h"/core.* 2>/dev/null
      done
      pkill -KILL -P $p 2>/dev/null; kill -KILL $p 2>/dev/null; wait $p 2>/dev/null
      echo hang >> "$OUT/edc.results"
    else
      wait $p; echo "rc=$?" >> "$OUT/edc.results"
    fi
    rm -rf "$d"
  done
  echo "exit_during_clone x$edc_runs: $(sort "$OUT/edc.results" | uniq -c | tr '\n' ' ')" | tee -a "$OUT/summary.txt"
fi
run_option plain
run_option disable_traces -disable_traces
cat "$OUT/summary.txt" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
