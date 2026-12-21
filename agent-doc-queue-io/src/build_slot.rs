//! `agent-doc build-slot -- <cmd...>` (`#buildconcurrencygate`): run a heavy
//! build or test command holding one of N machine-wide build slots.
//!
//! Slots are `flock(2)` files in a stable per-user directory
//! ([`default_slot_dir`]), so every worktree, coordinator session, and harness
//! on the machine shares one set. The kernel drops a lock when its descriptor
//! closes, so a slot is released when this process exits for any reason,
//! SIGKILL included. On Linux the child gets SIGTERM if this process dies
//! first, so a killed gate does not leave an unslotted build running. On
//! Linux the gate first moves itself into the idle build cgroup
//! (`#buildcgroupidle`, [`isolate_build_cgroup`]), so the command keeps every
//! core but yields to interactive work; without a systemd user manager the
//! child instead gets an affinity mask that reserves CPUs for interactive work.
//!
//! An in-process release is an explicit `LOCK_UN` (`LockedFile`), never just
//! a close: a close releases the lock only when no other descriptor shares the
//! open file description, and a `fork` on any thread shares every descriptor,
//! `O_CLOEXEC` ones included, until that child execs (`#buildslottestflake`).
//!
//! Waiting is FIFO through a gate lock: a blocked `flock` on `gate.lock` queues
//! waiters in the kernel, and only the gate holder polls the slots. `flock` has
//! no "any one of N" wait, so that single waiter's bounded poll is the narrow
//! imperative exception: this is an actorless one-shot CLI boundary with no
//! lifecycle graph to host an `Effect`. The poll also re-reads the load
//! average, which is how a load spike closes slots
//! ([`agent_doc_queue::build_slot::effective_build_slots`]).
//!
//! Sizing is pure and lives in `agent_doc_queue::build_slot`.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_queue::build_slot as policy;
use anyhow::{Context, Result, bail};

/// How often the gate holder re-checks the slots and the load average.
pub const BUILD_SLOT_POLL: Duration = Duration::from_secs(2);

/// Cores this process may use.
pub fn host_cores() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

/// The one-minute load average, when the host exposes one.
pub fn host_load1() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .as_deref()
        .and_then(policy::parse_loadavg)
}

/// `AGENT_DOC_BUILD_SLOTS`, validated.
pub fn configured_build_slots() -> Result<Option<NonZeroUsize>> {
    match std::env::var(policy::BUILD_SLOTS_ENV) {
        Ok(value) => policy::parse_build_slots(&value)
            .map(Some)
            .map_err(|err| anyhow::anyhow!("{}: {err}", policy::BUILD_SLOTS_ENV)),
        Err(_) => Ok(None),
    }
}

/// The host's base slot count: the seam a subagent dispatch pool
/// sizes from. An invalid override is ignored here (the `build-slot` command
/// reports it), so a caller never fails on it.
pub fn host_base_build_slots() -> NonZeroUsize {
    policy::base_build_slots(host_cores(), configured_build_slots().ok().flatten())
}

/// Slots open on this host right now (base scaled by the current load).
pub fn host_effective_build_slots() -> NonZeroUsize {
    policy::effective_build_slots(host_base_build_slots(), host_cores(), host_load1())
}

/// The shared slot directory: `AGENT_DOC_BUILD_SLOT_DIR`, else
/// `$XDG_RUNTIME_DIR/agent-doc/build-slots`, else
/// `/tmp/agent-doc-build-slots-<uid>`. It is deliberately not `TMPDIR`: a
/// harness may give each session its own `TMPDIR`, and slots must be shared.
pub fn default_slot_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(policy::BUILD_SLOT_DIR_ENV).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        let runtime = PathBuf::from(runtime);
        if runtime.is_dir() {
            return runtime.join("agent-doc").join("build-slots");
        }
    }
    #[cfg(unix)]
    let user = unsafe { libc::getuid() }.to_string();
    #[cfg(not(unix))]
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    PathBuf::from("/tmp").join(format!("agent-doc-build-slots-{user}"))
}

/// The slot directory and its lock files.
#[derive(Debug, Clone)]
pub struct SlotGate {
    dir: PathBuf,
}

/// A held `flock` that dropping releases with an explicit `LOCK_UN` before
/// the descriptor closes.
///
/// Closing a descriptor drops its `flock` only when it is the last descriptor
/// on the open file description. A `fork` anywhere in the process (another
/// thread's `Command::spawn`) copies every descriptor into the child until it
/// execs, so a close alone can leave the lock held by that child for the
/// fork-to-exec window. `LOCK_UN` through any descriptor releases the
/// description's lock at once, whoever else still holds a copy.
#[derive(Debug)]
struct LockedFile(File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// One held slot; dropping it releases the lock.
#[derive(Debug)]
pub struct HeldSlot {
    pub index: usize,
    pub of: usize,
    file: LockedFile,
}

impl HeldSlot {
    /// Record who holds the slot, for the wait message other commands print.
    pub fn record_holder(&mut self, holder: &str) {
        let file = &mut self.file.0;
        let _ = file.set_len(0);
        let _ = file.rewind();
        let _ = file.write_all(holder.as_bytes());
        let _ = file.flush();
    }
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open build slot lock {}", path.display()))
}

impl SlotGate {
    pub fn open(dir: &Path) -> Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(dir)
            .with_context(|| format!("create build slot directory {}", dir.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn slot_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("slot{index}"))
    }

    /// Take the first free slot among `1..=slots`, without waiting.
    pub fn try_acquire(&self, slots: NonZeroUsize) -> Result<Option<HeldSlot>> {
        for index in 1..=slots.get() {
            let file = open_lock(&self.slot_path(index))?;
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(HeldSlot {
                        index,
                        of: slots.get(),
                        file: LockedFile(file),
                    }));
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("lock build slot {index}"));
                }
            }
        }
        Ok(None)
    }

    /// What each slot's last holder recorded, for slots `1..=slots`.
    pub fn holders(&self, slots: NonZeroUsize) -> Vec<String> {
        (1..=slots.get())
            .map(|index| {
                let mut text = String::new();
                let _ = File::open(self.slot_path(index))
                    .and_then(|mut file| file.read_to_string(&mut text));
                let text = text.trim();
                format!("slot{index}: {}", if text.is_empty() { "?" } else { text })
            })
            .collect()
    }

    /// The FIFO gate in front of the slots. `Ok(None)` from the non-blocking
    /// attempt means another command is already queued ahead.
    fn gate(&self, block: bool) -> Result<Option<LockedFile>> {
        let file = open_lock(&self.dir.join("gate.lock"))?;
        if block {
            file.lock().context("lock build slot gate")?;
            return Ok(Some(LockedFile(file)));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(LockedFile(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err).context("lock build slot gate"),
        }
    }

    /// Wait (FIFO) for one of the `effective_build_slots` slots. `load` is
    /// re-read every poll; `pause` is the poll wait, injected so tests drive
    /// it without sleeping.
    pub fn acquire(
        &self,
        base: NonZeroUsize,
        cores: usize,
        mut load: impl FnMut() -> Option<f64>,
        mut pause: impl FnMut(),
        mut log: impl FnMut(&str),
    ) -> Result<HeldSlot> {
        let _gate = match self.gate(false)? {
            Some(gate) => gate,
            None => {
                log("another build is queued ahead; waiting for the build slot gate");
                self.gate(true)?.context("build slot gate")?
            }
        };
        let mut announced = false;
        loop {
            let slots = policy::effective_build_slots(base, cores, load());
            if let Some(held) = self.try_acquire(slots)? {
                return Ok(held);
            }
            if !announced {
                announced = true;
                let mut message = format!(
                    "all {} build slots are busy (base {base}, {cores} cores); waiting",
                    slots
                );
                for holder in self.holders(slots) {
                    message.push_str("\n  ");
                    message.push_str(&holder);
                }
                log(&message);
            }
            pause();
        }
    }
}

/// `agent-doc build-slot` options.
#[derive(Debug, Clone, Default)]
pub struct BuildSlotOptions {
    /// Explicit slot count (`--slots`); else `AGENT_DOC_BUILD_SLOTS`, else cores.
    pub slots: Option<NonZeroUsize>,
    /// Explicit slot directory (`--dir`); else [`default_slot_dir`].
    pub dir: Option<PathBuf>,
    /// Niceness increment for the command (0 leaves priority unchanged).
    pub nice: i32,
    pub command: Vec<OsString>,
}

fn log_line(message: &str) {
    eprintln!("[agent-doc build-slot] {message}");
}

fn display_command(command: &[OsString]) -> String {
    command
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

// Shared with scripts/build-priority.py, which also applies affinity for direct make.
#[cfg(target_os = "linux")]
const BUILD_AFFINITY_MANAGED_ENV: &str = "AGENT_DOC_BUILD_AFFINITY_MANAGED";

// `#buildcgroupidle`: shared with scripts/build-priority.py. A slice name must
// not contain `-`: systemd reads `a-b.slice` as a child of `a.slice`, and the
// idle weight would then rank the build only against its own siblings.
#[cfg(any(target_os = "linux", test))]
const BUILD_SLICE: &str = "agent_doc_build.slice";
#[cfg(target_os = "linux")]
const BUILD_SCOPE_PREFIX: &str = "agent-doc-build-";
#[cfg(target_os = "linux")]
const MEMORY_HIGH_ENV: &str = "AGENT_DOC_BUILD_MEMORY_HIGH";
#[cfg(target_os = "linux")]
const DEFAULT_MEMORY_HIGH: &str = "50%";
// `#buildthpoff`: shared with scripts/build-priority.py.
#[cfg(target_os = "linux")]
const BUILD_THP_ENV: &str = "AGENT_DOC_BUILD_THP";

#[cfg(any(target_os = "linux", test))]
/// True when a cgroup v2 path lies inside the idle build slice.
fn in_build_slice(path: &str) -> bool {
    format!("{path}/").contains(&format!("/{BUILD_SLICE}/"))
}

#[cfg(any(target_os = "linux", test))]
/// `50%` of `mem_total`, or an absolute size such as `96G`; None if invalid.
fn memory_high_bytes(spec: &str, mem_total: Option<u64>) -> Option<u64> {
    let spec = spec.trim();
    if let Some(percent) = spec.strip_suffix('%') {
        let percent: f64 = percent.parse().ok()?;
        if !(percent > 0.0 && percent <= 100.0) {
            return None;
        }
        return Some((mem_total? as f64 * percent / 100.0) as u64);
    }
    let (number, unit) = match spec.chars().last() {
        Some(last) if last.is_ascii_alphabetic() => {
            (&spec[..spec.len() - 1], last.to_ascii_uppercase())
        }
        _ => (spec, 'B'),
    };
    let scale: u64 = match unit {
        'B' => 1,
        'K' => 1 << 10,
        'M' => 1 << 20,
        'G' => 1 << 30,
        'T' => 1 << 40,
        _ => return None,
    };
    let value: f64 = number.parse().ok()?;
    let bytes = (value * scale as f64) as u64;
    (value > 0.0 && bytes > 0).then_some(bytes)
}

#[cfg(target_os = "linux")]
fn self_cgroup() -> Option<String> {
    std::fs::read_to_string("/proc/self/cgroup")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("0::").map(str::to_string))
}

#[cfg(target_os = "linux")]
fn mem_total_bytes() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kib| kib * 1024)
}

#[cfg(target_os = "linux")]
fn systemd_user_call(args: &[&str]) -> std::result::Result<(), String> {
    let output = std::process::Command::new("busctl")
        .args([
            "--user",
            "call",
            "--",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        ])
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// The online logical CPUs with their physical core and firmware ranking.
#[cfg(target_os = "linux")]
fn host_topology() -> Option<Vec<policy::LogicalCpu>> {
    let root = Path::new("/sys/devices/system/cpu");
    let online = policy::parse_cpu_list(&std::fs::read_to_string(root.join("online")).ok()?)?;
    let read = |cpu: usize, file: &str| {
        std::fs::read_to_string(root.join(format!("cpu{cpu}")).join(file))
            .ok()
            .map(|text| text.trim().to_string())
    };
    Some(
        online
            .into_iter()
            .map(|id| policy::LogicalCpu {
                id,
                core: read(id, "topology/thread_siblings_list").unwrap_or_else(|| id.to_string()),
                rank: [
                    "cpufreq/amd_pstate_prefcore_ranking",
                    "acpi_cppc/highest_perf",
                ]
                .iter()
                .find_map(|file| read(id, file)?.parse().ok())
                .unwrap_or(0),
            })
            .collect(),
    )
}

/// `#buildcpureserve`: (the CPUs the build slice may use, or empty for all;
/// the CPUs left to interactive work). An invalid
/// `AGENT_DOC_BUILD_RESERVE_CORES` keeps the default.
#[cfg(target_os = "linux")]
fn build_slice_cpus() -> (Vec<usize>, Vec<usize>) {
    let Some(cpus) = host_topology() else {
        return (Vec::new(), Vec::new());
    };
    let mut cores: Vec<&str> = cpus.iter().map(|cpu| cpu.core.as_str()).collect();
    cores.sort_unstable();
    cores.dedup();
    let reserve = std::env::var(policy::BUILD_RESERVE_CORES_ENV)
        .ok()
        .and_then(|value| policy::parse_reserved_cores(&value).ok())
        .unwrap_or_else(|| policy::default_reserved_cores(cores.len()));
    let allowed = policy::build_allowed_cpus(&cpus, reserve);
    let reserved = if allowed.is_empty() {
        Vec::new()
    } else {
        cpus.iter()
            .map(|cpu| cpu.id)
            .filter(|id| !allowed.contains(id))
            .collect()
    };
    (allowed, reserved)
}

/// `#buildcgroupidle`: move THIS process into a transient systemd user scope
/// inside the idle build slice (`CPUWeight=idle`, `MemoryHigh`), so the
/// command and everything it forks yield the CPU to every other cgroup under
/// contention and still use every idle core. A niceness ranks processes only
/// inside one cgroup, and systemd gives each tmux pane, terminal, and the
/// graphical session its own, so `nice` never lowered a build below them.
/// `Err` carries why isolation is unavailable (no systemd user manager, as in
/// a container); the caller then applies the legacy CPU reservation.
#[cfg(target_os = "linux")]
fn isolate_build_cgroup() -> std::result::Result<(String, Vec<usize>), String> {
    let before = self_cgroup().ok_or_else(|| "no cgroup v2".to_string())?;
    if in_build_slice(&before) {
        return Ok(("inherited".to_string(), Vec::new()));
    }
    let memory_high = memory_high_bytes(
        &std::env::var(MEMORY_HIGH_ENV).unwrap_or_else(|_| DEFAULT_MEMORY_HIGH.to_string()),
        mem_total_bytes(),
    );
    // 0 is systemd's CPUWeight=idle (cpu.idle=1).
    let mut props: Vec<String> = ["CPUWeight", "t", "0"].map(String::from).to_vec();
    if let Some(bytes) = memory_high {
        props.extend(["MemoryHigh".into(), "t".into(), bytes.to_string()]);
    }
    // `#buildcpureserve`: always sent, so an empty set clears an older
    // reservation on a live slice. It is one property of three-plus fields.
    let (allowed, reserved) = build_slice_cpus();
    let mask = policy::cpu_mask_bytes(&allowed);
    props.extend(["AllowedCPUs".into(), "ay".into(), mask.len().to_string()]);
    props.extend(mask.iter().map(u8::to_string));
    let count = (2 + usize::from(memory_high.is_some())).to_string();
    let props: Vec<&str> = props.iter().map(String::as_str).collect();
    let mut slice_args = vec![
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        BUILD_SLICE,
        "fail",
        &count,
    ];
    slice_args.extend(props.iter().copied());
    slice_args.push("0");
    if let Err(error) = systemd_user_call(&slice_args) {
        if !error.contains("already") {
            return Err(error);
        }
        // A live slice from another build: refresh its properties for this run.
        let mut refresh = vec!["SetUnitProperties", "sba(sv)", BUILD_SLICE, "true", &count];
        refresh.extend(props.iter().copied());
        let _ = systemd_user_call(&refresh);
    }
    let pid = std::process::id().to_string();
    let scope = format!("{BUILD_SCOPE_PREFIX}{pid}.scope");
    systemd_user_call(&[
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        &scope,
        "fail",
        "3",
        "PIDs",
        "au",
        "1",
        &pid,
        "Slice",
        "s",
        BUILD_SLICE,
        "Description",
        "s",
        "agent-doc build (#buildcgroupidle)",
        "0",
    ])?;
    // The manager migrates the PID while it runs the start job.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if self_cgroup().is_some_and(|path| in_build_slice(&path)) {
            let note = if reserved.is_empty() {
                String::new()
            } else {
                format!(
                    "; CPUs {} reserved for interactive work",
                    policy::format_cpu_list(&reserved)
                )
            };
            return Ok((format!("{BUILD_SLICE}/{scope}{note}"), reserved));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("the systemd user manager did not move the process".to_string())
}

#[cfg(target_os = "linux")]
fn current_affinity() -> std::io::Result<libc::cpu_set_t> {
    // SAFETY: the mask is initialized and large enough for the size passed.
    unsafe {
        let mut mask = std::mem::zeroed();
        if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut mask) == 0 {
            Ok(mask)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "linux")]
fn reserve_interactive_cpus(mask: libc::cpu_set_t) -> libc::cpu_set_t {
    // Keep this reservation in sync with scripts/build-priority.py. Choose
    // the lowest IDs in the inherited mask, which can be sparse in a cpuset.
    // SAFETY: both masks are initialized and the CPU indices are in bounds.
    unsafe {
        let count = libc::CPU_COUNT(&mask) as usize;
        let reserve = (count / 8).max(1).min(count.saturating_sub(1));
        let mut build_mask = mask;
        for cpu in (0..libc::CPU_SETSIZE as usize)
            .filter(|&cpu| libc::CPU_ISSET(cpu, &mask))
            .take(reserve)
        {
            libc::CPU_CLR(cpu, &mut build_mask);
        }
        build_mask
    }
}

/// `#buildcpureserve`: keep the command off `reserved` when the slice cannot.
///
/// systemd accepts `AllowedCPUs` on any slice, but the kernel enforces it only
/// when the user manager has the cpuset controller delegated. The 4-CPU
/// GitHub runner does not: on 2026-12-20 its slice reported CPUs 0-1 reserved
/// while the build ran on CPUs 0-3. When this process, already moved, can
/// still run on a reserved CPU, the child and its descendants are pinned off
/// them instead. Returns how the reservation holds: `None` when the cgroup
/// enforces it. Mirrors `enforce_reservation` in scripts/build-priority.py.
#[cfg(target_os = "linux")]
fn enforce_reservation(
    command: &mut std::process::Command,
    reserved: &[usize],
) -> Option<&'static str> {
    use std::os::unix::process::CommandExt;

    if reserved.is_empty() {
        return None;
    }
    let mask = match current_affinity() {
        Ok(mask) => mask,
        Err(_) => return Some("not enforced: the CPU affinity is unreadable"),
    };
    let mut target = mask;
    for &cpu in reserved
        .iter()
        .filter(|&&cpu| cpu < libc::CPU_SETSIZE as usize)
    {
        // SAFETY: the mask is initialized and the CPU index is in bounds.
        unsafe { libc::CPU_CLR(cpu, &mut target) };
    }
    // SAFETY: both masks are initialized.
    let (before, after) = unsafe { (libc::CPU_COUNT(&mask), libc::CPU_COUNT(&target)) };
    if after == before {
        return None;
    }
    if after == 0 {
        return Some("not enforced: the caller's CPU mask holds only reserved CPUs");
    }
    // SAFETY: only the forked child is pinned, before it can start threads or
    // subprocesses. The hook uses libc calls and a static warning.
    unsafe {
        command.pre_exec(move || {
            if libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &target) != 0 {
                let warning = b"[agent-doc build-slot] could not set child CPU affinity\n";
                libc::write(libc::STDERR_FILENO, warning.as_ptr().cast(), warning.len());
            }
            Ok(())
        });
    }
    Some("by CPU affinity: the cgroup does not enforce AllowedCPUs")
}

#[cfg(target_os = "linux")]
fn pin_build_child(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    let mask = match current_affinity() {
        Ok(mask) => reserve_interactive_cpus(mask),
        Err(error) => {
            log_line(&format!("could not read CPU affinity: {error}"));
            return;
        }
    };
    command.env(BUILD_AFFINITY_MANAGED_ENV, "1");
    // SAFETY: only the forked child is pinned, before it can start threads or
    // subprocesses. The hook uses libc calls and a static warning.
    unsafe {
        command.pre_exec(move || {
            if libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &mask) != 0 {
                let warning = b"[agent-doc build-slot] could not set child CPU affinity\n";
                libc::write(libc::STDERR_FILENO, warning.as_ptr().cast(), warning.len());
            }
            Ok(())
        });
    }
}

/// `#buildthpoff`: the command and every descendant run without transparent
/// huge pages. `PR_SET_THP_DISABLE` is inherited across `fork` and kept
/// across `execve`. With THP `enabled=always` and `defrag=defer+madvise`,
/// every failed huge-page fault wakes `kswapd`, which reclaims by global LRU:
/// on 2026-12-20 one `cargo test --no-run` made 17,709 of the host's 23,015
/// THP faults in a minute while `kswapd` pushed 4.1 GiB of the graphical
/// session's pages (the IDE's) into zram and the IDE took 352,262 major
/// faults. The gate itself keeps THP.
#[cfg(target_os = "linux")]
fn disable_build_child_thp(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl is async-signal-safe and runs in the forked child only.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) != 0 {
                let warning = b"[agent-doc build-slot] could not disable transparent huge pages\n";
                libc::write(libc::STDERR_FILENO, warning.as_ptr().cast(), warning.len());
            }
            Ok(())
        });
    }
}

/// Run `options.command` under a build slot and return its exit status.
pub fn run(options: BuildSlotOptions) -> Result<i32> {
    run_with_parent(options, std::env::var_os(policy::BUILD_SLOT_HELD_ENV))
}

/// [`run`] with the inherited `AGENT_DOC_BUILD_SLOT_HELD` value injected.
pub fn run_with_parent(options: BuildSlotOptions, parent: Option<OsString>) -> Result<i32> {
    let Some((program, args)) = options.command.split_first() else {
        bail!("build-slot needs a command: agent-doc build-slot -- <command...>");
    };
    let mut command = std::process::Command::new(program);
    command.args(args);
    // A nested `build-slot` (e.g. a Makefile recipe under a gated `make`)
    // already runs inside its parent's slot; waiting would deadlock at N=1.
    let mut _held = None;
    if let Some(parent) = parent {
        log_line(&format!(
            "running inside held slot {}: {}",
            parent.to_string_lossy(),
            display_command(&options.command)
        ));
    } else {
        let base = match options.slots {
            Some(slots) => slots,
            None => policy::base_build_slots(host_cores(), configured_build_slots()?),
        };
        let gate = SlotGate::open(&options.dir.clone().unwrap_or_else(default_slot_dir))?;
        let started = Instant::now();
        let mut held = gate.acquire(
            base,
            host_cores(),
            host_load1,
            || std::thread::sleep(BUILD_SLOT_POLL),
            log_line,
        )?;
        let shown = display_command(&options.command);
        let cwd = std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        held.record_holder(&format!("pid {} in {cwd}: {shown}", std::process::id()));
        log_line(&format!(
            "slot {}/{} acquired after {}s ({}): {shown}",
            held.index,
            held.of,
            started.elapsed().as_secs(),
            gate.dir().display()
        ));
        command.env(
            policy::BUILD_SLOT_HELD_ENV,
            format!("{}/{}", held.index, held.of),
        );
        _held = Some(held);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let nice = options.nice;
        // SAFETY: the hook runs in the forked child before exec and calls only
        // async-signal-safe libc functions.
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if nice != 0 {
                    libc::nice(nice);
                }
                Ok(())
            });
        }
    }
    #[cfg(target_os = "linux")]
    {
        let priority = std::env::var("AGENT_DOC_BUILD_PRIORITY").unwrap_or_default();
        let legacy_parent = std::env::var_os(BUILD_AFFINITY_MANAGED_ENV).as_deref()
            == Some(std::ffi::OsStr::new("1"));
        if priority != "normal" && std::env::var(BUILD_THP_ENV).as_deref() != Ok("keep") {
            disable_build_child_thp(&mut command);
        }
        if priority != "normal" && !legacy_parent {
            let isolated = if priority == "legacy" {
                Err("AGENT_DOC_BUILD_PRIORITY=legacy".to_string())
            } else {
                isolate_build_cgroup()
            };
            match isolated {
                Ok((cgroup, reserved)) => {
                    let how = enforce_reservation(&mut command, &reserved)
                        .map(|how| format!(" ({how})"))
                        .unwrap_or_default();
                    if cgroup != "inherited" {
                        log_line(&format!("running in idle build cgroup {cgroup}{how}"));
                    }
                }
                Err(reason) => {
                    if priority != "legacy" {
                        log_line(&format!(
                            "idle build cgroup unavailable ({reason}); reserving CPUs instead"
                        ));
                    }
                    pin_build_child(&mut command);
                }
            }
        }
    }
    let status = command
        .status()
        .with_context(|| format!("run {}", program.to_string_lossy()))?;
    // Make the handoff boundary explicit: the child has exited and the slot
    // is released before its status becomes observable to a successor.
    drop(_held);
    Ok(exit_code(status))
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn cpu_ids(mask: &libc::cpu_set_t) -> Vec<usize> {
        (0..libc::CPU_SETSIZE as usize)
            // SAFETY: the CPU index is within the mask.
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, mask) })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn memory_ceiling_is_a_share_of_ram_or_an_absolute_size() {
        assert_eq!(memory_high_bytes("50%", Some(1000)), Some(500));
        assert_eq!(memory_high_bytes("96G", None), Some(96 << 30));
        assert_eq!(memory_high_bytes("512m", None), Some(512 << 20));
        assert_eq!(memory_high_bytes("4096", None), Some(4096));
        for bad in ["", "0", "150%", "lots", "-1G", "5Q"] {
            assert_eq!(memory_high_bytes(bad, Some(1000)), None, "{bad:?}");
        }
        assert_eq!(memory_high_bytes("50%", None), None);
    }

    #[test]
    fn the_build_slice_is_recognized_and_never_nested_by_a_dash() {
        assert!(in_build_slice(&format!(
            "/user.slice/user-1000.slice/user@1000.service/{BUILD_SLICE}/agent-doc-build-7.scope"
        )));
        assert!(in_build_slice(&format!("/x/{BUILD_SLICE}")));
        assert!(!in_build_slice(
            "/user.slice/user-1000.slice/user@1000.service/tmux-spawn-1.scope"
        ));
        assert!(!in_build_slice("/x/not_agent_doc_build.slice/y"));
        assert!(!BUILD_SLICE.trim_end_matches(".slice").contains('-'));
    }

    #[test]
    fn reservation_uses_the_inherited_cpu_ids_and_keeps_at_least_one() {
        // SAFETY: a zeroed CPU mask is empty, and CPU 7 is in bounds.
        let mut mask = unsafe {
            let mut mask = std::mem::zeroed();
            libc::CPU_SET(7, &mut mask);
            mask
        };
        assert_eq!(cpu_ids(&reserve_interactive_cpus(mask)), [7]);

        let allowed: Vec<_> = (7..39).step_by(2).collect();
        for &cpu in &allowed {
            // SAFETY: all selected CPU IDs are below CPU_SETSIZE.
            unsafe { libc::CPU_SET(cpu, &mut mask) };
        }
        assert_eq!(cpu_ids(&reserve_interactive_cpus(mask)), allowed[2..]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn affinity_is_inherited_by_the_command_and_its_children() {
        let original = current_affinity().unwrap();
        let allowed = cpu_ids(&original);
        let reserve = (allowed.len() / 8).max(1).min(allowed.len() - 1);
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "cat /proc/$$/status /proc/self/status"]);
        pin_build_child(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let masks: Vec<Vec<usize>> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("Cpus_allowed_list:\t"))
            .map(|list| {
                list.split(',')
                    .flat_map(|ids| {
                        let (first, last) = ids.split_once('-').unwrap_or((ids, ids));
                        first.parse().unwrap()..=last.parse().unwrap()
                    })
                    .collect()
            })
            .collect();
        let expected = &allowed[reserve..];
        assert_eq!(masks, [expected, expected]);
        assert_eq!(cpu_ids(&current_affinity().unwrap()), allowed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unenforced_reservation_pins_the_command_off_the_reserved_cpus() {
        let allowed = cpu_ids(&current_affinity().unwrap());
        if allowed.len() < 2 {
            return;
        }
        let child_cpus = |reserved: &[usize]| {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "sed -n 's/^Cpus_allowed_list:\t//p' /proc/$$/status"]);
            let how = enforce_reservation(&mut command, reserved);
            let output = command.output().unwrap();
            assert!(output.status.success());
            let list = String::from_utf8(output.stdout).unwrap();
            (how, policy::parse_cpu_list(list.trim()).unwrap())
        };
        let (how, cpus) = child_cpus(&allowed[..1]);
        assert_eq!(
            how,
            Some("by CPU affinity: the cgroup does not enforce AllowedCPUs")
        );
        assert_eq!(cpus, allowed[1..]);
        // Reserved CPUs this process cannot run on are already enforced.
        let outside = (0..libc::CPU_SETSIZE as usize)
            .find(|cpu| !allowed.contains(cpu))
            .unwrap();
        assert_eq!(child_cpus(&[outside]), (None, allowed.clone()));
        assert_eq!(child_cpus(&[]), (None, allowed.clone()));
        let (how, cpus) = child_cpus(&allowed);
        assert!(how.is_some_and(|how| how.starts_with("not enforced")));
        assert_eq!(cpus, allowed);
        assert_eq!(cpu_ids(&current_affinity().unwrap()), allowed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_command_and_its_children_run_without_transparent_huge_pages() {
        let own_thp = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find(|line| line.starts_with("THP_enabled:"))
                .map(str::to_string)
        };
        let before = own_thp();
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "grep THP_enabled /proc/$$/status; sh -c 'grep THP_enabled /proc/$$/status'",
        ]);
        disable_build_child_thp(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout, "THP_enabled:\t0\nTHP_enabled:\t0\n");
        // The gate keeps its own setting.
        assert_eq!(own_thp(), before);
    }

    #[test]
    fn slots_are_exclusive_and_free_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let gate = SlotGate::open(dir.path()).unwrap();
        let first = gate.try_acquire(n(2)).unwrap().unwrap();
        let second = gate.try_acquire(n(2)).unwrap().unwrap();
        assert_eq!((first.index, second.index), (1, 2));
        assert!(gate.try_acquire(n(2)).unwrap().is_none());
        drop(first);
        assert_eq!(gate.try_acquire(n(2)).unwrap().unwrap().index, 1);
    }

    #[test]
    fn acquire_waits_until_a_slot_frees_and_names_the_holders() {
        let dir = tempfile::tempdir().unwrap();
        let gate = SlotGate::open(dir.path()).unwrap();
        let mut busy = gate.try_acquire(n(1)).unwrap().unwrap();
        busy.record_holder("pid 7 in /w: make check");
        let mut busy = Some(busy);
        let mut logs = Vec::new();
        let mut pauses = 0;
        let held = gate
            .acquire(
                n(1),
                32,
                || None,
                || {
                    pauses += 1;
                    busy.take();
                },
                |line| logs.push(line.to_string()),
            )
            .unwrap();
        assert_eq!((held.index, held.of, pauses), (1, 1, 1));
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].contains("all 1 build slots are busy"), "{logs:?}");
        assert!(
            logs[0].contains("slot1: pid 7 in /w: make check"),
            "{logs:?}"
        );
    }

    #[test]
    fn load_above_cores_closes_slots_until_it_falls() {
        let dir = tempfile::tempdir().unwrap();
        let gate = SlotGate::open(dir.path()).unwrap();
        // Slot 1 is busy; base 4 would admit slot 2, but load 100 on 32 cores
        // leaves one slot, so the command waits until the load falls.
        let _busy = gate.try_acquire(n(1)).unwrap().unwrap();
        let mut loads = vec![Some(20.0), Some(100.0)];
        let mut logs = Vec::new();
        let held = gate
            .acquire(
                n(4),
                32,
                || loads.pop().flatten(),
                || {},
                |line| logs.push(line.to_string()),
            )
            .unwrap();
        assert_eq!((held.index, held.of), (2, 4));
        assert!(logs[0].contains("all 1 build slots are busy"), "{logs:?}");
    }

    #[test]
    fn run_propagates_the_exit_status_and_marks_the_slot_held() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("held");
        let script = format!(
            "printf %s \"${}\" > '{}'; exit 7",
            policy::BUILD_SLOT_HELD_ENV,
            marker.display()
        );
        let options = BuildSlotOptions {
            slots: Some(n(1)),
            dir: Some(dir.path().join("slots")),
            nice: 0,
            command: vec!["sh".into(), "-c".into(), script.into()],
        };
        let code = run_with_parent(options.clone(), None).unwrap();
        assert_eq!(code, 7);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "1/1");
        // The slot was released on return.
        let gate = SlotGate::open(&dir.path().join("slots")).unwrap();
        let busy = gate.try_acquire(n(1)).unwrap().unwrap();
        // A nested gate runs inside its parent's slot instead of waiting on it.
        let code = run_with_parent(options, Some("1/1".into())).unwrap();
        assert_eq!(code, 7);
        drop(busy);
    }

    /// A forked child parked between `fork` and `exec`: it holds a copy of
    /// every descriptor this process had open at the fork, `O_CLOEXEC` ones
    /// included, exactly as a sibling test thread's `Command::spawn` does
    /// until its child execs. Dropping it releases and reaps the child.
    #[cfg(target_os = "linux")]
    struct ForkedDescriptorHolder {
        pid: libc::pid_t,
        release: libc::c_int,
    }

    #[cfg(target_os = "linux")]
    impl ForkedDescriptorHolder {
        fn park() -> Self {
            let mut fds = [0; 2];
            // O_CLOEXEC keeps the pipe out of sibling threads' exec'd
            // children. Another test's parked child still inherits the write
            // end, so the release is an explicit byte, never EOF.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                // Child: only async-signal-safe calls between fork and _exit.
                unsafe {
                    libc::close(fds[1]);
                    let mut byte = 0u8;
                    while libc::read(fds[0], (&mut byte as *mut u8).cast(), 1) < 0 {}
                    libc::_exit(0);
                }
            }
            unsafe { libc::close(fds[0]) };
            Self {
                pid,
                release: fds[1],
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ForkedDescriptorHolder {
        fn drop(&mut self) {
            unsafe {
                let byte = 1u8;
                libc::write(self.release, (&byte as *const u8).cast(), 1);
                libc::close(self.release);
                let mut status = 0;
                libc::waitpid(self.pid, &mut status, 0);
            }
        }
    }

    /// `#buildslottestflake`: closing a descriptor releases its `flock` only
    /// when no other descriptor shares the open file description, and a fork
    /// on any other thread shares it until that child execs. The slot must be
    /// free the moment its holder drops, whatever another thread forked.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_slot_is_free_while_a_forked_child_still_holds_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let gate = SlotGate::open(dir.path()).unwrap();
        let held = gate.try_acquire(n(1)).unwrap().unwrap();
        let holder = ForkedDescriptorHolder::park();
        drop(held);
        let retaken = gate.try_acquire(n(1)).unwrap().map(|slot| slot.index);
        drop(holder);
        assert_eq!(retaken, Some(1), "slot stayed locked by the forked copy");
    }

    /// The same interleaving for the FIFO gate: a forked copy of the gate
    /// descriptor must not make the next command report a phantom queue.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_gate_is_free_while_a_forked_child_still_holds_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let gate = SlotGate::open(dir.path()).unwrap();
        let entered = gate.gate(false).unwrap().unwrap();
        let holder = ForkedDescriptorHolder::park();
        drop(entered);
        let reentered = gate.gate(false).unwrap().is_some();
        drop(holder);
        assert!(reentered, "gate stayed locked by the forked copy");
    }

    /// `run` itself under the interleaving: a sibling forks while the command
    /// runs in its slot, and the slot is free as soon as `run` returns.
    #[cfg(target_os = "linux")]
    #[test]
    fn run_releases_its_slot_while_a_child_forked_during_the_command_lives() {
        let dir = tempfile::tempdir().unwrap();
        let slots = dir.path().join("slots");
        let started = dir.path().join("started");
        let proceed = dir.path().join("proceed");
        let script = format!(
            ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
            started.display(),
            proceed.display()
        );
        let options = BuildSlotOptions {
            slots: Some(n(1)),
            dir: Some(slots.clone()),
            nice: 0,
            command: vec!["sh".into(), "-c".into(), script.into()],
        };
        let runner = std::thread::spawn(move || run_with_parent(options, None));
        while !started.exists() {
            assert!(
                !runner.is_finished(),
                "run returned before its command started"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // The slot is held now; fork while it is, as a sibling test would.
        let holder = ForkedDescriptorHolder::park();
        std::fs::write(&proceed, "").unwrap();
        assert_eq!(runner.join().unwrap().unwrap(), 0);
        let retaken = SlotGate::open(&slots)
            .unwrap()
            .try_acquire(n(1))
            .unwrap()
            .map(|slot| slot.index);
        drop(holder);
        assert_eq!(retaken, Some(1), "run left its slot to the forked copy");
    }

    #[test]
    fn an_empty_command_is_refused() {
        let err = run_with_parent(BuildSlotOptions::default(), None).unwrap_err();
        assert!(format!("{err}").contains("agent-doc build-slot -- <command...>"));
    }
}
