#!/bin/bash
# usage: defer-run.sh MODE(base|defer) TAG
set -u
cd ~/.claude/worktrees/seedbox-simspeed
export SEEDBOX_STATE="$TMPDIR/simspeed-state"; SB=target/release/seedbox
mkdir -p out/defer
if [ "$1" = defer ]; then touch out/defer-wake.on; else rm -f out/defer-wake.on; fi
/usr/bin/time -p $SB run out/etcd-long --backend pv --seed 1 --json > out/defer/$2.json 2> out/defer/$2.err
echo "exit=$?"
rm -f out/defer-wake.on
grep real out/defer/$2.err
jq -c '{id:.metadata.id,v:.status.verdict,sim:.status.simulatedTimeNs,exec:.status.stageTimings.executing.elapsedWallNs}' out/defer/$2.json
