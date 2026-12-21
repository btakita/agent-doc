#!/usr/bin/env python3
"""Run agent-doc's own builds and tests below interactive work (`#keepidesnappy`).

`make check` is a full Cargo build, nextest, three JetBrains Gradle builds, and
a parallel TLC sweep. With several worktrees checking at once (2026-10-15: ~11
concurrent checks, load average 115-427 on 32 cores) they inherited the nice
level of the tmux server that launched them -- `-4` on CachyOS, whose ananicy
rules class tmux as `Doc-View` -- while the IDE ran at `+9` (`Heavy_CPU`). The
builds out-ranked the editor the operator was typing into.

The Makefile calls this at parse time:

* `apply --pid <make pid>` first tries cgroup isolation (`#buildcgroupidle`):
  it moves the make process into a transient systemd user scope inside
  `agent_doc_build.slice`, a slice with `CPUWeight=idle` (`cpu.idle=1`) and a
  `MemoryHigh` ceiling. A niceness only ranks processes inside one cgroup, and
  systemd gives every tmux pane, terminal, and the graphical session its own
  cgroup, so `nice 19` never lowered a build below the editor in another
  cgroup; an idle cgroup does, and it yields only under contention, so the
  build still gets every idle core. Every recipe, compiler, test, and JVM make
  forks inherits the cgroup.
* When there is no systemd user manager (a Coder or other container, macOS,
  CI) or the move is refused, it falls back to the legacy throttle: it raises
  make to `--nice` (default 19) and the idle I/O class, and on Linux limits
  make and its descendants to the inherited CPU mask minus a reservation for
  interactive work. It only ever *lowers* priority, and every failure is
  reported in the status string and never fails the build. A build already
  isolated or restricted by an outer make or build-slot reuses that.
* `jobs --cpus N` sizes Cargo / nextest / Gradle / TLC parallelism. Under
  cgroup isolation the build keeps every core (`--isolated`); under the legacy
  throttle it takes only the cores that are actually free
  (`cpus - headroom - load1`), clamped between a floor that keeps progress and
  a ceiling that always leaves headroom.

`AGENT_DOC_BUILD_PRIORITY=low` (default) is cgroup isolation with the legacy
fallback, `legacy` forces the legacy throttle, and `normal` opts out. Tune with
`AGENT_DOC_BUILD_MEMORY_HIGH`, `BUILD_NICE`, `BUILD_IONICE_CLASS`,
`BUILD_JOBS`, `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, `GRADLE_MAX_WORKERS`,
`TLA_JOBS`, `TLA_WORKERS` (see docs/development/building.md).
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import List, Optional, Tuple

ROOT = Path(__file__).resolve().parent.parent
IONICE_IDLE = 3
BUILD_AFFINITY_MANAGED_ENV = "AGENT_DOC_BUILD_AFFINITY_MANAGED"
_IONICE_NAMES = {"none": 0, "realtime": 1, "best-effort": 2, "idle": 3}

# `#buildcgroupidle`: shared with agent-doc-queue-io's build-slot. A slice name
# must not contain `-`: systemd reads `a-b.slice` as a child of `a.slice`, and
# the idle weight would then rank the build only against its own siblings.
BUILD_SLICE = "agent_doc_build.slice"
BUILD_SCOPE_PREFIX = "agent-doc-build-"
MEMORY_HIGH_ENV = "AGENT_DOC_BUILD_MEMORY_HIGH"
DEFAULT_MEMORY_HIGH = "50%"
# `#buildcpureserve` / `#buildthpoff`: shared with agent-doc-queue's build_slot.
RESERVE_CORES_ENV = "AGENT_DOC_BUILD_RESERVE_CORES"
THP_ENV = "AGENT_DOC_BUILD_THP"
PR_SET_THP_DISABLE = 41
_CPU_ROOT = Path("/sys/devices/system/cpu")
_SYSTEMD = ("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager")


def read_nice(pid: int) -> Optional[int]:
    """Niceness of `pid`, or None when it is gone or unreadable."""
    try:
        return os.getpriority(os.PRIO_PROCESS, pid)
    except (OSError, AttributeError):
        return None


def read_ionice_class(pid: int) -> Optional[int]:
    """I/O scheduling class of `pid` (0 none, 1 realtime, 2 best-effort, 3 idle)."""
    tool = shutil.which("ionice")
    if tool is None:
        return None
    try:
        out = subprocess.run(
            [tool, "-p", str(pid)],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            universal_newlines=True,
            check=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError):
        return None
    head = out.strip().split(":", 1)[0].strip().lower()
    return _IONICE_NAMES.get(head)


def apply(pid: int, nice: int, ionice_class: int) -> str:
    """Lower `pid`'s CPU and I/O priority; return a one-line status, never raise."""
    parts = ["applied pid={}".format(pid)]
    before = read_nice(pid)
    if before is None:
        return "skipped pid={} reason=no_such_process".format(pid)
    target = max(before, min(nice, 19))
    if target == before:
        parts.append("nice={}(kept)".format(before))
    else:
        try:
            os.setpriority(os.PRIO_PROCESS, pid, target)
            parts.append("nice={}->{}".format(before, read_nice(pid)))
        except OSError as error:
            parts.append("nice={}(error:{})".format(before, error.errno))
    io_before = read_ionice_class(pid)
    if io_before is None:
        parts.append("ionice=unavailable")
    elif io_before in (ionice_class, IONICE_IDLE):
        # Already where requested, or already idle: never move a process out
        # of the idle class.
        parts.append("ionice={}(kept)".format(io_before))
    else:
        parts.append(_set_ionice(pid, io_before, ionice_class))
    return " ".join(parts)


def apply_build_priority(pid: int, nice: int, ionice_class: int, mode: str) -> str:
    """One status line for the Makefile: `cgroup=...` or the legacy fields.

    `low` tries cgroup isolation first. Under it the build keeps every core and
    the caller's CPU mask; nice and the idle I/O class still apply, since they
    cost nothing. A legacy-pinned outer build (affinity env set) stays legacy.
    """
    if mode == "low" and os.environ.get(BUILD_AFFINITY_MANAGED_ENV) != "1":
        memory_high = memory_high_bytes(os.environ.get(MEMORY_HIGH_ENV) or DEFAULT_MEMORY_HIGH, mem_total_bytes())
        moved, status = isolate_cgroup(pid, memory_high)
        if moved:
            return "{} {}".format(apply(pid, nice, ionice_class), status)
        return "{} {} {}".format(apply(pid, nice, ionice_class), apply_affinity(pid), status)
    return "{} {}".format(apply(pid, nice, ionice_class), apply_affinity(pid))


def build_cpus(allowed: set[int]) -> set[int]:
    """Keep the lowest eighth of available CPU IDs free, with a minimum of one."""
    # Match agent-doc-queue-io's build-slot policy and keep one CPU for the build.
    reserve = min(max(1, len(allowed) // 8), max(0, len(allowed) - 1))
    return set(sorted(allowed)[reserve:])


def apply_affinity(pid: int) -> str:
    if os.environ.get(BUILD_AFFINITY_MANAGED_ENV) == "1":
        return "affinity=inherited"
    try:
        allowed = os.sched_getaffinity(pid)
        cpus = build_cpus(allowed)
        if cpus != allowed:
            os.sched_setaffinity(pid, cpus)
    except AttributeError:
        return "affinity=unavailable"
    except OSError as error:
        return "affinity=error:{}".format(error.errno)
    return "affinity=managed"


def _set_ionice(pid: int, before: int, ionice_class: int) -> str:
    tool = shutil.which("ionice")
    if tool is None:
        return "ionice=unavailable"
    try:
        subprocess.run(
            [tool, "-c", str(ionice_class), "-p", str(pid)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
    except (OSError, subprocess.CalledProcessError):
        return "ionice={}(error)".format(before)
    return "ionice={}->{}".format(before, read_ionice_class(pid))


def cgroup_path(pid: int) -> Optional[str]:
    """The cgroup v2 path of `pid` (`0::<path>`), or None."""
    try:
        for line in Path("/proc/{}/cgroup".format(pid)).read_text().splitlines():
            if line.startswith("0::"):
                return line[3:]
    except OSError:
        return None
    return None


def in_build_slice(path: Optional[str]) -> bool:
    return path is not None and "/{}/".format(BUILD_SLICE) in path + "/"


def memory_high_bytes(spec: str, mem_total: Optional[int]) -> Optional[int]:
    """`50%` of MemTotal, or an absolute size such as `96G`; None if invalid."""
    spec = spec.strip()
    if spec.endswith("%"):
        try:
            percent = float(spec[:-1])
        except ValueError:
            return None
        if mem_total is None or not 0 < percent <= 100:
            return None
        return int(mem_total * percent / 100)
    units = {"": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}
    number, unit = spec, ""
    if spec[-1:].isalpha():
        number, unit = spec[:-1], spec[-1:].upper()
    try:
        value = int(float(number) * units[unit])
    except (ValueError, KeyError):
        return None
    return value if value > 0 else None


def mem_total_bytes() -> Optional[int]:
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                return int(line.split()[1]) * 1024
    except (OSError, ValueError, IndexError):
        return None
    return None


def parse_cpu_list(text: str) -> Optional[List[int]]:
    """A kernel CPU list such as `0-8,10-24,26`; None when malformed."""
    text = text.strip()
    if not text:
        return []
    ids: List[int] = []
    for part in text.split(","):
        first, _, last = part.partition("-")
        try:
            lo, hi = int(first), int(last or first)
        except ValueError:
            return None
        if lo > hi:
            return None
        ids.extend(range(lo, hi + 1))
    return ids


def format_cpu_list(cpus) -> str:
    ids = sorted(set(cpus))
    parts: List[str] = []
    i = 0
    while i < len(ids):
        j = i
        while j + 1 < len(ids) and ids[j + 1] == ids[j] + 1:
            j += 1
        parts.append(str(ids[i]) if i == j else "{}-{}".format(ids[i], ids[j]))
        i = j + 1
    return ",".join(parts)


def default_reserved_cores(physical_cores: int) -> int:
    """One physical core per eight (minimum one once there are two)."""
    return 0 if physical_cores < 2 else max(1, physical_cores // 8)


def build_allowed_cpus(cpus: List[Tuple[int, str, int]], reserve: int) -> List[int]:
    """`#buildcpureserve`: CPUs the build slice may use, from (id, core, rank).

    Every CPU except the `reserve` physical cores ranked highest, each with all
    of its SMT threads; ties go to the lowest CPU id, and the build keeps at
    least one core. Empty means no reservation (systemd: every CPU). Mirrors
    `agent_doc_queue::build_slot::build_allowed_cpus`.
    """
    cores = {}
    for cpu_id, core, rank in cpus:
        best, first = cores.get(core, (rank, cpu_id))
        cores[core] = (max(best, rank), min(first, cpu_id))
    reserve = min(reserve, max(0, len(cores) - 1))
    if reserve <= 0:
        return []
    ranked = sorted(cores.items(), key=lambda item: (-item[1][0], item[1][1]))
    reserved = {core for core, _ in ranked[:reserve]}
    return sorted({cpu_id for cpu_id, core, _ in cpus if core not in reserved})


def cpu_mask_bytes(cpus: List[int]) -> List[int]:
    """A CPU set as systemd's `AllowedCPUs` D-Bus value (`ay`)."""
    mask = [0] * ((max(cpus) // 8 + 1) if cpus else 0)
    for cpu in cpus:
        mask[cpu // 8] |= 1 << (cpu % 8)
    return mask


def host_topology() -> Optional[List[Tuple[int, str, int]]]:
    """(id, physical core, firmware rank) for every online CPU, or None."""
    try:
        online = parse_cpu_list((_CPU_ROOT / "online").read_text())
    except OSError:
        return None
    if online is None:
        return None

    def read(cpu: int, name: str) -> Optional[str]:
        try:
            return (_CPU_ROOT / "cpu{}".format(cpu) / name).read_text().strip()
        except OSError:
            return None

    out = []
    for cpu in online:
        rank = 0
        for name in ("cpufreq/amd_pstate_prefcore_ranking", "acpi_cppc/highest_perf"):
            value = read(cpu, name)
            if value is not None and value.isdigit():
                rank = int(value)
                break
        out.append((cpu, read(cpu, "topology/thread_siblings_list") or str(cpu), rank))
    return out


def build_slice_cpus() -> Tuple[List[int], List[int]]:
    """(CPUs the build slice may use or [] for all, CPUs left to interactive work)."""
    cpus = host_topology()
    if not cpus:
        return [], []
    reserve = default_reserved_cores(len({core for _, core, _ in cpus}))
    value = os.environ.get(RESERVE_CORES_ENV, "").strip()
    if value.isdigit():
        reserve = int(value)
    allowed = build_allowed_cpus(cpus, reserve)
    reserved = [cpu for cpu, _, _ in cpus if allowed and cpu not in allowed]
    return allowed, reserved


def exec_without_thp(command: List[str]) -> int:
    """`#buildthpoff`: exec `command` with transparent huge pages disabled.

    `PR_SET_THP_DISABLE` is inherited across fork and kept across execve, so
    every compiler, linker, and test binary below the command runs without
    THP. Only Linux has it; elsewhere, or with AGENT_DOC_BUILD_THP=keep, the
    command runs unchanged.
    """
    if sys.platform.startswith("linux") and os.environ.get(THP_ENV) != "keep":
        try:
            import ctypes

            ctypes.CDLL(None, use_errno=True).prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0)
        except (OSError, AttributeError):
            pass
    os.execvp(command[0], command)
    return 127


def _busctl(args: List[str]) -> Tuple[bool, str]:
    tool = shutil.which("busctl")
    if tool is None:
        return False, "busctl_unavailable"
    try:
        result = subprocess.run(
            [tool, "--user", "call", "--", *_SYSTEMD, *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            universal_newlines=True,
            timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return False, type(error).__name__
    return result.returncode == 0, (result.stderr or result.stdout).strip()


def enforce_reservation(pid: int, reserved: List[int]) -> str:
    """`#buildcpureserve`: keep `pid` off `reserved` when the slice cannot.

    systemd accepts `AllowedCPUs` on any slice but the kernel enforces it
    only when the user manager has the cpuset controller delegated. The
    4-CPU GitHub runner does not: on 2026-12-20 its slice reported
    `reserved_cpus=0-1` while the recipe ran on CPUs 0-3. There the moved
    process still runs on every CPU, so pin it, and everything it starts, off
    the reserved cores. Returns "" when the cgroup already enforces the
    reservation and `(affinity)` when the pin did it. Mirrors
    `agent_doc_queue_io::build_slot::enforce_reservation`.
    """
    if not reserved:
        return ""
    try:
        current = os.sched_getaffinity(pid)
        if not current & set(reserved):
            return ""
        target = current - set(reserved)
        if not target:
            return "(unenforced:caller_mask)"
        os.sched_setaffinity(pid, target)
    except AttributeError:
        return "(unenforced:no_affinity)"
    except OSError as error:
        return "(unenforced:error:{})".format(error.errno)
    return "(affinity)"


def isolate_cgroup(pid: int, memory_high: Optional[int]) -> Tuple[bool, str]:
    """Move `pid` into a scope in the idle build slice; (moved, status)."""
    if not sys.platform.startswith("linux"):
        return False, "cgroup=unavailable(platform)"
    before = cgroup_path(pid)
    if before is None:
        return False, "cgroup=unavailable(no_cgroup_v2)"
    if in_build_slice(before):
        return True, "cgroup=inherited"
    props = ["CPUWeight", "t", "0"]  # 0 is systemd's CPUWeight=idle (cpu.idle=1)
    if memory_high is not None:
        props += ["MemoryHigh", "t", str(memory_high)]
    # `#buildcpureserve`: always sent, so an empty set clears an older
    # reservation on a live slice.
    allowed, reserved = build_slice_cpus()
    mask = cpu_mask_bytes(allowed)
    props += ["AllowedCPUs", "ay", str(len(mask))] + [str(byte) for byte in mask]
    count = str(2 + (memory_high is not None))
    ok, detail = _busctl(
        ["StartTransientUnit", "ssa(sv)a(sa(sv))", BUILD_SLICE, "fail", count, *props, "0"]
    )
    if not ok:
        if "already" not in detail:
            return False, "cgroup=unavailable({})".format(detail.split(":")[0].replace(" ", "_")[:60])
        # A live slice from another build: refresh its properties for this run.
        _busctl(["SetUnitProperties", "sba(sv)", BUILD_SLICE, "true", count, *props])
    scope = "{}{}.scope".format(BUILD_SCOPE_PREFIX, pid)
    ok, detail = _busctl(
        [
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            scope,
            "fail",
            "3",
            "PIDs",
            "au",
            "1",
            str(pid),
            "Slice",
            "s",
            BUILD_SLICE,
            "Description",
            "s",
            "agent-doc build (#buildcgroupidle)",
            "0",
        ]
    )
    if not ok:
        return False, "cgroup=unavailable({})".format(detail.split(":")[0].replace(" ", "_")[:60])
    # The manager migrates the PID while it runs the start job.
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        if in_build_slice(cgroup_path(pid)):
            note = " reserved_cpus={}".format(format_cpu_list(reserved)) if reserved else ""
            return True, "cgroup={}/{}{}{}".format(BUILD_SLICE, scope, note, enforce_reservation(pid, reserved))
        time.sleep(0.05)
    return False, "cgroup=unavailable(not_moved)"


def plan_jobs(cpus: int, load1: float) -> Tuple[int, int, int]:
    """Return (jobs, floor, ceiling) for a machine with `cpus` cores at `load1`.

    Headroom of an eighth of the cores (at least one) is never handed to a
    build. Under load the build gets the cores that are actually idle, but
    never fewer than the floor (at least two) so a busy machine still makes
    progress -- the low nice level, not starvation, keeps it out of the way.
    """
    cpus = max(1, int(cpus))
    headroom = max(1, cpus // 8)
    ceiling = max(1, cpus - headroom)
    floor = min(ceiling, max(2, cpus // 8))
    free = cpus - headroom - int(round(max(0.0, load1)))
    return max(floor, min(ceiling, free)), floor, ceiling


def current_load1() -> float:
    try:
        return os.getloadavg()[0]
    except (OSError, AttributeError):
        return 0.0


# --- Self-test ---------------------------------------------------------------


def _expect(condition: bool, message: str, failures: List[str]) -> None:
    if not condition:
        failures.append(message)


def _probe_make(env_overrides: dict) -> dict:
    """Run the Makefile's `build-priority-probe` target and parse its report."""
    env = dict(os.environ)
    for key in (
        "AGENT_DOC_BUILD_PRIORITY",
        BUILD_AFFINITY_MANAGED_ENV,
        MEMORY_HIGH_ENV,
        RESERVE_CORES_ENV,
        THP_ENV,
        "BUILD_NICE",
        "BUILD_IONICE_CLASS",
        "BUILD_JOBS",
        "CARGO_BUILD_JOBS",
        "NEXTEST_TEST_THREADS",
        "GRADLE_MAX_WORKERS",
        "TLA_JOBS",
        "TLA_WORKERS",
        "MAKEFLAGS",
        "MAKELEVEL",
        "MFLAGS",
    ):
        env.pop(key, None)
    env.update(env_overrides)
    out = subprocess.run(
        ["make", "--no-print-directory", "-s", "-C", str(ROOT), "build-priority-probe"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        universal_newlines=True,
        env=env,
        check=True,
    ).stdout
    report = {}
    for line in out.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            report[key.strip()] = value.strip()
    return report


def self_test() -> int:
    failures: List[str] = []

    # Job sizing: idle machine keeps headroom, loaded machine drops to the floor.
    jobs, floor, ceiling = plan_jobs(32, 0.0)
    _expect((jobs, floor, ceiling) == (28, 4, 28), "idle 32-core plan {}".format((jobs, floor, ceiling)), failures)
    _expect(plan_jobs(32, 77.0)[0] == 4, "loaded 32-core machine must drop to the floor", failures)
    _expect(plan_jobs(32, 10.0)[0] == 18, "partially loaded 32-core machine gets the idle cores", failures)
    _expect(plan_jobs(1, 0.0)[0] == 1, "a single core still gets one job", failures)
    _expect(plan_jobs(4, 0.0)[0] == 3, "4 cores keep one core of headroom", failures)
    _expect(plan_jobs(4, 50.0)[0] == 2, "4 loaded cores keep two jobs of progress", failures)

    _expect(memory_high_bytes("50%", 1000) == 500, "a percentage is of MemTotal", failures)
    _expect(memory_high_bytes("96G", None) == 96 << 30, "an absolute size takes a unit", failures)
    _expect(memory_high_bytes("4096", None) == 4096, "a bare number is bytes", failures)
    for bad in ("", "0", "150%", "lots", "-1G"):
        _expect(memory_high_bytes(bad, 1000) is None, "invalid memory ceiling {!r}".format(bad), failures)
    _expect(memory_high_bytes("50%", None) is None, "a percentage needs MemTotal", failures)
    _expect(in_build_slice("/user.slice/u@1000.service/{}/agent-doc-build-7.scope".format(BUILD_SLICE)), "scope in slice", failures)
    _expect(not in_build_slice("/user.slice/u@1000.service/tmux-spawn-x.scope"), "a tmux pane is not the build slice", failures)
    _expect(not in_build_slice(None), "no cgroup is not the build slice", failures)
    _expect("-" not in BUILD_SLICE[: -len(".slice")], "a dash would nest the slice under another slice", failures)

    # `#buildcpureserve`: the 2026-12-20 9950X3D (frequency CCD ranks first).
    ranks = [191, 201, 196, 176, 186, 181, 171, 166, 226, 236, 221, 231, 216, 236, 206, 211]
    x3d = [(cpu, "{},{}".format(cpu % 16, cpu % 16 + 16), ranks[cpu % 16]) for cpu in range(32)]
    _expect(default_reserved_cores(16) == 2, "16 physical cores reserve two", failures)
    _expect(
        format_cpu_list(build_allowed_cpus(x3d, 2)) == "0-8,10-12,14-24,26-28,30-31",
        "reserve the top-ranked cores with their SMT threads: {}".format(build_allowed_cpus(x3d, 2)),
        failures,
    )
    _expect(format_cpu_list(build_allowed_cpus(x3d, 99)) == "7,23", "the build keeps one core", failures)
    _expect(build_allowed_cpus(x3d, 0) == [], "zero clears the reservation", failures)
    flat = [(cpu, str(cpu), 0) for cpu in range(8)]
    _expect(build_allowed_cpus(flat, 1) == list(range(1, 8)), "unranked hosts reserve the lowest id", failures)
    _expect(cpu_mask_bytes(build_allowed_cpus(x3d, 2)) == [255, 221, 255, 221], "AllowedCPUs ay mask", failures)
    _expect(parse_cpu_list("0-2,5\n") == [0, 1, 2, 5] and parse_cpu_list("3-1") is None, "cpu list parse", failures)
    if hasattr(os, "sched_getaffinity") and len(os.sched_getaffinity(0)) > 1:
        # `#buildcpureserve`: a cgroup without the cpuset controller leaves the
        # moved process on every CPU; the reservation then falls to affinity.
        mask = os.sched_getaffinity(0)
        child = subprocess.Popen(["sleep", "30"])
        try:
            first = min(mask)
            status = enforce_reservation(child.pid, [first])
            _expect(
                status == "(affinity)" and os.sched_getaffinity(child.pid) == mask - {first},
                "an unenforced reservation pins the process off the reserved CPUs: {}".format(status),
                failures,
            )
            _expect(enforce_reservation(child.pid, [first]) == "", "an enforced reservation is left alone", failures)
            _expect(
                enforce_reservation(child.pid, sorted(mask)) == "(unenforced:caller_mask)",
                "a reservation never empties the CPU set",
                failures,
            )
        finally:
            child.kill()
            child.wait()
    if sys.platform.startswith("linux") and os.path.exists("/proc/self/status"):
        out = subprocess.run(
            [sys.executable, str(Path(__file__).resolve()), "thp-off", "--", "sh", "-c", "grep THP_enabled /proc/$$/status"],
            stdout=subprocess.PIPE,
            universal_newlines=True,
            env=dict(os.environ, **{THP_ENV: ""}),
        ).stdout
        _expect(out.split() == ["THP_enabled:", "0"], "thp-off must disable THP for the command: {!r}".format(out), failures)

    _expect(build_cpus({7}) == {7}, "a single CPU stays available to the build", failures)
    sparse = set(range(7, 39, 2))
    _expect(build_cpus(sparse) == sparse - {7, 9}, "reserve only inherited CPU IDs", failures)

    # apply(): lowers a child's priority and never raises it back.
    own = read_nice(os.getpid())
    child = subprocess.Popen(["sleep", "30"])
    try:
        status = apply(child.pid, 19, IONICE_IDLE)
        _expect(read_nice(child.pid) == 19, "apply must leave the child at nice 19 ({})".format(status), failures)
        io_class = read_ionice_class(child.pid)
        if io_class is not None:
            _expect(io_class == IONICE_IDLE, "apply must move the child to idle I/O ({})".format(status), failures)
        status = apply(child.pid, 5, IONICE_IDLE)
        _expect(read_nice(child.pid) == 19, "apply must never raise priority ({})".format(status), failures)
        _expect("(kept)" in status, "a no-op apply reports kept: {}".format(status), failures)
    finally:
        child.kill()
        child.wait()
    _expect(apply(2 ** 22 + 7, 19, IONICE_IDLE).startswith("skipped"), "a vanished pid is skipped", failures)

    # Makefile wiring: the default lowers make itself, and every recipe inherits it.
    if shutil.which("make") is not None:
        report = _probe_make({})
        _expect(report.get("priority", "").startswith("applied"), "default make must apply: {}".format(report), failures)
        _expect(
            "pid={}".format(report.get("make_pid")) in report.get("priority", ""),
            "apply must target the make process itself: {}".format(report),
            failures,
        )
        _expect(report.get("recipe_nice") == "19", "a recipe must run at nice 19: {}".format(report), failures)
        # The status line is the only discriminating proof when this self-test
        # already runs at nice 19 (as it does under `make check`, whose own make
        # was lowered first): a recipe inherits 19 then whether or not the
        # probe's make applied anything.
        _expect(
            re.search(r"\bnice=(?:-?\d+->19|19\(kept\))", report.get("priority", "")) is not None,
            "apply must report the make process at nice 19: {}".format(report),
            failures,
        )
        if own == 19:
            print("build-priority self-test: note: caller already at nice 19; recipe-nice checks rely on the apply status")
        io_class = report.get("recipe_ionice", "")
        if io_class not in ("", "unavailable"):
            _expect(io_class.startswith("idle"), "a recipe must run in the idle I/O class: {}".format(report), failures)
        for key in ("cargo_build_jobs", "nextest_test_threads", "gradle_max_workers", "tla_workers"):
            _expect(report.get(key, "").isdigit(), "{} must be exported as a number: {}".format(key, report), failures)
        _expect(
            "--priority=low" in report.get("gradle_flags", ""),
            "Gradle must run a low-priority daemon: {}".format(report),
            failures,
        )
        if sys.platform.startswith("linux") and os.environ.get(THP_ENV) != "keep":
            _expect(report.get("cargo_thp") == "0", "Cargo must run without THP (#buildthpoff): {}".format(report), failures)

        # `#buildcgroupidle`: with a systemd user manager the default isolates
        # make in the idle build slice and keeps every core; without one it
        # falls back to the legacy throttle, which the `legacy` probe below
        # always checks.
        isolated = re.search(r"\bcgroup=(?:inherited|{}/)".format(re.escape(BUILD_SLICE)), report.get("priority", ""))
        if isolated:
            _expect(
                in_build_slice(report.get("recipe_cgroup")),
                "an isolated make's recipe must run in {}: {}".format(BUILD_SLICE, report),
                failures,
            )
            _expect(
                report.get("cargo_build_jobs") == str(report.get("cpu_count")),
                "an isolated build uses every core of the build slice: {}".format(report),
                failures,
            )
        else:
            _expect(
                "cgroup=unavailable" in report.get("priority", ""),
                "the default reports why it fell back: {}".format(report),
                failures,
            )
        if hasattr(os, "sched_getaffinity"):
            allowed = os.sched_getaffinity(0)
            restricted = ",".join(map(str, sorted(build_cpus(allowed))))
            inherited = ",".join(map(str, sorted(allowed)))
            # `#buildcpureserve`: an isolated recipe runs on the slice's CPUs,
            # every CPU but the cores left to interactive work, whether the
            # cgroup's cpuset or the `(affinity)` fallback enforces it.
            slice_cpus = sorted(set(build_slice_cpus()[0]) & allowed) or sorted(allowed)
            sliced = ",".join(map(str, slice_cpus))
            _expect(
                report.get("recipe_cpus") == (sliced if isolated else restricted),
                "a recipe must run on the {} CPU set: {}".format("build slice's" if isolated else "restricted", report),
                failures,
            )
            legacy = _probe_make({"AGENT_DOC_BUILD_PRIORITY": "legacy"})
            _expect(
                "cgroup=" not in legacy.get("priority", "") and legacy.get("recipe_cpus") == restricted,
                "legacy must restrict the CPU set without cgroup isolation: {}".format(legacy),
                failures,
            )
            _expect(legacy.get("recipe_nice") == "19", "legacy recipes run at nice 19: {}".format(legacy), failures)
            nested = _probe_make({BUILD_AFFINITY_MANAGED_ENV: "1"})
            _expect(
                "affinity=inherited" in nested.get("priority", "") and nested.get("recipe_cpus") == inherited,
                "an already-managed build must reuse its inherited CPU set: {}".format(nested),
                failures,
            )

        report = _probe_make({"AGENT_DOC_BUILD_PRIORITY": "normal"})
        _expect(report.get("priority") == "disabled", "normal must not touch priority: {}".format(report), failures)
        if hasattr(os, "sched_getaffinity"):
            _expect(report.get("recipe_cpus") == inherited, "normal must keep the caller's CPU set", failures)
        _expect(
            report.get("recipe_nice") == str(own),
            "normal must leave recipes at the caller's nice {}: {}".format(own, report),
            failures,
        )
        _expect(
            "--priority=low" not in report.get("gradle_flags", ""),
            "normal must not request a low-priority Gradle daemon: {}".format(report),
            failures,
        )

        report = _probe_make({"CARGO_BUILD_JOBS": "3", "GRADLE_MAX_WORKERS": "2"})
        _expect(report.get("cargo_build_jobs") == "3", "an explicit CARGO_BUILD_JOBS wins: {}".format(report), failures)
        _expect(report.get("gradle_max_workers") == "2", "an explicit GRADLE_MAX_WORKERS wins: {}".format(report), failures)

    if failures:
        for failure in failures:
            print("build-priority self-test FAILED: " + failure, file=sys.stderr)
        return 1
    print("build-priority self-test: ok")
    return 0


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--self-test", action="store_true", help="run the wiring and sizing regressions")
    sub = parser.add_subparsers(dest="command")
    apply_parser = sub.add_parser("apply", help="lower a process's CPU and I/O priority")
    apply_parser.add_argument("--pid", type=int, required=True)
    apply_parser.add_argument("--nice", type=int, default=19)
    apply_parser.add_argument("--ionice-class", type=int, default=IONICE_IDLE)
    apply_parser.add_argument("--mode", choices=("low", "legacy"), default="low")
    thp_parser = sub.add_parser("thp-off", help="exec a command with transparent huge pages disabled")
    thp_parser.add_argument("argv", nargs=argparse.REMAINDER)
    jobs_parser = sub.add_parser("jobs", help="print a parallelism level that leaves headroom")
    jobs_parser.add_argument("--cpus", type=int, default=os.cpu_count() or 4)
    jobs_parser.add_argument("--load", type=float, default=None)
    jobs_parser.add_argument("--isolated", action="store_true", help="the build runs in the idle build cgroup: use every core")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()
    if args.command == "apply":
        print(apply_build_priority(args.pid, args.nice, args.ionice_class, args.mode))
        return 0
    if args.command == "thp-off":
        argv = args.argv[1:] if args.argv[:1] == ["--"] else args.argv
        if not argv:
            parser.error("thp-off needs a command")
        return exec_without_thp(argv)
    if args.command == "jobs":
        if args.isolated:
            print(max(1, args.cpus))
            return 0
        load = current_load1() if args.load is None else args.load
        print(plan_jobs(args.cpus, load)[0])
        return 0
    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
