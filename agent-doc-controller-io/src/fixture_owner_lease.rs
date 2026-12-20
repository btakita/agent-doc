//! `#fixtureownerlease`: a controller a test launched lives no longer than the
//! test process that owns it.
//!
//! A launched `agent-doc controller serve` is detached on purpose (`setsid`,
//! reparented to pid 1) so it outlives the CLI that launched it. Under a test
//! that meant nothing owned it. A test whose process died without unwinding (a
//! nextest timeout's `SIGTERM`/`SIGKILL`, an abort, a cancelled run) never
//! dropped its fixture, so the fixture's root was never removed and the root
//! incarnation check never fired. A supervisor in the fixture's private tmux
//! server kept the controller busy, so the idle exit for temporary roots never
//! fired either. Live counts reached 214 such controllers and 4.2 GB, and
//! handoff replacements of them kept serving for hours.
//!
//! The lease closes that gap. A controller launch the test policy admits (the
//! harness itself after it opted in, or a CLI a harness spawned with
//! `AGENT_DOC_TEST_CONTROLLER_LAUNCH_REASON`) passes the owning test process to
//! the controller as [`FIXTURE_OWNER_ENV`] = `<pid>:<starttime>`. The serve loop
//! checks the owner on its idle tick, and once that exact process (same pid and
//! same kernel start time, so a reused pid never extends a lease) is gone, the
//! controller stops through its ordinary shutdown path. The env is inherited,
//! so a handoff replacement the controller launches carries the same lease.
//!
//! Only test launches set the env. A production controller has no owner and is
//! never affected. Where the kernel start time cannot be read (no procfs), no
//! lease is recorded and no controller ever treats its owner as gone.

use std::fmt;

/// The test process that owns a launched controller, as `<pid>:<starttime>`.
pub const FIXTURE_OWNER_ENV: &str = "AGENT_DOC_TEST_FIXTURE_OWNER";

/// One exact process: its pid and the kernel's record of when it started
/// (`/proc/<pid>/stat` field 22, clock ticks since boot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixtureOwner {
    pub pid: u32,
    pub start_ticks: u64,
}

/// What an owner check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerLiveness {
    /// The exact owner process is still running.
    Alive,
    /// The owner exited (or is a zombie), or its pid now names a different
    /// process.
    Gone,
    /// The check cannot tell (no procfs): treated as alive.
    Unknown,
}

impl FixtureOwner {
    /// The owner process `pid`, when its start time is readable.
    pub fn of_pid(pid: u32) -> Option<Self> {
        let (state, start_ticks) = read_state_and_start(pid)?;
        (!is_exited_state(state)).then_some(Self { pid, start_ticks })
    }

    /// This process as an owner.
    pub fn current_process() -> Option<Self> {
        Self::of_pid(std::process::id())
    }

    /// Parse the [`FIXTURE_OWNER_ENV`] value.
    pub fn parse(raw: &str) -> Option<Self> {
        let (pid, start_ticks) = raw.trim().split_once(':')?;
        let pid = pid.parse::<u32>().ok().filter(|pid| *pid > 1)?;
        let start_ticks = start_ticks.parse::<u64>().ok()?;
        Some(Self { pid, start_ticks })
    }

    /// The owner this process inherited through [`FIXTURE_OWNER_ENV`].
    pub fn from_env() -> Option<Self> {
        std::env::var(FIXTURE_OWNER_ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }

    pub fn liveness(&self) -> OwnerLiveness {
        if !procfs_available() {
            return OwnerLiveness::Unknown;
        }
        owner_liveness_from_stat(self, read_state_and_start(self.pid))
    }
}

impl fmt::Display for FixtureOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.pid, self.start_ticks)
    }
}

/// The pure decision behind [`FixtureOwner::liveness`]: `observed` is the
/// owner pid's `(state, starttime)` now, or `None` when the pid has no
/// `/proc` entry.
pub fn owner_liveness_from_stat(
    owner: &FixtureOwner,
    observed: Option<(char, u64)>,
) -> OwnerLiveness {
    match observed {
        None => OwnerLiveness::Gone,
        Some((state, _)) if is_exited_state(state) => OwnerLiveness::Gone,
        Some((_, start_ticks)) if start_ticks != owner.start_ticks => OwnerLiveness::Gone,
        Some(_) => OwnerLiveness::Alive,
    }
}

fn is_exited_state(state: char) -> bool {
    matches!(state, 'Z' | 'X' | 'x')
}

fn procfs_available() -> bool {
    std::path::Path::new("/proc/self/stat").exists()
}

fn read_state_and_start(pid: u32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    agent_doc_fs::process_start::parse_proc_stat_state_and_start_ticks(&stat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_env_value_round_trips_and_rejects_malformed_owners() {
        let owner = FixtureOwner {
            pid: 4242,
            start_ticks: 987_654,
        };
        assert_eq!(FixtureOwner::parse(&owner.to_string()), Some(owner));
        for malformed in ["", "4242", ":5", "4242:", "x:5", "1:5", "0:5", "4242:-1"] {
            assert_eq!(FixtureOwner::parse(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn an_owner_is_gone_when_exited_a_zombie_or_its_pid_was_reused() {
        let owner = FixtureOwner {
            pid: 4242,
            start_ticks: 100,
        };
        assert_eq!(
            owner_liveness_from_stat(&owner, Some(('S', 100))),
            OwnerLiveness::Alive
        );
        assert_eq!(owner_liveness_from_stat(&owner, None), OwnerLiveness::Gone);
        assert_eq!(
            owner_liveness_from_stat(&owner, Some(('Z', 100))),
            OwnerLiveness::Gone
        );
        assert_eq!(
            owner_liveness_from_stat(&owner, Some(('S', 101))),
            OwnerLiveness::Gone,
            "a reused pid must not extend the lease"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_is_a_live_owner_and_an_exited_child_is_gone() {
        let me = FixtureOwner::current_process().expect("procfs start time");
        assert_eq!(me.liveness(), OwnerLiveness::Alive);

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let owner = FixtureOwner::of_pid(child.id()).expect("child start time");
        assert_eq!(owner.liveness(), OwnerLiveness::Alive);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(owner.liveness(), OwnerLiveness::Gone);
    }
}
