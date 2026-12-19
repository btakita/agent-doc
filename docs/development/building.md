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
work (`#keepidesnappy`), so concurrent worktree checks do not make the editor
lag. At parse time the Makefile lowers its own process to `BUILD_NICE` and the
`BUILD_IONICE_CLASS` I/O class. Every recipe, compiler, test binary, and
Gradle or TLC JVM inherits that priority. On Linux, the Makefile also reserves
the lowest eighth of its allowed logical CPUs for interactive work, with a
minimum reservation of one CPU whenever at least two are available. It sizes
parallelism from the cores that are actually idle (`scripts/build-priority.py`).

| Variable | Default | Effect |
|---|---|---|
| `AGENT_DOC_BUILD_PRIORITY` | `low` | `normal` skips the Makefile's CPU affinity, nice, I/O class, and Gradle priority settings |
| `BUILD_NICE` | `19` | nice level for make and everything it starts |
| `BUILD_IONICE_CLASS` | `3` (idle) | I/O scheduling class |
| `BUILD_JOBS` | `cores - cores/8 - load1`, clamped to `[max(2, cores/8), cores - cores/8]` | base parallelism |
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

Run concurrent verification through `agent-doc build-slot -- make check` or
`agent-doc build-slot -- cargo test` (`#buildconcurrencygate`). Each command
holds one of the machine's shared build slots (one per 8 cores, fewer while
load exceeds the core count; `AGENT_DOC_BUILD_SLOTS` overrides). On Linux,
the wrapper applies the same CPU reservation before the command starts.
Nested `build-slot` and `make` commands reuse the inherited mask.
`AGENT_DOC_BUILD_PRIORITY=normal` skips the reservation in the wrapper.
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
