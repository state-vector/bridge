//! BR#24530 — the per-workspace memory fence and the admission cap derived
//! from it. Ray's directive (2026-12-01): a task that cannot complete due to
//! resources must SAY SO and escalate — not die silently to the global OOM
//! killer. Three owners, one module:
//!
//! 1. The ceiling: the gateway launches every bridge-worker systemd unit
//!    with `MemoryMax` (+ `OOMPolicy=continue`), so an oversized build is
//!    killed INSIDE the session by the memcg OOM killer — the agent sees the
//!    failure, the worker survives to write its terminal receipt — instead
//!    of the whole session tree vanishing as a preferred global victim
//!    (workers run oom_score_adj=200 by design).
//! 2. The named cause: the worker reads its own cgroup's `memory.events`
//!    (oom/oom_kill counters) around the run; a delta is KERNEL evidence of
//!    the fence firing, stamped as the typed `resource` cause on the outcome
//!    (never prose-derived), so the hub can route the release to a typed
//!    resource wait instead of plain todo churn.
//! 3. The derived admission cap: capacity = f(host RAM + swap, ceiling), not
//!    a flat operator guess — a host cannot admit 19 concurrent 8-GiB
//!    builders (the 2026-12-01 receipt: 5 OOM kills, capacity 20/19).

use super::DispatchConfig;

/// Default per-workspace ceiling: 8 GiB (the card's "start ~6-8GiB for
/// small-tier builders"). Overridable per host (config field
/// `session_memory_ceiling_mb` / env `BRIDGE_SESSION_MEMORY_CEILING_MB`) so
/// a beefy builder host can raise it without a code change.
pub const DEFAULT_SESSION_CEILING_MB: u64 = 8 * 1024;

pub fn session_ceiling_bytes(cfg: &DispatchConfig) -> u64 {
    let mb = cfg
        .session_memory_ceiling_mb
        .unwrap_or(DEFAULT_SESSION_CEILING_MB)
        .max(64);
    mb.saturating_mul(1024).saturating_mul(1024)
}

/// Host memory as one probe (/proc/meminfo). `None` off Linux or unreadable —
/// every caller then keeps the explicitly configured capacity unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostMemory {
    pub total_bytes: u64,
    pub swap_bytes: u64,
}

pub fn host_memory() -> Option<HostMemory> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&text)
}

/// `MemTotal:  32719296 kB` / `SwapTotal: 16777212 kB` → bytes.
pub fn parse_meminfo(text: &str) -> Option<HostMemory> {
    let mut total_kb: Option<u64> = None;
    let mut swap_kb: u64 = 0;
    for line in text.lines() {
        let (key, value) = match line.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let kb = value
            .trim()
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok());
        match key.trim() {
            "MemTotal" => total_kb = Some(kb.unwrap_or(0)),
            "SwapTotal" => swap_kb = kb.unwrap_or(0),
            _ => {}
        }
    }
    // zram counts: swap is real additional anonymous capacity (compressed),
    // and the incidents show it absorbing builder pressure (BR#24529).
    total_kb.map(|kb| HostMemory {
        total_bytes: kb.saturating_mul(1024),
        swap_bytes: swap_kb.saturating_mul(1024),
    })
}

/// BR#24530 — the memory-derived concurrent-builder count. Transparent
/// formula, unit-tested across RAM/swap shapes:
///   usable  = ram + swap − reserve, reserve = max(ram/4, 4 GiB)
///   builders = floor(usable / ceiling), at least 1
/// The reserve keeps the OS, hub and non-builder work funded (a host that
/// admits N builders must still run while all N peak). The m7g.2xlarge
/// receipt (32 GiB + 16 GiB zram, 8 GiB ceiling) lands at 5 — inside the
/// card's "~4-6" target, where the flat 19 let ten linkers duel for RAM.
pub fn memory_derived_builders(ram_total: u64, swap_total: u64, ceiling_bytes: u64) -> usize {
    const GIB: u64 = 1024 * 1024 * 1024;
    // A nonsensical zero ceiling never multiplies admission: the host admits
    // one builder and the config floor elsewhere refuses to arm MemoryMax=0.
    if ceiling_bytes == 0 {
        return 1;
    }
    let reserve = (ram_total / 4).max(4 * GIB);
    let usable = ram_total.saturating_sub(reserve).saturating_add(swap_total);
    ((usable / ceiling_bytes) as usize).max(1)
}

/// The effective session capacity: the memory-derived builder count is a
/// CEILING on the explicitly configured one (an operator's flat number still
/// caps admission, an old config upgrades without edits, and off-Linux
/// probes keep the configured value). Clamped to the hub's advertised range.
pub fn effective_session_capacity(cfg: &DispatchConfig) -> usize {
    let derived = host_memory()
        .map(|m| memory_derived_builders(m.total_bytes, m.swap_bytes, session_ceiling_bytes(cfg)));
    let capacity = match derived {
        Some(derived) => cfg.max_sessions.min(derived),
        None => cfg.max_sessions,
    };
    capacity.clamp(1, 64)
}

/// Advertised headroom facts (contracts ExecutorCapabilitiesSchema.memory,
/// additive). The hub's escalation ask cites these numbers; a multi-host
/// scheduler can match a resource wait against them (single-host today).
pub fn advertised_memory(cfg: &DispatchConfig) -> serde_json::Value {
    let memory = host_memory();
    serde_json::json!({
        "total_bytes": memory.map(|m| m.total_bytes).unwrap_or(0),
        "swap_bytes": memory.map(|m| m.swap_bytes).unwrap_or(0),
        "session_ceiling_bytes": session_ceiling_bytes(cfg),
    })
}

// ---------- the worker-side cgroup fence facts ----------

/// Parsed `memory.events` counters for the fence-evidence comparison.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryEvents {
    pub oom: u64,
    pub oom_kill: u64,
}

/// `oom 3\noom_kill 1\n…` (cgroup v2; unknown lines ignored).
pub fn parse_memory_events(text: &str) -> MemoryEvents {
    let mut events = MemoryEvents::default();
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("oom", value)) => events.oom = value.trim().parse().unwrap_or(0),
            Some(("oom_kill", value)) => events.oom_kill = value.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    events
}

/// The unit's own cgroup dir (from `/proc/self/cgroup`, `0::<path>` line)
/// joined onto the cgroup v2 mount — `None` when the shape is not ours.
pub fn unit_cgroup_dir(proc_cgroup: &str, mount: &std::path::Path) -> Option<std::path::PathBuf> {
    let relative = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .trim();
    if relative.is_empty() {
        return None;
    }
    Some(mount.join(relative.trim_start_matches('/')))
}

/// A fence observation: the enforced `memory.max` plus the `memory.events`
/// counters at one instant. `None` when the cgroup exposes no ceiling (the
/// fence was never armed) — a unit without MemoryMax must never produce a
/// named resource cause (misattribution).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryFence {
    pub max_bytes: Option<u64>,
    pub events: MemoryEvents,
}

/// `memory.max` → the enforced ceiling in bytes. `None` when the ceiling is
/// not armed (`"max"` — the global killer owns failures there, not a fence
/// we set) or the value is garbage: refuse to name what we did not enforce.
/// Deliberately NON-gated so the parse logic is type-checked and unit-tested
/// on every platform — logic hidden behind `#[cfg(target_os = "linux")]` is
/// invisible to dev-machine checks (the first CI run of BR#24530 caught a
/// type error here that no local gate could see).
pub fn parse_memory_max(text: &str) -> Option<u64> {
    match text.trim() {
        "max" => None,
        value => value.parse::<u64>().ok(),
    }
}

#[cfg(target_os = "linux")]
pub fn unit_memory_fence(cgroup_dir: &std::path::Path) -> Option<MemoryFence> {
    let max = std::fs::read_to_string(cgroup_dir.join("memory.max")).ok()?;
    let events =
        parse_memory_events(&std::fs::read_to_string(cgroup_dir.join("memory.events")).ok()?);
    Some(MemoryFence {
        max_bytes: Some(parse_memory_max(&max)?),
        events,
    })
}

/// Non-Linux (dev machines): cgroup v2 fences do not exist, so no worker can
/// observe one — the fence is never armed and never named.
#[cfg(not(target_os = "linux"))]
pub fn unit_memory_fence(_cgroup_dir: &std::path::Path) -> Option<MemoryFence> {
    None
}

/// The typed cause stamped when the kernel counters moved inside the fence.
/// Evidence is the exact delta plus the unit's ceiling — kernel facts, never
/// prose classification.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourceFenceEvidence {
    pub ceiling_bytes: u64,
    pub oom_before: u64,
    pub oom_after: u64,
    pub oom_kill_before: u64,
    pub oom_kill_after: u64,
    pub total_memory_bytes: Option<u64>,
}

pub fn fence_fired(before: &MemoryFence, after: &MemoryFence) -> bool {
    after.events.oom_kill > before.events.oom_kill || after.events.oom > before.events.oom
}

/// The one-line kernel evidence for the journal/UI surfaces (redaction-free:
/// counters and a ceiling, no secrets).
pub fn fence_evidence_line(evidence: &ResourceFenceEvidence) -> String {
    let unit = if evidence.total_memory_bytes.is_some() {
        " GiB host memory observed"
    } else {
        ""
    };
    format!(
        "memory fence: memcg oom {}→{} (oom_kill {}→{}) under MemoryMax {} bytes{}",
        evidence.oom_before,
        evidence.oom_after,
        evidence.oom_kill_before,
        evidence.oom_kill_after,
        evidence.ceiling_bytes,
        unit
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn meminfo_parses_ram_and_swap_in_bytes() {
        let host = parse_meminfo("MemTotal:       32719296 kB\nMemFree:         1234567 kB\nSwapTotal:      16777212 kB\nSwapFree:       16777212 kB\n").unwrap();
        assert_eq!(
            host,
            HostMemory {
                total_bytes: 32719296 * 1024,
                swap_bytes: 16777212 * 1024
            }
        );
        assert_eq!(parse_meminfo("garbage"), None, "no MemTotal is no probe");
        let none = parse_meminfo("MemTotal: 0 kB\nSwapTotal: 0 kB\n").unwrap();
        assert_eq!(
            none,
            HostMemory {
                total_bytes: 0,
                swap_bytes: 0
            }
        );
    }

    #[test]
    fn memory_events_counters_parse_and_ignore_unknown_lines() {
        let events =
            parse_memory_events("low 0\nhigh 42\nmax 7\noom 3\noom_group_kill 0\noom_kill 1\n");
        assert_eq!(
            events,
            MemoryEvents {
                oom: 3,
                oom_kill: 1
            }
        );
        assert_eq!(parse_memory_events(""), MemoryEvents::default());
    }

    /// `memory.max` parsing is non-gated logic: an unarmed ceiling ("max")
    /// and garbage both refuse the fence — kernel-shaped names only, never
    /// an unwrapped Option double-wrap (the Linux-only type error the first
    /// CI run caught).
    #[test]
    fn memory_max_parse_refuses_unarmed_and_garbage_ceilings() {
        assert_eq!(parse_memory_max("max"), None, "no ceiling armed");
        assert_eq!(parse_memory_max("8589934592"), Some(8 * GIB));
        assert_eq!(parse_memory_max("  8589934592\n"), Some(8 * GIB));
        assert_eq!(parse_memory_max("not-a-number"), None);
        assert_eq!(parse_memory_max(""), None);
        assert_eq!(parse_memory_max("-1"), None, "negative is not a ceiling");
    }

    #[test]
    fn unit_cgroup_dir_resolves_the_v2_relative_path() {
        let dir = unit_cgroup_dir(
            "0::/user.slice/user-999.slice/user@999.service/app.slice/bridge-worker-abc.service\n",
            std::path::Path::new("/sys/fs/cgroup"),
        )
        .unwrap();
        assert_eq!(dir, std::path::PathBuf::from("/sys/fs/cgroup/user.slice/user-999.slice/user@999.service/app.slice/bridge-worker-abc.service"));
        assert!(unit_cgroup_dir("0::/\n", std::path::Path::new("/sys/fs/cgroup")).is_some());
        assert!(
            unit_cgroup_dir(
                "1:devices::/user.slice\n",
                std::path::Path::new("/sys/fs/cgroup")
            )
            .is_none(),
            "v1 lines are not the v2 path"
        );
    }

    /// BR#24530 test (c): the derived-cap formula across RAM/swap shapes.
    #[test]
    fn derived_builders_across_host_shapes() {
        let ceiling = 8 * GIB;
        // The incident host: 32 GiB + 16 GiB zram → 40 usable / 8 = 5 (the
        // card's "~4-6", where the flat 19 starved ten linkers).
        assert_eq!(memory_derived_builders(32 * GIB, 16 * GIB, ceiling), 5);
        // Same host with the interim zram absent: 24 usable / 8 = 3.
        assert_eq!(memory_derived_builders(32 * GIB, 0, ceiling), 3);
        // A small host still admits exactly one builder.
        assert_eq!(memory_derived_builders(8 * GIB, 0, ceiling), 1);
        assert_eq!(memory_derived_builders(2 * GIB, 0, ceiling), 1);
        // A big host scales: 128 GiB → 96 usable / 8 = 12.
        assert_eq!(memory_derived_builders(128 * GIB, 0, ceiling), 12);
        // Swap extends capacity (zram is real anonymous headroom): 8 GiB +
        // 16 GiB zram → 4+16=20 usable / 8 = 2.
        assert_eq!(memory_derived_builders(8 * GIB, 16 * GIB, ceiling), 2);
        // A higher ceiling concentrates: 16-GiB ceilings on the incident host
        // → 40/16 = 2.
        assert_eq!(memory_derived_builders(32 * GIB, 16 * GIB, 16 * GIB), 2);
        // Degenerate inputs never admit zero.
        assert_eq!(memory_derived_builders(0, 0, ceiling), 1);
        assert_eq!(
            memory_derived_builders(32 * GIB, 16 * GIB, 0),
            1,
            "a nonsensical zero ceiling still admits one"
        );
    }

    #[test]
    fn fence_detection_is_kernel_counter_deltas() {
        let before = MemoryFence {
            max_bytes: Some(8 * GIB),
            events: MemoryEvents {
                oom: 0,
                oom_kill: 0,
            },
        };
        let killed = MemoryFence {
            max_bytes: Some(8 * GIB),
            events: MemoryEvents {
                oom: 3,
                oom_kill: 1,
            },
        };
        assert!(fence_fired(&before, &killed));
        let quiet = MemoryFence {
            max_bytes: Some(8 * GIB),
            events: MemoryEvents {
                oom: 0,
                oom_kill: 0,
            },
        };
        assert!(!fence_fired(&before, &quiet));
        // allocation pressure without a kill (oom counter) also counts: the
        // fence throttled the session even if it recovered.
        let throttled = MemoryFence {
            max_bytes: Some(8 * GIB),
            events: MemoryEvents {
                oom: 2,
                oom_kill: 0,
            },
        };
        assert!(fence_fired(&before, &throttled));
        let evidence = ResourceFenceEvidence {
            ceiling_bytes: 8 * GIB,
            oom_before: 0,
            oom_after: 3,
            oom_kill_before: 0,
            oom_kill_after: 1,
            total_memory_bytes: Some(48 * GIB),
        };
        assert!(fence_evidence_line(&evidence).contains("oom_kill 0→1"));
        assert!(fence_evidence_line(&evidence).contains("MemoryMax 8589934592"));
    }

    #[test]
    fn ceiling_config_has_a_floored_default() {
        let base = serde_json::from_value::<super::super::DispatchConfig>(
            serde_json::json!({"url":"https://hub.test"}),
        )
        .unwrap();
        assert_eq!(
            session_ceiling_bytes(&base),
            DEFAULT_SESSION_CEILING_MB * 1024 * 1024
        );
        let raised = serde_json::from_value::<super::super::DispatchConfig>(
            serde_json::json!({"url":"https://hub.test","session_memory_ceiling_mb":16384}),
        )
        .unwrap();
        assert_eq!(session_ceiling_bytes(&raised), 16 * GIB);
        let degenerate = serde_json::from_value::<super::super::DispatchConfig>(
            serde_json::json!({"url":"https://hub.test","session_memory_ceiling_mb":1}),
        )
        .unwrap();
        assert_eq!(
            session_ceiling_bytes(&degenerate),
            64 * 1024 * 1024,
            "a nonsensical sub-floor ceiling floors at 64 MiB, never zero"
        );
    }
}
