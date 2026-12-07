#!/usr/bin/env bash
# TEMPORARY (storm-flake investigation): repeat only the signal storm fixture
# (storm 1 1 0 1, plain-release, options [] and [-disable_traces]) for a fixed
# time per option, LANES at a time, and report pass/fail/hang counts.
# usage: storm_stress.sh OUT MINUTES_PER_OPTION LANES
set -u
OUT=$1 MINUTES=$2 LANES=$3
F=${SEEDBOX_DYNAMORIO_FIXTURES:?}
mkdir -p "$OUT"
STORM_BIN=${STORM_BIN:-}
run_option() {
  local tag=$1; shift
  local bin=${STORM_BIN:-$F/bin/unix-signal-models-storm}
  local end=$(( $(date +%s) + MINUTES * 60 ))
  lane() {
    local l=$1; shift
    while [ "$(date +%s)" -lt "$end" ]; do
      local d; d=$(mktemp -d)
      ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" "$F/runtime/bin64/drrun" \
          -use_dll "$F/runtime/lib64/release/libdynamorio.so" "$@" -- \
          "$bin" 1 1 0 1 >out 2>err ) &
      local p=$! t=0
      while kill -0 $p 2>/dev/null && [ $t -lt 600 ]; do sleep 0.1; t=$((t+1)); done
      if kill -0 $p 2>/dev/null; then
        { echo "HANG lane=$l rounds=$(grep -c '^round=' "$d/out")"
          grep -E "^(SigPnd|ShdPnd|SigBlk)" /proc/$p/task/$p/status | tr '\n' ' '; echo
          tail -n 3 "$d/err"; } >> "$OUT/$tag.hangs"
        local hd="$OUT/$tag-hang-l$l-$(date +%s%N)"; mkdir -p "$hd"
        for tk in /proc/$p/task/*; do
          echo "$tk $(grep -E '^(State|SigPnd|ShdPnd|SigBlk)' $tk/status | tr '\n' ' ') wchan=$(cat $tk/wchan 2>/dev/null)"
        done > "$hd/proc.txt"
        sudo cat /proc/$p/maps > "$hd/maps.txt" 2>&1
        sudo timeout -s KILL 120 gdb -p $p -batch -ex 'info threads' -ex 'thread apply all bt 30' -ex 'info registers' > "$hd/gdb.txt" 2>&1
        if [ "$(ls -d "$OUT"/*-hang-*/core.* 2>/dev/null | wc -l)" -lt 3 ]; then
          sudo timeout -s KILL 180 gcore -o "$hd/core" $p > /dev/null 2>&1 && sudo chmod a+r "$hd"/core.* 2>/dev/null
        fi
        pkill -KILL -P $p 2>/dev/null; kill -KILL $p 2>/dev/null; wait $p 2>/dev/null
        echo hang >> "$OUT/$tag.results"
      else
        wait $p; local rc=$?
        echo "rc=$rc" >> "$OUT/$tag.results"
        if [ $rc != 0 ]; then { echo "FAIL lane=$l rc=$rc"; grep -E 'failures=[1-9]' "$d/out"; tail -n 3 "$d/out"; tail -n 8 "$d/err"; } >> "$OUT/$tag.fails"; fi
      fi
      rm -rf "$d"
    done
  }
  for l in $(seq 1 "$LANES"); do lane "$l" "$@" & done
  wait
  echo "$tag: $(sort "$OUT/$tag.results" | uniq -c | tr '\n' ' ')" | tee -a "$OUT/summary.txt"
}
{ nproc; uname -a; grep -m1 'model name' /proc/cpuinfo; grep -m1 -i 'hypervisor\|flags' /proc/cpuinfo | cut -c1-80; } | tee "$OUT/host.txt"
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
# exit_during_clone: base 10ebb1de hung 4 in 200 on x86-64 in run 47752823514 and
# 0 in 200 in 47768746811.  Repeat it for EDC_MINUTES on LANES lanes; on a hang
# (alive after 120 s) record every thread's state, backtraces, maps and (for the
# first 3) a core.
EDC_MINUTES=${EDC_MINUTES:-5}
if [ -x "$F/bin/unix-exit_during_clone" ]; then
  command -v gdb >/dev/null || sudo apt-get install -y -qq gdb >/dev/null 2>&1 || true
  edc_end=$(( $(date +%s) + EDC_MINUTES * 60 ))
  edc_lane() {
    local l=$1 k=0
    while [ "$(date +%s)" -lt "$edc_end" ]; do
      k=$((k+1))
      local d; d=$(mktemp -d)
      ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" "$F/runtime/bin64/drrun" \
          -use_dll "$F/runtime/lib64/release/libdynamorio.so" -- "$F/bin/unix-exit_during_clone" 50 ) \
        > "$d/out" 2>&1 &
      local p=$! t=0
      while kill -0 $p 2>/dev/null && [ $t -lt 1200 ]; do sleep 0.1; t=$((t+1)); done
      if kill -0 $p 2>/dev/null; then
        local h="$OUT/edc-hang-l$l-$k"; mkdir -p "$h"
        for q in $p $(pgrep -P $p); do
          for tk in /proc/$q/task/*; do
            echo "$tk $(grep -E '^(State|SigPnd|ShdPnd|SigBlk)' $tk/status | tr '\n' ' ') wchan=$(cat $tk/wchan 2>/dev/null)"
          done >> "$h/proc.txt"
          sudo timeout -s KILL 120 gdb -p $q -batch -ex 'info threads' -ex 'thread apply all bt 30' > "$h/gdb-$q.txt" 2>&1
          sudo cat /proc/$q/maps > "$h/maps-$q.txt" 2>&1
          if [ "$(ls -d "$OUT"/edc-hang-*/core.* 2>/dev/null | wc -l)" -lt 3 ]; then
            sudo timeout -s KILL 180 gcore -o "$h/core" $q > /dev/null 2>&1 && sudo chmod a+r "$h"/core.* 2>/dev/null
          fi
        done
        pkill -KILL -P $p 2>/dev/null; kill -KILL $p 2>/dev/null; wait $p 2>/dev/null
        echo hang >> "$OUT/edc.results"
      else
        wait $p; echo "rc=$?" >> "$OUT/edc.results"
      fi
      rm -rf "$d"
    done
  }
  for l in $(seq 1 "$LANES"); do edc_lane "$l" & done
  wait
  echo "exit_during_clone ${EDC_MINUTES}min x$LANES lanes: $(sort "$OUT/edc.results" | uniq -c | tr '\n' ' ')" | tee -a "$OUT/summary.txt"
fi
run_option plain
run_option disable_traces -disable_traces
# The ARM64 storm_tls hang: a signal at an exit stub's "br x1" after its "ldr x1"
# left the IBL hit to run the next fragment's blocking inline read with the signal
# queued.  stub_branch_signal returns into a read over and over while another
# thread interrupts every read; a held signal blocks it (alive after 30 s).
SBS_MINUTES=${SBS_MINUTES:-10}
if gcc -O2 -g -o "$OUT/stub_branch_signal" stress-tools/tools/dynamorio-ci/stub_branch_signal.c -lpthread; then
  for opt in "" -disable_traces; do
    tag=sbs${opt:+-dt}; end=$(( $(date +%s) + SBS_MINUTES * 60 ))
    sbs_lane() {
      while [ "$(date +%s)" -lt "$end" ]; do
        local d; d=$(mktemp -d)
        ( cd "$d" && exec env -i DYNAMORIO_CONFIGDIR="$d" "$F/runtime/bin64/drrun" \
            -use_dll "$F/runtime/lib64/release/libdynamorio.so" $opt -- "$OUT/stub_branch_signal" 200000 ) \
          > /dev/null 2>&1 &
        local p=$! t=0
        while kill -0 $p 2>/dev/null && [ $t -lt 300 ]; do sleep 0.1; t=$((t+1)); done
        if kill -0 $p 2>/dev/null; then
          kill -KILL $p 2>/dev/null; wait $p 2>/dev/null; echo hang >> "$OUT/$tag.results"
        else
          wait $p; echo "rc=$?" >> "$OUT/$tag.results"
        fi
        rm -rf "$d"
      done
    }
    for l in $(seq 1 "$LANES"); do sbs_lane & done
    wait
    echo "$tag: $(sort "$OUT/$tag.results" | uniq -c | tr '\n' ' ')" | tee -a "$OUT/summary.txt"
  done
fi
# The x86-64 "lost N000" (a whole round's h_t1 sees my_waiter < 0): the same storm
# with diagnostics (storm_tls.c), built here against this checkout's headers.
S=src/vendor/dynamorio/seedbox-tests/dynamorio/unix/signal_models
if gcc -O2 -g -fno-omit-frame-pointer -rdynamic -I"$S" -o "$OUT/storm_tls" \
    stress-tools/tools/dynamorio-ci/storm_tls.c -lpthread -ldl -lrt; then
  STORM_BIN="$OUT/storm_tls" run_option tls-plain
  STORM_BIN="$OUT/storm_tls" run_option tls-disable_traces -disable_traces
  cat "$OUT"/tls-*.fails 2>/dev/null | grep TLSDBG >> "$OUT/summary.txt"
fi
cat "$OUT/summary.txt" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
