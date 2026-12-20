//! Build concurrency for subagent queues (`#buildconcurrencygate`).
//!
//! On 2026-11-05 a `subagents` queue dispatched 20 workers whose concurrent
//! `make check` runs drove the load average to ~100 on 32 cores: wall-clock
//! test flakes, a 12.3 s IDE start past the plugin's 10 s kill, and Lazily
//! actor timeouts that failed a closeout. The coordinator had to improvise a
//! flock script. agent-doc owns the gate instead:
//!
//! * **Heavy verification** runs through `agent-doc build-slot -- <cmd...>`,
//!   which holds one of [`effective_build_slots`] machine-wide slots. The
//!   worker brief names that command ([`SUBAGENT_BUILD_SLOT_RULE`]).
//!
//! Dispatch pacing (how many workers run at once) belongs to the dispatch
//! pool, which reads the host slot count through
//! `agent_doc_queue_io::build_slot::host_base_build_slots`.
//!
//! Everything here is pure: cores and load are injected, so the sizing is
//! tested without reading the host.

use std::num::NonZeroUsize;

/// One build slot per this many cores. A Cargo build or nextest run already
/// uses every core it is given, so a slot is a whole build, not a thread.
pub const CORES_PER_BUILD_SLOT: usize = 8;

/// Environment override for the slot count (`AGENT_DOC_BUILD_SLOTS=N`).
pub const BUILD_SLOTS_ENV: &str = "AGENT_DOC_BUILD_SLOTS";

/// Environment override for the shared slot directory.
pub const BUILD_SLOT_DIR_ENV: &str = "AGENT_DOC_BUILD_SLOT_DIR";

/// Set for a command running under a slot, so a nested `build-slot` runs it
/// directly instead of waiting on the slot its own parent holds.
pub const BUILD_SLOT_HELD_ENV: &str = "AGENT_DOC_BUILD_SLOT_HELD";

/// The coordinator rule every worker brief restates.
#[macro_export]
macro_rules! subagent_build_slot_rule {
    () => {
        "Build concurrency: sibling workers share this machine's cores, so run every heavy \
         build or test command (`cargo build`/`test`/`nextest`/`clippy`, `make check`) as \
         `agent-doc build-slot -- <command...>`. It waits for a free machine-wide build slot \
         and returns the command's exit status."
    };
}

/// The build-slot rule (`subagent_build_slot_rule!`).
pub const SUBAGENT_BUILD_SLOT_RULE: &str = subagent_build_slot_rule!();

/// Slots the machine's cores support, or the configured count.
pub fn base_build_slots(cores: usize, configured: Option<NonZeroUsize>) -> NonZeroUsize {
    configured.unwrap_or_else(|| {
        NonZeroUsize::new(cores / CORES_PER_BUILD_SLOT).unwrap_or(NonZeroUsize::MIN)
    })
}

/// Slots open right now: the base count, scaled down by `cores / load1` once
/// the one-minute load average exceeds the core count. Never below one, so a
/// load the gate does not control (another user's build) slows queued
/// commands down but never stops them.
pub fn effective_build_slots(base: NonZeroUsize, cores: usize, load1: Option<f64>) -> NonZeroUsize {
    let cores = cores.max(1) as f64;
    let Some(load) = load1.filter(|load| load.is_finite() && *load > cores) else {
        return base;
    };
    let scaled = (base.get() as f64 * cores / load).floor() as usize;
    NonZeroUsize::new(scaled.min(base.get())).unwrap_or(NonZeroUsize::MIN)
}

/// Parse a positive slot count (`--slots` / [`BUILD_SLOTS_ENV`]).
pub fn parse_build_slots(value: &str) -> Result<NonZeroUsize, String> {
    value.trim().parse::<NonZeroUsize>().map_err(|_| {
        format!(
            "expected a positive build slot count, got `{}`",
            value.trim()
        )
    })
}

/// The first field of `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

/// Environment override for the physical cores the idle build slice leaves
/// to interactive work (`AGENT_DOC_BUILD_RESERVE_CORES=N`, `0` disables).
pub const BUILD_RESERVE_CORES_ENV: &str = "AGENT_DOC_BUILD_RESERVE_CORES";

/// One logical CPU as the host topology describes it (`#buildcpureserve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalCpu {
    pub id: usize,
    /// Names the physical core: SMT siblings share it (Linux
    /// `topology/thread_siblings_list`).
    pub core: String,
    /// Firmware performance ranking, higher is preferred by the scheduler
    /// (`amd_pstate_prefcore_ranking`, `acpi_cppc/highest_perf`); 0 if unknown.
    pub rank: u64,
}

/// Physical cores kept free of builds by default: one per eight (minimum one
/// once there are two), the same share the legacy reservation uses.
pub fn default_reserved_cores(physical_cores: usize) -> usize {
    if physical_cores < 2 {
        0
    } else {
        (physical_cores / 8).max(1)
    }
}

/// Parse [`BUILD_RESERVE_CORES_ENV`]: a count of physical cores, `0` allowed.
pub fn parse_reserved_cores(value: &str) -> Result<usize, String> {
    value.trim().parse::<usize>().map_err(|_| {
        format!(
            "expected a number of physical cores to reserve, got `{}`",
            value.trim()
        )
    })
}

/// The CPUs the idle build slice may use (`#buildcpureserve`): every CPU
/// except the `reserve` physical cores the firmware ranks highest, each with
/// all of its SMT threads, so interactive work there shares neither a run
/// queue nor a core with a build. Ties go to the lowest CPU id. At least one
/// core always stays with the build. Empty means no reservation, which is
/// also what an empty `AllowedCPUs` means to systemd: every CPU.
pub fn build_allowed_cpus(cpus: &[LogicalCpu], reserve: usize) -> Vec<usize> {
    let mut cores: Vec<(u64, usize, &str)> = Vec::new();
    for cpu in cpus {
        match cores.iter_mut().find(|(_, _, core)| *core == cpu.core) {
            Some((rank, first, _)) => {
                *rank = (*rank).max(cpu.rank);
                *first = (*first).min(cpu.id);
            }
            None => cores.push((cpu.rank, cpu.id, cpu.core.as_str())),
        }
    }
    let reserve = reserve.min(cores.len().saturating_sub(1));
    if reserve == 0 {
        return Vec::new();
    }
    cores.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let reserved: Vec<&str> = cores[..reserve].iter().map(|(_, _, core)| *core).collect();
    let mut allowed: Vec<usize> = cpus
        .iter()
        .filter(|cpu| !reserved.contains(&cpu.core.as_str()))
        .map(|cpu| cpu.id)
        .collect();
    allowed.sort_unstable();
    allowed.dedup();
    allowed
}

/// Parse a kernel CPU list such as `0-8,10-24,26`; None when malformed.
pub fn parse_cpu_list(text: &str) -> Option<Vec<usize>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(Vec::new());
    }
    let mut ids = Vec::new();
    for part in text.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last): (usize, usize) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
        if first > last {
            return None;
        }
        ids.extend(first..=last);
    }
    Some(ids)
}

/// A CPU set as systemd's `AllowedCPUs` D-Bus value (`ay`): bit `n % 8` of
/// byte `n / 8` is CPU `n`.
pub fn cpu_mask_bytes(cpus: &[usize]) -> Vec<u8> {
    let mut bytes = vec![0u8; cpus.iter().max().map_or(0, |max| max / 8 + 1)];
    for &cpu in cpus {
        bytes[cpu / 8] |= 1 << (cpu % 8);
    }
    bytes
}

/// A CPU set in kernel list form (`0-8,10-24`).
pub fn format_cpu_list(cpus: &[usize]) -> String {
    let mut sorted = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts = Vec::new();
    let mut index = 0;
    while index < sorted.len() {
        let start = sorted[index];
        while index + 1 < sorted.len() && sorted[index + 1] == sorted[index] + 1 {
            index += 1;
        }
        let end = sorted[index];
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        index += 1;
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).unwrap()
    }

    #[test]
    fn base_slots_are_one_per_eight_cores_with_a_floor_of_one() {
        assert_eq!(base_build_slots(32, None), n(4));
        assert_eq!(base_build_slots(64, None), n(8));
        assert_eq!(base_build_slots(12, None), n(1));
        assert_eq!(base_build_slots(4, None), n(1));
        assert_eq!(base_build_slots(0, None), n(1));
        assert_eq!(base_build_slots(32, Some(n(2))), n(2));
    }

    #[test]
    fn load_above_cores_scales_slots_down_but_never_to_zero() {
        // The 2026-11-05 incident: load ~100 on 32 cores leaves one slot.
        assert_eq!(effective_build_slots(n(4), 32, Some(100.0)), n(1));
        assert_eq!(effective_build_slots(n(4), 32, Some(40.0)), n(3));
        assert_eq!(effective_build_slots(n(4), 32, Some(64.0)), n(2));
        assert_eq!(effective_build_slots(n(4), 32, Some(1000.0)), n(1));
        // At or below the core count the base stands.
        assert_eq!(effective_build_slots(n(4), 32, Some(32.0)), n(4));
        assert_eq!(effective_build_slots(n(4), 32, Some(3.5)), n(4));
        assert_eq!(effective_build_slots(n(4), 32, None), n(4));
        assert_eq!(effective_build_slots(n(4), 32, Some(f64::NAN)), n(4));
    }

    #[test]
    fn slot_counts_and_loadavg_parse() {
        assert_eq!(parse_build_slots(" 3 "), Ok(n(3)));
        assert!(parse_build_slots("0").unwrap_err().contains("positive"));
        assert!(parse_build_slots("x").is_err());
        assert_eq!(
            parse_loadavg("97.31 80.02 60.00 3/2000 12345\n"),
            Some(97.31)
        );
        assert_eq!(parse_loadavg(""), None);
    }

    /// The 2026-12-20 host: a 16-core, 32-thread Ryzen 9 9950X3D whose
    /// frequency CCD (cores 8-15) ranks above the V-cache CCD.
    fn ryzen_9950x3d() -> Vec<LogicalCpu> {
        let ranks = [
            191, 201, 196, 176, 186, 181, 171, 166, 226, 236, 221, 231, 216, 236, 206, 211,
        ];
        (0..32)
            .map(|id| LogicalCpu {
                id,
                core: format!("{},{}", id % 16, id % 16 + 16),
                rank: ranks[id % 16],
            })
            .collect()
    }

    #[test]
    fn reservation_takes_the_top_ranked_physical_cores_with_their_smt_threads() {
        let cpus = ryzen_9950x3d();
        assert_eq!(default_reserved_cores(16), 2);
        let allowed = build_allowed_cpus(&cpus, 2);
        // Cores 9 and 13 tie at the top rank; both SMT threads leave the build.
        assert_eq!(format_cpu_list(&allowed), "0-8,10-12,14-24,26-28,30-31");
        assert_eq!(
            format_cpu_list(&build_allowed_cpus(&cpus, 4)),
            "0-7,10,12,14-23,26,28,30-31"
        );
        assert_eq!(build_allowed_cpus(&cpus, 0), Vec::<usize>::new());
        // Never every core: the build keeps one.
        assert_eq!(format_cpu_list(&build_allowed_cpus(&cpus, 99)), "7,23");
    }

    #[test]
    fn an_unranked_host_reserves_the_lowest_cpu_ids() {
        let cpus: Vec<LogicalCpu> = (0..8)
            .map(|id| LogicalCpu {
                id,
                core: id.to_string(),
                rank: 0,
            })
            .collect();
        assert_eq!(default_reserved_cores(8), 1);
        assert_eq!(build_allowed_cpus(&cpus, 1), (1..8).collect::<Vec<_>>());
        assert_eq!(default_reserved_cores(1), 0);
        let single = &cpus[..1];
        assert_eq!(build_allowed_cpus(single, 1), Vec::<usize>::new());
    }

    #[test]
    fn cpu_lists_round_trip_and_encode_as_a_systemd_mask() {
        assert_eq!(parse_cpu_list("0-2,5\n"), Some(vec![0, 1, 2, 5]));
        assert_eq!(parse_cpu_list(""), Some(vec![]));
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(parse_cpu_list("x"), None);
        assert_eq!(format_cpu_list(&[5, 0, 1, 2, 7, 8]), "0-2,5,7-8");
        let allowed = build_allowed_cpus(&ryzen_9950x3d(), 2);
        assert_eq!(cpu_mask_bytes(&allowed), [255, 221, 255, 221]);
        assert_eq!(cpu_mask_bytes(&[]), Vec::<u8>::new());
        assert_eq!(parse_reserved_cores(" 0 "), Ok(0));
        assert!(parse_reserved_cores("-1").is_err());
    }

    #[test]
    fn the_brief_rule_names_the_exact_command() {
        assert!(SUBAGENT_BUILD_SLOT_RULE.contains("`agent-doc build-slot -- <command...>`"));
        assert!(SUBAGENT_BUILD_SLOT_RULE.contains("`make check`"));
    }
}
