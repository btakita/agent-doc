.PHONY: test-archive test-archive-run test-archive-extract test-archive-shard test-batched-doc tmux-ci-archive
.PHONY: build build-release release release-check release-preflight release-macos-assets release-macos-cadence-check release-version release-macos-coverage-check audit-docs test sim-medium sim-net sim-fuzz cross-editor-simworld editor-conformance editor-parity editor-parity-docs jetbrains-classic-check jetbrains-262-check jetbrains-263-check jetbrains-keystroke-bench tmux-ci clippy fmt-check check check-fast check-batch dev-check-self-test release-driver-self-test release-publication-self-test target-stable-channel-self-test installer-self-test jetbrains-repository-self-test build-priority-self-test git-env-isolation-self-test build-priority-probe python-compat-check artifact-purge-check preview-artifact-check verify-jetbrains-262-preview precommit pypi-quota-check pypi-quota-self-test homebrew-formula-self-test vscode-remote-smoke-self-test timings install install-full install-editor-plugins editor-generation-bump cleanup-build-artifacts install-hooks clean init-python python-bootstrap-test wheel publish publish-pypi bump-plugin bump-plugin-262 version-sync dev-harness-test lean tla tla-runner-self-test fuzz

# `#tmuxscopesteward`: tmux built with systemd support (e.g. Arch/CachyOS tmux
# 3.8) asks the systemd user manager for one transient `tmux-spawn-<uuid>.scope`
# per pane over the session D-Bus. Test runs create and kill thousands of
# throwaway panes; under load a pane exits before systemd attaches it and the
# FAILED unit stays loaded until `reset-failed` (3,911 loaded scopes preceded an
# X11 session crash on 2026-10-16). tmux has no per-server opt-out, but it skips
# the scope when the user bus is unreachable, so every test target gives its
# processes (and every tmux server a test spawns) an unreachable bus. Install
# and release targets keep the real bus. `systemctl --user` is unaffected: it
# reaches the manager over `$XDG_RUNTIME_DIR/systemd/private`.
TEST_SESSION_BUS_ADDRESS := unix:path=/nonexistent/agent-doc-test-no-session-bus
check check-fast test tmux-ci sim-medium sim-net cross-editor-simworld test-archive test-archive-run test-archive-shard tmux-ci-archive test-batched-doc: export DBUS_SESSION_BUS_ADDRESS = $(TEST_SESSION_BUS_ADDRESS)

CPU_COUNT ?= $(shell nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)

# Build priority (`#keepidesnappy`, `#buildcgroupidle`): agent-doc's own builds
# and tests run below interactive work without giving up parallelism. Parse
# time moves THIS make process into a transient systemd user scope inside
# `agent_doc_build.slice` (CPUWeight=idle, MemoryHigh=AGENT_DOC_BUILD_MEMORY_HIGH,
# default 50% of RAM), so every recipe, compiler, test binary, and Gradle/TLC
# JVM runs in an idle cgroup that yields the CPU to any other cgroup that wants
# it, and the build keeps every core. `nice` alone could not do this: it only
# ranks processes inside one cgroup, and systemd gives each tmux pane, terminal,
# and the graphical session its own. Without a systemd user manager (Coder and
# other containers, macOS, CI) or when the move is refused, the legacy throttle
# applies instead: nice $(BUILD_NICE), the idle I/O class, a CPU reservation on
# Linux, and job counts cut to the cores that are free.
# AGENT_DOC_BUILD_PRIORITY=low (default) | legacy (force the throttle) | normal
# (opt out); every knob below is overridable.
AGENT_DOC_BUILD_PRIORITY ?= low
BUILD_NICE ?= 19
BUILD_IONICE_CLASS ?= 3
ifneq ($(filter low legacy,$(AGENT_DOC_BUILD_PRIORITY)),)
BUILD_PRIORITY_STATUS := $(shell python3 scripts/build-priority.py apply --pid $$PPID --mode $(AGENT_DOC_BUILD_PRIORITY) --nice $(BUILD_NICE) --ionice-class $(BUILD_IONICE_CLASS) 2>/dev/null || echo unavailable)
ifneq ($(filter affinity=managed,$(BUILD_PRIORITY_STATUS)),)
export AGENT_DOC_BUILD_AFFINITY_MANAGED := 1
endif
ifneq ($(filter cgroup=inherited cgroup=agent_doc_build.slice/%,$(BUILD_PRIORITY_STATUS)),)
BUILD_ISOLATED := 1
endif
GRADLE_PRIORITY_FLAG := --priority=low
else
BUILD_PRIORITY_STATUS := disabled
GRADLE_PRIORITY_FLAG :=
endif
# `#buildthpoff`: Cargo and everything it starts (rustc, the linker, test
# binaries) run without transparent huge pages. With THP `enabled=always` and
# `defrag=defer+madvise`, every failed huge-page fault wakes kswapd, which
# reclaims by global LRU and pushed the IDE's pages into zram while a build ran
# (docs/development/ide-responsiveness.md). AGENT_DOC_BUILD_THP=keep opts out.
ifneq ($(filter applied,$(BUILD_PRIORITY_STATUS)),)
ifneq ($(AGENT_DOC_BUILD_THP),keep)
BUILD_THP_OFF := python3 scripts/build-priority.py thp-off --
endif
endif
# Simply expanded (`:=`) so the load-average probe runs once per parse, not per use.
ifndef BUILD_JOBS
BUILD_JOBS := $(shell python3 scripts/build-priority.py jobs --cpus $(CPU_COUNT) $(if $(BUILD_ISOLATED),--isolated) 2>/dev/null || echo $(CPU_COUNT))
endif
export CARGO_BUILD_JOBS ?= $(BUILD_JOBS)
export NEXTEST_TEST_THREADS ?= $(BUILD_JOBS)
GRADLE_MAX_WORKERS ?= $(BUILD_JOBS)
export AGENT_DOC_GRADLE_FLAGS := $(GRADLE_PRIORITY_FLAG) --max-workers=$(GRADLE_MAX_WORKERS)
ifndef TLA_JOBS
TLA_JOBS := $(shell n=$$(( $(BUILD_JOBS) / 4 )); [ $$n -gt 8 ] && n=8; [ $$n -ge 1 ] && echo $$n || echo 1)
endif
export TLA_JOBS
export TLA_WORKERS ?= $(BUILD_JOBS)

TEST_THREADS ?= 2
TMUX_TEST_THREADS ?= 1
CARGO_TARGET_DIR_ABS := $(abspath $(if $(strip $(CARGO_TARGET_DIR)),$(CARGO_TARGET_DIR),target))
# Build artifacts may live outside the repository, but install destinations follow Cargo's bin root.
CARGO_INSTALL_BIN_DIR_ABS := $(abspath $(if $(strip $(CARGO_INSTALL_ROOT)),$(CARGO_INSTALL_ROOT)/bin,$(if $(strip $(CARGO_HOME)),$(CARGO_HOME)/bin,$(if $(strip $(HOME)),$(HOME)/.cargo/bin,$(USERPROFILE)/.cargo/bin))))
AGENT_DOC_TEST_TMPDIR ?= $(if $(strip $(TMPDIR)),$(TMPDIR),$(shell if test -d /var/tmp && test -w /var/tmp; then printf '%s' /var/tmp; else printf '%s' /tmp; fi))
VSCODE_NODE_LOCK := editors/vscode/node_modules/.package-lock.json
# `#testgitenvisolation`: Git's `local_repo_env` (`git rev-parse --local-env-vars`),
# the same list `.cargo/config.toml`'s runner removes. An inherited GIT_DIR (from
# `git bisect run`, `git rebase --exec`, or a hook) makes a fixture's `git init` /
# `git config` rewrite the REAL repository; see git-env-isolation-self-test.
GIT_LOCAL_REPO_ENV := GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_CONFIG GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS GIT_DIR GIT_GRAFT_FILE GIT_IMPLICIT_WORK_TREE GIT_INDEX_FILE GIT_NO_REPLACE_OBJECTS GIT_OBJECT_DIRECTORY GIT_PREFIX GIT_REPLACE_REF_BASE GIT_SHALLOW_FILE GIT_WORK_TREE
# `#testharnessisolation`: detect_harness() trusts GROK_SESSION_ID before Claude,
# Codex, and OpenCode. make test/check from inside one of those sessions must
# still simulate the harness a test sets, not the operator's session.
# AGENT_DOC_LOG makes a command create `.agent-doc/logs` in the cwd project.
# The supervisor and write-authority vars would otherwise point tests at the
# operator's live session.
HARNESS_LEAK_ENV := GROK_SESSION_ID CLAUDECODE CLAUDE_CODE CLAUDE_CODE_SESSION CODEX CODEX_CLI CODEX_SESSION CODEX_THREAD_ID OPENCODE OPENCODE_CLIENT AGENT_DOC_LOG AGENT_DOC_SUPERVISOR AGENT_DOC_WRITE_AUTHORITY AGENT_DOC_PREFLIGHT_HOOK_BUDGET_SECS AGENT_DOC_TURN_STATUS_ROOT
CARGO_CLEAN_ENV = env $(foreach var,$(GIT_LOCAL_REPO_ENV) $(HARNESS_LEAK_ENV),-u $(var))
CARGO_CMD ?= $(BUILD_THP_OFF) ./scripts/with-cargo-cache cargo
NEXTEST_QUIET_FLAGS ?= --cargo-quiet --show-progress none --status-level fail --final-status-level fail --failure-output immediate-final --success-output never
# A run over an archive builds nothing, and nextest rejects every cargo flag there.
NEXTEST_ARCHIVE_QUIET_FLAGS = $(filter-out --cargo-quiet,$(NEXTEST_QUIET_FLAGS))
BATCHED_TEST_PACKAGES := agent-doc-controller agent-doc-controller-io agent-doc-route-io agent-doc-session-check-io agent-doc-start-runtime-io
NEXTEST_NON_BATCHED_FILTER := not (package(agent-doc-controller) | package(agent-doc-controller-io) | package(agent-doc-route-io) | package(agent-doc-session-check-io) | package(agent-doc-start-runtime-io))
# `#flakyintegrate0494`: every test step `make test`/`check` runs keeps its
# output, exit status, nextest JUnit report (with the failing test's captured
# output), and a snapshot of concurrent test runs under one per-invocation,
# per-checkout directory outside target/, so a failure can never be lost to a
# deleted log. See scripts/test-run-record for layout and pruning.
TEST_RUN_ARTIFACT_ROOT ?= $(CURDIR)/tmp/test-runs
ifndef TEST_RUN_DIR
TEST_RUN_DIR := $(TEST_RUN_ARTIFACT_ROOT)/$(shell date -u +%Y%m%dT%H%M%SZ)-$(shell echo $$PPID)
endif
# CI selects `NEXTEST_PROFILE=ci` (`#cifastflakyretry`); nextest writes each
# profile's report under its own directory.
NEXTEST_JUNIT := $(CARGO_TARGET_DIR_ABS)/nextest/$(or $(NEXTEST_PROFILE),default)/junit.xml
# Check turnaround: ONE Cargo build serves every Rust step of `make test`/`check`.
# `--workspace --all-targets` resolves features exactly as nextest's
# `--workspace` test build does (dev-dependency features included), and it
# uplifts both `target/debug/agent-doc` (AGENT_DOC_BIN) and the cdylib
# `target/debug/libagent_doc.so`. The old `build --bin agent-doc --lib`,
# `test -p <batched>`, and root-only `test <filter>` invocations each resolved
# features differently, so after one core-crate edit the check recompiled
# ~479 units instead of ~256. Steps that need a test executable select it from
# this build (`--workspace --bin agent-doc ...`) instead of re-resolving.
TEST_BUILD = $(CARGO_CLEAN_ENV) $(CARGO_CMD) build --workspace --all-targets --quiet
# Concurrent batched test binaries (scripts/run-batched-tests). Each binary is
# still one libtest process with --test-threads=$(TEST_THREADS).
# Sized from BUILD_JOBS so batched binaries x TEST_THREADS stay inside the headroom.
ifndef BATCHED_TEST_JOBS
BATCHED_TEST_JOBS := $(shell n=$$(( $(BUILD_JOBS) / 2 )); [ $$n -ge 1 ] && echo $$n || echo 1)
endif
TEST_RECORD = python3 scripts/test-run-record exec --run-dir "$(TEST_RUN_DIR)"
LOCAL_INSTALL_PROFILE ?= release-local
LOCAL_INSTALL_TARGET_DIR ?= target/local-install
LOCAL_LINKER ?= $(shell if command -v mold >/dev/null 2>&1; then printf '%s' mold; elif command -v ld.lld >/dev/null 2>&1 || command -v lld >/dev/null 2>&1; then printf '%s' lld; fi)
LOCAL_RUSTFLAGS ?= $(if $(LOCAL_LINKER),-C link-arg=-fuse-ld=$(LOCAL_LINKER),)
LOCAL_CARGO_ENV = CARGO_INCREMENTAL=1
ifneq ($(strip $(LOCAL_RUSTFLAGS)),)
LOCAL_CARGO_ENV += RUSTFLAGS="$(LOCAL_RUSTFLAGS)"
endif

# Build debug binary
build:
	$(LOCAL_CARGO_ENV) $(CARGO_CMD) build

# Build release binary, cdylib, and symlink to .bin/
build-release:
	$(CARGO_CMD) build --release
	@mkdir -p .bin
	@ln -sf ../target/release/agent-doc .bin/agent-doc
	@agent-doc lib-install 2>/dev/null || true
	@echo "Installed .bin/agent-doc -> target/release/agent-doc"

# Release via CI: check, tag, push, then install locally. GitHub Actions builds
# Linux, Windows, and both Darwin archives for every tag.
# The release owns the one authoritative full-suite gate. A content-identical
# successful `make check` and `make tmux-ci` performed after integration/version
# projection are reused independently; source/toolchain changes invalidate both.
release: release-check
	@version=$$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)"/\1/'); \
	python3 scripts/release-driver.py --version "$$version" --make "$(MAKE)"

release-preflight: version-sync
	@python3 scripts/check_editor_parity.py

release-check: release-preflight
	@$(MAKE) check-batch

# The gate for an integrated batch, and the release's own gate
# (`#tmuxciorphandrain`). `make check` deliberately skips the ignored live-tmux
# sweep, so a batch that ran only `check` read green while main stayed red in CI's
# `make tmux-ci` step. Each suite reuses its content-identical proof, and both run
# as sub-makes, one after the other: TEST_ISOLATION_GOALS keys on MAKECMDGOALS, so
# they would lose their test isolation as prerequisites of this target.
check-batch:
	@if ! python3 scripts/dev-check.py verify-full-check; then \
		$(MAKE) check; \
	fi
	@python3 scripts/dev-check.py verify-full-check
	@if ! python3 scripts/dev-check.py verify-tmux-ci; then \
		$(MAKE) tmux-ci; \
	fi
	@python3 scripts/dev-check.py verify-tmux-ci

release-macos-cadence-check:
	@python3 scripts/agent-doc-dev verify-macos-release-cadence

# Report releases published after the last Darwin upload that dropped either
# Darwin archive. Deliberately NOT part of `check`: clearing it needs Mac
# hardware, so wiring it into the build would redden every unrelated change.
release-macos-coverage-check:
	@python3 scripts/agent-doc-dev verify-macos-release-coverage

# Repair both Darwin archives from a Mac and attach them to an existing release.
# Usage: make release-macos-assets TAG=v0.35.398
release-macos-assets:
	@test -n "$(TAG)" || (echo "ERROR: TAG is required (for example, make release-macos-assets TAG=v0.35.398)" && exit 1)
	@scripts/release-macos-assets "$(TAG)"

# Project one release version across packages, internal dependency constraints,
# lockfile entries, Python metadata, and both shipped/development skill copies.
release-version:
	@test -n "$(VERSION)" || (echo "ERROR: VERSION is required (for example, make release-version VERSION=0.35.89)" && exit 1)
	@python3 scripts/agent-doc-dev release-version "$(VERSION)"
	@python3 scripts/check_plugin_versions.py --release-version "$(VERSION)"
	@# `#skillinstallstalemirror`: installed copies are the installer's output,
	@# not a sed target. `--root .` reaches the submodule-local install that bare
	@# root resolution skips in favour of the superproject.
	@$(LOCAL_CARGO_ENV) $(CARGO_CMD) run --quiet --bin agent-doc -- skill install --root . --all
	@$(LOCAL_CARGO_ENV) $(CARGO_CMD) run --quiet --bin agent-doc -- skill install --all

# Run tests (unset git hook env vars so temp-repo tests are not confused by GIT_DIR).
# Prefer cargo-nextest when installed; it runs ordinary test binaries
# concurrently. Controller-heavy packages use one libtest process per test
# binary instead: nextest's one-process-per-test model repeatedly paid controller
# initialization cost. scripts/run-batched-tests runs those binaries from the
# shared TEST_BUILD, concurrently. The fallback remains one
# workspace-wide cargo-test run.
TEST_ISOLATION_GOALS := test sim-medium sim-net cross-editor-simworld editor-conformance dev-harness-test editor-parity tmux-ci check-fast check test-archive test-archive-run test-archive-shard tmux-ci-archive test-batched-doc
$(TEST_ISOLATION_GOALS): export TMPDIR := $(AGENT_DOC_TEST_TMPDIR)

# `#testisolationtests`: a TMPDIR under a directory holding `.agent-doc/` (e.g.
# `$$HOME/.agent-doc`) lets tests adopt that real project as their root and
# write the operator's state. Refuse it before any test runs, and bound every
# test process -- and the agent-doc binaries and controllers they spawn -- with
# a discovery ceiling at the test temp root and this workspace.
ifneq ($(filter $(TEST_ISOLATION_GOALS),$(MAKECMDGOALS)),)
AGENT_DOC_TEST_ROOT_CEILING := $(shell env -u AGENT_DOC_ROOT_CEILING_DIRECTORIES scripts/check-test-tmpdir "$(AGENT_DOC_TEST_TMPDIR)" || echo __refused__)
ifneq ($(filter __refused__,$(AGENT_DOC_TEST_ROOT_CEILING)),)
$(error refusing to run tests with TMPDIR=$(AGENT_DOC_TEST_TMPDIR); see the error above (#testisolationtests))
endif
$(TEST_ISOLATION_GOALS): export AGENT_DOC_ROOT_CEILING_DIRECTORIES := $(AGENT_DOC_TEST_ROOT_CEILING)
# `#testisolationleaks`: confine every test process, and the agent-doc binaries
# it spawns, to the test temp root: /proc discovery never returns a live
# controller or supervisor, and driving a live socket, state.db, or
# install-recycle request fails the test.
$(TEST_ISOLATION_GOALS): export AGENT_DOC_TEST_RUNTIME_SCOPE := $(AGENT_DOC_TEST_TMPDIR)
endif

$(VSCODE_NODE_LOCK): editors/vscode/package.json editors/vscode/package-lock.json
	npm ci --prefix editors/vscode

TEST_AGENT_DOC_BIN = $(CARGO_TARGET_DIR_ABS)/debug/agent-doc
# The batched and doctest steps of `make test`, shared with CI's build job.
BATCHED_TEST_RUN = AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(TEST_RECORD) --label batched -- $(CARGO_CLEAN_ENV) python3 scripts/run-batched-tests $(foreach package,$(BATCHED_TEST_PACKAGES),--package $(package)) --jobs "$(BATCHED_TEST_JOBS)" --test-threads "$(TEST_THREADS)" --log-dir "$(TEST_RUN_DIR)/batched"
DOCTEST_RUN = AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(TEST_RECORD) --label doctest -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --doc --quiet

test:
	@set -e; \
	$(TEST_BUILD); \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(TEST_RECORD) --label nextest --junit "$(NEXTEST_JUNIT)" --echo -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) nextest run --workspace --all-targets -E '$(NEXTEST_NON_BATCHED_FILTER)' $(NEXTEST_QUIET_FLAGS); \
		$(BATCHED_TEST_RUN); \
		$(DOCTEST_RUN); \
	else \
		AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(TEST_RECORD) --label cargo-test -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --all-targets --quiet -- --test-threads="$(TEST_THREADS)"; \
	fi

# `#cisplitcheck`: hosted CI splits `make check` into parallel jobs that share
# ONE build. The build job runs `test-archive` (the TEST_BUILD, then a nextest
# archive of it, which compiles nothing more) and `test-batched-doc`; the test
# shards and the tmux sweep download the archive, unpack it in place with
# `test-archive-extract`, and run `test-archive-shard` / `tmux-ci-archive`
# without compiling. Unpacking in place keeps the absolute paths the binaries
# were built with (`env!("CARGO_MANIFEST_DIR")`, `CARGO_BIN_EXE_*`) valid, so
# every job checks the sources out at the same path as the build job.
NEXTEST_ARCHIVE ?= $(CARGO_TARGET_DIR_ABS)/nextest-archive.tar.zst
NEXTEST_REUSE_BUILD = --binaries-metadata "$(CARGO_TARGET_DIR_ABS)/nextest/binaries-metadata.json" --cargo-metadata "$(CARGO_TARGET_DIR_ABS)/nextest/cargo-metadata.json" --target-dir-remap "$(CARGO_TARGET_DIR_ABS)" --workspace-remap "$(CURDIR)"
NEXTEST_PARTITION ?=

test-archive:
	@set -e; \
	$(TEST_BUILD); \
	$(CARGO_CLEAN_ENV) $(CARGO_CMD) nextest archive --workspace --all-targets --cargo-quiet --archive-file "$(NEXTEST_ARCHIVE)"

# Run a selection from the build this checkout just made, before it is archived
# (`#cisplitcheck`: the build job's early source-scan gate).
NEXTEST_EXPR ?= all()
test-archive-run:
	@AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(CARGO_CLEAN_ENV) $(CARGO_CMD) nextest run --workspace --all-targets -E '$(NEXTEST_EXPR)' $(NEXTEST_QUIET_FLAGS)

# CARGO_TARGET_TMPDIR (target/tmp) is made by cargo at build time and is not
# part of an archive.
test-archive-extract:
	@mkdir -p "$(CARGO_TARGET_DIR_ABS)/tmp"
	@$(CARGO_CLEAN_ENV) $(CARGO_CMD) nextest list --archive-file "$(NEXTEST_ARCHIVE)" --extract-to "$(CURDIR)" --extract-overwrite --workspace-remap "$(CURDIR)" --message-format oneline >/dev/null

test-archive-shard:
	@AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" $(TEST_RECORD) --label nextest$(if $(NEXTEST_PARTITION),-$(subst /,-of-,$(subst :,-,$(NEXTEST_PARTITION)))) --junit "$(NEXTEST_JUNIT)" --echo -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) nextest run $(NEXTEST_REUSE_BUILD) $(if $(NEXTEST_PARTITION),--partition $(NEXTEST_PARTITION)) -E '$(NEXTEST_NON_BATCHED_FILTER)' $(NEXTEST_ARCHIVE_QUIET_FLAGS)

test-batched-doc:
	@set -e; \
	$(BATCHED_TEST_RUN); \
	$(DOCTEST_RUN)

tmux-ci-archive:
	@AGENT_DOC_BIN="$(TEST_AGENT_DOC_BIN)" python3 scripts/tmux-ci-sweep nextest --test-threads "$(TMUX_TEST_THREADS)" --profile "$(or $(NEXTEST_PROFILE),default)" --record "$(TEST_RUN_DIR)" "$(NEXTEST_JUNIT)" --reuse-build $(NEXTEST_REUSE_BUILD) -- $(CARGO_CLEAN_ENV) $(CARGO_CMD)

# Wider deterministic simulator budget. Kept outside normal cargo test via
# #[ignore], but make check runs it explicitly so CI exercises more schedules.
sim-medium:
	@$(TEST_RECORD) --label sim-medium -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --bin agent-doc closeout_sim_medium_seed_corpus_runs_wider_deterministic_budget --quiet -- --ignored --test-threads="$(TEST_THREADS)"

# `#netadv4`: the fast corpus schedules (seeds 0..512) under the seeded
# `coder_zscaler` and `hostile` network profiles, each across the fixed net seeds
# in `src/sim_world/net.rs` (NET_CORPUS_SEEDS). Structural invariants and the
# corpus coverage floor must hold; any oracle finding class outside
# KNOWN_OPEN_NET_FINDINGS fails the run. Scripted scenarios can be replayed under a
# profile ad hoc: AGENT_DOC_SIM_NET_PROFILE=hostile AGENT_DOC_SIM_NET_SEED=3 cargo test sim_world::
sim-net:
	@$(TEST_RECORD) --label sim-net -- $(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --bin agent-doc sim_world::net::tests::closeout_sim_net_ --quiet -- --ignored --test-threads="$(TEST_THREADS)"

# `#netadv6`: deterministic simulation fuzzing on FRESH seeds for FUZZ_SECS
# seconds (src/sim_world/fuzz.rs). `make check` already runs the short fixed
# budget and replays every regression seed in src/sim_world/fuzz_seeds.txt
# through `make test`. Each NEW finding kind's shrunk, replayable trace is printed
# and written to FUZZ_OUT/<kind>.trace; paste it into fuzz_seeds.txt to make it a
# permanent regression seed. FUZZ_SEED pins the base seed (default: clock).
FUZZ_SECS ?= 600
FUZZ_STEPS ?= 160
FUZZ_OUT ?= $(CARGO_TARGET_DIR_ABS)/sim-fuzz
sim-fuzz:
	@mkdir -p "$(FUZZ_OUT)"; log="$(FUZZ_OUT)/sim-fuzz.log"; \
	if AGENT_DOC_SIM_FUZZ_SECS="$(FUZZ_SECS)" AGENT_DOC_SIM_FUZZ_STEPS="$(FUZZ_STEPS)" \
		AGENT_DOC_SIM_FUZZ_OUT="$(FUZZ_OUT)" $(if $(FUZZ_SEED),AGENT_DOC_SIM_FUZZ_SEED="$(FUZZ_SEED)") \
		$(CARGO_CLEAN_ENV) $(CARGO_CMD) test --bin agent-doc sim_world::fuzz::tests::sim_fuzz_long_budget \
		-- --ignored --nocapture --test-threads=1 >"$$log" 2>&1; then status=0; else status=1; fi; \
	grep -v '^\[template\]' "$$log" | grep -v '^\[perf\]'; \
	echo "sim-fuzz: exit=$$status log=$$log out=$(FUZZ_OUT)"; \
	exit $$status

# Compile and run the shipped JetBrains and VS Code CRDT forwarders, controller
# transports, and native FFI nodes as peers through a real agent-doc controller.
# Zed stays staged by editors/plugin-parity.tsv until its native endpoint exists.
cross-editor-simworld: $(VSCODE_NODE_LOCK)
	@set -e; \
	test_agent_doc_bin="$(CARGO_TARGET_DIR_ABS)/debug/agent-doc"; \
	$(TEST_BUILD); \
	( cd editors/vscode && npm run compile ); \
	( cd editors/jetbrains && ./gradlew $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain -q testClasses ); \
	AGENT_DOC_BIN="$$test_agent_doc_bin" $(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --test cross_editor_simworld native_plugin_harnesses_peer_through_real_agent_doc_controller -- --ignored --nocapture --test-threads=1

# EDITOR-API.md section 5.3, layer L1: tests/editor_conformance.rs drives the
# real `agent-doc editor-lsp --editor <kind>` against a real controller for
# every row of editors/conformance-scenarios.tsv and every bridge kind. A row
# with no runner case, or a case with no row, fails the run.
#
# Layer L2 (P3 onward): a client's harness drives the real editor running its
# real client package against the same bridge and controller. Neovim's
# (`l2_nvim::*`, editors/nvim/test/harness.lua) runs when `nvim` 0.11 or newer
# is on PATH, Emacs's (`l2_emacs::*`, editors/emacs/test/harness.el) when
# `emacs` 29 or newer is, and Vim's (`l2_vim::*`, editors/vim/test/harness.vim)
# when `vim` 9.1 or newer with +channel and +job is (AGENT_DOC_NVIM /
# AGENT_DOC_EMACS / AGENT_DOC_VIM pick another binary). A missing, older or
# featureless editor is reported SKIPPED, never passed;
# EDITOR_CONFORMANCE_REQUIRE_L2="nvim emacs vim" (CI) makes it a failure
# instead.
EDITOR_CONFORMANCE_THREADS ?= 4
EDITOR_CONFORMANCE_REQUIRE_L2 ?=
editor-conformance:
	@set -e; \
	$(TEST_BUILD); \
	$(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --test editor_conformance -- --test-threads=$(EDITOR_CONFORMANCE_THREADS); \
	echo "editor-conformance: L1 passed"; \
	nvim_bin=$${AGENT_DOC_NVIM:-nvim}; \
	nvim_version=$$("$$nvim_bin" --version 2>/dev/null | sed -n '1s/^NVIM v\([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p'); \
	emacs_bin=$${AGENT_DOC_EMACS:-emacs}; \
	emacs_version=$$("$$emacs_bin" --version 2>/dev/null | sed -n '1s/^GNU Emacs \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p'); \
	vim_bin=$${AGENT_DOC_VIM:-vim}; \
	vim_features=$$("$$vim_bin" --version 2>/dev/null || true); \
	vim_version=$$(printf '%s\n' "$$vim_features" | sed -n '1s/^VIM - Vi IMproved \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p'); \
	for client in nvim emacs vim; do \
		missing=; \
		case $$client in \
			nvim) version=$$nvim_version; minimum=0.11;; \
			emacs) version=$$emacs_version; minimum=29.1;; \
			vim) version=$$vim_version; minimum=9.1; \
				for feature in channel job timers; do \
					printf '%s\n' "$$vim_features" | grep -q -- "+$$feature" || missing="$$missing +$$feature"; \
				done;; \
		esac; \
		if [ -z "$$version" ]; then skip="$$client is not on PATH"; \
		elif ! printf '%s\n%s\n' "$$minimum" "$$version" | sort -C -V; then skip="$$client $$version is older than $$minimum"; \
		elif [ -n "$$missing" ]; then skip="$$client $$version lacks$$missing"; \
		else skip=; fi; \
		if [ -n "$$skip" ]; then \
			case " $(EDITOR_CONFORMANCE_REQUIRE_L2) " in \
				*" $$client "*) echo "editor-conformance: L2 $$client is required, but $$skip" >&2; exit 1;; \
			esac; \
			echo "editor-conformance: L2 $$client SKIPPED, not passed: $$skip"; \
		else \
			$(CARGO_CLEAN_ENV) $(CARGO_CMD) test --workspace --test editor_conformance -- --ignored l2_$$client:: --test-threads=$(EDITOR_CONFORMANCE_THREADS); \
			echo "editor-conformance: L2 $$client $$version passed"; \
		fi; \
	done

# Live tmux integration sweep. These tests are intentionally ignored in the
# default development suite and run on CI where tmux is installed. The rows
# live in scripts/tmux-ci-sweep, which CI also runs over its prebuilt nextest
# archive (`tmux-ci-archive`, `#cisplitcheck`). `$$TMUX` beats
# `TMUX_TMPDIR`, so the sweep drops it: run from a live pane, as `check-batch` is,
# it must behave as on CI, where nothing can reach the operator's server.
# `#tmuxcinofailfast`: report every failing test binary. Cargo stops at the first
# failing binary unless `--no-fail-fast` is set, and this recipe used to stop at
# the first non-zero status, so one red hid every later binary. Each `cargo test`
# passes `--no-fail-fast` (cargo's flag, before `--`; libtest already runs every
# test inside one binary). A red invocation is recorded and the list continues.
# The shell exits non-zero only after that, so the receipt below is recorded
# only when every invocation passed. A build failure still stops the sweep:
# later binaries cannot run without the binary under test.
tmux-ci:
	@set -u; \
	unset TMUX TMUX_PANE; \
	test_agent_doc_bin="$(CARGO_TARGET_DIR_ABS)/debug/agent-doc"; \
	if ! $(CARGO_CLEAN_ENV) $(CARGO_CMD) build --bin agent-doc --quiet; then \
		echo "tmux-ci: build failed; remaining binaries were not run" >&2; \
		exit 1; \
	fi; \
	AGENT_DOC_BIN="$$test_agent_doc_bin" python3 scripts/tmux-ci-sweep cargo --test-threads "$(TMUX_TEST_THREADS)" -- $(CARGO_CLEAN_ENV) $(CARGO_CMD)
	@AGENT_DOC_TMUX_CI_SUCCEEDED=1 python3 scripts/dev-check.py record-tmux-ci

# Workspace rustfmt gate (`#fmtcigate`). One `cargo fmt --all` cleared the
# existing drift; this check fails `make check` (and CI) if it returns.
fmt-check:
	@$(CARGO_CLEAN_ENV) $(CARGO_CMD) fmt --all --check

# Lint every workspace member (`#clippyworkspacegap`). The workspace has no
# `default-members`, so a bare `cargo clippy` selects only the root agent-doc
# package: the other members' lib targets were linted only as its dependencies,
# and their tests, examples, and benches, plus members the root does not depend
# on, were linted only by `check-fast` when affected. `--workspace` makes the
# authoritative gate lint them all. Clippy runs rustc in check mode, so it
# cannot reuse TEST_BUILD's artifacts; it shares the target dir and the
# `--workspace` member selection instead.
clippy:
	@$(CARGO_CLEAN_ENV) $(CARGO_CMD) clippy --quiet --workspace --all-targets --all-features -- -D warnings

# Verify the complete release projection and every agent-doc crate's privacy.
version-sync:
	@python3 scripts/agent-doc-dev verify-release-version

dev-harness-test: $(VSCODE_NODE_LOCK)
	@python3 scripts/agent-doc-dev self-test
	@if command -v xvfb-run >/dev/null 2>&1; then \
		cd editors/jetbrains && xvfb-run -a ./gradlew $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain -q -I gradle/show-failed-tests.init.gradle test; \
	else \
		cd editors/jetbrains && ./gradlew $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain -q -I gradle/show-failed-tests.init.gradle test; \
	fi
	@cd editors/vscode && npm test
	@cd editors/vscode && npm run test:package

# Every release records coverage, tests both supported plugins, and executes
# their shipped native forwarders together through a real controller.
# The README.md and editors/PARITY.md parity tables, generated from
# editors/plugin-parity.tsv (`python3 scripts/check_editor_parity.py --write`).
# Needs no build, so `check` and the CI lint job run it on every change.
editor-parity-docs:
	@python3 scripts/check_editor_parity.py --self-test
	@python3 scripts/check_editor_parity.py --check-docs

editor-parity: dev-harness-test cross-editor-simworld editor-conformance
	@python3 scripts/check_editor_parity.py --self-test
	@python3 scripts/check_editor_parity.py

# `#jbshrinkrestarts`: the JetBrains per-keystroke native-boundary latency gate.
# Builds the local-install profile, then times the plugin's keystroke path
# against that library. Pass JETBRAINS_BENCH_BASELINE=<report.json> to gate a
# rule move (exit 1 on a keystroke regression); JETBRAINS_BENCH_OUT keeps this
# run's report; AGENT_DOC_BENCH_FIXTURE types into a copied document instead
# of the synthetic ~120 KB one.
JETBRAINS_BENCH_BIN_DIR ?= $(CURDIR)/target/$(LOCAL_INSTALL_PROFILE)
jetbrains-keystroke-bench:
	$(LOCAL_CARGO_ENV) $(CARGO_CMD) build --profile "$(LOCAL_INSTALL_PROFILE)" --bin agent-doc --lib
	@cd editors/jetbrains && AGENT_DOC_BENCH_BIN_DIR="$(JETBRAINS_BENCH_BIN_DIR)" \
		AGENT_DOC_BENCH_OUT="$(JETBRAINS_BENCH_OUT)" AGENT_DOC_BENCH_BASELINE="$(JETBRAINS_BENCH_BASELINE)" \
		./gradlew $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain -q -I benchmark/keystroke-latency.init.gradle.kts runKeystrokeLatencyBenchmark

# The classic ZIP (242-261.*) and the one modular ZIP (262-263.*) share one
# Marketplace plugin ID, so both disjoint compatibility ranges and the modular
# role/sandbox contract are release gates.
jetbrains-classic-check:
	@cd editors/jetbrains && ./gradlew $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain verifyClassicArtifact

# The modular ZIP is compiled against 262 and serves 262 through 263.*.
# `verifyPlugin` runs the plugin verifier against both ends of that range (IU
# `platformVersion` and `upperPlatformVersion`), so the 263 IDE's binary
# compatibility with the 262-compiled bytes is a gate. The gate is
# compatibility-level: the Marketplace-level run (plain `gradle verifyPlugin`)
# also fails on API-status findings such as internal API usage.
jetbrains-262-check:
	@cd editors/jetbrains-262 && gradle $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain -PverifierFailureLevel=compatibility test buildPlugin verifySplitArtifact verifySplitModeSandboxes verifyPlugin

# The same modular sources and tests on the 263 platform. This builds no
# package: the release ships only the 262-compiled modular ZIP, so this target
# runs `test` alone and leaves build/distributions untouched.
jetbrains-263-check:
	@set -e; \
	upper=$$(sed -n 's/^upperPlatformVersion *= *//p' editors/jetbrains-262/gradle.properties | tr -d '[:space:]'); \
	test -n "$$upper" || { echo "editors/jetbrains-262/gradle.properties has no upperPlatformVersion" >&2; exit 1; }; \
	cd editors/jetbrains-262 && gradle $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain \
		-PplatformVersion="$$upper" test

# Bump JB plugin patch versions (when their sources changed) and build all zips.
# `#installgenskew`: the bump goes through check_plugin_versions.py so it also
# records `pluginSourceDigest`. A bare `sed` bump left the digest stale, and the
# next install then bumped AGAIN after the binary had been built, shipping plugin
# 0.2.443 beside a binary that expected 0.2.442 (plugin_generation_mismatch).
bump-plugin:
	@python3 scripts/check_plugin_versions.py --bump JetBrains
	@cd editors/jetbrains && \
	new=$$(grep '^pluginVersion' gradle.properties | sed 's/.*= *//'); \
	./gradlew $(AGENT_DOC_GRADLE_FLAGS) buildPlugin signPlugin && \
	ls -1 build/distributions/agent-doc-jetbrains-$$new*.zip

bump-plugin-262:
	@python3 scripts/check_plugin_versions.py --bump "JetBrains 262"
	@cd editors/jetbrains-262 && \
	new=$$(grep '^pluginVersion' gradle.properties | sed 's/.*= *//'); \
	gradle $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain buildPlugin verifySplitArtifact && \
	ls -1 build/distributions/agent-doc-jetbrains-262-$$new.zip

# `#installgenskew`: the binary embeds the JetBrains generation it expects
# (agent-doc-reliable-sync-io/build.rs reads gradle.properties), so any bump
# must land BEFORE the binary builds. install-editor-plugins bumps again only if
# sources changed in between, which this makes a no-op.
editor-generation-bump:
	@if agent-doc plugin list 2>/dev/null | grep -q '^jetbrains'; then \
		python3 scripts/check_plugin_versions.py --bump JetBrains || exit 1; \
		python3 scripts/check_plugin_versions.py --bump "JetBrains 262" || exit 1; \
	fi

# Check staged changes and committed history since each target's last package
# generation. This catches a same-version plugin behavior commit even when the
# normal check runs after that commit, while ignoring unrelated unstaged work.
plugin-version-check:
	@python3 scripts/check_plugin_versions.py --self-test
	@python3 scripts/check_plugin_versions.py

# Every tracked `*.py` must parse under pyproject's `requires-python` floor (gh #117).
# A 3.12-only construct (PEP 701 f-string expressions) lands green on a 3.12+
# runner and breaks `make check` for every pre-3.12 developer, so this runs first
# and refuses those constructs on any interpreter. Offline, no network.
python-compat-check:
	@python3 scripts/check_python_compat.py --self-test
	@python3 scripts/check_python_compat.py

# Refusal-path regressions for the artifact purge executor (`#lzartifactpurgeexec`).
# Offline only: the self-test never contacts the Actions API and never deletes.
# The live dry run needs `gh` auth, so it stays an explicit operator invocation
# (`python3 scripts/purge-actions-artifacts.py`).
artifact-purge-check:
	@python3 scripts/purge-actions-artifacts.py --self-test

# Offline refusal-path coverage for the immutable JetBrains 262 preview manifest.
preview-artifact-check:
	@python3 scripts/verify_jetbrains_preview.py --self-test

# Verify separately downloaded backend and Client/Gateway copies plus live GitHub
# release/PR provenance before running the GH #218 Remote Dev acceptance matrix.
verify-jetbrains-262-preview:
	@test -n "$(BACKEND_ZIP)" || (echo "ERROR: BACKEND_ZIP is required" >&2 && exit 1)
	@test -n "$(CLIENT_GATEWAY_ZIP)" || (echo "ERROR: CLIENT_GATEWAY_ZIP is required" >&2 && exit 1)
	@python3 scripts/verify_jetbrains_preview.py --backend "$(BACKEND_ZIP)" --client-gateway "$(CLIENT_GATEWAY_ZIP)"

# PyPI storage headroom + limit-request status, unauthenticated (`#pypislim`).
# Reads per-file sizes from the PEP 691 simple index, NOT `pypi.org/pypi/<name>/json`
# (which has served a stale CDN view listing deleted releases) and NOT the
# authenticated `/manage/project/` settings page (PyPI gates it behind a password
# re-confirmation, which is what used to stall this check on a human). Exits 1 only
# when a ceiling is actually in reach; an unreachable ceiling is never a reason to
# delete release history.
pypi-quota-check:
	@python3 scripts/pypi-quota-check.py

# Offline arithmetic + verdict thresholds for the check above. Part of `make check`;
# the live network read stays an explicit invocation (`make pypi-quota-check`).
pypi-quota-self-test:
	@python3 scripts/pypi-quota-check.py --self-test

# Fixture regressions for the Homebrew formula generator (GH #31). Offline: the
# Homebrew workflow feeds it the release's real SHA256SUMS on every tag.
# The VS Code remote smoke's helpers and step cascade (`#vscodecodersmoke`); offline,
# no workspace needed. The smoke itself runs on a Coder / Remote-SSH host.
vscode-remote-smoke-self-test:
	@python3 scripts/vscode-remote-smoke.py --self-test

homebrew-formula-self-test:
	@python3 scripts/bump-homebrew-formula.py --self-test

# Build + machine-check the Lean formal models under formal/ (including the
# wait-machine bound and captured-response closeout safety/completeness proofs).
# Skips gracefully when the Lean
# toolchain (lake) is not installed, so non-Lean environments / CI without elan
# are not blocked; when lake IS present the proofs must build clean.
lean:
	@if command -v lake >/dev/null 2>&1; then \
		for proj in formal/*/; do \
			if [ -f "$$proj/lakefile.toml" ] || [ -f "$$proj/lakefile.lean" ]; then \
				log=$$(mktemp "$${TMPDIR:-/tmp}/agent-doc-lean.XXXXXX.log"); \
				if ! ( cd "$$proj" && lake build ) >"$$log" 2>&1; then \
					echo "[lean] build failed: $$proj"; \
					cat "$$log"; \
					rm -f "$$log"; \
					exit 1; \
				fi; \
				rm -f "$$log"; \
			fi; \
		done; \
	else \
		echo "[lean] lake not found on PATH — skipping formal proof build (install elan/lean to verify formal/ proofs)"; \
	fi

# clippy + tests + deterministic simulator corpus + release harness + formal checks
#
# `audit-docs` belongs here, not only in `precommit` (#skillinstallstalemirror):
# the release process runs `make check`, so leaving the installed-surface audit
# out of it let 0.35.224 ship with harness runbooks several versions behind the
# binary while every version marker matched.
dev-check-self-test:
	@python3 scripts/dev-check.py self-test
	@python3 scripts/test-run-record self-test
	@python3 scripts/run-batched-tests --self-test
	@python3 scripts/tmux-ci-sweep --self-test

release-driver-self-test:
	@python3 scripts/release-driver.py --self-test

release-publication-self-test:
	@python3 scripts/verify-release-publication.py --self-test

target-stable-channel-self-test:
	@python3 scripts/target-stable-channel.py --self-test

installer-self-test:
	@python3 scripts/test-install-script.py

jetbrains-repository-self-test:
	@python3 scripts/jetbrains-custom-repository.py --self-test

# `#keepidesnappy`/`#buildcgroupidle`: prove the parse-time priority wrapper
# reaches recipes (cgroup isolation or the legacy fallback), and that
# AGENT_DOC_BUILD_PRIORITY=legacy/normal and explicit job overrides are honoured.
build-priority-self-test:
	@python3 scripts/build-priority.py --self-test

# `#testgitenvisolation`: run a fixture-shaped test (git init + git config in a
# tempdir) through plain `cargo test` -- NOT CARGO_CLEAN_ENV -- with GIT_DIR and
# GIT_WORK_TREE aimed at a sentinel repository, exactly as `git bisect run` from
# a linked worktree exports them. The sentinel's config must be byte-identical
# afterwards, and the runner must still cover every variable Git lists (older
# or newer Git may list a different set, so this is a superset check).
git-env-isolation-self-test:
	@expected="$$(git rev-parse --local-env-vars | sort | tr '\n' ' ')"; \
	runner="$$(sed -n 's/^ *"-u", "\(GIT_[A-Z_]*\)",$$/\1/p' .cargo/config.toml | sort | tr '\n' ' ')"; \
	make_list="$$(printf '%s\n' $(GIT_LOCAL_REPO_ENV) | sort | tr '\n' ' ')"; \
	if [ "$$runner" != "$$make_list" ]; then \
		echo "error: .cargo/config.toml runner [$$runner] != Makefile GIT_LOCAL_REPO_ENV [$$make_list] (#testgitenvisolation)" >&2; \
		exit 1; \
	fi; \
	for var in $$expected; do \
		case " $$runner" in *" $$var "*) ;; *) \
			echo "error: git rev-parse --local-env-vars lists $$var but the .cargo/config.toml runner does not remove it (#testgitenvisolation)" >&2; \
			exit 1;; \
		esac; \
	done; \
	sentinel="$$(mktemp -d "$${TMPDIR:-/tmp}/agent-doc-git-env-sentinel.XXXXXX")"; \
	$(CARGO_CLEAN_ENV) git init -q "$$sentinel/repo"; \
	before="$$(cksum < "$$sentinel/repo/.git/config")"; \
	GIT_DIR="$$sentinel/repo/.git" GIT_WORK_TREE="$$sentinel/repo" $(CARGO_CMD) test --quiet -p agent-doc-git-io --test inherited_git_env_isolation; \
	status=$$?; \
	after="$$(cksum < "$$sentinel/repo/.git/config")"; \
	rm -rf "$$sentinel"; \
	if [ $$status -ne 0 ] || [ "$$before" != "$$after" ]; then \
		if [ "$$before" != "$$after" ]; then changed=yes; else changed=no; fi; \
		echo "error: a test process inherited GIT_DIR aimed at a sentinel repository (test status=$$status, sentinel config rewritten=$$changed) (#testgitenvisolation)" >&2; \
		exit 1; \
	fi

# Report what a recipe actually runs under (read by build-priority-self-test).
build-priority-probe:
	@echo "priority=$(BUILD_PRIORITY_STATUS)"
	@echo "make_pid=$$PPID"
	@echo "recipe_nice=$$(python3 -c 'import os; print(os.getpriority(os.PRIO_PROCESS, 0))')"
	@echo "recipe_ionice=$$(ionice -p $$$$ 2>/dev/null || echo unavailable)"
	@echo "recipe_cpus=$$(python3 -c 'import os; print(",".join(map(str, sorted(os.sched_getaffinity(0)))) if hasattr(os, "sched_getaffinity") else "unavailable")')"
	@echo "recipe_cgroup=$$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null)"
	@echo "cpu_count=$(CPU_COUNT)"
	@echo "cargo_build_jobs=$$CARGO_BUILD_JOBS"
	@echo "nextest_test_threads=$$NEXTEST_TEST_THREADS"
	@echo "gradle_max_workers=$(GRADLE_MAX_WORKERS)"
	@echo "gradle_flags=$$AGENT_DOC_GRADLE_FLAGS"
	@echo "tla_workers=$$TLA_WORKERS"
	@echo "cargo_thp=$$($(BUILD_THP_OFF) sh -c 'sed -n "s/^THP_enabled:[[:space:]]*//p" /proc/$$$$/status' 2>/dev/null)"

# Fast edit-loop validation: helper checks plus Rust packages affected by the
# diff and their reverse-dependency closure. This is not a release proof.
check-fast: python-compat-check plugin-version-check artifact-purge-check preview-artifact-check pypi-quota-self-test homebrew-formula-self-test vscode-remote-smoke-self-test dev-check-self-test release-driver-self-test release-publication-self-test target-stable-channel-self-test installer-self-test jetbrains-repository-self-test build-priority-self-test git-env-isolation-self-test
	@$(CARGO_CLEAN_ENV) -u TMUX -u TMUX_PANE python3 scripts/dev-check.py run

check: fmt-check editor-parity-docs python-compat-check plugin-version-check artifact-purge-check preview-artifact-check pypi-quota-self-test homebrew-formula-self-test vscode-remote-smoke-self-test dev-check-self-test release-driver-self-test release-publication-self-test target-stable-channel-self-test installer-self-test jetbrains-repository-self-test build-priority-self-test git-env-isolation-self-test clippy test sim-medium sim-net version-sync audit-docs editor-parity jetbrains-classic-check jetbrains-262-check jetbrains-263-check python-bootstrap-test lean tla-runner-self-test tla
	@AGENT_DOC_FULL_CHECK_SUCCEEDED=1 python3 scripts/dev-check.py record-full-check

# Target-specific, so it reaches the `audit-docs` prerequisite of `check` only.
check: AUDIT_DOCS_FROM_TEST_BUILD := 1

# Audit generated instruction surfaces (skill, runbooks, OKF) against the binary.
# Inside `make check` it runs the binary the shared TEST_BUILD
# already produced; a bare `cargo run` resolved features without dev-dependencies
# and rebuilt the root crate's dependency chain (~100 units per core edit).
audit-docs:
	@if [ "$(AUDIT_DOCS_FROM_TEST_BUILD)" = 1 ]; then \
		$(TEST_BUILD) && "$(CARGO_TARGET_DIR_ABS)/debug/agent-doc" audit-docs; \
	else \
		$(CARGO_CMD) run --quiet -- audit-docs; \
	fi

# Translate the PlusCal concurrency model and check its TLA+ safety/liveness properties.
tla:
	@./scripts/run_tla.sh

# The TLC runner's own isolation (private java.io.tmpdir, jar snapshot) under a
# hostile JAVA_TOOL_OPTIONS. Needs java and the pinned jar, so `check` only.
tla-runner-self-test:
	@./scripts/run_tla.sh --self-test

# Coverage-guided fuzzing of untrusted input (`#netadv7`). Opt-in: needs a
# nightly toolchain and `cargo install cargo-fuzz`, so it is NOT part of
# `check`. `check` still exercises every target on stable: the
# `agent-doc-fuzz-harness` tests replay fuzz/corpus and fuzz/regressions
# through the same harness functions. New inputs go to a scratch corpus so the
# committed seed corpus stays small; promote a crasher by minimizing it
# (`cargo +nightly fuzz tmin`) into fuzz/regressions/<target>/ and adding a
# unit regression test beside the fix.
FUZZ_SECONDS ?= 60
FUZZ_TARGETS ?= ipc_wire markdown_patch frontmatter crdt_update crdt_edits
FUZZ_WORK ?= $(or $(TMPDIR),/tmp)/agent-doc-fuzz
fuzz:
	@set -e; \
	for target in $(FUZZ_TARGETS); do \
		mkdir -p "$(FUZZ_WORK)/$$target"; \
		echo "fuzz: $$target for $(FUZZ_SECONDS)s"; \
		$(CARGO_CMD) +nightly fuzz run -O $$target "$(FUZZ_WORK)/$$target" fuzz/corpus/$$target fuzz/regressions/$$target -- \
			-max_total_time=$(FUZZ_SECONDS) -timeout=10 -rss_limit_mb=2048 -max_len=16384; \
	done

# Pre-commit: clippy + test + audit-docs + plugin version check
precommit: check

# Emit Cargo's build-timing report for local bottleneck analysis.
timings:
	$(LOCAL_CARGO_ENV) $(CARGO_CMD) build --timings

# Fast local install: reusable incremental target dir + local release profile.
# Build first, then let the freshly-built binary atomically replace the installed
# executable. `cargo install --force` unlinks the old executable before persisting
# the new one, creating a short ENOENT window that can strand controller/supervisor
# execve handoffs.
# `#installbuildskew`: the binary and the cdylib are built by ONE cargo
# invocation, before either is installed. Two invocations each re-run build.rs,
# whose IPC build id is a digest of the working tree; a concurrent session
# editing the shared tree between them gave the binary 3d7dff.. and the cdylib
# c7a28f.. under one version (2026-09-29), and every editor handshake was then
# refused until the next install. `lib-install` also refuses that skew.
# `~/.cargo/bin/agent-doc` is the canonical machine/dogfood executable. Verify
# the atomic install byte-for-byte and keep every remaining install step on the
# freshly-built binary, never an older `agent-doc` resolved from PATH.
install: editor-generation-bump
	$(LOCAL_CARGO_ENV) $(CARGO_CMD) build --profile "$(LOCAL_INSTALL_PROFILE)" --target-dir "$(LOCAL_INSTALL_TARGET_DIR)" --bin agent-doc --lib
	@"$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" binary-install --source "$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc"
	@cmp -s "$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" "$(CARGO_INSTALL_BIN_DIR_ABS)/agent-doc" || { echo "installed agent-doc does not match the freshly built dogfood binary" >&2; exit 1; }
	@CARGO_TARGET_DIR="$(LOCAL_INSTALL_TARGET_DIR)" "$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" lib-install --profile "$(LOCAL_INSTALL_PROFILE)" --target-dir "$(CARGO_INSTALL_BIN_DIR_ABS)"
	@"$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" skill install --all
	@"$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" skill install --root . --all
	@"$(LOCAL_INSTALL_TARGET_DIR)/$(LOCAL_INSTALL_PROFILE)/agent-doc" skill hooks --fix --known-projects
	@$(MAKE) install-editor-plugins

# Pre-release parity install. NOT the dev-loop install -- use `make install`.
#
# `#installfulloom`: this builds `[profile.release]`, which is `lto = "fat"` +
# `codegen-units = 1` across a 144-crate workspace. Fat LTO collapses that into
# one enormous LLVM process, so peak memory is far higher than a normal build and
# repeated runs can OOM the machine (observed 2026-07-18: a session that called
# this ~10 times during iteration was killed with SIGKILL/137).
#
# `make install` builds `release-local` (lto = off, codegen-units = 256,
# incremental) and is the correct install for the edit -> install -> recycle
# loop. Reserve `install-full` for verifying pre-release parity, which is what
# the `release` target uses it for.
install-full: editor-generation-bump
	$(CARGO_CMD) build --release --target-dir "$(CARGO_TARGET_DIR_ABS)" --bin agent-doc --lib
	@"$(CARGO_TARGET_DIR_ABS)/release/agent-doc" binary-install --source "$(CARGO_TARGET_DIR_ABS)/release/agent-doc"
	@cmp -s "$(CARGO_TARGET_DIR_ABS)/release/agent-doc" "$(CARGO_INSTALL_BIN_DIR_ABS)/agent-doc" || { echo "installed agent-doc does not match the freshly built release binary" >&2; exit 1; }
	@CARGO_TARGET_DIR="$(CARGO_TARGET_DIR_ABS)" "$(CARGO_TARGET_DIR_ABS)/release/agent-doc" lib-install --profile release --target-dir "$(CARGO_INSTALL_BIN_DIR_ABS)"
	@"$(CARGO_TARGET_DIR_ABS)/release/agent-doc" skill install --all
	@"$(CARGO_TARGET_DIR_ABS)/release/agent-doc" skill install --root . --all
	@"$(CARGO_TARGET_DIR_ABS)/release/agent-doc" skill hooks --fix --known-projects
	@$(MAKE) install-editor-plugins
	@$(MAKE) cleanup-build-artifacts

# Keep every existing JetBrains and VS Code agent-doc package, and every managed
# Neovim/Vim/Emacs client install (the binary just installed carries those;
# EDITOR-API.md §4.1), on the source generation.
# `#jbversionbumpperbuild`: bump the JetBrains generation FIRST when its sources
# differ from the last packaged one, so a rebuild cannot ship distinct bytes under
# a version string that already shipped. Two 0.2.388 builds on 2026-09-20 did, and
# the running IDE then mapped an unlinked jar whose version claimed to be current.
# The bump is conditional, not per-invocation: an unchanged rebuild holds its
# version, so this adds no churn to a no-op `make install`.
# The native cdylib and editor package are separate install surfaces: updating
# only the former leaves running turns reporting the older package generation.
# The classic (242-261.*) and modular (262-263.*) packages are disjoint
# artifacts with one plugin ID. Build both before convergence so each target
# selects its range: a 262 IDE (Rider 2026.2) and a 263 IDE (IntelliJ IDEA
# 2026.3) both receive the one modular ZIP; never substitute another range.
install-editor-plugins:
	@if agent-doc plugin list 2>/dev/null | grep -q '^jetbrains'; then \
		python3 scripts/check_plugin_versions.py --bump JetBrains || exit 1; \
		( cd editors/jetbrains && ./gradlew $(AGENT_DOC_GRADLE_FLAGS) buildPlugin ) || { \
			echo "JetBrains classic plugin build failed. Its Gradle daemon is pinned to Temurin 21 (gradle/gradle-daemon-jvm.properties); check that Gradle can detect or download it. Refusing to install a stale package." >&2; \
			exit 1; \
		}; \
		if [ -f editors/jetbrains-262/gradle.properties ]; then \
			python3 scripts/check_plugin_versions.py --bump "JetBrains 262" || exit 1; \
			( cd editors/jetbrains-262 && gradle $(AGENT_DOC_GRADLE_FLAGS) --no-daemon --console=plain buildPlugin verifySplitArtifact ) || { \
				echo "JetBrains 262-263 modular plugin build failed. Refusing to install the classic package into a 262 or 263 IDE." >&2; \
				exit 1; \
			}; \
		else \
			echo "WARNING: this checkout has no editors/jetbrains-262 project; any build-262 or build-263 IDE target is refused rather than given the classic package." >&2; \
		fi; \
		agent-doc plugin install jetbrains --local --all-installed; \
	else \
		echo "No existing JetBrains agent-doc package; editor package sync skipped."; \
	fi
	@if agent-doc plugin list 2>/dev/null | grep -q '^vscode'; then \
		if [ -x editors/vscode/node_modules/.bin/vsce ] || command -v vsce >/dev/null 2>&1; then \
			( cd editors/vscode && npm run package ) || exit 1; \
			( cd editors/vscode && AGENT_DOC_VSIX="agent-doc-$$(node -p "require('./package.json').version").vsix" npm run test:package ) || { \
				echo "The VS Code package is missing its koffi FFI runtime (#vscodekoffivsix). Refusing to install a VSIX whose native library cannot load." >&2; \
				exit 1; \
			}; \
			agent-doc plugin install vscode --local; \
		else \
			echo "WARNING: vsce is not installed; VS Code package sync skipped. The installed VS Code agent-doc package stays on its previous generation. Run \`npm install\` in editors/vscode (or install @vscode/vsce globally), then re-run \`make install-editor-plugins\` to refresh it." >&2; \
		fi; \
	else \
		echo "No existing VS Code agent-doc package; editor package sync skipped."; \
	fi
	@for client in nvim vim emacs; do \
		if agent-doc plugin list 2>/dev/null | grep -q "^$$client "; then \
			agent-doc plugin update $$client || exit 1; \
		fi; \
	done

# A full release install leaves the executable, native library, and plugins in
# their installed destinations, so repo-owned compilation outputs are no longer
# required. Preserve Cargo's global dependency caches; opt out when another
# incremental build is imminent with AGENT_DOC_CLEAN_BUILD_ARTIFACTS=0.
cleanup-build-artifacts:
	@scripts/cleanup-build-artifacts.sh


# Remove the legacy full-suite pre-commit hook (works for both standalone repos and submodules)
install-hooks:
	@HOOK_DIR=$$(git rev-parse --git-dir)/hooks; \
	mkdir -p "$$HOOK_DIR"; \
	rm -f "$$HOOK_DIR/pre-commit"; \
	echo "Removed $$HOOK_DIR/pre-commit; run 'make check' explicitly after changes instead of relying on a git hook."

# Remove build artifacts
clean:
	$(CARGO_CMD) clean
	rm -f .bin/agent-doc

# Set up a Python venv for building and publishing the bootstrap wheel.
init-python: PY_VERSION = $(shell [ -f .python-version ] && \
	cat .python-version || echo "3.14")
init-python:
	@echo "Setting up Python $(PY_VERSION) venv..."
	@if command -v mise >/dev/null 2>&1; then \
		mise install; \
	fi
	uv venv .venv --python "$(PY_VERSION)" --no-project --clear --seed $(VENV_ARGS)
	uv pip install build twine
	@echo "Venv ready. Use 'make wheel' to build the universal bootstrap wheel."

python-bootstrap-test:
	@python3 -m unittest discover -s python/tests -v

# Build the native-free universal bootstrap wheel.
wheel: python-bootstrap-test
	rm -rf dist
	.venv/bin/python -m build --wheel

# Publish to PyPI
publish-pypi:
	@set +x; \
		token="$$(passage btak/PYPI_PUBLISH_TOKEN)" || { printf '%s\n' 'PYPI_PUBLISH_TOKEN lookup failed' >&2; exit 1; }; \
		test -n "$$token" || { printf '%s\n' 'PYPI_PUBLISH_TOKEN lookup returned empty' >&2; exit 1; }; \
		TWINE_USERNAME=__token__ TWINE_PASSWORD="$$token" .venv/bin/python -m twine upload --skip-existing dist/*

# agent-doc's Rust workspace is private; release binaries through GitHub and PyPI.
publish: publish-pypi
