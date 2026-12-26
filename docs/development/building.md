# Building

## Developer setup

```sh
git clone https://github.com/btakita/agent-doc.git
cd agent-doc
make release    # build + symlink to .bin/agent-doc
```

## Make targets

```sh
make build        # Debug build
make release      # Release build + symlink to .bin/agent-doc
make test         # Run tests
make clippy       # Lint
make check        # Lint + test
make precommit    # Full pre-commit checks (lint + test + audit-docs)
make install      # Install to ~/.cargo/bin
make init-python  # Set up Python venv with maturin
make wheel        # Build wheel and install into venv
```

## Build priority and parallelism

Every `make` invocation runs agent-doc's builds and tests below interactive
work (`#keepidesnappy`) without giving up parallelism (`#buildcgroupidle`). At
parse time the Makefile moves its own process into a transient systemd user
scope inside `agent_doc_build.slice`. The slice has `CPUWeight=idle`
(`cpu.idle=1`) and a `MemoryHigh` ceiling shared by every build in it. Every
recipe, compiler, test binary, and Gradle or TLC JVM inherits the cgroup. An
idle cgroup takes CPU only when no other cgroup wants it, so the build uses
every core the machine is not using, and yields at once when the editor,
terminal, or an agent session wakes up. The memory ceiling makes a large build
reclaim its own pages instead of pushing the editor's into swap.

The slice also leaves the fastest-ranked eighth of the physical cores (both
SMT threads of each) to interactive work (`#buildcpureserve`), and Cargo and
everything it starts run without transparent huge pages (`#buildthpoff`). The
idle weight protects terminals and tmux panes, but not the IDE: the graphical
session meets the build above the systemd user manager, where neither side is
idle. See [IDE responsiveness](ide-responsiveness.md#cpu-reservation-and-thp-measured-2026-12-20).

`AllowedCPUs` holds only where the systemd user manager has the cpuset
controller delegated. Where it is not (the GitHub runner), the build still
runs in the slice, but its CPU affinity keeps it off the reserved cores.

A `nice` value could not do this. It ranks processes only inside one cgroup,
and systemd gives every tmux pane, every terminal, and the graphical session
(which holds the IDE) a cgroup of its own. A nice-19 build in one tmux pane
therefore competed with the IDE as an equal, which is why the old throttle also
had to cut job counts.

Without a systemd user manager (Coder and other containers, macOS, CI), or
when the manager refuses the move, the Makefile falls back to the legacy
throttle: it lowers its process to `BUILD_NICE` and the `BUILD_IONICE_CLASS`
I/O class, reserves the lowest eighth of its allowed logical CPUs for
interactive work on Linux (at least one CPU whenever two are available), and
sizes parallelism from the cores that are actually idle
(`scripts/build-priority.py`). `make build-priority-probe` shows which mode a
recipe runs under (`priority=... cgroup=agent_doc_build.slice/...` or
`cgroup=unavailable(<reason>)`).

| Variable | Default | Effect |
|---|---|---|
| `AGENT_DOC_BUILD_PRIORITY` | `low` | `low`: idle build cgroup, legacy throttle as fallback; `legacy`: always the legacy throttle; `normal`: none of these settings |
| `AGENT_DOC_BUILD_MEMORY_HIGH` | `50%` | `MemoryHigh` of `agent_doc_build.slice`, a share of RAM or a size such as `96G` |
| `AGENT_DOC_BUILD_RESERVE_CORES` | one eighth of the physical cores (min 1) | physical cores, top firmware rank first, kept out of `agent_doc_build.slice` (`AllowedCPUs`); `0` disables |
| `AGENT_DOC_BUILD_THP` | off | `keep` leaves transparent huge pages on for Cargo and `build-slot` commands |
| `BUILD_NICE` | `19` | nice level for make and everything it starts |
| `BUILD_IONICE_CLASS` | `3` (idle) | I/O scheduling class |
| `BUILD_JOBS` | every core in the idle cgroup; legacy: `cores - cores/8 - load1`, clamped to `[max(2, cores/8), cores - cores/8]` | base parallelism |
| `CARGO_BUILD_JOBS` | `BUILD_JOBS` | Cargo `-j` |
| `NEXTEST_TEST_THREADS` | `BUILD_JOBS` | nextest test threads |
| `BATCHED_TEST_JOBS` | `BUILD_JOBS / 2` | concurrent batched test binaries (each runs `TEST_THREADS`) |
| `GRADLE_MAX_WORKERS` | `BUILD_JOBS` | Gradle `--max-workers`; Gradle also gets `--priority=low` |
| `TLA_JOBS` / `TLA_WORKERS` | `BUILD_JOBS / 4` (max 8) / `BUILD_JOBS` | concurrent TLC JVMs / workers per JVM |

An explicit value in the environment or on the `make` command line always
wins. `make build-priority-probe` prints what a recipe actually runs under, and
`make build-priority-self-test` (part of `check-fast` and `check`) proves the
wiring. Machine and IDE settings that only the operator can change are
covered in [IDE responsiveness](ide-responsiveness.md).

Hosted CI turns the wrapper off (`#cifastunthrottle`): every CI job sets
`AGENT_DOC_BUILD_PRIORITY=normal` and `BUILD_JOBS=$(nproc)`, because a runner
has no interactive work to protect. Test jobs set `NEXTEST_PROFILE=ci`, whose
profile in `.config/nextest.toml` retries a short, named list of
wall-clock-sensitive tests and keeps their failure output in `junit.xml`. Each
job uploads that report and `tmp/test-runs/` as a `test-reports-*` artifact
(`#cifastflakyretry`).

## Hosted CI layout

`make check` is still the one local gate. Hosted CI (`.github/workflows/ci.yml`)
runs the same steps as parallel jobs that share one build (`#cisplitcheck`):

| Job | Runs | Needs |
|---|---|---|
| `lint` | `fmt-check`, every script self-test, `version-sync`, `python-bootstrap-test`, `clippy`, `git-env-isolation-self-test` | |
| `build` | `make test-archive` (the TEST_BUILD plus a `cargo nextest archive` of it), the source-scan gates (callsite ledger, generated bundles, `audit-docs`), then `test-batched-doc`, `sim-medium`, `sim-net` | |
| `test` (3 shards) | `make test-archive-extract test-archive-shard` with `NEXTEST_PARTITION=hash:k/3` | `lint`, `build` |
| `tmux-ci` | `make test-archive-extract tmux-ci-archive`: the rows of `scripts/tmux-ci-sweep` as nextest filtersets over the archive, one test at a time | `lint`, `build` |
| `tla` | `tla-runner-self-test`, `tla` (skipped on a cached receipt, `#citlareceipt`), `lean` | |
| `editors` | `editor-parity` and the three JetBrains checks; on a PR only when an editor path changed (`changes` job), always on main | `changes` |
| `check` | the single aggregate status: green only when every job above passed | all |

The shards and the tmux sweep compile nothing: they unpack the archive into
the checkout, so the absolute paths the binaries were built with
(`env!("CARGO_MANIFEST_DIR")`, `CARGO_BIN_EXE_*`) stay valid. `make tmux-ci`
runs the same `scripts/tmux-ci-sweep` rows through `cargo test`. Rust jobs
restore `Swatinem/rust-cache`; only main saves it.

The live tmux job retains a separate report for each sweep row, including any
JUnit output. When the job fails, it uploads those reports as
`test-reports-tmux-<attempt>` so a later passing row cannot hide the failure.

Run concurrent verification through `agent-doc build-slot -- make check` or
`agent-doc build-slot -- cargo test` (`#buildconcurrencygate`). Each command
holds one of the machine's shared build slots (one per 8 cores, fewer while
load exceeds the core count; `AGENT_DOC_BUILD_SLOTS` overrides). On Linux,
the wrapper first moves itself into the same idle build cgroup, and applies
the legacy CPU reservation only when that is unavailable. Nested `build-slot`
and `make` commands reuse the inherited cgroup or mask.
`AGENT_DOC_BUILD_PRIORITY=normal` skips both in the wrapper.
See [build-slot](../../specs/07-core-commands.md#build-slot).

## .gitignore

The following are gitignored:

```
target/
.bin/
.agent-doc/
.venv/
CLAUDE.local.md
.idea/
```

## Release build

The release profile optimizes for binary size and performance:

```toml
[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
panic = "abort"
strip = true
```
