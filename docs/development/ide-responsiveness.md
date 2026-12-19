# Keeping the IDE Responsive Under Build Load

agent-doc development runs many concurrent sessions, and each one may build,
test, and model-check in its own worktree. This page records what made IntelliJ
IDEA lag while the operator typed, what the repository now does about it, and
which settings only the operator can change (`#keepidesnappy`).

## What was measured (2026-10-15, 32-thread Ryzen 9 9950X3D, 186 GiB RAM)

| Source | Evidence |
|---|---|
| Concurrent worktree builds | Load average 115 (15 min), 427 peak during `make check`; ~10 `rustc`/`rust-lld`/`clippy-driver` processes at 60-270% CPU each, plus Gradle and TLC JVMs. |
| Priority inversion | `ananicy-cpp` (CachyOS rules) classes `tmux` as `Doc-View` (nice -4) and `idea` as `Heavy_CPU` (nice +9, best-effort I/O level 7). Every agent session and every build it starts inherits -4 from the tmux server, so builds outranked the editor by 13 nice levels. |
| IDEA itself | 130-280% CPU: six G1 concurrent-mark threads at ~20% each, the C2 JIT, and the EDT at ~28% (heap 2.6 GiB used of 16 GiB, so not heap exhaustion). |
| IDEA Git integration | In 3 of 5 `jstack` samples a worker was in `forkAndExec` for `git4idea` (`GitBranchIncomingOutgoingManager.getNumberOfCommitsBetween`, `GitStashTracker`). The project registers ~70 submodules as VCS roots, and every agent commit invalidates refs. |
| IDEA VFS refresh | The longest freeze (13 s, `threadDumps-freeze-20261015-161354`) was the EDT inside a transferred write action running `IndexedFilesListener.scheduleForIndexingRecursively` over a newly created directory tree: a large directory appeared inside a content root. |
| Memory | `/tmp` (tmpfs) held 110 GiB, nearly all of it pushed into zram swap (161 GiB of 186 GiB used, ~58 GiB compressed); `kswapd0` used ~57% CPU, and 1.3 GiB of IDEA's own pages were swapped out, so typing could fault on a compressed page. The largest entries were one copied checkout with its `target/` (34 GiB) and ~103,000 leaked `.tmp*` test-fixture directories. |
| agent-doc plugin | No agent-doc frame on the EDT in any freeze dump. Its per-keystroke listeners already record O(1) events and defer work to worker threads. Two EDT costs remained: the visual-highlight refresh (fixed, below) and the remote CRDT apply (`[crdt-perf] remote-apply-edt` 86-222 ms on a 32 KB document, once per remote delivery, not per keystroke). |

## Why `nice` was not enough (measured 2026-12-19)

The 2026-10-15 fix ran every build at nice 19 and, because that alone did not
keep the editor responsive, also cut job counts to the cores that were idle.
The reason nice did not work is the cgroup layout, not the build:

- `/proc/sys/kernel/sched_autogroup_enabled` is 1, but autogroup applies only
  to tasks in the root task group. With the cgroup v2 `cpu` controller enabled
  (it is, down to `user@1000.service`), CPU time is shared per cgroup instead.
- systemd gives every tmux pane its own `tmux-spawn-<uuid>.scope`, every
  terminal its own `kitty-*.scope`, and the X session (IDEA, the window
  manager) `session-c1.scope`. Each has `cpu.weight` 100.
- A niceness only ranks processes inside one cgroup. A nice-19 build in a tmux
  pane's scope therefore competed with the IDE's and the terminals' scopes as
  an equal, so the only lever left was running fewer jobs.

## What the repository does now

- **Builds run in an idle cgroup with every core** (`#buildcgroupidle`).
  `make` (at parse time) and `agent-doc build-slot` move themselves into
  `agent_doc_build.slice`, a transient systemd user slice with
  `CPUWeight=idle` (`cpu.idle=1`) and `MemoryHigh` (50% of RAM by default),
  and keep every core. An idle cgroup runs only on CPU time no other cgroup
  wants, so the build fills idle cores and yields when the editor, a terminal,
  or an agent session wakes. The ceiling makes a large build reclaim its own
  pages instead of the editor's. Without a systemd user manager (a Coder
  container, macOS) the legacy throttle below still applies. Gradle also gets
  `--priority=low`. Set `AGENT_DOC_BUILD_PRIORITY=legacy` for the old
  behaviour, or `normal` to opt out. See
  [Building](building.md#build-priority-and-parallelism) for the knobs.
- **The legacy throttle is the fallback.** Nice 19 and the idle I/O class for
  every recipe, and Cargo, nextest, Gradle, and TLC sizes from the cores that
  are actually idle (`cores - cores/8 - load1`), never below
  `max(2, cores/8)` and never above `cores - cores/8`.

### Measurements

One `make test` per mode on a warm worktree after touching
`agent-doc-element/src/lib.rs` (136 crates rebuild), run through
`agent-doc build-slot` beside the usual sibling agent load (load average 8-15
before each run). Two probes sampled the first 240 s: a wake-up probe at
nice 0 (sleep 2 ms, then 0.3 ms of work; the overshoot of each 2 ms sleep) in
its own sibling scope, like a terminal, and IDEA's own threads from
`/proc/<pid>/task/*/schedstat` (run-queue wait per timeslice). Rerun it with
`scripts/responsiveness/run.sh <output-dir>` from a warm worktree.

| Mode | Jobs | Probe wake-up p99 / p99.9 / max | Wake-ups > 10 ms | IDEA threads: wait per timeslice | `make test` |
|---|---|---|---|---|---|
| no build | – | 0.61 / 1.6 / 3.3 ms | 0 | 0.031 ms | – |
| legacy throttle (nice 19, CPU reservation, jobs cut by load) | 13 | 0.84 / 1.8 / 6.8 ms | 0 | 0.036 ms | 570 s |
| idle cgroup, `MemoryHigh` 96 GiB, every core (new default) | 32 | 1.24 / 1.7 / 3.4 ms | 0 | 0.081 ms | **432 s** |
| `SCHED_IDLE` in the caller's cgroup, every core | 32 | 0.77 / 1.6 / 9.6 ms | 0 | 0.211 ms | (stopped after 240 s) |
| no throttle, every core | 32 | 1.40 / 3.1 / 9.5 ms (23.6 ms in the build's own scope) | 9 (build's scope) | 0.126 ms | (stopped after 240 s) |

- Every mode stays far below what a person notices (tens of milliseconds).
  The idle cgroup's tail (p99.9, max) matches no build at all; its p99 and
  IDEA's wait per timeslice are higher than under the legacy throttle (1.24
  vs 0.84 ms, 0.081 vs 0.036 ms), because the legacy throttle leaves 19 of 32
  cores idle at this load.
- `SCHED_IDLE` alone (`chrt --idle`) is the wrong tool: it ranks the build
  below the other tasks of its own cgroup only, and IDEA's threads waited
  1.06 ms per timeslice, the worst of any mode.
- The idle cgroup finished the same `make test` 24% faster than the legacy
  throttle at this light sibling load (nextest 276 s). The legacy sizing
  subtracts the load average, so it shrinks further on a busy machine: the
  same day, a `make check` under it spent 1,638 s in nextest while other
  worktrees were building.
- The build's peak memory was 38 GiB (`memory.peak`), well under the ceiling,
  with no `memory.high` events.
- The run with no throttle swapped in 5.5 M pages (21 GiB) in its window and
  `SCHED_IDLE` swapped out 5.4 M; the idle cgroup with a ceiling swapped
  0.7 M in and 0.8 M out. On this machine memory, not CPU, is the stall to
  watch (see section 4 below).
- These are single runs on a shared machine; rerun them after a kernel or
  desktop change.

- **The visual-highlight refresh no longer rebuilds on every pause.** The
  JetBrains plugin reconciles its range highlighters against the new tokens. It
  keeps every highlighter whose range, layer, kind, and style still match, so
  a pause in typing changes only the tokens that actually changed. Before, it
  removed and re-added every highlighter on the EDT, which meant hundreds of
  markup events and repaints on a long session document.

## What only the operator can change

These are machine or IDE settings. Apply the ones that fit; none is required
by agent-doc.

### 1. Undo the ananicy priority inversion

Create `/etc/ananicy.d/99-local.rules` (later files override earlier rules for
the same name), then `sudo systemctl restart ananicy-cpp`:

```json
{ "name": "idea", "nice": -4, "ioclass": "best-effort", "ionice": 2 }
{ "name": "tmux", "type": "IN_DIFF" }
{ "name": "tmux: server", "type": "IN_DIFF" }
{ "name": "rustc", "type": "BG_CPUIO" }
{ "name": "rust-lld", "type": "BG_CPUIO" }
{ "name": "clippy-driver", "type": "BG_CPUIO" }
{ "name": "cargo", "type": "BG_CPUIO" }
{ "name": "cargo-nextest", "type": "BG_CPUIO" }
{ "name": "sccache", "type": "BG_CPUIO" }
```

Verify with `ps -eo ni,comm | grep -E 'idea|tmux|rustc'`. The tmux server and
any shell started before the change keep their old nice value until they
restart. The Makefile wrapper covers agent-doc builds regardless.

### 2. Keep build and scratch trees out of IDEA's VFS

- **Settings → Editor → File Types → Ignored Files and Folders**: add
  `target`, `tmp`, `.tsift`, `.agent-doc`, `node_modules`, and `.gradle`.
  Ignored names never enter the VFS, so a new `target/` tree cannot trigger the
  recursive indexing walk that froze the EDT for 13 s.
- Create worktrees outside the opened project (for example in a sibling
  `<project>-worktrees/` directory), never under it.
- For directories you still want to browse, **Project Structure → Modules →
  Excluded** stops indexing but still has a VFS cost.

### 3. Reduce Git integration churn

- **Settings → Version Control → Directory Mappings**: unregister submodules
  you do not edit from this IDE. Each mapped root is refreshed on every ref
  change, and agents commit constantly. The IDE log also warns repeatedly about
  submodules that are not registered.
- **Settings → Version Control → Git**: turn off incoming/outgoing commit
  markers on branches and automatic fetching. These drive the repeated
  `git rev-list --count` forks.

### 4. Memory pressure

On 2026-12-19, with 104 GiB free, `kswapd0` was still swapping out about
110 MiB/s (`pswpout` 277k pages in 10 s) and 42 GiB of the X session's pages
(IDEA's included) sat in zram. Transparent huge pages are `enabled=always`,
`defrag=defer+madvise`, and order-9 free blocks were scarce (`/proc/buddyinfo`),
so background compaction for huge pages keeps waking `kswapd`, which with
`vm.swappiness=150` reclaims anonymous pages into zram. Every page IDEA later
touches has to be decompressed on the EDT's critical path. Consider
`echo madvise | sudo tee /sys/kernel/mm/transparent_hugepage/defrag` (or
`enabled=madvise`) and a lower swappiness, then compare `pswpout` in
`/proc/vmstat` over a minute.

- Clear stale scratch trees from `/tmp`: old `agent-doc-*` checkouts with a
  `target/`, and leaked `.tmp*` fixture directories that no running process
  uses (`lsof +D` or check `/proc/*/cwd` first). Every GiB on tmpfs lives in RAM
  or in zram, and decompressing it costs CPU.
- `vm.swappiness` is 150 (zram default). Lowering it (for example
  `sysctl vm.swappiness=60`) keeps more of IDEA's working set resident.
- IDEA's `-Xmx16384m` is ample; heap use was 2.6 GiB. Do not raise it, because a
  larger heap only makes zram swap and G1 marking more expensive.

### 5. CPU power profile

The CPU governor is `powersave` with EPP `balance_performance`. For lower
wake-up latency while typing, set
`echo performance | sudo tee /sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference`
(not persistent; use `cpupower` or a power-profiles daemon to persist it).

### 6. Diagnose the next lag

- `top -H -p $(pgrep -x idea)` shows the hot IDEA threads, and
  `jstack $(pgrep -x idea)` (repeat 3-5 times) shows what they do.
- Freeze reports: `~/.cache/JetBrains/<product>/log/threadDumps-freeze-*`. Look
  at the `AWT-EventQueue-0` stack and grep it for `com.github.btakita.agentdoc`.
- agent-doc's own EDT timings: `grep 'crdt-perf' idea.log | grep AWT-EventQueue`.
