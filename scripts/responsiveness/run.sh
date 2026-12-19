#!/usr/bin/env bash
# `#buildcgroupidle`: interactive responsiveness under a full `make test`, per
# build-priority mode (docs/development/ide-responsiveness.md § Measurements).
# One `make test` per mode after touching a core crate; probes sample the first
# WINDOW seconds. Usage, from the repository root of a warm worktree:
#   scripts/responsiveness/run.sh <output-dir>
#   MODES="cgroup old" WINDOW=120 scripts/responsiveness/run.sh <output-dir>
set -u
WT=$(cd "$(dirname "$0")/../.." && pwd)
B=$(mkdir -p "${1:?usage: run.sh <output-dir>}" && cd "$1" && pwd)
cc -O2 -o "$B/wakeprobe" "$WT/scripts/responsiveness/wakeprobe.c" || exit 1
WINDOW=${WINDOW:-240}
MEMHIGH=${MEMHIGH:-50%}
cd "$WT"
ide=${IDE_PID:-$(pgrep -x idea | head -1)}
[ -n "$ide" ] || { echo "no IDE process (set IDE_PID)" >&2; exit 1; }
run_mode() {
  local mode=$1; shift
  touch agent-doc-element/src/lib.rs
  local start=$(date +%s)
  # Own session, so a window-only mode can stop the whole build by its group id.
  setsid "$@" > "$B/$mode.make.log" 2>&1 &
  local bpid=$!
  # Start the probes once the build holds its slot.
  for _ in $(seq 1 900); do grep -q "acquired" "$B/$mode.make.log" 2>/dev/null && break; sleep 2; done
  echo "$(date -u +%FT%TZ) $mode slot acquired load=$(cut -d' ' -f1 /proc/loadavg)" >> "$B/progress.log"
  systemd-run --user --scope --quiet --slice=-.slice "$B/wakeprobe" "$WINDOW" "$mode-sibling-scope" > "$B/$mode.probe-sibling" 2>&1 &
  local p1=$!
  "$B/wakeprobe" "$WINDOW" "$mode-launcher-scope" > "$B/$mode.probe-launcher" 2>&1 &
  local p2=$!
  python3 "$WT/scripts/responsiveness/ide-schedstat.py" "$ide" "$WINDOW" "$mode" > "$B/$mode.edt" 2>&1 &
  local p3=$!
  wait $p1 $p2 $p3
  case " ${WINDOW_ONLY:-none schedidle} " in
    *" $mode "*) kill -TERM -- "-$bpid" 2>/dev/null; echo "$(date -u +%FT%TZ) $mode stopped after window" >> "$B/progress.log" ;;
  esac
  wait $bpid; echo $? > "$B/$mode.exit"; echo $(( $(date +%s) - start )) > "$B/$mode.secs"
  echo "$(date -u +%FT%TZ) $mode done exit=$(cat "$B/$mode.exit") secs=$(cat "$B/$mode.secs")" >> "$B/progress.log"
}
for mode in ${MODES:-baseline cgroup old schedidle none}; do
  case $mode in
    baseline)
      echo "$(date -u +%FT%TZ) baseline" >> "$B/progress.log"
      systemd-run --user --scope --quiet --slice=-.slice "$B/wakeprobe" 60 baseline-sibling-scope > "$B/baseline.probe-sibling" 2>&1 &
      "$B/wakeprobe" 60 baseline-launcher-scope > "$B/baseline.probe-launcher" 2>&1 &
      python3 "$WT/scripts/responsiveness/ide-schedstat.py" "$ide" 60 baseline > "$B/baseline.edt" 2>&1
      wait ;;
    old) run_mode old env AGENT_DOC_BUILD_PRIORITY=legacy agent-doc build-slot -- make test ;;
    none) run_mode none env AGENT_DOC_BUILD_PRIORITY=normal BUILD_JOBS=$(nproc) agent-doc build-slot --nice 0 -- make test ;;
    cgroup) run_mode cgroup env AGENT_DOC_BUILD_PRIORITY=low AGENT_DOC_BUILD_MEMORY_HIGH="$MEMHIGH" agent-doc build-slot -- sh -c 'make test; s=$?; cg=/sys/fs/cgroup$(sed "s/^0:://" /proc/self/cgroup); cat "$cg/memory.peak" > "'"$B"'/cgroup.memory.peak" 2>/dev/null; exit $s' ;;
    schedidle) run_mode schedidle env AGENT_DOC_BUILD_PRIORITY=normal BUILD_JOBS=$(nproc) agent-doc build-slot --nice 0 -- chrt --idle 0 make test ;;
  esac
done
echo "$(date -u +%FT%TZ) all done" >> "$B/progress.log"
