//! train.rs — the native merge-train executor (`bridge train`, BR#3879 per
//! accepted decision BR#3880). Behavior-verbatim port of the former Node
//! executor (BR#3516/BR#3517). Since BR#4104 the module also powers the
//! GATEWAY-NATIVE leg: the daemon (desktop app / headless `bridge` runner)
//! spawns it beside the dispatch loop and runs the very same tick
//! opportunistically — any gateway contends the lane lease, first-to-lease
//! wins, no hand-installed systemd unit, binary updates ride the normal
//! deploy path.
//!
//! Division of labour (the whole point of the design): the HUB holds NO VCS
//! credentials, ever. This executor runs on a gateway machine that HAS `gh`
//! (+ a clone of the target repo), fetches every GitHub fact live, and
//! reports them through the hub's train ops — the HUB decides (lease CAS,
//! classification, events, queue). The executor never self-certifies.
//!
//! Identity law (BR#3181, enforced here since BR#4104): the tick probes its
//! gh identity class before any GitHub WRITE — merge / update-branch / close
//! legs execute only under the worker-class credential (detached-cody). A
//! personally-authed gateway (e.g. rayh's keyring gh) still reconciles and
//! reports, but refuses the write legs LOUDLY and releases the lease so a
//! worker-class gateway can take the lane. An unclassifiable identity is
//! refused writes too (fail-closed).
//!
//! Lease liveness (the zombie fix, BR#4104): every renewal carries
//! proof-of-progress (last ledger action + its age + queue depth). The hub
//! ignores the payload today; consuming it (deny renewal when progress is
//! stale while the queue is non-empty) is the filed hub-eviction follow-up —
//! the seam is real and already on the wire.
//!
//! Loop (one tick): preflight → train_status → per lane: CAS-lease →
//! reconcile from live GitHub → awaiting-CI poll → else WALK the derived
//! queue in bounded, saved steps. Failed reads and individual repairs do not
//! discard other ready changes. Compatible candidates are rechecked and merged
//! in queue order, with one deployment check for the final batch commit.
//! A saved scan position is never permission to merge. Carry law (BR#3516 §5): machine-clean carries,
//! human-resolved invalidates. Local git plumbing is three-valued (BR#3935):
//! a git FAILURE is never folded into a conflict/behind verdict — the PR
//! head is fetched explicitly before any local op names it.

use crate::train_gate::{
    carry_chain_tip, classify_base_check_runs, decide_train_gate, drain_burst_decision, format_deploy_coverage_summary,
    infer_deploy_workflow, is_deploy_workflow_run, is_root_fix_card, latest_red_deploy_health_runs, normalize_gh_mergeable,
    normalize_gh_merge_state, parse_burst_max, parse_iso8601_epoch_ms, reconcile_base_verdict_with_deploy_coverage,
    reconcile_deploy_coverage, sole_required_workflow_file, train_leg_landed, train_leg_state, train_legs, workflow_path_matches,
    verdict_covers_head_leg, CheckVerdict, DeployCoverageState, DeployReconcilePlan, DeployWorkflowRun, DrainDecision,
    MainCheckRun, MainVerdict, MechanicalMove, MergeAction, TrainLeg, DEPLOY_RECONCILE_GRACE_SECS,
    TRAIN_CI_BOUND_MULTIPLIER, TRAIN_CI_TYPICAL_MINUTES,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::logging::{emit, iso, now_ms, prefer_stdout};

const SESSION: &str = "merge-train-executor";
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const SCAN_BUDGET: Duration = Duration::from_secs(30);
const CARD_READ_BUDGET: Duration = Duration::from_secs(10);
const FINAL_CARD_READ_BUDGET: Duration = Duration::from_secs(30);
const CARD_FIRST_ATTEMPT: Duration = Duration::from_secs(4);
const SCAN_MAX_ENTRIES: usize = 32;
/// BR#27348: how long a once-per-tip deploy dispatch stays binding. The
/// 2026-12-09..11 `superpositional@main` starvation (62h, 10 cars held on a
/// green, deployed main): the auto-dispatched run succeeded 38 minutes later,
/// aged out of the exact-tip window, and the once-per-sha guard then forbade
/// the re-dispatch that would have produced the covering proof. A dispatch
/// record older than this no longer binds, so an uncovered tip gets at most
/// one fresh dispatch per window instead of waiting forever.
const DEPLOY_REDISPATCH_AFTER_MS: u64 = 3 * 60 * 60 * 1000;

/// BR#27348: does a recorded deploy dispatch still forbid a fresh one?
/// Zero/unknown records never bind; a record ages out after
/// `DEPLOY_REDISPATCH_AFTER_MS`.
fn dispatch_still_binding(dispatched_at_ms: u64, now_ms_value: u64) -> bool {
    dispatched_at_ms > 0 && now_ms_value.saturating_sub(dispatched_at_ms) < DEPLOY_REDISPATCH_AFTER_MS
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum QueueScan {
    Complete,
    Checking { after_id: String },
}

fn queue_scan_order(queue: &[Value], scan: &QueueScan) -> Vec<usize> {
    let start = match scan {
        QueueScan::Checking { after_id } => queue.iter().position(|q| q["id"].as_str() == Some(after_id))
            .map(|i| (i + 1) % queue.len().max(1)).unwrap_or(0),
        QueueScan::Complete => 0,
    };
    (start..queue.len()).chain(0..start).collect()
}

/// How the tick's gh credential classifies (BR#3181). Probed from
/// `gh api user --jq .login`; Worker = an identity on the worker allowlist.
#[derive(Clone, Debug, PartialEq)]
pub enum IdentityClass {
    /// Worker-class credential — merge/carry legs allowed.
    Worker(String),
    /// A named personal credential — read-only reconcile/report; write legs
    /// REFUSED loudly. NEVER merges as this identity.
    Personal(String),
    /// Probe failed (gh broken/transient) — fail-closed, re-probed next tick.
    Unknown(String),
}

/// Pure classifier — the identity law's decision point (unit-pinned below).
fn classify_login(login: &str, worker_identities: &[String]) -> IdentityClass {
    let l = login.trim().to_lowercase();
    if l.is_empty() {
        return IdentityClass::Unknown(login.trim().to_string());
    }
    if worker_identities.iter().any(|w| w.trim().to_lowercase() == l) {
        IdentityClass::Worker(login.trim().to_string())
    } else {
        IdentityClass::Personal(login.trim().to_string())
    }
}

/// BR#4687 (L1.2) branch provenance — pure, unit-pinned. The branch is the
/// train's own (machine-updatable) iff it is non-empty and EVERY commit was
/// authored by a worker-class identity. An empty commit list (API hiccup)
/// fails closed to human-owned: a bounce is the safe direction, a machine
/// rewrite of an unknown branch is not.
fn branch_is_worker_authored(commit_logins: &[String], worker_identities: &[String]) -> bool {
    !commit_logins.is_empty()
        && commit_logins
            .iter()
            .all(|l| matches!(classify_login(l, worker_identities), IdentityClass::Worker(_)))
}

/// A merge recorded from GitHub may be an intermediate topic merge with no
/// main-push CI of its own. Only a proven containing live tip can settle it.
fn settle_from_descendant_ci(proven_descendant: bool, runs: &[MainCheckRun], required: &[String]) -> bool {
    if !proven_descendant || required.is_empty() || !runs.iter().all(|r| r.status.as_deref() == Some("completed")) {
        return false;
    }
    let required_run = |r: &MainCheckRun| required.iter().any(|n| n == &r.name);
    if runs.iter().any(|r| required_run(r) && matches!(r.conclusion.as_deref(), Some("failure" | "timed_out" | "action_required"))) {
        return false;
    }
    runs.is_empty()
        || runs.iter().any(|r| required_run(r) && r.conclusion.as_deref() == Some("cancelled"))
        || !runs.iter().any(required_run)
        || runs.iter().any(|r| r.conclusion.as_deref() == Some("startup_failure"))
}

/// "detached-cody, rayh" → ["detached-cody", "rayh"] — trimmed, lowercased.
fn parse_identities(raw: &str) -> Vec<String> {
    raw.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect()
}

/// MERGE_TRAIN_ENABLED parsing: absent → on; "0"/"false"/"no"/"off" → off.
fn env_enabled(raw: Option<String>) -> bool {
    !matches!(raw.as_deref().map(|s| s.trim().to_lowercase()).as_deref(), Some("0" | "false" | "no" | "off"))
}

/// Daemon tick cadence: clamped so a gateway can never starve the lease
/// (TTL is 5 min) or hammer the hub.
fn clamp_interval_secs(v: u64) -> u64 {
    v.clamp(5, 240)
}

/// BR#4170 reconcile cadence: clamped so the read-only `gh pr list` leg can
/// neither hammer GitHub (≥ 5 min) nor let the board↔GitHub invariant go
/// stale for a day (≤ 6 h).
fn clamp_reconcile_interval_secs(v: u64) -> u64 {
    v.clamp(300, 21_600)
}

/// L1.1 (BR#4685): the mergeability backoff-poll ladder, in seconds. MERGE_TRAIN_POLL_SECS
/// overrides ("15,30,60" shape); anything unparsable/empty keeps the default.
fn parse_poll_secs(raw: &str) -> Vec<u64> {
    let parsed: Vec<u64> = raw.split(',').filter_map(|s| s.trim().parse::<u64>().ok()).collect();
    if parsed.is_empty() {
        vec![15, 30, 60]
    } else {
        parsed
    }
}

fn mergeability_poll_secs() -> Vec<u64> {
    parse_poll_secs(&std::env::var("MERGE_TRAIN_POLL_SECS").unwrap_or_default())
}

/// L1.1 (BR#4685): has GitHub ANSWERED the mergeability question? The state
/// is the answer — null/"" (computing) or "unknown" (GraphQL UNKNOWN) is not
/// an answer, and the `mergeable` field rides the same async recomputation,
/// so neither field is definitive until the state names itself. Facts are
/// normalized at the boundary (pr_facts), so comparison is lowercase; the
/// normalizer is idempotent, so raw uppercase shapes work too (tests).
fn mergeability_definitive(facts: &Value) -> bool {
    match normalize_gh_merge_state(facts.get("mergeStateStatus").unwrap_or(&Value::Null)) {
        Some(s) => {
            let s = s.trim();
            !s.is_empty() && s != "unknown"
        }
        None => false,
    }
}

/// Managed clone-cache path for a lane repo: base/owner/name — one clone per
/// repo per gateway, shared by every lane of that repo.
fn cache_dir(base: &str, repo: &str) -> PathBuf {
    let mut p = PathBuf::from(base);
    for seg in repo.split('/') {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." || seg == ".." {
            continue; // never let a lane key walk out of the cache
        }
        p.push(seg);
    }
    p
}

/// Root of the managed clone cache. MERGE_TRAIN_CACHE_DIR overrides (tests).
fn clone_cache_base() -> String {
    std::env::var("MERGE_TRAIN_CACHE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.bridge/train", std::env::var("HOME").unwrap_or_else(|_| ".".into())))
}

enum CheckRunRead {
    Complete(Vec<MainCheckRun>),
    Incomplete(Vec<MainCheckRun>),
}

impl CheckRunRead {
    fn into_runs(self) -> Vec<MainCheckRun> {
        match self {
            Self::Complete(runs) | Self::Incomplete(runs) => runs,
        }
    }
}

struct PrCommit {
    sha: String,
    verified: bool,
    login: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpRead {
    Normal,
    FinalCandidate,
}

struct Ctx {
    /// Local time budget only; progress and merge authority live on the hub.
    operation_deadline: Option<Instant>,
    preparation_scan: HashMap<String, QueueScan>,
    http: reqwest::blocking::Client,
    hub: String,
    token: String,
    holder: String,
    interval_ms: u64,
    method: String,
    workdir: String,
    lane_filter: Option<String>,
    once: bool,
    /// BR#4691: explicit, risk-acknowledged empty-config override — carried on
    /// acquire so the hub leases an EMPTY required_workflows lane, stamps the
    /// acknowledgement on the lane card, and audits it. Daemon leg never sets
    /// this; the standalone operator opts in by hand.
    allow_empty_workflows: bool,
    rpc_id: u64,
    // ---- gateway-native leg (BR#4104) ----
    /// true: running inside the daemon — never `std::process::exit`, per-lane
    /// clone-cache workdirs, stderr logging, lane allowlist honoured.
    in_process: bool,
    /// MCP session name (hub attribution). Standalone: SESSION; the daemon leg
    /// names the gateway (`merge-train@<label>`).
    session: String,
    /// Worker-class gh identities allowed to execute write legs (BR#3181).
    worker_identities: Vec<String>,
    /// Probed identity class (cached ≤5 min — claim-time truth, not startup
    /// truth; Unknown re-probes every tick).
    identity: Option<IdentityClass>,
    /// When `identity` was probed (ms epoch) — drives the ≤5-min re-probe.
    identity_probed_ms: u64,
    /// The identity label last announced — logs only on change.
    identity_announced: Option<String>,
    /// BR#4489: a mid-merge permission refusal demotes the host for the
    /// PROCESS LIFETIME — startup truth was runtime falsehood; gh could
    /// still classify the login as a worker, so this gate is separate from
    /// `identity` and never re-probes away.
    demoted: Option<String>,
    skip_log_ms: u64,
    /// Lane allowlist (`repo@base` keys). Empty = every lane the hub reports.
    lane_allow: Vec<String>,
    /// Fixed workdir (MERGE_TRAIN_WORKDIR). None → managed clone cache.
    workdir_override: Option<String>,
    /// BR#4977: shell out to gh before acquiring a lane to prove its base
    /// branch still exists on the remote (404 ⇒ the lane is retired — skip
    /// with no lease, no hub meta writes). On in production; off in the
    /// test ctxs so the drills stay hermetic.
    base_probe: bool,
    /// BR#5186 test seam: a stub base-liveness verdict that bypasses the gh
    /// shell entirely (hermetic drills for the all-terminal reseed). None in
    /// production — the tick always probes for real.
    base_probe_stub: Option<fn(repo: &str, base: &str) -> BaseProbe>,
    // ---- lease liveness: proof of progress ----
    /// Last meaningful ledger action this executor took (renewals carry it).
    last_action: String,
    /// When `last_action` happened (ms epoch).
    last_action_ms: u64,
    // ---- BR#5376: the batch-stall tracker + merge-method fallback ----
    /// Per-lane (`repo@base`) batch-stall state: a batch that selects
    /// members and attempts merges but lands NOTHING, consecutive ticks.
    /// At the threshold the walk fires ONE "stalled" train event per
    /// episode; the hub renders the loud STALLED lane and files the
    /// one-per-episode alarm ask (the same dedupe law as base-red).
    stall: std::collections::HashMap<String, BatchStall>,
    /// Per-repo merge method discovered by the BR#5376 fallback (the repo
    /// refuses the configured method — GitHub enforces its merge policy at
    /// the mutation even when REST still reads the flag true). Remembered
    /// for the process so a batch lands back-to-back without one wasted
    /// refusal per member.
    method_sub: std::collections::HashMap<String, String>,
    /// Per-tick scratch (drive_lane resets, drive_lane_inner fills,
    /// stall_settle reads): the batch this tick selected, whether a merge
    /// attempt ran, how many members landed, the error that ended the tick.
    tick_batch: Vec<i64>,
    tick_attempted: bool,
    tick_landed: u32,
    tick_error: Option<String>,
    /// BR#23699: the last write-boundary DEFERRAL reason this tick (a
    /// batch member that never reached a gh merge call). Feeds
    /// stall_settle's last_error when no hard error ended the tick, so a
    /// selected-but-never-attempted batch stalls LOUDLY with its real
    /// reason instead of reading idle.
    tick_deferred: Option<String>,
    /// Per-(lane, sha) auto-rerun guard for rapid red-train self-healing:
    /// when a lane stops on a failing required workflow (no burst bisect),
    /// the executor automatically triggers one `gh run rerun` per `(key, sha)`
    /// so marginal races (e.g. Post-Deploy Smoke deadline race) self-heal.
    auto_rerun_shas: std::collections::HashSet<String>,
    /// BR#6179: Per-(lane, tip_sha) auto-dispatch guard (`"{key}:{sha}"` -> `dispatched_at_ms`)
    /// so level-based deploy reconciliation dispatches `workflow_dispatch` at most ONCE per sha.
    auto_deploy_dispatched_shas: std::collections::HashMap<String, u64>,
    /// BR#6179: Redundant queued workflow run IDs already cancelled this process lifetime.
    cancelled_redundant_runs: std::collections::HashSet<i64>,
    /// BR#25129: Deploy workflow run IDs whose cancelled-run apply-phase proof
    /// (apply-job conclusion) has already been fetched this process lifetime —
    /// a completed run's jobs are immutable, so one fetch per run id.
    apply_proof_by_attempt: std::collections::HashMap<(i64, i64), String>,
    /// BR#25129: Deploy workflow run IDs already narrow-re-run (`gh run rerun
    /// <id> --failed`) this process lifetime — one same-run retry per run.
    rerun_failed_runs: std::collections::HashSet<i64>,
    #[cfg(test)]
    sh_mock: Option<std::sync::Arc<dyn Fn(&str, &[&str]) -> Option<Result<String, String>> + Send + Sync>>,
    // ---- token-rot visibility (BR#4754) ----
    /// The lane card id train_status last reported (the one-per-episode
    /// token-rot note lands there after a self-healed blind episode).
    last_lane_card: Option<String>,
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Train lines ride the single logging mechanism (BR#4400): the lane
/// (`owner/repo@base`) is the scope; stream selection lives in logging.rs
/// (stdout for the standalone CLI via `prefer_stdout`, stderr in-process
/// beside the dispatch loop).
fn log(lane: Option<&str>, msg: &str) {
    emit("train", lane.unwrap_or(""), msg);
}

/// Drain both pipes while the command runs: waiting for exit before reading
/// can deadlock on large GitHub responses. A timeout stops this command's own
/// process group only. Callers must inspect GitHub before repeating a write.
fn train_command_output(mut command: Command, budget: Duration) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::process::Stdio;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)] {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| format!("Cannot start train command: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).map(|_| bytes)
    });
    let out = read(Box::new(stdout));
    let err = read(Box::new(stderr));
    let deadline = Instant::now() + budget;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                #[cfg(unix)] unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
                let _ = child.kill();
                let _ = child.wait();
                break Err(match result {
                    Err(e) => format!("Cannot check train command: {e}; inspect outside results before repeating a write"),
                    _ => format!("Train command exceeded {}ms; inspect GitHub before repeating a write", budget.as_millis()),
                });
            }
        }
    };
    // A child may exit while a descendant still holds the output pipe open.
    #[cfg(unix)] unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
    let stdout = out.join().map_err(|_| "Cannot read train command output")?.map_err(|e| e.to_string())?;
    let stderr = err.join().map_err(|_| "Cannot read train command error")?.map_err(|e| e.to_string())?;
    Ok(std::process::Output { status: status?, stdout, stderr })
}

fn short_host() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .unwrap_or_default()
        .split('.')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Worker-class gh identities from env, defaulting to the BR#3181 ruling:
/// merge legs execute as detached-cody or not at all.
fn worker_identities_from_env() -> Vec<String> {
    let parsed = parse_identities(&std::env::var("MERGE_TRAIN_WORKER_IDENTITIES").unwrap_or_default());
    if parsed.is_empty() { vec!["detached-cody".into()] } else { parsed }
}

impl Ctx {
    fn flag(args: &[String], name: &str) -> Option<String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
    }

    fn resolve(args: &[String]) -> Result<Ctx, String> {
        let paired = crate::dispatch::DispatchConfig::resolve();
        let hub = std::env::var("BRIDGE_URL").ok().or(paired.as_ref().map(|c| c.url.clone())).unwrap_or_default();
        let token = std::env::var("BRIDGE_TOKEN").ok().or(paired.as_ref().map(|c| c.token.clone())).unwrap_or_default();
        if hub.trim().is_empty() || token.trim().is_empty() {
            return Err("BRIDGE_URL / BRIDGE_TOKEN not set and no pairing found — run `bridge pair` (or `bridge doctor`), retry".into());
        }
        let method = Self::flag(args, "--method").or_else(|| std::env::var("MERGE_TRAIN_METHOD").ok()).unwrap_or_else(|| "merge".into());
        let holder = std::env::var("MERGE_TRAIN_HOLDER")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("merge-train@{}", short_host()));
        let interval_secs: u64 = Self::flag(args, "--interval")
            .and_then(|v| v.parse().ok())
            .or_else(|| std::env::var("MERGE_TRAIN_INTERVAL_SECS").ok().and_then(|v| v.parse().ok()))
            .unwrap_or(45);
        let workdir_env = std::env::var("MERGE_TRAIN_WORKDIR").ok().filter(|s| !s.is_empty());
        Ok(Ctx {
            operation_deadline: None,
            preparation_scan: HashMap::new(),
            http: reqwest::blocking::Client::builder().timeout(RPC_TIMEOUT).build().map_err(|e| e.to_string())?,
            hub: hub.trim_end_matches('/').to_string(),
            token,
            holder,
            interval_ms: interval_secs.max(1) * 1000,
            method,
            workdir: workdir_env.clone().unwrap_or_else(|| ".".into()),
            lane_filter: Self::flag(args, "--lane"),
            once: args.iter().any(|a| a == "--once"),
            allow_empty_workflows: args.iter().any(|a| a == "--allow-empty-workflows"),
            rpc_id: 0,
            in_process: false,
            session: SESSION.into(),
            worker_identities: worker_identities_from_env(),
            identity: None,
            identity_probed_ms: 0,
            identity_announced: None,
            demoted: None,
            skip_log_ms: 0,
            lane_allow: vec![],
            workdir_override: workdir_env,
            base_probe: true,
            base_probe_stub: None,
            last_action: "executor started".into(),
            last_action_ms: now_ms(),
            stall: std::collections::HashMap::new(),
            method_sub: std::collections::HashMap::new(),
            tick_batch: Vec::new(),
            tick_attempted: false,
            tick_landed: 0,
            tick_error: None,
            tick_deferred: None,
            auto_rerun_shas: std::collections::HashSet::new(),
            auto_deploy_dispatched_shas: std::collections::HashMap::new(),
            cancelled_redundant_runs: std::collections::HashSet::new(),
            apply_proof_by_attempt: std::collections::HashMap::new(),
            rerun_failed_runs: std::collections::HashSet::new(),
            #[cfg(test)]
            sh_mock: None,
            last_lane_card: None,
        })
    }

    /// MCP over the hub's /mcp — the same JSON-RPC surface the agents use.
    fn mcp(&mut self, name: &str, args_body: Value) -> Result<Value, String> {
        self.mcp_request(name, args_body, McpRead::Normal)
    }

    fn mcp_request(&mut self, name: &str, args_body: Value, read: McpRead) -> Result<Value, String> {
        self.rpc_id += 1;
        let mut arguments = args_body;
        if let Value::Object(map) = &mut arguments {
            map.insert("session".into(), json!(self.session));
            // Candidate reads (including the final write-boundary check) need
            // canonical state, never optional related-work/embedding discovery.
            if name == "get_artefact" { map.insert("view".into(), json!("execution")); }
        }
        let card_read = name == "get_artefact";
        let maximum = match read {
            McpRead::FinalCandidate => FINAL_CARD_READ_BUDGET,
            McpRead::Normal if card_read => CARD_READ_BUDGET,
            McpRead::Normal => RPC_TIMEOUT,
        };
        let timeout = self.operation_budget(maximum)?;
        let deadline = Instant::now() + timeout;
        let request = self.http
            .post(format!("{}/mcp", self.hub))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", self.token))
            .json(&json!({ "jsonrpc": "2.0", "id": self.rpc_id, "method": "tools/call", "params": { "name": name, "arguments": arguments } }));
        let result = if read == McpRead::Normal && card_read && timeout > CARD_FIRST_ATTEMPT {
            // The canonical card read has no effects. Retry one transport
            // failure within the original deadline, using the same request.
            let first = request.try_clone().expect("JSON request body is replayable")
                .timeout(CARD_FIRST_ATTEMPT).send().and_then(|response| response.json());
            match first {
                Err(error) if error.is_timeout() || error.is_connect() => {
                    match deadline.checked_duration_since(Instant::now()).filter(|time| !time.is_zero()) {
                        Some(remaining) => request.timeout(remaining).send().and_then(|response| response.json()),
                        None => Err(error),
                    }
                }
                result => result,
            }
        } else {
            request.timeout(timeout).send().and_then(|response| response.json())
        };
        let out: Value = result.map_err(|error| {
            if error.is_timeout() { format!("hub request timed out ({name}): {error}") }
            else if error.is_decode() { format!("hub rpc non-JSON ({name}): {error}") }
            else { format!("hub unreachable ({name}): {error}") }
        })?;
        if let Some(err) = out.get("error") {
            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or(&err.to_string()).to_string();
            return Err(format!("hub rpc error ({name}): {msg}"));
        }
        let result = out.get("result").cloned().unwrap_or(Value::Null);
        let raw = result
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if result.get("isError").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("hub tool error ({name}): {}", trunc(&raw, 300)));
        }
        Ok(parsed)
    }

    fn train_lease(&mut self, repo: &str, base: &str, action: &str, extra: Value) -> Result<Value, String> {
        let mut body = json!({ "repo": repo, "base": base, "action": action });
        if let (Value::Object(dst), Value::Object(src)) = (&mut body, &extra) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        self.mcp("train_lease", body)
    }

    // gh/git inside the target clone; we read stdout, surface stderr on failure.
    fn operation_budget(&self, maximum: Duration) -> Result<Duration, String> {
        match self.operation_deadline {
            Some(deadline) => deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
                .map(|remaining| remaining.min(maximum)).ok_or_else(|| "Time for checking this group has elapsed; continue from the saved position".into()),
            None => Ok(maximum),
        }
    }

    fn sh(&self, cmd: &str, cmd_args: &[&str]) -> Result<String, String> {
        #[cfg(test)]
        if let Some(ref mock) = self.sh_mock {
            if let Some(res) = mock(cmd, cmd_args) {
                return res;
            }
        }
        let mut command = Command::new(cmd);
        command.args(cmd_args).current_dir(&self.workdir);
        let maximum = if cmd == "git" && cmd_args.iter().any(|a| matches!(*a, "clone" | "fetch")) {
            Duration::from_secs(90)
        } else { Duration::from_secs(30) };
        let out = train_command_output(command, self.operation_budget(maximum)?)?;
        if !out.status.success() {
            return Err(format!("{cmd} {} failed ({}): {}", cmd_args.join(" "), out.status, trunc(String::from_utf8_lossy(&out.stderr).trim(), 400)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn gh_json(&self, cmd_args: &[&str]) -> Result<Value, String> {
        let out = self.sh("gh", cmd_args)?;
        serde_json::from_str(&out).map_err(|_| format!("gh gave non-JSON output: {}", trunc(&out, 200)))
    }

    /// Record a meaningful ledger action — renewals carry this as the lease's
    /// proof-of-progress (the zombie fix's gateway half, BR#4104).
    fn note(&mut self, action: &str) {
        self.last_action = trunc(action, 200);
        self.last_action_ms = now_ms();
    }

    /// Probe (`gh api user --jq .login`) and classify this tick's gh
    /// credential. Decided classes are cached ≤5 min (BR#4489: startup truth
    /// is not runtime truth — the check re-runs at claim time on that
    /// cadence); Unknown (gh broke / transient) re-probes every tick. Logs
    /// loudly on change — the identity law must be VISIBLE, not ambient.
    fn ensure_identity(&mut self) -> IdentityClass {
        const IDENTITY_CACHE_MS: u64 = 5 * 60_000;
        let decided = match &self.identity {
            Some(c @ (IdentityClass::Worker(_) | IdentityClass::Personal(_)))
                if now_ms().saturating_sub(self.identity_probed_ms) < IDENTITY_CACHE_MS =>
            {
                c.clone()
            }
            _ => {
                let login = self.sh("gh", &["api", "user", "--jq", ".login"]).unwrap_or_default();
                let class = classify_login(&login, &self.worker_identities);
                self.identity_probed_ms = now_ms();
                let changed = matches!(&self.identity, Some(prev) if *prev != class);
                self.identity = Some(class.clone());
                if changed {
                    log(None, &format!("gh identity CHANGED mid-run → {class:?} — re-classified at claim time (≤5-min cache)"));
                }
                class
            }
        };
        let label = match &decided {
            IdentityClass::Worker(l) => format!("{l} (worker class — merge legs allowed)"),
            IdentityClass::Personal(l) => format!("{l} (PERSONAL class — merge legs REFUSED per BR#3181)"),
            IdentityClass::Unknown(e) => format!("unknown ({e}) (fail-closed — merge legs REFUSED)"),
        };
        if self.identity_announced.as_deref() != Some(&label) {
            log(None, &format!("gh identity: {label}"));
            self.identity_announced = Some(label);
        }
        decided
    }

    /// THE identity gate (BR#3181): only a worker-class credential may execute
    /// GitHub write legs (merge / update-branch / close). Personal and
    /// unknown identities are refused — fail-closed — and the refusal is
    /// loud, never silent. A demoted host (BR#4489: gh refused a write this
    /// process had every reason to believe it could make) is refused
    /// unconditionally for the process lifetime.
    fn write_allowed(&mut self) -> bool {
        if self.demoted.is_some() {
            return false;
        }
        matches!(self.ensure_identity(), IdentityClass::Worker(_))
    }

    /// BR#4489 self-demotion: the capability claim was false at merge time —
    /// never trust this process's classification again. The demote is
    /// process-lifetime by construction (a fresh process re-classifies from
    /// live gh, which is the recovery path: fix the credential, restart).
    fn demote(&mut self, reason: &str) {
        if self.demoted.is_none() {
            log(None, &format!("SELF-DEMOTED: {reason} — this process will not claim the train lock again (restart the gateway after fixing the credential)"));
        }
        self.demoted = Some(reason.to_string());
        self.identity_announced = None;
    }

    /// BR#4489: the incapable-host skip, logged on a slow throttle (once per
    /// 10 min) — visible without spamming a 45s loop.
    fn note_skip_throttled(&mut self, key: &str, reason: &str) {
        let now = now_ms();
        if now - self.skip_log_ms >= 10 * 60_000 {
            self.skip_log_ms = now;
            log(Some(key), reason);
            self.note(reason);
        }
    }

    /// Resolve the workdir for a lane's repo: the explicit override
    /// (MERGE_TRAIN_WORKDIR, standalone behavior) or the managed clone cache
    /// (`~/.bridge/train/<owner>/<repo>`, cloned on first use). Daemon mode
    /// calls this per lane right before driving it.
    fn workdir_for(&mut self, repo: &str) -> Result<(), String> {
        if let Some(wd) = &self.workdir_override {
            self.workdir = wd.clone();
            return Ok(());
        }
        if !self.in_process {
            return Ok(()); // standalone: workdir was resolved once from env/cwd
        }
        let dir = cache_dir(&clone_cache_base(), repo);
        if !dir.join(".git").exists() {
            if let Some(parent) = dir.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            log(None, &format!("clone cache: fetching {repo} → {}", dir.display()));
            let url = format!("https://github.com/{repo}");
            let out = Command::new("git")
                .args(["clone", "--quiet", &url])
                .arg(&dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!("clone {repo} failed: {}", trunc(String::from_utf8_lossy(&out.stderr).trim(), 200)));
            }
            self.note(&format!("cloned {repo} into the gateway train cache"));
        }
        self.workdir = dir.to_string_lossy().to_string();
        Ok(())
    }

    fn preflight(&self, announce: bool) -> Result<(), String> {
        let mut bad: Vec<String> = vec![];
        for c in ["gh", "git"] {
            if Command::new(c).arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
                bad.push(format!("{c} not runnable"));
            }
        }
        match Command::new("gh").args(["auth", "status"]).output() {
            Ok(o) if !o.status.success() => bad.push(format!("gh not authed ({})", trunc(String::from_utf8_lossy(&o.stderr).trim(), 120))),
            Ok(_) => {}
            Err(_) => bad.push("gh not authed".into()),
        }
        // The daemon resolves the workdir per lane from the managed clone
        // cache — there is no single cwd to check.
        let check_workdir = !self.in_process || self.workdir_override.is_some();
        if check_workdir
            && !Command::new("git")
                .args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&self.workdir)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        {
            bad.push(format!("{} is not a git clone (set MERGE_TRAIN_WORKDIR)", self.workdir));
        }
        if !["merge", "squash", "rebase"].contains(&self.method.as_str()) {
            bad.push(format!("unknown merge method '{}'", self.method));
        }
        if !bad.is_empty() {
            return Err(format!("preflight failed: {}", bad.join("; ")));
        }
        if announce {
            log(None, &format!("executor up — holder={} method={} interval={}s workdir={}", self.holder, self.method, self.interval_ms / 1000, self.workdir));
        }
        Ok(())
    }

    /// PR head facts, normalized AT the fact boundary (BR#3714).
    fn pr_facts(&self, repo: &str, n: i64) -> Result<Value, String> {
        let mut raw = self.gh_json(&[
            "pr",
            "view",
            &n.to_string(),
            "--repo",
            repo,
            "--json",
            "number,headRefOid,headRefName,mergeable,mergeStateStatus,state,mergeCommit,mergedAt,baseRefName,isDraft,reviewDecision",
        ])?;
        let norm_mergeable = normalize_gh_mergeable(raw.get("mergeable").unwrap_or(&Value::Null));
        let norm_state = normalize_gh_merge_state(raw.get("mergeStateStatus").unwrap_or(&Value::Null));
        if let Value::Object(map) = &mut raw {
            map.insert("mergeable".into(), json!(norm_mergeable));
            map.insert("mergeStateStatus".into(), json!(norm_state));
        }
        Ok(raw)
    }

    /// BR#5623: PAGINATED — GitHub defaults to per_page=30 and returns runs
    /// newest-first. The 2026-11-02 lane death (10.6h BLOCKED, 54-PR pileup):
    /// the tip froze after the last merge while scheduled workflows kept
    /// attaching check-runs to it; once the newest-30 were all newer than the
    /// deploy runs, the four lane-required runs fell onto page 2 and the
    /// base-green gate read a false "empty" verdict every tick — fail-closed
    /// on a green base, self-sustaining (no merge → frozen tip → still more
    /// runs → worse each hour). Read per_page=100 pages until a short page;
    /// any gh/parse failure still yields an EMPTY vec (→ Empty verdict →
    /// lane blocked → fail-closed), never a partial read.
    fn check_runs(&self, repo: &str, sha: &str) -> Vec<MainCheckRun> {
        self.read_check_runs(repo, sha).into_runs()
    }

    fn read_check_runs(&self, repo: &str, sha: &str) -> CheckRunRead {
        let mut pages: Vec<Option<Vec<Value>>> = Vec::new();
        for page in 1..=10 {
            let out = self.gh_json(&[
                "api",
                &format!("repos/{repo}/commits/{sha}/check-runs?per_page=100&page={page}"),
                "--jq",
                "[.check_runs[] | {id, name, status, conclusion, html_url, check_suite, app}]",
            ]);
            match out {
                Ok(Value::Array(a)) => {
                    let short = a.len() < 100;
                    pages.push(Some(a));
                    if short {
                        break;
                    }
                }
                _ => {
                    pages.push(None);
                    break;
                }
            }
        }
        let checks_complete = pages.last().and_then(Option::as_ref).is_some_and(|page| page.len() < 100);
        let mut runs = check_runs_from_pages(&pages);
        // BR#6142: when a GitHub Actions workflow fails with `conclusion ==
        // "startup_failure"` (e.g. invalid reusable workflow permissions or YAML
        // syntax error), GitHub creates a workflow_run in `/actions/runs` with
        // `conclusion: "startup_failure"` and ZERO job entries in `/check-runs`.
        // Without folding those workflow-level startup_failures into `check_runs`,
        // a PR whose CI workflow died at startup reads 0 red checks (Green), and
        // a main deploy that died at startup reads 0 required checks (Empty /
        // 60m pending settle).
        // BR#27348 (follow-up): PAGINATED. This scan is what makes the read
        // "complete", and completeness gates every batch landing. One
        // newest-first page (100 runs) is complete only while a tip is young:
        // the 2026-12-11 `superpositional@main` stall (7 cars selected, 0
        // landed in 13m, no error) had a green, covered base and 383 runs on
        // the tip — the full first page read Incomplete forever and the
        // landing loop aborted before every `gh pr merge`. Read pages until a
        // short one (cap: 10 pages); any failed page stays fail-closed.
        let mut workflows_complete = false;
        let mut wf_runs: Vec<Value> = Vec::new();
        for page in 1..=10 {
            let out = self.gh_json(&[
                "api",
                &format!("repos/{repo}/actions/runs?head_sha={sha}&per_page=100&page={page}"),
                "--jq",
                "[.workflow_runs[] | {id, name, status, conclusion, html_url, workflow_id, run_attempt}]",
            ]);
            match out {
                Ok(Value::Array(a)) => {
                    let short = a.len() < 100;
                    wf_runs.extend(a);
                    if short {
                        workflows_complete = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        runs.extend(workflow_startup_failures(&wf_runs));
        if checks_complete && workflows_complete {
            CheckRunRead::Complete(runs)
        } else {
            CheckRunRead::Incomplete(runs)
        }
    }

    /// BR#6179: Read the base branch tip SHA and its commit age in seconds
    /// (`now_ms - committed_at`). Accepts either `{sha, committed_at}` JSON
    /// or a bare SHA string (backwards-compatible with `.sha` mocks).
    fn base_tip_facts(&self, repo: &str, base: &str) -> Result<(String, u64), String> {
        if let Ok(out) = self.sh(
            "gh",
            &[
                "api",
                &format!("repos/{repo}/commits/{base}"),
                "--jq",
                "{sha: .sha, committed_at: (.commit.committer.date // .commit.author.date)}",
            ],
        ) {
            if let Ok(v) = serde_json::from_str::<Value>(&out) {
                if let Some(sha) = v.get("sha").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                    let age_secs = v
                        .get("committed_at")
                        .and_then(|d| d.as_str())
                        .and_then(parse_iso8601_epoch_ms)
                        .map(|ms| now_ms().saturating_sub(ms) / 1000)
                        .unwrap_or(0);
                    return Ok((sha.to_string(), age_secs));
                }
            }
            let trimmed = out.trim().trim_matches('"').to_string();
            if !trimmed.is_empty() && !trimmed.starts_with('{') {
                return Ok((trimmed, 0));
            }
        }
        let sha = self.sh("gh", &["api", &format!("repos/{repo}/commits/{base}"), "--jq", ".sha"])?;
        Ok((sha.trim().trim_matches('"').to_string(), 0))
    }

    fn workflow_runs_for_sha(&self, repo: &str, sha: &str) -> Option<Vec<DeployWorkflowRun>> {
        match self.gh_json(&[
            "api",
            &format!("repos/{repo}/actions/runs?head_sha={sha}&per_page=100"),
            "--jq",
            "[.workflow_runs[] | {id, run_attempt, name, path, head_sha, event, status, conclusion, html_url}]",
        ]) {
            Ok(Value::Array(runs)) => Some(parse_deploy_workflow_runs(&runs)),
            _ => None,
        }
    }

    /// BR#6179: Read recent workflow runs on `base` (and on `tip_sha`) for
    /// level-based deploy coverage and redundant-queued-run detection.
    /// BR#27348: when that window holds no deploy run for the exact tip, the
    /// covering deployment is recovered from outside it — a frozen tip keeps
    /// collecting scheduled runs, and past 100 of them the deploy run leaves
    /// the newest-first page while the lane still needs its proof.
    fn workflow_runs(&self, repo: &str, base: &str, tip_sha: &str, required: &[String]) -> Vec<DeployWorkflowRun> {
        let mut combined: Vec<DeployWorkflowRun> = Vec::new();
        if let Ok(Value::Array(branch_runs)) = self.gh_json(&[
            "api",
            &format!("repos/{repo}/actions/runs?branch={base}&per_page=30"),
            "--jq",
            "[.workflow_runs[] | {id, run_attempt, name, path, head_sha, event, status, conclusion, html_url}]",
        ]) {
            for r in parse_deploy_workflow_runs(&branch_runs) {
                if !combined.iter().any(|x| x.id == r.id) {
                    combined.push(r);
                }
            }
        }
        if !tip_sha.is_empty() {
            if let Some(sha_runs) = self.workflow_runs_for_sha(repo, tip_sha) {
                merge_exact_workflow_runs(&mut combined, sha_runs);
            }
            if !tip_has_deploy_run(&combined, tip_sha, required) {
                self.recover_tip_workflow_runs(repo, base, tip_sha, required, &mut combined);
            }
        }
        combined
    }

    /// BR#27348: recover the exact tip's deploy runs from outside the
    /// newest-100 window. Only reached when the window holds none, so a
    /// healthy fresh tip never pays for it. Three bounded reads: the lane's
    /// deploy workflow by file (whatever event started it), then the two
    /// events a merge tip's deploy arrives on (a push, or a re-dispatch).
    fn recover_tip_workflow_runs(
        &self,
        repo: &str,
        base: &str,
        tip_sha: &str,
        required: &[String],
        combined: &mut Vec<DeployWorkflowRun>,
    ) {
        const PROJECTION: &str =
            "[.workflow_runs[] | {id, run_attempt, name, path, head_sha, event, status, conclusion, html_url}]";
        let absorb = |runs: Value, combined: &mut Vec<DeployWorkflowRun>| {
            if let Value::Array(runs) = runs {
                merge_exact_workflow_runs(
                    combined,
                    parse_deploy_workflow_runs(&runs).into_iter().filter(|run| run.head_sha == tip_sha),
                );
            }
        };
        if let Some(file) = infer_deploy_workflow(required, combined) {
            let runs = self.gh_json(&[
                "api",
                &format!("repos/{repo}/actions/workflows/{file}/runs?branch={base}&per_page=40"),
                "--jq",
                PROJECTION,
            ]);
            if let Ok(runs) = runs {
                absorb(runs, combined);
            }
        }
        for event in ["push", "workflow_dispatch"] {
            let runs = self.gh_json(&[
                "api",
                &format!("repos/{repo}/actions/runs?head_sha={tip_sha}&event={event}&per_page=100"),
                "--jq",
                PROJECTION,
            ]);
            if let Ok(runs) = runs {
                absorb(runs, combined);
            }
        }
    }

    fn pr_commit_rows(&self, repo: &str, n: i64) -> Vec<PrCommit> {
        // Slurp all pages atomically. A malformed or partial reply cannot
        // establish signatures or branch ownership.
        let out = self.gh_json(&["api", &format!("repos/{repo}/pulls/{n}/commits"), "--paginate", "--slurp"]);
        let Ok(Value::Array(pages)) = out else { return vec![]; };
        let mut commits = Vec::new();
        for page in pages {
            let Value::Array(rows) = page else { return vec![]; };
            for row in rows {
                let Some(sha) = vstr(&row, "sha").filter(|sha| !sha.is_empty()) else { return vec![]; };
                commits.push(PrCommit {
                    sha: sha.into(),
                    verified: row.pointer("/commit/verification/verified").and_then(Value::as_bool).unwrap_or(false),
                    login: row.pointer("/author/login").and_then(Value::as_str).unwrap_or("").into(),
                });
            }
        }
        commits
    }

    fn pr_commits(&self, repo: &str, n: i64) -> Vec<(String, bool)> {
        self.pr_commit_rows(repo, n).into_iter().map(|c| (c.sha, c.verified)).collect()
    }

    fn pr_commit_logins(&self, repo: &str, n: i64) -> Vec<String> {
        self.pr_commit_rows(repo, n).into_iter().map(|c| c.login).collect()
    }

    /// Trial merge (plumbing, no worktree): {clean, files} for the bounce
    /// brief. `git merge-tree --write-tree --name-only --no-messages` exits
    /// 1 on conflict and names the files; line 0 is the (partial) tree oid.
    /// CAUTION (BR#3935, probed on git 2.50): merge-tree exits 1 for a BAD
    /// OBJECT too ("not something we can merge") — the same code as a real
    /// conflict — so both inputs are verified commits FIRST
    /// (`git cat-file -e`), and exit 1 can only ever mean a genuine
    /// conflict. Any other failure is an Err — it used to be folded into
    /// `clean=false`, producing a lying bounce with an empty conflict list.
    /// `--no-messages` keeps the file list pure — without it the
    /// informational "Auto-merging …" / "CONFLICT (content) …" lines land
    /// in the parsed files and ride the bounce brief as fake filenames.
    fn trial_merge(&self, base: &str, head_sha: &str) -> Result<(bool, Vec<String>), String> {
        self.sh("git", &["fetch", "--quiet", "origin", base])?;
        self.trial_merge_at(&format!("origin/{base}"), head_sha)
    }

    fn trial_merge_at(&self, base_ref: &str, head_sha: &str) -> Result<(bool, Vec<String>), String> {
        for obj in [base_ref, head_sha] {
            if self.sh("git", &["cat-file", "-e", &format!("{obj}^{{commit}}")]).is_err() {
                return Err(format!(
                    "trial merge aborted: {obj} is not a commit object in {} — fetch it explicitly first (BR#3935: merge-tree cannot be trusted to say so)",
                    self.workdir
                ));
            }
        }
        let mut command = Command::new("git");
        command.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", base_ref, head_sha])
            .current_dir(&self.workdir);
        let out = train_command_output(command, self.operation_budget(SCAN_BUDGET)?)?;
        if out.status.success() {
            return Ok((true, vec![]));
        }
        if out.status.code() != Some(1) {
            return Err(format!(
                "git merge-tree {} {} failed ({}) — not a conflict verdict, fail-closed: {}",
                base_ref,
                head_sha,
                out.status,
                trunc(String::from_utf8_lossy(&out.stderr).trim(), 300)
            ));
        }
        let files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .skip(1)
            .collect();
        Ok((false, files))
    }

    /// Fetch the PR head EXPLICITLY before any local git op names it
    /// (BR#3935). The executor's git plumbing runs against a local clone
    /// (MERGE_TRAIN_WORKDIR / the managed clone cache): a head authored on
    /// another box is a bad object there, and `git merge-base` exit 128 used
    /// to read as `behind=true` — a lying bounce with an empty conflict list.
    /// GitHub serves `refs/pull/<n>/head` to anyone who can read the repo;
    /// head_sha itself always comes from live pr_facts (headRefOid).
    fn fetch_pr_head(&self, n: i64) -> Result<(), String> {
        self.fetch_pr_head_verified(n, None, None)
    }

    /// BR#23913 — `fetch_pr_head` with the sha-pinned head-BRANCH fallback.
    /// Live 2026-11-30 (PR #4208, state-vector/superpositional, held 129+
    /// minutes): GitHub GENUINELY lacks `refs/pull/<n>/head` while
    /// `refs/pull/<n>/merge` AND the head branch `refs/heads/<headRef>` both
    /// exist — verified from two independent accounts, the branch tip equal
    /// to the PR's headRefOid. BR#3935's fail-closed exclusion is correct
    /// for an unreadable head, but with no fallback the PR was excluded from
    /// the batch FOREVER: every tick fetched the same missing ref, every
    /// tick skipped the member as not-known-clean. The fallback fetches the
    /// head branch instead and admits it ONLY when the branch's resolved
    /// commit equals the PR's live headRefOid — sha-pinned and therefore
    /// content-identical to what `refs/pull/<n>/head` would have served. A
    /// moved branch (mismatch), a cross-repo PR whose head branch is absent
    /// from origin, or a missing pin still fails closed exactly as before.
    fn fetch_pr_head_verified(&self, n: i64, head_ref: Option<&str>, expected_head: Option<&str>) -> Result<(), String> {
        let pull_ref = format!("+refs/pull/{n}/head");
        match self.sh("git", &["fetch", "--quiet", "origin", &pull_ref]) {
            Ok(_) => Ok(()),
            Err(pull_error) => {
                let (head_ref, expected_head) = match (head_ref, expected_head) {
                    (Some(r), Some(h)) if !r.is_empty() && !h.is_empty() => (r, h),
                    _ => return Err(pull_error), // no pin to verify against — the old fail-closed law
                };
                // keep a hostile/odd head ref name from reaching git as an argument
                self.sh("git", &["check-ref-format", &format!("refs/heads/{head_ref}")])
                    .map_err(|e| format!("PR #{n}: pull ref missing and head ref {head_ref} is not a valid branch name — {e}"))?;
                self.sh("git", &["fetch", "--quiet", "origin", &format!("refs/heads/{head_ref}")])
                    .map_err(|e| format!("PR #{n}: refs/pull/{n}/head missing ({}) and the head branch {head_ref} is unreadable — {e}", trunc(&pull_error, 120)))?;
                let resolved = self.sh("git", &["rev-parse", "--verify", "FETCH_HEAD^{commit}"])
                    .map_err(|e| format!("PR #{n}: the head branch {head_ref} fetched but its commit is unreadable — {e}"))?;
                if !resolved.trim().eq_ignore_ascii_case(expected_head) {
                    return Err(format!(
                        "PR #{n}: refs/pull/{n}/head missing and the head branch {head_ref} resolved {}, not the PR's live head {expected_head} — refusing the fallback (fail-closed: the branch moved or is not this PR's head)",
                        resolved.trim()));
                }
                Ok(())
            },
        }
    }

    /// BR#4996 batch plumbing: a candidate head's changed-file set — `git
    /// diff --name-only merge-base(origin/base, head)..head`. The PR head is
    /// fetched EXPLICITLY first (BR#3935); a git failure is an Err, never a
    /// silently-empty set (the caller excludes the member as not-known-clean).
    /// BR#23913: the fetch carries the sha-pinned head-branch fallback —
    /// `head_ref` is the PR's live headRefName, `head_sha` its headRefOid
    /// (the pin); a PR whose pull ref GitHub genuinely lacks is admitted
    /// through its head branch only when the branch resolves to the exact
    /// pinned head. Callers without the PR facts pass None and keep the old
    /// fail-closed law.
    fn pr_file_set(&self, base: &str, n: i64, head_sha: &str, head_ref: Option<&str>) -> Result<crate::train_gate::FileSet, String> {
        self.fetch_pr_head_verified(n, head_ref, Some(head_sha))?;
        let mb = self.sh("git", &["merge-base", &format!("origin/{base}"), head_sha])?;
        let out = self.sh("git", &["diff", "--name-only", &mb, head_sha])?;
        Ok(out.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
    }

    /// BR#4996 batch plumbing: do two candidate heads conflict head-vs-head?
    /// Three-valued (BR#3935): true / false / CANNOT-READ (Err) — a merge-tree
    /// exit ∉ {0, 1} is never folded into a conflict verdict.
    fn heads_conflict(&self, a: &str, b: &str) -> Result<bool, String> {
        for obj in [a.to_string(), b.to_string()] {
            let known = Command::new("git")
                .args(["cat-file", "-e", &format!("{obj}^{{commit}}")])
                .current_dir(&self.workdir)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !known {
                return Err(format!(
                    "conflict probe aborted: {obj} is not a commit object in {} — fetch it explicitly first (BR#3935: merge-tree cannot be trusted to say so)",
                    self.workdir
                ));
            }
        }
        let out = Command::new("git")
            .args(["merge-tree", "--write-tree", "--name-only", "--no-messages", a, b])
            .current_dir(&self.workdir)
            .output()
            .map_err(|e| e.to_string())?;
        match out.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            code => Err(format!(
                "git merge-tree {a} {b} failed ({code:?}) — not a conflict verdict, fail-closed: {}",
                trunc(String::from_utf8_lossy(&out.stderr).trim(), 300)
            )),
        }
    }

    /// BR#4689 L1.4: is `new_head` a MECHANICAL move of `old_head` — the same
    /// patch series rebased (same patch-ids, same order, no content delta)?
    /// The two ranges EXCLUDE the base branch explicitly (`base_ref..old` vs
    /// `base_ref..new`): the merge-base-anchored `old...new` form would count
    /// the base's own advance as an added patch and read every rebase onto a
    /// moved main as substantive. `git range-diff` answers the patch-ids:
    /// every line an `=` pair ⇒ mechanical; any added/removed/rewritten patch
    /// (`<` / `>` / `!`) ⇒ substantive. Three-valued like `is_ancestor`: a git
    /// failure is an Err, never a silent "not mechanical" — the caller treats
    /// cannot-prove as NO carry (fail-closed to the coverage bounce).
    fn mechanical_rebase(&self, base_ref: &str, old_head: &str, new_head: &str) -> Result<String, String> {
        // The production caller supplies the lane name (e.g. "main"), NOT
        // a local branch. Fetch an explicit tracking ref and pin its commit:
        // fetching origin/main never advances a stale local main, and a
        // later fetch must not change the base halfway through the proof.
        let branch = base_ref.strip_prefix("origin/").unwrap_or(base_ref);
        self.sh("git", &["check-ref-format", &format!("refs/heads/{branch}")])?;
        let remote_ref = format!("refs/remotes/origin/{branch}");
        self.sh("git", &["fetch", "--quiet", "origin", &format!("+refs/heads/{branch}:{remote_ref}")])?;
        let base_sha = self.sh("git", &["rev-parse", "--verify", &format!("{remote_ref}^{{commit}}")])?;
        // phase 1 — sync: a stamped head
        // orphaned by a force-push is under no fetched ref — GitHub serves
        // fetch-by-sha, so each missing probe head is fetched by name. A miss
        // stays an honest cannot-prove (phase 2), never a silent carry.
        for head in [old_head, new_head] {
            if !self.commit_object_present(head) {
                self.sh("git", &["fetch", "--quiet", "origin", head])?;
            }
        }
        // phase 2 — verify: every probe object must be a readable commit;
        // anything else aborts the proof (BR#3935 posture: fail closed).
        let base_obj = format!("{base_sha}^{{commit}}");
        for obj in [&base_obj, old_head, new_head] {
            if !self.commit_object_present(obj) {
                return Err(format!(
                    "mechanical check aborted: {obj} is not a commit object in {} — cannot prove the head move content-preserving (BR#3935 posture: fail closed)",
                    self.workdir
                ));
            }
        }
        // range-diff omits merge commits. Prove the actual integration tree
        // before carrying a review across a GitHub-generated branch update.
        let parents = self.sh("git", &["show", "-s", "--format=%P", new_head])?;
        let parents: Vec<_> = parents.split_whitespace().collect();
        if let [first, second] = parents.as_slice() {
            let base_parent = if *first == old_head { second } else if *second == old_head { first }
                else { return Err("Updated merge does not include the reviewed head as a parent".into()); };
            if !self.is_ancestor(base_parent, &base_sha)? {
                return Err("Updated branch does not merge the reviewed head with the lane base".into());
            }
            let merged = self.sh("git", &["merge-tree", "--write-tree", old_head, base_parent])?;
            let new_tree = self.sh("git", &["rev-parse", &format!("{new_head}^{{tree}}")])?;
            if merged.lines().next().map(str::trim) != Some(new_tree.trim()) {
                return Err("Updated branch tree differs from the clean trial merge".into());
            }
            return Ok(format!("clean merge tree for {old_head} and {base_parent} against {base_sha}"));
        }
        let merges = self.sh("git", &["rev-list", "--merges", old_head, new_head, "--not", &base_sha])?;
        if parents.len() > 1 || !merges.trim().is_empty() {
            // A branch repair can flatten the gateway's integration merge.
            // Accept that rewrite only on the same lane base commit and
            // only when the complete reviewed and rewritten trees match.
            if let [new_base] = parents.as_slice() {
                let old_parents = self.sh("git", &["show", "-s", "--format=%P", old_head])?;
                let old_parents: Vec<_> = old_parents.split_whitespace().collect();
                if let [_, old_base] = old_parents.as_slice() {
                    if old_base == new_base && self.is_ancestor(new_base, &base_sha)? {
                        let old_tree = self.sh("git", &["rev-parse", &format!("{old_head}^{{tree}}")])?;
                        let new_tree = self.sh("git", &["rev-parse", &format!("{new_head}^{{tree}}")])?;
                        if old_tree == new_tree {
                            return Ok(format!("identical Git tree {new_tree} at reviewed {old_head} and rewritten {new_head}, both integrated with lane base {new_base}"));
                        }
                    }
                }
            }
            return Err("Updated branch includes merges outside the proven integration".into());
        }
        // Linear rebase: each patch must survive unchanged and in order.
        let out = Command::new("git")
            .args([
                "range-diff",
                "--no-color",
                &format!("{base_sha}..{old_head}"),
                &format!("{base_sha}..{new_head}"),
            ])
            .current_dir(&self.workdir)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "git range-diff {base_sha}..{old_head} {base_sha}..{new_head} failed ({}) — cannot prove the head move mechanical, fail-closed: {}",
                out.status,
                trunc(String::from_utf8_lossy(&out.stderr).trim(), 300)
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let pairs = range_diff_equal_pairs(&text).ok_or_else(|| {
            format!("git range-diff shows a NON-mechanical move (added/removed/rewritten patch lines) old {old_head} → new {new_head}")
        })?;
        Ok(format!("git range-diff {base_sha}..{old} {base_sha}..{new} — {pairs} patch-id pair(s), all '=' (content-preserving rebase; fetched {remote_ref})", old = &old_head[..old_head.len().min(9)], new = &new_head[..new_head.len().min(9)]))
    }

    /// One object's local presence (BR#4689 L1.4 probe): `git cat-file -e`
    /// success is the only truth; a spawn failure reads as ABSENT, never as
    /// present — a missing object can never be waved through as probeable.
    fn commit_object_present(&self, obj: &str) -> bool {
        Command::new("git")
            .args(["cat-file", "-e", obj])
            .current_dir(&self.workdir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Ancestry is a three-valued answer: true / false / CANNOT-READ. Only
    /// the first two are bools — a git failure (exit ∉ {0, 1}, e.g. a bad
    /// object) is an Err, never a silent `false` (BR#3935: exit 128 used to
    /// read as behind=true). Callers decide what CANNOT-READ means: the
    /// merge arm fails the tick closed; the awaiting-CI reconcile defers to
    /// its live pr_facts double-check.
    fn is_ancestor(&self, a: &str, b: &str) -> Result<bool, String> {
        #[cfg(test)]
        if let Some(mock) = &self.sh_mock {
            if let Some(result) = mock("git", &["merge-base", "--is-ancestor", a, b]) {
                return result.map(|value| value.trim() != "false");
            }
        }
        let out = Command::new("git")
            .args(["merge-base", "--is-ancestor", a, b])
            .current_dir(&self.workdir)
            .output()
            .map_err(|e| e.to_string())?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            code => Err(format!(
                "git merge-base --is-ancestor {a} {b} failed ({code:?}) — cannot read ancestry, fail-closed: {}",
                trunc(String::from_utf8_lossy(&out.stderr).trim(), 300)
            )),
        }
    }
}

/// BR#5623: fold paginated check-run pages into MainCheckRuns. A `None`
/// page (gh/parse failure) fails CLOSED — empty vec, never a partial read:
/// downstream classifies empty as an "empty" verdict and blocks the lane,
/// which is the safe direction (a partial page-1-only read is exactly the
/// bug that killed the lane for 10.6h).
fn check_runs_from_pages(pages: &[Option<Vec<Value>>]) -> Vec<MainCheckRun> {
    let mut runs = Vec::new();
    for page in pages {
        let arr = match page {
            None => return vec![],
            Some(a) => a,
        };
        runs.extend(arr.iter().map(|r| MainCheckRun {
            id: r.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            source: match r.pointer("/check_suite/id").and_then(Value::as_i64).filter(|id| *id > 0) {
                // BR#9268: the producer class is derived from the provider
                // payload itself — the check run's GitHub URL shape — at read
                // time, so every downstream identity (obligation grouping,
                // dispatch target) separates a native Actions job from an
                // API-published report sharing name/app/suite.
                Some(suite_id) => crate::train_gate::CheckSource::CheckRun {
                    suite_id,
                    app_id: r.pointer("/app/id").and_then(Value::as_i64).unwrap_or(0),
                    producer: crate::train_gate::check_run_producer(r.get("html_url").and_then(Value::as_str)),
                },
                None => crate::train_gate::CheckSource::Unknown,
            },
            name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            status: r.get("status").and_then(|v| v.as_str()).map(String::from),
            conclusion: r.get("conclusion").and_then(|v| v.as_str()).map(String::from),
            html_url: r.get("html_url").and_then(|v| v.as_str()).map(String::from),
        }));
    }
    runs
}

/// BR#6142: extract workflow-level `startup_failure` runs from `/actions/runs`
/// when the newest non-cancelled run of a workflow on the commit died at
/// startup (producing 0 job check-runs in `/commits/{sha}/check-runs`).
fn workflow_startup_failures(wf_runs: &[Value]) -> Vec<MainCheckRun> {
    let mut by_name: Vec<(String, Vec<MainCheckRun>)> = Vec::new();
    for r in wf_runs {
        let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        let item = MainCheckRun {
            id: r.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            source: match r.get("workflow_id").and_then(Value::as_i64).filter(|id| *id > 0) {
                Some(workflow_id) => crate::train_gate::CheckSource::WorkflowRun { workflow_id, run_attempt: r.get("run_attempt").and_then(Value::as_u64).unwrap_or(1) },
                None => crate::train_gate::CheckSource::Unknown,
            },
            name: name.clone(),
            status: r.get("status").and_then(|v| v.as_str()).map(String::from),
            conclusion: r.get("conclusion").and_then(|v| v.as_str()).map(String::from),
            html_url: r.get("html_url").and_then(|v| v.as_str()).map(String::from),
        };
        match by_name.iter_mut().find(|(n, _)| *n == name) {
            Some((_, list)) => list.push(item),
            None => by_name.push((name, vec![item])),
        }
    }
    let mut out = Vec::new();
    for (_, mut list) in by_name {
        list.sort_by(|a, b| b.id.cmp(&a.id));
        if let Some(judge) = list.into_iter().find(|r| r.conclusion.as_deref() != Some("cancelled")) {
            if judge.conclusion.as_deref() == Some("startup_failure") {
                out.push(judge);
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CheckRetryTarget {
    CheckRun { id: i64 },
    ActionsJob { id: i64 },
    WorkflowRun { id: i64 },
}

impl CheckRetryTarget {
    fn endpoint(&self, repo: &str) -> String {
        match self {
            Self::CheckRun { id } => format!("repos/{repo}/check-runs/{id}/rerequest"),
            Self::ActionsJob { id } => format!("repos/{repo}/actions/jobs/{id}/rerun"),
            Self::WorkflowRun { id } => format!("repos/{repo}/actions/runs/{id}/rerun"),
        }
    }
}

fn check_retry_target(repo: &str, run: &MainCheckRun) -> Result<CheckRetryTarget, String> {
    use crate::train_gate::{CheckRunProducer, CheckSource, GITHUB_ACTIONS_APP_ID};
    if run.id <= 0 { return Err("Cannot retry a check without a positive GitHub id".into()); }
    match &run.source {
        CheckSource::Unknown => Err("Cannot retry an untyped observation; refresh GitHub source identity".into()),
        CheckSource::WorkflowRun { .. } => Ok(CheckRetryTarget::WorkflowRun { id: run.id }),
        // BR#9268: the dispatch aim is producer-typed. The Actions job id is
        // not the Checks API id — read the job's explicit GitHub URL, scoped
        // to this repository; never guess.
        CheckSource::CheckRun { producer: CheckRunProducer::ActionsJob, .. } => {
            let prefix = format!("https://github.com/{repo}/actions/runs/");
            if let Some(path) = run.html_url.as_deref().and_then(|url| url.strip_prefix(&prefix)) {
                let parts: Vec<_> = path.split('/').collect();
                if parts.len() == 3 && parts[1] == "job" {
                    if let (Ok(workflow), Ok(job)) = (parts[0].parse::<i64>(), parts[2].parse::<i64>()) {
                        if workflow > 0 && job > 0 { return Ok(CheckRetryTarget::ActionsJob { id: job }); }
                    }
                }
                return Err("Actions check URL does not identify a dispatchable job".into());
            }
            if run.html_url.as_deref().is_some_and(|url| url.contains("/actions/runs/")) {
                return Err("Actions job URL belongs to a different repository".into());
            }
            Err("A native Actions job observation without its actions/runs URL cannot be dispatched — fail-closed (BR#9268)".into())
        }
        // A published check run created by the GitHub Actions app is a
        // REPORT (deploy-health-record publishes the gate verdict with
        // GITHUB_TOKEN): `check-runs/{id}/rerequest` re-executes nothing —
        // the BR#9081 no-op burn. Dispatch the producing workflow or the
        // native gate job instead; never rerequest the shell.
        CheckSource::CheckRun { app_id, producer: CheckRunProducer::Published, .. } if *app_id == GITHUB_ACTIONS_APP_ID => {
            Err("A GitHub Actions app published check run is a report, not a job — rerequest re-executes nothing (BR#9268); dispatch the native gate job or the producing workflow".into())
        }
        // A third-party app's published check run honors
        // `check_run.rerequested` — the app re-runs it.
        CheckSource::CheckRun { producer: CheckRunProducer::Published, .. } => Ok(CheckRetryTarget::CheckRun { id: run.id }),
        // Unclassified URL: the producer cannot be identified from the
        // provider payload — fail-closed, never dispatch on a guess.
        CheckSource::CheckRun { producer: CheckRunProducer::Unclassified, .. } => {
            Err("Cannot classify this check run's producer from its URL — fail-closed, never dispatch on a guess (BR#9268)".into())
        }
    }
}

/// BR#8824 closed retry purpose — why this dispatch re-requests a check. The
/// hub validates the purpose against its own lane evidence: a
/// `stale_destination_gate` retry is licensed only by the lane's current
/// canonical green deploy coverage (scoped to the receipt the hub derives);
/// an `ordinary_head_check` keeps the permanent [task, head, obligation]
/// budget. The caller never asserts green itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckRetryPurpose {
    OrdinaryHeadCheck,
    StaleDestinationGate { pr: i64 },
}

impl CheckRetryPurpose {
    fn wire(&self) -> &'static str {
        match self {
            Self::OrdinaryHeadCheck => "ordinary_head_check",
            Self::StaleDestinationGate { .. } => "stale_destination_gate",
        }
    }
}

fn dispatch_check_retry(ctx: &mut Ctx, repo: &str, base: &str, task: &str, head: &str, run: &MainCheckRun, purpose: CheckRetryPurpose) -> Result<(), String> {
    let target = check_retry_target(repo, run)?;
    let reservation = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "check_retry": {
        "kind": "reserve", "task_id": task, "head_sha": head, "name": run.name, "source": run.source, "target": target,
        "purpose": purpose.wire(),
        "pr": match purpose { CheckRetryPurpose::StaleDestinationGate { pr } => Some(pr), _ => None },
    } }))?;
    if reservation.get("kind").and_then(Value::as_str) != Some("reserved") {
        return Err(format!("Retry budget consumed for this head/obligation: {}", reservation));
    }
    let key = reservation.get("key").and_then(Value::as_str).ok_or("Retry reservation missing key")?;
    let endpoint = target.endpoint(repo);
    let result = ctx.sh("gh", &["api", &endpoint, "-X", "POST"]);
    // A lost response is an unknown effect, never permission to repeat. The
    // durable prepared reservation already fences restarts and lease takeovers.
    ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "check_retry": {
        "kind": "result", "key": key, "outcome": if result.is_ok() { "dispatched" } else { "outcome_unknown" },
        "receipt": match &result { Ok(_) => endpoint.clone(), Err(e) => e.clone() },
    } }))?;
    result.map(|_| ())
}

/// BR#27348: does the observed run set already carry a deploy run for the
/// exact tip? Drives the outside-window recovery in `workflow_runs`.
fn tip_has_deploy_run(runs: &[DeployWorkflowRun], tip_sha: &str, required: &[String]) -> bool {
    runs.iter().any(|run| run.head_sha == tip_sha && is_deploy_workflow_run(run, required))
}

fn merge_exact_workflow_runs(combined: &mut Vec<DeployWorkflowRun>, exact: impl IntoIterator<Item = DeployWorkflowRun>) {
    for run in exact {
        if let Some(prior) = combined.iter_mut().find(|prior| prior.id == run.id) {
            // Reruns retain the run ID; the exact read wins equal attempts.
            if run.run_attempt >= prior.run_attempt {
                *prior = run;
            }
        } else {
            combined.push(run);
        }
    }
}

fn parse_deploy_workflow_runs(wf_runs: &[Value]) -> Vec<DeployWorkflowRun> {
    let mut out = Vec::new();
    for r in wf_runs {
        let id = r.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let head_sha = r.get("head_sha").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if id <= 0 || name.is_empty() {
            continue;
        }
        out.push(DeployWorkflowRun {
            id,
            run_attempt: r.get("run_attempt").and_then(|v| v.as_i64()),
            name,
            path: r.get("path").and_then(|v| v.as_str()).map(String::from),
            head_sha,
            event: r.get("event").and_then(|v| v.as_str()).map(String::from),
            status: r.get("status").and_then(|v| v.as_str()).map(String::from),
            conclusion: r.get("conclusion").and_then(|v| v.as_str()).map(String::from),
            html_url: r.get("html_url").and_then(|v| v.as_str()).map(String::from),
            apply_job_conclusion: None,
        });
    }
    out
}

fn apply_conclusion_from_complete_jobs(jobs: &Value) -> Option<String> {
    let rows = jobs.get("jobs").and_then(Value::as_array)?;
    if jobs.get("total_count").and_then(Value::as_u64)? != rows.len() as u64 {
        return None;
    }
    let actual_apply = rows.iter().filter(|job| {
        job.get("name").and_then(Value::as_str).is_some_and(|name| {
            name.starts_with("deploy / Deploy to ") || name.starts_with("Deploy to ")
        })
    }).collect::<Vec<_>>();
    if let [job] = actual_apply.as_slice() {
        if job.get("status").and_then(Value::as_str) == Some("completed") {
            return job.get("conclusion").and_then(Value::as_str)
                .filter(|result| matches!(*result, "success" | "skipped")).map(String::from);
        }
        return None;
    }
    // The reusable deploy job retains its wrapper name if cancellation kept
    // the ref guard from passing. Both receipts are required for this shape.
    let completed_as = |name, conclusion| rows.iter().any(|job| {
        job.get("name").and_then(Value::as_str) == Some(name)
            && job.get("status").and_then(Value::as_str) == Some("completed")
            && job.get("conclusion").and_then(Value::as_str) == Some(conclusion)
    });
    (actual_apply.is_empty()
        && completed_as("deploy", "skipped")
        && completed_as("Ref guard (main or verified recovery)", "cancelled"))
        .then(|| "skipped".to_string())
}

#[cfg(test)]
#[test]
fn pre_apply_wrapper_needs_both_exact_terminal_job_receipts() {
    let receipt = json!({"total_count":2, "jobs":[
        {"name":"deploy", "status":"completed", "conclusion":"skipped"},
        {"name":"Ref guard (main or verified recovery)", "status":"completed", "conclusion":"cancelled"}
    ]});
    assert_eq!(apply_conclusion_from_complete_jobs(&receipt).as_deref(), Some("skipped"));
    let mut without_complete_page = receipt.clone();
    without_complete_page["total_count"] = json!(3);
    assert_eq!(apply_conclusion_from_complete_jobs(&without_complete_page), None);
    let mut with_passed_guard = receipt;
    with_passed_guard["jobs"][1]["conclusion"] = json!("success");
    assert_eq!(apply_conclusion_from_complete_jobs(&with_passed_guard), None);
    let applied = json!({"total_count":2, "jobs":[
        {"name":"deploy / Deploy to dev", "status":"completed", "conclusion":"success"},
        {"name":"deploy / Dry-run deploy (no mutation)", "status":"completed", "conclusion":"skipped"}
    ]});
    assert_eq!(apply_conclusion_from_complete_jobs(&applied).as_deref(), Some("success"));
}

/// Resolve immutable apply receipts for exact completed attempts. Keep
/// successful reads across ticks, with an attempt-specific cache key.
fn attach_apply_proof(
    ctx: &mut Ctx,
    repo: &str,
    tip_sha: &str,
    required: &[String],
    runs: &mut [DeployWorkflowRun],
    for_failed_descendant: bool,
) {
    if tip_sha.is_empty() {
        return;
    }
    for r in runs.iter_mut() {
        if r.head_sha != tip_sha || r.apply_job_conclusion.is_some()
            || r.status.as_deref() != Some("completed") {
            continue;
        }
        let needs_proof = match r.conclusion.as_deref() {
            Some("cancelled") => is_deploy_workflow_run(r, required),
            Some("success") => sole_required_workflow_file(required).is_some_and(|file| workflow_path_matches(r, file)),
            Some("failure") if for_failed_descendant =>
                sole_required_workflow_file(required).is_some_and(|file| workflow_path_matches(r, file)),
            _ => false,
        };
        if !needs_proof {
            continue;
        }
        let attempt = r.run_attempt.unwrap_or(1);
        let key = (r.id, attempt);
        if let Some(proof) = ctx.apply_proof_by_attempt.get(&key) {
            r.apply_job_conclusion = Some(proof.clone());
            continue;
        }
        let route = format!(
            "repos/{repo}/actions/runs/{}/attempts/{attempt}/jobs?per_page=100",
            r.id
        );
        let Ok(jobs) = ctx.gh_json(&["api", &route, "--jq", "{total_count,jobs:[.jobs[]|{name,status,conclusion}]}"]) else {
            continue;
        };
        if let Some(proof) = apply_conclusion_from_complete_jobs(&jobs) {
            ctx.apply_proof_by_attempt.insert(key, proof.clone());
            r.apply_job_conclusion = Some(proof);
        }
    }
}

/// BR#4694 (L4.3): is this card the train canary's synthetic fixture?
/// The canary stamps `meta.canary=true` on its card; the `train-canary` tag
/// is accepted as a legacy/alias marker. Canary rides ride the REAL lane but
/// their ledger events are tagged `canary=true` (throughput metrics exclude
/// them) and they never file human-leg asks — they test mechanics, not
/// judgment; their own watcher (`bridge train-canary`) owns the alarm.
pub fn card_is_canary(card: &Value) -> bool {
    if card.pointer("/meta/canary").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    card.get("tags")
        .and_then(|t| t.as_array())
        .map(|tags| tags.iter().filter_map(|t| t.as_str()).any(|t| t == "train-canary"))
        .unwrap_or(false)
}

/// The `"canary": true` stamp for train_event bodies (BR#4694): inserted
/// only when true — a missing key means "not canary" to legacy hubs, and the
/// ledger's metrics filter keys on the key's presence.
fn stamp_canary(ev: &mut Value, canary: bool) {
    if canary {
        if let Some(map) = ev.as_object_mut() {
            map.insert("canary".into(), json!(true));
        }
    }
}

fn vstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

/// Pure parse of `git range-diff --no-color old...new` output (BR#4689 L1.4):
/// `Some(pairs)` iff EVERY line is an `=` pair (`1: abc1234 = 2: def5678 fix`)
/// and there is at least one — same patch-ids, same order, no content delta.
/// Any added (`-:  ------- > 2: …`), removed (`1: … < -:  -------`) or
/// rewritten (`… ! …`) row, or unparseable output, is `None` — a substantive
/// move; the caller never carries on a None.
fn range_diff_equal_pairs(text: &str) -> Option<usize> {
    let mut pairs = 0usize;
    for raw in text.lines() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let (idx, rest) = t.split_once(": ")?;
        if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
            return None; // an added patch's row starts "-: …"
        }
        let mut it = rest.split_whitespace();
        it.next()?; // the old-side abbreviated sha
        match it.next()? {
            "=" => pairs += 1,
            _ => return None, // "!" rewritten · "<" removed · ">" added · anything else unparsed
        }
    }
    (pairs > 0).then_some(pairs)
}

/// BR#4689 L1.4 probe: when the live head is NOT covered by the leg's chain,
/// try to prove the move mechanical (same patch-ids, content-preserving
/// rebase). Returns the proof only when the chain has a contiguous tip, the
/// tip ≠ live head, both objects are readable, and range-diff says all-'='.
/// Anything else is None — the coverage bounce stands: carry is the DEFAULT
/// path for mechanical moves, never a bypass for authored ones.
fn probe_mechanical_move(
    ctx: &Ctx,
    pr: i64,
    base: &str,
    leg: &TrainLeg,
    head_sha: &str,
) -> Option<MechanicalMove> {
    let tip = carry_chain_tip(leg.head_sha_at_acceptance.as_deref().unwrap_or(""), leg.carry.as_ref())?;
    if tip.eq_ignore_ascii_case(head_sha) {
        return None; // covered after all — no probe needed
    }
    // fetch the live head explicitly before any local op names it (BR#3935)
    let _ = ctx.fetch_pr_head(pr);
    match ctx.mechanical_rebase(base, &tip, head_sha) {
        Ok(evidence) => {
            // operability: the proof is a log event too — the carry arm logs
            // the ACTION later; the probe's own outcome belongs in the tick
            // trail, success and failure alike (re-review round-5 finding).
            log(None, &format!("mechanical-carry probe (PR #{pr}): PROVED mechanical — {evidence}"));
            Some(MechanicalMove { from_head: tip, to_head: head_sha.to_string(), evidence })
        }
        Err(e) => {
            log(None, &format!("mechanical-carry probe (PR #{pr}): cannot prove — {e}; the coverage bounce stands"));
            None
        }
    }
}

/// BR#5911 (F2): the self-heal's stall fact, stamped onto the entry's
/// queue_facts payload. PRECONDITION: only called from the RerunGate arm —
/// the gate firing already proves the classification found ≥1 healable
/// deploy-health red, so `dispatched == 0` (every gh rerun attempt failed,
/// or the dispatch set resolved no run ids) is a loud contradiction: a
/// remediation reporting success while doing nothing (proactive-support:
/// a no-op loop ran 5h on PR #2707 logging "dispatched 0" every tick).
/// The hub panel and the starvation duty read the stamp off train.status;
/// the next walk's entries rebuild drops it (self-clearing on success).
fn self_heal_stall_fact(reds: usize, dispatched: usize, last_error: Option<&str>) -> Option<Value> {
    (dispatched == 0).then(|| {
        json!({
            "reds": reds,
            "dispatched": dispatched,
            "error": last_error.unwrap_or("(no run resolved — dispatch set was empty against a red verdict)"),
        })
    })
}

/// Lease renewal carries proof-of-progress (BR#4104): the last ledger action
/// this holder took and its age. The hub ignores the payload today — consuming
/// it (deny renewal on stale progress while the queue is non-empty) is the
/// filed hub-eviction follow-up. The seam is on the wire either way.
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum BranchPreparationPhase {
    Updating,
    Observing,
}

#[derive(serde::Serialize)]
struct BranchPreparation {
    pr: i64,
    head_sha: String,
    phase: BranchPreparationPhase,
}

fn renew_lease(ctx: &mut Ctx, repo: &str, base: &str) -> bool {
    renew_lease_with_preparation(ctx, repo, base, None)
}

fn renew_lease_with_preparation(ctx: &mut Ctx, repo: &str, base: &str, preparation: Option<BranchPreparation>) -> bool {
    let progress = json!({
        "progress": ctx.last_action,
        "progress_age_ms": now_ms().saturating_sub(ctx.last_action_ms),
        "holder": ctx.holder,
        "preparation": preparation,
    });
    ctx.train_lease(repo, base, "renew", json!({ "progress": progress, "merge_capable": true })).is_ok()
}

/// Release only when nothing is in flight; an awaiting-CI lane keeps the
/// lease so the next tick polls under the same holder.
fn release_if_idle(ctx: &mut Ctx, key: &str, repo: &str, base: &str) -> Result<(), String> {
    let st = ctx.mcp("train_status", json!({ "repo": repo }))?;
    let me = st.get("lanes").and_then(|l| l.as_array()).and_then(|ls| ls.iter().find(|l| vstr(l, "lane") == Some(key)));
    match me {
        Some(me) if me.get("currently").map(|c| c.is_null()).unwrap_or(true) => {
            let line_green = !me.get("stop").map(|s| !s.is_null()).unwrap_or(false);
            let r = ctx.train_lease(repo, base, "release", json!({ "line_green": line_green }))?;
            log(Some(key), &format!("lease released — {}", vstr(&r, "note").unwrap_or("idle")));
        }
        Some(_) => log(Some(key), "lease held — merge in flight, next tick renews + polls CI"),
        None => {}
    }
    Ok(())
}

/// BR#5376 method fallback: the repo refused a merge METHOD — retry the
/// remaining allowed methods (squash first), loud, and land the member.
/// The working method is remembered per-repo for the process so the batch's
/// next members go straight to it (no wasted refusal per member).
fn method_fallback_merge(ctx: &mut Ctx, key: &str, repo: &str, base: &str, pr: i64, head_sha: &str, refused_err: &str) -> Result<(), String> {
    let configured = ctx.method.clone();
    let candidates = merge_fallback_candidates(&configured, refused_merge_method(refused_err), true);
    let allowed = effective_merge_methods(ctx, repo, base)?;
    let mut last: Option<String> = None;
    for m in candidates {
        if !allowed.iter().any(|method| method.name() == m) { continue; }
        match ctx.sh("gh", &["pr", "merge", &pr.to_string(), "--repo", repo, method_flag_for(&m), "--match-head-commit", head_sha]) {
            Ok(_) => {
                ctx.note(&format!(
                    "merge-method fallback: repo refuses {} — landed PR #{pr} as {} (if unintended, check the repo/org merge-commit policy)",
                    configured, m
                ));
                log(Some(key), &format!("BR#5376 method fallback: {} refused → PR #{pr} landed via {}", configured, m));
                ctx.method_sub.insert(repo.to_string(), m);
                return Ok(());
            }
            Err(e) => {
                log(Some(key), &format!("method fallback {} refused PR #{pr}: {}", m, trunc(&e, 160)));
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| "no merge method left to try".into()))
}

/// BR#5376: per-tick stall bookkeeping, called from `drive_lane` after the
/// inner walk returns (Ok or Err) with the tick's landing truth. Pure-state
/// update; the EVENT itself fires on the next walk under the lease
/// (`stall_fire_check` at the queue_facts stamp) — the lease is guaranteed
/// there, which the event handler requires.
fn stall_settle(ctx: &mut Ctx, key: &str) {
    let batch = std::mem::take(&mut ctx.tick_batch);
    let landed = ctx.tick_landed;
    // BR#23699: a hard tick error outranks the deferral reason, but a tick
    // that ended with only write-boundary deferrals (no gh attempt, no
    // error) still carries WHY — the silent arm of the stall law.
    let err = ctx
        .tick_error
        .clone()
        .filter(|e| !e.trim().is_empty())
        .or_else(|| ctx.tick_deferred.clone())
        .unwrap_or_default();
    let (next, _fire) = stall_next(ctx.stall.get(key), &batch, landed, &err, now_ms(), stall_alarm_ticks());
    match next {
        Some(st) => {
            log(
                Some(key),
                &format!(
                    "batch stall: {} member(s) selected, 0 landed, {} tick(s) this episode{}",
                    st.members.len(),
                    st.ticks,
                    if st.fired { " — alarm fired" } else { "" }
                ),
            );
            ctx.stall.insert(key.to_string(), st);
        }
        None => {
            if ctx.stall.remove(key).is_some() {
                log(Some(key), "stall episode cleared — the batch landed (or the queue went idle)");
            }
        }
    }
}

/// BR#5186: the tri-state answer to "is the lane's base branch live on the
/// remote?" — the executor's FIRST-HAND evidence (the hub holds no VCS
/// credentials, BR#3507):
///   Live     — the branch exists: a terminal lane card is an erroneous
///              close (the BR#5130 class that killed BR#3648 and BR#5050),
///              not a retirement — the lane must reseed;
///   Missing  — 404 / not-found: the BR#4977 retirement is real — skip;
///   NoSignal — gh absent / network / auth: fail-closed, the refusal
///              stands (a flaky environment must never reseed on a guess).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseProbe {
    Live,
    Missing,
    NoSignal,
}

/// The tri-state probe (BR#5186). `base_probe_stub` (tests) decides without
/// shelling; production shells gh exactly like the BR#4977 pre-lease probe —
/// a definitive 404 ⇒ Missing, anything else transient ⇒ NoSignal
/// (fail-closed). Gated by `ctx.base_probe` so tests stay hermetic.
fn probe_base_on_remote(ctx: &Ctx, repo: &str, base: &str) -> BaseProbe {
    if let Some(stub) = ctx.base_probe_stub {
        return stub(repo, base);
    }
    if !ctx.base_probe {
        return BaseProbe::NoSignal;
    }
    match ctx.sh("gh", &["api", &format!("repos/{repo}/branches/{base}"), "--jq", ".name"]) {
        Ok(_) => BaseProbe::Live,
        Err(e) => {
            if not_found_err(&e) {
                BaseProbe::Missing
            } else {
                BaseProbe::NoSignal
            }
        }
    }
}

/// BR#5376: fires the ONE-per-episode stalled event, under the walk's lease
/// (called right after the queue_facts stamp, before phase C), when the
/// tracker crossed the threshold on a previous settle. Returns the event
/// payload and marks the episode fired.
fn stall_fire_check(ctx: &mut Ctx, key: &str, repo: &str, base: &str) -> Option<Value> {
    let threshold = stall_alarm_ticks();
    let st = ctx.stall.get_mut(key)?;
    if st.fired || st.ticks < threshold {
        return None;
    }
    st.fired = true;
    Some(json!({
        "repo": repo, "base": base, "kind": "stalled",
        "pr": 0,
        "batch_members": st.members,
        "ticks": st.ticks,
        "since": st.since_ms,
        "last_error": st.last_error,
        "reason": format!("selected {} PR(s) to merge, landed 0 across {} tick(s) — likely executor breakage; restart the gateway onto the current build", st.members.len(), st.ticks),
    }))
}

/// BR#4977: is the lane's base branch gone from the remote? A 404 /
/// not-found from `gh api repos/<repo>/branches/<base>` is definitive (the
/// branch was deleted — the lane can never advance again); every other
/// failure is transient (gh absent, network, auth, no workdir) and fails
/// OPEN — the tick proceeds and the normal paths surface the error.
/// Gated by `ctx.base_probe` so tests stay hermetic.
fn base_missing_on_remote(ctx: &Ctx, repo: &str, base: &str) -> bool {
    matches!(probe_base_on_remote(ctx, repo, base), BaseProbe::Missing)
}

/// BR#5186: the reseed ask. The base was JUST probed Live on the remote —
/// pass that first-hand evidence to the hub (`train_lane` base_live) and
/// rebuild the lane view off the fresh card's meta (the hub already
/// migrated any volatile in-flight state onto it) so this same tick can
/// drive it. The queue is left empty: the next status poll re-derives it.
fn reseed_lane(ctx: &mut Ctx, repo: &str, base: &str) -> Result<Value, String> {
    let card = ctx.mcp("train_lane", json!({ "repo": repo, "base": base, "base_live": true }))?;
    // the op returns the raw SQL row — meta/tags ride as JSON STRINGS
    // (get_artefact parses; train.lane does not). Parse defensively either way.
    let meta = match card.get("meta").cloned().unwrap_or(json!({})) {
        Value::String(s) => serde_json::from_str::<Value>(&s).unwrap_or(json!({})),
        other => other,
    };
    let lane_meta = meta.get("lane").cloned().unwrap_or(json!({}));
    Ok(json!({
        "lane": format!("{repo}@{base}"),
        "card": card.get("id").cloned().unwrap_or(Value::Null),
        "required_workflows": lane_meta.get("required_workflows").cloned().unwrap_or(json!([])),
        "ci_typical_minutes": lane_meta.get("ci_typical_minutes").cloned().unwrap_or(Value::Null),
        "burst_max": lane_meta.get("burst_max").cloned().unwrap_or(Value::Null),
        "lease": meta.get("lease").cloned().unwrap_or(Value::Null),
        "currently": meta.get("currently").cloned().unwrap_or(Value::Null),
        "stop": meta.get("stop").cloned().unwrap_or(Value::Null),
        "queue": [],
    }))
}

/// The missing-branch classifier: 404 / "not found" in gh's error text is a
/// definitive no-such-branch; anything else is not a retirement signal.
fn not_found_err(e: &str) -> bool {
    let low = e.to_lowercase();
    low.contains("404") || low.contains("not found")
}

/// BR#5376 (hotfix P0, Ray directive 2026-11-01: "im still not convinced that
/// sp main is running… just says 'checking' — which doesnt take that long").
/// The receipt: state-vector/superpositional@main selected batches every
/// tick, attempted `gh pr merge --merge` every tick, and GitHub refused EVERY
/// attempt ("GraphQL: Merge commits are not allowed on this repository") from
/// 2026-10-30T11:30:23Z onward — 945+ consecutive attempts, logged to the
/// executor's local log only, ZERO hub events, while the lane read fake-busy
/// "checking review, signatures and CI" for days. Two laws close the class:
///
/// 1. LOUD STALL (this tracker): a batch that selects members and attempts
///    merges but lands NOTHING for `STALL_ALARM_TICKS` consecutive ticks
///    fires ONE "stalled" train event per episode — the hub renders the
///    STALLED lane/banner and files the one-per-episode alarm ask (the same
///    dedupe law as base-red, BR#5265).
/// 2. METHOD FALLBACK (`is_merge_method_refusal` + `method_fallback_merge`):
///    a merge-method refusal is a REPO POLICY mismatch, not a PR defect —
///    fall back to an allowed method (squash first, the standing sp law,
///    Ray 2026-10-30) and land the member instead of failing the tick.
const STALL_ALARM_TICKS_DEFAULT: u32 = 3;

/// Env override (`MERGE_TRAIN_STALL_TICKS`) for ops; clamped to ≥2 — a
/// single transient gh blip must never page a human.
fn stall_alarm_ticks() -> u32 {
    std::env::var("MERGE_TRAIN_STALL_TICKS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|v| v.max(2))
        .unwrap_or(STALL_ALARM_TICKS_DEFAULT)
}

/// One lane's batch-stall episode state.
#[derive(Clone, Debug, PartialEq)]
struct BatchStall {
    /// Consecutive land-0 ticks (batch non-empty + nothing landed — merges
    /// refused, or every member deferred at the write boundary before any
    /// gh attempt: BR#23699's silent arm).
    ticks: u32,
    /// Episode start (ms epoch) — the display's "none landed in Xm".
    since_ms: u64,
    /// The batch members (landing order) as of the last land-0 tick.
    members: Vec<i64>,
    /// The error that ended the last land-0 tick (truncated) — the display
    /// says WHY, never a bare "stalled".
    last_error: String,
    /// true once the threshold event fired for THIS episode; resets only
    /// when the episode clears (any landing / a land-0-free tick).
    fired: bool,
}

/// The stall counter's transition law, pure for the fixture. Called once per
/// lane per tick (after the walk's landing leg settled, Ok or Err). A tick
/// counts toward the STALL episode when a batch was selected and NOTHING
/// landed — in BOTH failure arms: merges attempted and refused (the
/// BR#5376 receipt: gh refusals logged locally only) AND merges never
/// attempted because every member deferred at the write boundary (the
/// BR#23699 receipt: stacked PRs deferred on baseRefName for 705 minutes
/// with zero hub events while the lane read fake-busy "checking review,
/// signatures and CI"). An EMPTY batch is idle, not stalled, and any
/// landing resets the episode (progress is the anti-alarm).
/// Returns the next state (None = no active episode) and whether the
/// threshold event should fire this tick.
fn stall_next(
    prev: Option<&BatchStall>,
    batch: &[i64],
    landed: u32,
    last_error: &str,
    now_ms: u64,
    threshold: u32,
) -> (Option<BatchStall>, bool) {
    if batch.is_empty() || landed > 0 {
        return (None, false);
    }
    let (ticks, since_ms, was_fired) = match prev {
        Some(p) => (p.ticks.saturating_add(1), p.since_ms, p.fired),
        None => (1, now_ms, false),
    };
    let fire = ticks >= threshold && !was_fired;
    (
        Some(BatchStall {
            ticks,
            since_ms,
            members: batch.to_vec(),
            last_error: trunc(last_error, 200),
            fired: was_fired || fire,
        }),
        fire,
    )
}

/// BR#5376: does this gh refusal name a MERGE METHOD the repo disallows?
/// Two eras of the same repo-policy refusal, both method mismatches:
/// - the classic repo-settings GraphQL answer "Merge commits are not allowed
///   on this repository." (squash/rebase variants exist), and
/// - the ruleset-era REST/gh answer "the base branch policy prohibits the
///   merge." (BR#6442/BR#6673: ruleset 24656303 "main: signed commits and
///   PRs" pins allowed_merge_methods to squash+rebase with no bypass, so
///   every `gh pr merge --merge` attempt is refused with that text — the
///   sp@main lane read fake-busy 22h+ while the queue starved because the
///   fallback never fired on this string).
/// Every other refusal is NOT a method mismatch.
fn is_merge_method_refusal(err: &str) -> bool {
    let low = err.to_lowercase();
    low.contains("not allowed on this repository")
        || low.contains("base branch policy prohibits the merge")
}

/// Which merge method did the refusal name? (Drives the fallback's skip.)
fn refused_merge_method(err: &str) -> Option<&'static str> {
    let low = err.to_lowercase();
    if low.contains("merge commit") {
        Some("merge")
    } else if low.contains("squash") {
        Some("squash")
    } else if low.contains("rebase") {
        Some("rebase")
    } else {
        None
    }
}

/// The fallback's method order: squash FIRST (the standing sp landing shape,
/// Ray 2026-10-30: "if it's still mergeable, go (squash merges)"), rebase
/// second, merge last. The just-refused method is skipped; the configured
/// method is skipped when the PRIMARY attempt itself was the refusal (it
/// already failed once — a second refused attempt is one wasted call).
fn merge_fallback_candidates(configured: &str, refused: Option<&str>, primary_refused: bool) -> Vec<String> {
    ["squash", "rebase", "merge"]
        .iter()
        .map(|m| m.to_string())
        .filter(|m| Some(m.as_str()) != refused)
        .filter(|m| !(primary_refused && m.as_str() == configured))
        .collect()
}

fn method_flag_for(m: &str) -> &'static str {
    match m {
        "squash" => "--squash",
        "rebase" => "--rebase",
        _ => "--merge",
    }
}

/// Effective branch rules can forbid a method even when the repository's
/// allow_merge_commit flag is true. Read policy BEFORE writing: gh's generic
/// "base branch policy prohibits the merge" does not identify a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeMethod {
    Squash,
    Rebase,
    Merge,
}

impl MergeMethod {
    fn name(self) -> &'static str {
        match self { Self::Squash => "squash", Self::Rebase => "rebase", Self::Merge => "merge" }
    }
}

fn policy_merge_methods(repo: &Value, rules: &Value, preferred: &str) -> Result<Vec<MergeMethod>, String> {
    let rules = rules.as_array().ok_or("Cannot read effective branch merge rules; holding merges")?;
    let mut allowed = vec![MergeMethod::Squash, MergeMethod::Rebase, MergeMethod::Merge];
    for (method, flag) in [(MergeMethod::Squash, "allow_squash_merge"), (MergeMethod::Rebase, "allow_rebase_merge"), (MergeMethod::Merge, "allow_merge_commit")] {
        let enabled = repo.get(flag).and_then(Value::as_bool).ok_or_else(|| format!("Cannot read repository {flag}; holding merges"))?;
        if !enabled { allowed.retain(|m| *m != method); }
    }
    for rule in rules {
        match vstr(rule, "type") {
            Some("required_linear_history") => allowed.retain(|m| *m != MergeMethod::Merge),
            Some("pull_request") => {
                if let Some(methods) = rule.pointer("/parameters/allowed_merge_methods") {
                    let methods = methods.as_array().ok_or("Cannot read allowed_merge_methods; holding merges")?;
                    allowed.retain(|m| methods.iter().any(|v| v.as_str() == Some(m.name())));
                }
            }
            _ => {}
        }
    }
    if allowed.is_empty() { return Err("No merge method satisfies the repository and effective branch rules; holding merges".into()); }
    // Honour configuration only within the policy intersection. Squash is
    // the first alternative, never an implicit admin/policy bypass.
    allowed.sort_by_key(|m| usize::from(m.name() != preferred));
    Ok(allowed)
}

fn effective_merge_methods(ctx: &Ctx, repo: &str, base: &str) -> Result<Vec<MergeMethod>, String> {
    let settings = ctx.gh_json(&["api", &format!("repos/{repo}")])?;
    let branch: String = base.bytes().map(|b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() }
        else { format!("%{b:02X}") }
    }).collect();
    let rules = ctx.gh_json(&["api", &format!("repos/{repo}/rules/branches/{branch}")])?;
    let preferred = ctx.method_sub.get(repo).unwrap_or(&ctx.method);
    policy_merge_methods(&settings, &rules, preferred)
}

/// BR#5252 — the merge-refusal fallback's decision law, pure so the fixture
/// locks it in both implementations (the `gh pr merge` refusal arm and the
/// settle-window probe). The refusal that reaches this fallback can be
/// PHANTOM (PR #332 episode, 2026-10-31: an out-of-date-shaped gh error on a
/// 0-behind MERGEABLE/CLEAN head), so the local ground truth — ancestry +
/// trial merge — outranks the gh error text:
/// - behind and trial merge clean → the machine
///   update-branch leg (verdict carries, BR#3516 §5), merge next tick;
/// - not clean AND base tip ∉ head ancestry AND files enumerated → a real
///   conflict: bounce conflict-class with the file list (fail-closed stays);
/// - anything else → stale-or-infra garbage, NEVER a conflict bounce: a
///   file-less not-clean read is structurally impossible for a real text
///   conflict (`merge-tree --name-only` always lists paths), and a 0-behind
///   head (base tip ∈ head ancestry) is structurally conflict-free.
enum RefusalFallback {
    UpdateBranch,
    ConflictBounce,
    StaleOrInfra,
}

fn merge_refusal_fallback(zero_behind: bool, trial_clean: bool, conflict_files: &[String]) -> RefusalFallback {
    if !zero_behind && trial_clean {
        RefusalFallback::UpdateBranch
    } else if !zero_behind && !conflict_files.is_empty() {
        RefusalFallback::ConflictBounce
    } else {
        RefusalFallback::StaleOrInfra
    }
}

/// One lane, one tick. Port of the former Node executor's driveLane.
fn drive_lane(ctx: &mut Ctx, lane: &Value) {
    let key = vstr(lane, "lane").unwrap_or("").to_string();
    let (repo, base) = key.split_once('@').map(|(r, b)| (r.to_string(), b.to_string())).unwrap_or_default();
    if repo.is_empty() || base.is_empty() {
        log(Some(&key), "malformed lane key (want repo@base) — skipping");
        return;
    }
    let required: Vec<String> = lane
        .get("required_workflows")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let typical_ms = lane.get("ci_typical_minutes").and_then(|v| v.as_u64()).unwrap_or(TRAIN_CI_TYPICAL_MINUTES) * 60_000;
    // BR#4934 lane config: the burst-drain cap per settle pass (0 = unlimited).
    let burst_cap = parse_burst_max(lane.get("burst_max").unwrap_or(&Value::Null));

    // ---- BR#4489 capability honesty: a host that cannot merge does not
    // contend the lock. Claiming without capability made the lane LOOK
    // served while nothing could advance (the 2026-10-29 outage). The check
    // re-probes gh on a ≤5-min cache at claim time; the skip logs on a
    // slow throttle so the reason stays visible without spamming. ----
    let capable = ctx.write_allowed();
    if !capable {
        ctx.note_skip_throttled(&key, "will not claim train lock as I cannot merge PRs (identity gate BR#3181 — bridge doctor names the fix)");
        return;
    }

    // ---- BR#4977 lane lifecycle: a lane whose base branch no longer exists
    // on the remote can never advance — a merge there is meaningless and the
    // lease stamps would keep a dead lane looking served. Skip WITHOUT
    // leasing (no hub meta writes). A 404 / not-found is definitive; any
    // other gh failure is transient — fail open and let the normal paths
    // surface it (a deleted base on a stopped lane already errors honestly
    // in the stop arm). ----
    if base_missing_on_remote(ctx, &repo, &base) {
        log(Some(&key), &format!("base branch `{base}` missing on the remote — lane retired, skipping (BR#4977)"));
        return;
    }

    // ---- CAS lease (the hub decides; a conflict means ANOTHER live executor).
    // holder is ALWAYS the authenticated actor (the hub stamps it). ----
    // BR#4691: the explicit empty-config override rides the acquire when the
    // operator passed --allow-empty-workflows; the hub stamps the lane card.
    let mut acquire_body = json!({ "required_workflows": required, "merge_capable": true });
    if ctx.allow_empty_workflows {
        acquire_body["allow_empty_workflows"] = json!(true);
    }
    let lease = match ctx.train_lease(&repo, &base, "acquire", acquire_body) {
        Ok(l) => l,
        Err(e) => {
            if e.contains("lane config refused") {
                // BR#4691: the hub refused an unconfigured lane — no lease was
                // granted, so there is nothing to release. Throttled skip keeps
                // the named reason visible without spamming every tick.
                ctx.note_skip_throttled(&key, &e);
            } else if e.contains("lane lease held live") {
                log(Some(&key), "lease held live elsewhere — standing down this tick");
            } else {
                log(Some(&key), &format!("tick error: {}", trunc(&e, 300)));
            }
            return;
        }
    };
    log(Some(&key), &format!("lease: {} (holder={})", vstr(&lease, "note").unwrap_or("acquired"), ctx.holder));

    // BR#5376: per-tick scratch reset — the inner walk fills, stall_settle
    // reads after it returns (Ok or Err).
    ctx.tick_batch.clear();
    ctx.tick_attempted = false;
    ctx.tick_landed = 0;
    ctx.tick_error = None;
    ctx.tick_deferred = None;
    ctx.note(&format!("ticking {key}"));
    let result = drive_lane_inner(ctx, lane, &key, &repo, &base, typical_ms, burst_cap);
    ctx.operation_deadline = None;
    // BR#5376: the tick's landing truth feeds the stall tracker BEFORE the
    // error path releases the lease. Pure state here; the EVENT fires on the
    // next walk under the lease (stall_fire_check at the queue_facts stamp).
    if let Err(e) = &result {
        ctx.tick_error = Some(e.clone());
    }
    stall_settle(ctx, &key);
    if let Err(e) = result {
        // BR#4489: a permission refusal mid-merge demotes the host for the
        // process lifetime — startup truth was runtime falsehood; fail closed.
        let low = e.to_lowercase();
        if low.contains("403") || low.contains("permission") || low.contains("not authorized") {
            ctx.demote("gh refused a merge write (403/permission)");
        }
        // fail-closed: the lease is released here (a demoted holder must not
        // keep the lane parked) and the next gateway reconciles from live
        // GitHub. Never retry-blind inside the tick.
        log(Some(&key), &format!("tick error: {}", trunc(&e, 300)));
        let _ = ctx.train_lease(&repo, &base, "release", json!({}));
        // The daemon leg must NEVER kill its host process (BR#4104): the
        // gateway keeps dispatching; the lease lapses; another gateway
        // reconciles. Only the standalone CLI exits nonzero on --once.
        if ctx.once && !ctx.in_process {
            std::process::exit(1);
        }
    }
}

/// BR#5190: the root-fix fast lane's stop carve-out condition — the DERIVED
/// queue's head is the bound root-fix card (the hub offers only tier 0 while
/// the base is red, so "head is the cure" == "a cure is in flight"). Only
/// then does the stopped lane fall through to the walk, so the gate can see
/// base red + the cure's head.
fn root_fix_head_under_stop(lane: &Value) -> bool {
    lane.get("queue")
        .and_then(|q| q.as_array())
        .map(|q| q.iter().any(|h| h.get("root_fix").and_then(|v| v.as_bool()).unwrap_or(false)))
        .unwrap_or(false)
}

fn root_fix_matches_base(card: &Value, base_sha: &str) -> bool {
    !base_sha.is_empty()
        && is_root_fix_card(card)
        && card.pointer("/meta/root_fix/head_sha").and_then(Value::as_str) == Some(base_sha)
}

/// BR#4996: one gate-clean queue head, classified in phase A of the drain
/// walk, eligible for phase B's batch selection and phase C's back-to-back
/// landing. Landing order is queue order (oldest-first).
struct BatchCandidate {
    qi: usize,
    head_id: String,
    pr: i64,
    head_sha: String,
    root_fix: bool,
    /// BR#4694: rides phase A → phase C so the merged ledger event is
    /// stamped canary=true (throughput metrics exclude canary rows).
    canary: bool,
    /// BR#23913: the PR's live headRefName, carried phase A → phase C so
    /// every explicit head fetch (file sets, trial merges) can use the
    /// sha-pinned head-branch fallback when GitHub genuinely lacks
    /// refs/pull/<n>/head. None when the facts carried no branch name —
    /// the fetch then keeps the plain fail-closed pull-ref law.
    head_ref: Option<String>,
}

enum MergeCommandResult {
    ObservedMerged,
    KnownRefusal(String),
    Held(PrHold),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrHold { Draft, ChangesRequested }

impl PrHold {
    fn as_str(self) -> &'static str {
        match self { Self::Draft => "draft", Self::ChangesRequested => "changes_requested" }
    }
}

fn pr_hold(facts: &Value) -> Option<PrHold> {
    if vstr(facts, "state") != Some("OPEN") { return None; }
    if facts["isDraft"].as_bool() == Some(true) { return Some(PrHold::Draft); }
    if vstr(facts, "reviewDecision") == Some("CHANGES_REQUESTED") { return Some(PrHold::ChangesRequested); }
    None
}

fn pr_hold_fact(id: &str, pr: i64, hold: PrHold) -> Value {
    json!({ "id": id, "pr": pr, "cls": "waiting", "pr_hold": hold.as_str() })
}

fn reconcile_merge_command(ctx: &Ctx, repo: &str, pr: i64, head: &str,
    attempted: Result<String, String>) -> Result<MergeCommandResult, String> {
    let facts = ctx.pr_facts(repo, pr).map_err(|error|
        format!("Cannot establish whether PR #{pr} merged; no more writes this pass: {error}"))?;
    if vstr(&facts, "headRefOid") != Some(head) {
        return Err(format!("PR #{pr} changed while merging; inspect the new version before any retry"));
    }
    if vstr(&facts, "state") == Some("MERGED") && facts.pointer("/mergeCommit/oid").and_then(Value::as_str).is_some() {
        return Ok(MergeCommandResult::ObservedMerged);
    }
    match attempted {
        Err(reason) if vstr(&facts, "state") == Some("OPEN") => Ok(pr_hold(&facts)
            .map(MergeCommandResult::Held).unwrap_or(MergeCommandResult::KnownRefusal(reason))),
        _ => Err(format!("PR #{pr} has no confirmed merge result; no more writes this pass")),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StrictBranchRepair {
    AwaitingCi { base_sha: String, head_sha: String },
    RepairDispatched,
}

enum BranchUpdate {
    Requested,
    Unconfirmed(String),
    NotWorkerOwned,
}

/// Update the exact worker-owned branch under the lane lease. GitHub may
/// complete the request asynchronously; callers must observe the new head.
fn request_branch_update(ctx: &mut Ctx, repo: &str, base: &str, pr: i64, head: &str) -> Result<BranchUpdate, String> {
    let commits = ctx.pr_commit_rows(repo, pr);
    if !commits.last().is_some_and(|commit| commit.sha.eq_ignore_ascii_case(head))
        || !commits.iter().all(|commit| commit.verified) {
        return Err(format!("Cannot verify the exact signed head of PR #{pr}"));
    }
    let logins = commits.into_iter().map(|commit| commit.login).collect::<Vec<_>>();
    if !branch_is_worker_authored(&logins, &ctx.worker_identities) {
        return Ok(BranchUpdate::NotWorkerOwned);
    }
    let live = ctx.pr_facts(repo, pr)?;
    if vstr(&live, "state") != Some("OPEN") || vstr(&live, "baseRefName") != Some(base)
        || vstr(&live, "headRefOid") != Some(head) || pr_hold(&live).is_some() {
        return Err(format!("PR #{pr} changed before branch preparation"));
    }
    ctx.note(&format!("Preparing PR #{pr} for the next batch — updating against {base}"));
    if !renew_lease_with_preparation(ctx, repo, base, Some(BranchPreparation { pr, head_sha: head.into(), phase: BranchPreparationPhase::Updating })) {
        return Err("Cannot renew permission to update this branch".into());
    }
    Ok(match ctx.sh("gh", &["api", &format!("repos/{repo}/pulls/{pr}/update-branch"), "-X", "PUT",
        "-f", &format!("expected_head_sha={head}")]) {
        Ok(_) => BranchUpdate::Requested,
        Err(error) => BranchUpdate::Unconfirmed(error),
    })
}

/// Repair a worker branch only after a native up-to-date refusal and a
/// clean trial merge confirm this exact head is behind.
fn integrate_after_strict_refusal(ctx: &mut Ctx, repo: &str, base: &str, cand: &BatchCandidate,
    base_sha: String) -> Result<StrictBranchRepair, String> {
    let pr = cand.pr;
    let head = cand.head_sha.as_str();
    match request_branch_update(ctx, repo, base, pr, head)? {
        BranchUpdate::Requested => {}
        BranchUpdate::Unconfirmed(error) => return Err(error),
        BranchUpdate::NotWorkerOwned => {
        ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "bounced", "pr": pr,
            "task_id": cand.head_id, "head_sha": head, "bounce_kind": "gate",
            "reason": "GitHub requires an up-to-date head. This branch is not worker-authored; its owner must update it and run CI." }))?;
        return Ok(StrictBranchRepair::RepairDispatched);
        }
    }
    let updated = ctx.pr_facts(repo, pr)?;
    let to_head = vstr(&updated, "headRefOid").ok_or("Updated branch has no readable head")?;
    if to_head == head { return Err("Branch update accepted but new head not yet observable; hold for fresh CI".into()); }
    ctx.mechanical_rebase(base, head, to_head)?;
    ctx.mcp("train_carry", json!({ "repo": repo, "base": base, "pr": pr, "from_head": head, "to_head": to_head }))?;
    Ok(StrictBranchRepair::AwaitingCi { base_sha, head_sha: to_head.into() })
}

enum BatchCandidateReadiness {
    Ready,
    Held(PrHold),
    Recomputing(String),
    Deferred(String),
}

const RETIRED_SP_DEPLOY_GATE: &str = "Deploy health (merge gate)";

fn sp_deploy_gate_retired(ctx: &Ctx, repo: &str, base: &str, base_sha: &str) -> bool {
    // Superpositional #3099 retired this exact candidate check and moved
    // deployment health to the train's independent destination check.
    const RETIREMENT: &str = "223e4e27f51b59876c45dcfd2ff33a9fded47a48";
    if repo != "state-vector/superpositional" || base != "main" || base_sha.is_empty() {
        return false;
    }
    let Ok(rules) = ctx.gh_json(&["api", &format!("repos/{repo}/rules/branches/main")]) else { return false; };
    let Some(rules) = rules.as_array() else { return false; };
    let mut checked = false;
    for rule in rules.iter().filter(|rule| vstr(rule, "type") == Some("required_status_checks")) {
        let Some(checks) = rule.pointer("/parameters/required_status_checks").and_then(Value::as_array) else { return false; };
        if checks.iter().any(|check| vstr(check, "context").is_none_or(|name| name.eq_ignore_ascii_case(RETIRED_SP_DEPLOY_GATE))) {
            return false;
        }
        checked |= !checks.is_empty();
    }
    checked && ctx.gh_json(&["api", &format!("repos/{repo}/compare/{RETIREMENT}...{base_sha}")])
        .is_ok_and(|comparison| matches!(vstr(&comparison, "status"), Some("ahead" | "identical")))
}

fn omit_retired_deploy_gate(checks: &mut Vec<MainCheckRun>, retired: bool) {
    if retired {
        checks.retain(|check| !check.name.eq_ignore_ascii_case(RETIRED_SP_DEPLOY_GATE));
    }
}

/// Recheck acceptance, exact head, signatures and CI at the write boundary.
/// A scan position or an earlier ready result is never permission to merge.
fn candidate_ready_to_land(ctx: &mut Ctx, repo: &str, base: &str, cand: &BatchCandidate,
    base_verdict: MainVerdict, base_red_names: &[String], base_sha: &str) -> Result<BatchCandidateReadiness, String> {
    use crate::train_gate::{classify_candidate_gate_phase, classify_head_checks, CandidateGatePhase};
    use BatchCandidateReadiness::{Deferred, Ready, Recomputing};

    // The short queue scan can defer an individual card. At the write
    // boundary, allow one complete fresh read within the member deadline.
    let card = ctx.mcp_request("get_artefact", json!({ "id": cand.head_id }), McpRead::FinalCandidate)?;
    let meta = card.get("meta").cloned().unwrap_or(json!({}));
    let legs = train_legs(&meta);
    let Some((index, _)) = legs.iter().enumerate().find(|(_, leg)| leg.repo == repo
        && leg.number == cand.pr && leg.base.as_deref().unwrap_or("main") == base) else {
        return Ok(Deferred("the current task no longer carries this train leg".into()));
    };
    let facts = ctx.pr_facts(repo, cand.pr)?;
    if vstr(&facts, "state") != Some("OPEN") {
        return Ok(Deferred("GitHub no longer reports this PR open".into()));
    }
    if vstr(&facts, "headRefOid") != Some(&cand.head_sha) {
        return Ok(Deferred("GitHub no longer reports the selected reviewed head".into()));
    }
    if let Some(current) = vstr(&facts, "baseRefName").filter(|current| *current != base) {
        // BR#23699: the scan now classifies stacked cars loudly (cls
        // "stacked") so this arm should be unreachable for them — it stays
        // as the write-boundary backstop, now naming the exit.
        return Ok(Deferred(format!(
            "PR #{n} targets {current}, not {base} (stacked/retargeted base) — land its parent PR, then retarget (gh pr edit {n} --base {base})",
            n = cand.pr
        )));
    }
    if let Some(hold) = pr_hold(&facts) {
        return Ok(BatchCandidateReadiness::Held(hold));
    }
    let CheckRunRead::Complete(mut checks) = ctx.read_check_runs(repo, &cand.head_sha) else {
        return Err("GitHub did not return complete candidate check and workflow evidence".into());
    };
    if base_verdict == MainVerdict::Green && checks.iter().any(|check| check.name.eq_ignore_ascii_case(RETIRED_SP_DEPLOY_GATE)) {
        omit_retired_deploy_gate(&mut checks, sp_deploy_gate_retired(ctx, repo, base, base_sha));
    }
    let commits = ctx.pr_commits(repo, cand.pr);
    let input = crate::train_gate::TrainGateInput {
        pr_number: cand.pr, head_sha: &cand.head_sha, card_meta: &meta,
        card_status: vstr(&card, "status"), base_gate_green: base_verdict == MainVerdict::Green,
        base_verdict, mergeable: facts.get("mergeable").and_then(Value::as_bool),
        merge_state_status: vstr(&facts, "mergeStateStatus").map(String::from),
        commits: &commits, head_checks: &checks, leg_number: Some(index + 1),
        mechanical_move: None, root_fix: cand.root_fix && root_fix_matches_base(&card, base_sha), base_red_names,
        train_owned_branch: false,
    };
    if let CandidateGatePhase::MergeabilityComputing { reason } = classify_candidate_gate_phase(&input) {
        let head = classify_head_checks(&checks);
        match head.verdict {
            MainVerdict::Red => return Ok(Deferred(format!("head checks failed: {}",
                head.red.iter().map(|check| check.name.as_str()).collect::<Vec<_>>().join(", ")))),
            // BR#14088: a settling head (queued/in_progress checks) is pending,
            // exactly like an unsettled read — never admission.
            MainVerdict::Settling | MainVerdict::Unsettled => return Ok(Deferred(format!("head checks are pending: {}", head.unsettled.join(", ")))),
            MainVerdict::Green | MainVerdict::Empty => {}
        }
        if !commits.iter().any(|(sha, _)| sha == &cand.head_sha) || commits.iter().any(|(_, verified)| !verified) {
            return Ok(Deferred("GitHub did not verify every commit on the exact selected head".into()));
        }
        return Ok(Recomputing(reason));
    }
    Ok(match decide_train_gate(input) {
        MergeAction::Merge { .. } => Ready,
        MergeAction::Skip { reason } | MergeAction::Note { reason } | MergeAction::HumanLeg { reason }
        | MergeAction::RerunGate { reason } | MergeAction::RootFixBypass { reason }
        | MergeAction::CloseSuperseded { reason } => Deferred(reason),
        MergeAction::Bounce { defect, bounce_kind } => Deferred(format!("{defect} [{}]", bounce_kind.as_str())),
        MergeAction::Carry { receipt, .. } => Deferred(receipt),
    })
}

// ---- BR#5633: the Awaiting-park sweep ---------------------------------
//
// The Awaiting park had NO machine exit: a card parked by a coverage
// bounce (hub train:bounced → awaiting_park) was never re-evaluated —
// the machine re-queue existed only at bounce-event time, so cars whose
// verdicts lapsed while the lane was blocked sat parked forever
// (bridge#364: 10 cars dead since Oct 30; the panel's aging/lapsed chips
// are render-only). The sweep re-asserts every parked card through the
// EXISTING audited bounce path with LIVE facts; the hub handler branches
// correctly for all three cases:
//   (a) accepted verdict covers the live head → machine re-queue (BR#5226)
//   (b) machine-clean lapse / head moved → impl bounce — the verify pool
//       re-verifies at the new head
//   (c) human-leg class (conflict files / dismissed review / signing env)
//       → stays parked (the hub classifies a re-asserted park on its
//       STORED defect/conflict files — the sweep reason is only a trigger
//       marker, deliberately free of the human-leg vocabulary)
// Verdict validity becomes head-anchored, not clock-anchored. Runs every
// tick BEFORE the stop arm: verdicts lapse exactly while the lane is
// stopped / settling — the states the walk never reaches.

/// One Awaiting-park entry as the hub's train.status serves it on the lane.
struct AwaitingPark {
    task: String,
    pr: i64,
}

/// The per-card sweep decision (pure — table-tested below).
#[derive(Debug, PartialEq)]
enum SweepAction {
    /// Re-assert the bounce through the audited hub path with live facts.
    Reassert {
        task: String,
        pr: i64,
        head_sha: String,
    },
    /// Leave the card this tick; the reason names whose path owns it.
    Skip {
        task: String,
        why: &'static str,
    },
}

fn awaiting_sweep_action(task: &str, pr: i64, facts: Result<&Value, &str>, last_sweep: Option<&Value>) -> SweepAction {
    let facts = match facts {
        Ok(f) => f,
        Err(_) => {
            // transient gh read — no stamp, the next tick retries
            return SweepAction::Skip { task: task.to_string(), why: "live facts unreadable — retry next tick" };
        }
    };
    if vstr(facts, "state").unwrap_or("") != "OPEN" {
        // MERGED/CLOSED — the landed/close path owns the card
        return SweepAction::Skip { task: task.to_string(), why: "PR not OPEN — the landed/close path owns it" };
    }
    let head = vstr(facts, "headRefOid").unwrap_or("").to_string();
    if head.is_empty() {
        return SweepAction::Skip { task: task.to_string(), why: "OPEN PR with no live head — fail closed, retry next tick" };
    }
    if let Some(last) = last_sweep {
        let same_head = last.get("head").and_then(|v| v.as_str()) == Some(head.as_str());
        let settled = last.get("outcome").and_then(|v| v.as_str()) == Some("awaiting_park");
        if same_head && settled {
            // a human-leg park re-asserted at an unchanged head re-parked
            // identically — one event per (card, head), never per tick
            return SweepAction::Skip { task: task.to_string(), why: "settled human-leg park at an unchanged head — rate-limited" };
        }
    }
    SweepAction::Reassert { task: task.to_string(), pr, head_sha: head }
}

/// The train_event payload a sweep re-assert emits — mirrors the executor's
/// real coverage-bounce shape (kind bounced + bounce_kind coverage + the
/// live head + the task). The reason is a trigger marker: it must carry NO
/// human-leg vocabulary (conflict files ride `conflict_files`, never prose;
/// "dismiss…review" / "signing environment" / "key unavailable" /
/// "NO_USER" would misclassify a re-asserted park).
fn awaiting_sweep_bounce_event(repo: &str, base: &str, task: &str, pr: i64, head_sha: &str) -> Value {
    json!({
        "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": task,
        "head_sha": head_sha, "bounce_kind": "coverage",
        "reason": "awaiting sweep: re-assert parked card with live facts (BR#5633)",
    })
}

/// Per-tick awaiting sweep (BR#5633) — see the block comment above.
/// Never fails the tick: per-card errors are logged and retried next tick.
fn awaiting_sweep(ctx: &mut Ctx, key: &str, repo: &str, base: &str, lane: &Value) {
    let parks: Vec<AwaitingPark> = lane
        .get("awaiting")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            let task = e.get("task").and_then(|v| v.as_str())?.to_string();
            let pr = e.get("pr").and_then(|v| v.as_i64()).unwrap_or(0);
            Some(AwaitingPark { task, pr })
        })
        .filter(|p| p.pr > 0)
        .collect();
    if parks.is_empty() {
        return;
    }
    log(Some(key), &format!("awaiting sweep: {} parked card(s) (BR#5633)", parks.len()));
    let stamps = lane.get("awaiting_sweep").cloned().unwrap_or(json!({}));
    let mut asserted: Vec<(String, Value)> = Vec::new();
    for park in parks {
        let facts = ctx.pr_facts(repo, park.pr);
        let action = match &facts {
            Ok(f) => awaiting_sweep_action(&park.task, park.pr, Ok(f), stamps.get(park.task.as_str())),
            Err(e) => awaiting_sweep_action(&park.task, park.pr, Err(e.as_str()), stamps.get(park.task.as_str())),
        };
        let (task, pr, head) = match action {
            SweepAction::Reassert { task, pr, head_sha } => (task, pr, head_sha),
            SweepAction::Skip { task, why } => {
                log(Some(key), &format!("awaiting sweep: {task} PR #{} — {why}", park.pr));
                continue;
            }
        };
        renew_lease(ctx, repo, base);
        match ctx.mcp("train_event", awaiting_sweep_bounce_event(repo, base, &task, pr, &head)) {
            Ok(resp) => {
                let outcome = if resp.get("machine_requeue").and_then(|v| v.as_bool()).unwrap_or(false) {
                    "machine_requeue"
                } else if resp.get("awaiting_park").and_then(|v| v.as_bool()).unwrap_or(false) {
                    "awaiting_park"
                } else {
                    "impl_bounce"
                };
                log(Some(key), &format!("awaiting sweep: {task} PR #{pr} re-asserted at {} → {outcome}", &head[..head.len().min(9)]));
                ctx.note(&format!("awaiting sweep: {task} PR #{pr} → {outcome} (BR#5633)"));
                asserted.push((task, json!({ "head": head, "outcome": outcome, "at": now_ms() })));
            }
            Err(e) => {
                // no stamp — the refusal is loud here and the next tick retries
                log(Some(key), &format!("awaiting sweep: {task} re-assert refused — {} (retry next tick)", trunc(&e, 200)));
            }
        }
    }
    if asserted.is_empty() {
        return;
    }
    // one stamp op for the whole tick (the rate-limit ledger lives hub-side
    // — the executor is stateless across ticks by design). ABSENT entries
    // preserve the walk's stored queue blocks (the hub merges, BR#5633).
    let mut map = serde_json::Map::new();
    for (task, v) in asserted {
        map.insert(task, v);
    }
    if let Err(e) = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "awaiting_sweep": Value::Object(map) })) {
        log(Some(key), &format!("awaiting sweep: rate-limit stamp failed — settled parks may re-assert next tick: {}", trunc(&e, 200)));
    }
}

fn github_merge_time(facts: &Value) -> Option<u64> {
    vstr(facts, "mergedAt").and_then(parse_iso8601_epoch_ms)
}

fn lane_required_workflows(lane: &Value) -> Vec<String> {
    lane.get("required_workflows")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn has_rerun_request(lane: &Value) -> bool {
    lane.get("rerun_failed").filter(|v| !v.is_null()).is_some()
}

/// Extract the GitHub Actions workflow run ID from a check-run `html_url`
/// (`https://github.com/<owner>/<repo>/actions/runs/<run_id>/job/<job_id>`),
/// falling back to the last all-digit path segment when no `/runs/<id>` pair
/// is present.
fn extract_actions_run_id(url: &str) -> Option<i64> {
    let segs: Vec<&str> = url.split('/').filter(|s| !s.is_empty()).collect();
    for w in segs.windows(2) {
        if w[0] == "runs" && w[1].chars().all(|c| c.is_ascii_digit()) {
            if let Ok(id) = w[1].parse::<i64>() {
                return Some(id);
            }
        }
    }
    segs.iter()
        .rev()
        .find(|p| p.chars().all(|c| c.is_ascii_digit()))
        .and_then(|p| p.parse::<i64>().ok())
}

fn build_base_state(base_class: &CheckVerdict, required: &[String], pass_merged: u32) -> Value {
    // BR#14088 honest stamp: mid-drain (pass_merged > 0) the destination-green
    // is STILL owned by the pass settle (BR#4934 — admission gates keep their
    // own verdict; this only stops the PUBLISHED stamp from lying), but a
    // required check that is queued/in_progress (the post-admission smoke
    // settles LAST, ~50-60 min after admission) has NO verdict yet — the
    // stamp reads SETTLING (amber), never green. Only a fully settled-green
    // read at the observed tip (or a red, which always speaks) publishes.
    let verdict_str = if pass_merged > 0 {
        match base_class.verdict {
            MainVerdict::Green => "green",
            MainVerdict::Red => "red",
            _ => "settling", // Settling | Unsettled | Empty mid-drain = in flight / unread, never green
        }
    } else {
        base_class.verdict.as_str()
    };
    let mut base_state = json!({
        "verdict": verdict_str,
        "scoped_to_required": !required.is_empty(),
        "red": base_class.red.iter().map(|r| json!({ "name": r.name, "url": r.url })).collect::<Vec<_>>(),
        "unsettled": base_class.unsettled,
    });
    // BR#14088: the settling names ride the stamp so every consumer (banner,
    // lane vocabulary, TrainPanel) names the checks that are still in flight.
    if !base_class.settling.is_empty() {
        base_state.as_object_mut().unwrap().insert("settling".into(), json!(base_class.settling));
    }
    // BR#5674 P1 (empty-is-loud): annotate base_state with the alarm string
    // when the base verdict is empty (either N runs read with 0 matching
    // required_workflows, or 0 total runs on the tip).
    if pass_merged == 0 {
        if let Some(ref alarm) = base_class.alarm {
            base_state.as_object_mut().unwrap().insert("alarm".into(), json!(alarm));
        }
        // BR#5883 (gate-consumed qualifier): the scoped verdict reads green
        // but the repo's own merge gate (`main-green gate`, which judges
        // main's WHOLE tip) would judge it non-green — stamp the qualifier
        // whole so the hub escalates at P1 (immediate diagnostic duty +
        // one-per-episode ask) instead of the P4 starve clock, and the lane
        // vocabulary names the gate-blocking checks. Mid-drain the stamp
        // mirrors the gate's forced green (BR#4934) and omits the
        // qualifier — the pass settle owns destination-green.
        if let Some(ref gate) = base_class.gate {
            let obj = base_state.as_object_mut().unwrap();
            obj.insert("gate_blocked".into(), json!(true));
            obj.insert("gate_verdict".into(), json!(gate.verdict.as_str()));
            obj.insert(
                "gate_red".into(),
                json!(gate.red.iter().map(|r| json!({ "name": r.name, "url": r.url })).collect::<Vec<_>>()),
            );
            obj.insert("gate_unsettled".into(), json!(gate.unsettled));
        }
    }
    base_state
}

fn build_base_state_with_coverage(
    base_class: &CheckVerdict,
    required: &[String],
    pass_merged: u32,
    plan: Option<&DeployReconcilePlan>,
    cancelled_runs: &[i64],
    rerun_done: Option<i64>,
) -> Value {
    let reconciled_class = match plan {
        Some(p) => reconcile_base_verdict_with_deploy_coverage(base_class, &p.coverage, required),
        None => base_class.clone(),
    };
    let mut base_state = build_base_state(&reconciled_class, required, pass_merged);
    if pass_merged == 0 {
        if let Some(p) = plan {
            let obj = base_state.as_object_mut().unwrap();
            let (tip_sha, tip_age_secs) = match &p.coverage {
                DeployCoverageState::Covered { tip_sha, tip_age_secs, .. }
                | DeployCoverageState::Settling { tip_sha, tip_age_secs, .. }
                | DeployCoverageState::UncoveredGrace { tip_sha, tip_age_secs, .. }
                | DeployCoverageState::UncoveredDispatched { tip_sha, tip_age_secs, .. }
                | DeployCoverageState::UncoveredDark { tip_sha, tip_age_secs, .. }
                | DeployCoverageState::Failed { tip_sha, tip_age_secs, .. } => (tip_sha.clone(), *tip_age_secs),
            };
            if !tip_sha.is_empty() {
                obj.insert("tip_sha".into(), json!(tip_sha));
                obj.insert("tip_age_secs".into(), json!(tip_age_secs));
                obj.insert("covered_by".into(), json!(p.covered_by_sha));
                obj.insert("coverage_age_secs".into(), json!(p.coverage_age_secs));
                if let Ok(cov_val) = serde_json::to_value(&p.coverage) {
                    obj.insert("deploy_coverage".into(), cov_val);
                }
            }
            if !cancelled_runs.is_empty() {
                obj.insert("cancelled_redundant_runs".into(), json!(cancelled_runs));
            }
            // BR#25129: the narrow same-run remedy receipt — stamped only for
            // a rerun this walk ACTUALLY fired (`gh run rerun --failed`
            // succeeded), never for a merely planned one.
            if let Some(run_id) = rerun_done {
                obj.insert("rerun_failed_run".into(), json!(run_id));
            }
        }
    }
    base_state
}

/// Read and classify the deployment evidence without performing the plan's
/// actions. The lane tick owns those actions. A landing recheck only needs
/// the fresh verdict for the exact base tip.
fn read_deploy_plan(
    ctx: &mut Ctx,
    repo: &str,
    base: &str,
    tip_sha: &str,
    tip_age_secs: u64,
    base_class: &CheckVerdict,
    required: &[String],
    already_dispatched: Option<u64>,
) -> (DeployReconcilePlan, Vec<DeployWorkflowRun>) {
    let mut wf_runs = ctx.workflow_runs(repo, base, tip_sha, required);
    // A cancelled run may still have applied the exact commit.
    attach_apply_proof(ctx, repo, tip_sha, required, &mut wf_runs, false);
    let plan = reconcile_deploy_coverage(
        tip_sha, tip_age_secs, DEPLOY_RECONCILE_GRACE_SECS, base_class, required,
        &wf_runs, already_dispatched,
    );
    (plan, wf_runs)
}

/// BR#6179 level-based deploy reconciler (A + B + D):
/// 1. Evaluates `reconcile_deploy_coverage` on `tip_sha`.
/// 2. (D) Cancels redundant queued first-attempt push runs when the
///    same `head_sha` is already covered by an `in_progress` or `completed/success`
///    deploy run (or duplicate queued runs).
/// 3. (A) Auto-dispatches `workflow_dispatch` (`gh workflow run <wf> --ref <base>`)
///    ONCE per `tip_sha` when the tip is uncovered past `DEPLOY_RECONCILE_GRACE_SECS`.
/// 4. (B) Returns the enriched `base_state` JSON carrying `deploy_coverage`,
///    `covered_by`, `coverage_age_secs`, and `cancelled_redundant_runs`.
fn reconcile_base_deploy(
    ctx: &mut Ctx,
    lane: &Value,
    key: &str,
    repo: &str,
    base: &str,
    tip_sha: &str,
    tip_age_secs: u64,
    base_class: &mut CheckVerdict,
    required: &[String],
    pass_merged: u32,
) -> Result<Value, String> {
    if tip_sha.is_empty() || !ctx.base_probe {
        return Ok(build_base_state(base_class, required, pass_merged));
    }
    let auto_key = format!("{key}:{tip_sha}");
    let manual_redispatch = lane.get("dispatch_deploy").filter(|v| !v.is_null()).is_some();
    let hub_dispatched_at = if manual_redispatch {
        None
    } else {
        lane.get("deploy_dispatched")
            .filter(|d| d.get("sha").and_then(|v| v.as_str()) == Some(tip_sha))
            .and_then(|d| d.get("at").and_then(|v| v.as_u64()))
    };
    // BR#27348: the NEWEST record binds — the hub's stamp or this process's
    // own dispatch — and only while it is fresh. An expired record no longer
    // forbids a dispatch, so a tip whose dispatched run left the window is
    // re-covered instead of waiting on a deployment that already finished.
    let already_dispatched = if manual_redispatch {
        None
    } else {
        hub_dispatched_at
            .into_iter()
            .chain(ctx.auto_deploy_dispatched_shas.get(&auto_key).copied())
            .max()
            .filter(|at| dispatch_still_binding(*at, now_ms()))
    };
    let (mut plan, mut wf_runs) = read_deploy_plan(
        ctx, repo, base, tip_sha, tip_age_secs, base_class, required, already_dispatched,
    );
    if matches!(plan.coverage, DeployCoverageState::Failed { .. })
        && sole_required_workflow_file(required).is_some()
        && root_fix_head_under_stop(lane)
        && lane.pointer("/currently/phase").and_then(Value::as_str) == Some("awaiting-ci")
    {
        if let Some(ancestor) = lane.pointer("/currently/merge_sha").and_then(Value::as_str)
            .filter(|ancestor| *ancestor != tip_sha)
        {
            attach_apply_proof(ctx, repo, tip_sha, required, &mut wf_runs, true);
            if let Some(ancestor_runs) = ctx.workflow_runs_for_sha(repo, ancestor) {
                merge_exact_workflow_runs(&mut wf_runs, ancestor_runs.into_iter().filter(|run| run.head_sha == ancestor));
            } else {
                wf_runs.retain(|run| run.head_sha != ancestor);
            }
        }
    }
    let mut cancelled_ok: Vec<i64> = Vec::new();
    for &run_id in &plan.cancel_run_ids {
        if !ctx.cancelled_redundant_runs.contains(&run_id) {
            if ctx.sh("gh", &["run", "cancel", &run_id.to_string(), "--repo", repo]).is_ok() {
                ctx.cancelled_redundant_runs.insert(run_id);
                cancelled_ok.push(run_id);
                log(
                    Some(key),
                    &format!(
                        "deploy reconcile (D): cancelled redundant queued deploy run #{run_id} for already-covered sha {} (BR#6179)",
                        &tip_sha[..tip_sha.len().min(8)]
                    ),
                );
            }
        }
    }
    // BR#25129 (R): narrow same-run remedy — the tip's deploy run was
    // cancelled AFTER its apply job succeeded, so the stage already carries
    // this commit. Re-run the SAME run's failed/cancelled jobs (`gh run
    // rerun <id> --failed`): the success apply job is not re-run (the apply
    // is retained) and the cancelled/skipped verification jobs complete
    // normally in a new attempt. A fresh `workflow_dispatch` would apply the
    // same commit a second time and is never produced alongside this id.
    // One retry per run id per process lifetime; a run we cancelled as
    // redundant is never resurrected.
    let mut rerun_ok: Option<i64> = None;
    if pass_merged == 0 {
        if let Some(run_id) = plan.rerun_failed_run_id {
            if run_id > 0
                && !ctx.rerun_failed_runs.contains(&run_id)
                && !ctx.cancelled_redundant_runs.contains(&run_id)
            {
                if ctx.sh("gh", &["run", "rerun", &run_id.to_string(), "--failed", "--repo", repo]).is_ok() {
                    ctx.rerun_failed_runs.insert(run_id);
                    rerun_ok = Some(run_id);
                    log(
                        Some(key),
                        &format!(
                            "deploy reconcile (R): re-ran failed jobs of cancelled-applied deploy run #{run_id} on {base} — apply retained, no second dispatch (BR#25129)"
                        ),
                    );
                } else {
                    log(
                        Some(key),
                        &format!(
                            "deploy reconcile (R): `gh run rerun {run_id} --failed` failed — leaving the lane's existing recovery paths in charge (BR#25129)"
                        ),
                    );
                }
            }
        }
    }
    if pass_merged == 0 {
        if let Some(ref wf) = plan.dispatch_workflow.clone() {
            if ctx.sh("gh", &["workflow", "run", wf, "--repo", repo, "--ref", base]).is_ok() {
                let ts = now_ms();
                ctx.auto_deploy_dispatched_shas.insert(auto_key, ts);
                let (last_green_sha, last_green_run_id) = match &plan.coverage {
                    DeployCoverageState::UncoveredDark { last_green_sha, last_green_run_id, .. }
                    | DeployCoverageState::UncoveredGrace { last_green_sha, last_green_run_id, .. }
                    | DeployCoverageState::UncoveredDispatched { last_green_sha, last_green_run_id, .. }
                    | DeployCoverageState::Settling { last_green_sha, last_green_run_id, .. }
                    | DeployCoverageState::Failed { last_green_sha, last_green_run_id, .. } => {
                        (last_green_sha.clone(), *last_green_run_id)
                    }
                    DeployCoverageState::Covered { covered_by_sha, covered_by_run_id, .. } => {
                        (Some(covered_by_sha.clone()), *covered_by_run_id)
                    }
                };
                plan.coverage = DeployCoverageState::UncoveredDispatched {
                    tip_sha: tip_sha.to_string(),
                    tip_age_secs,
                    workflow: wf.clone(),
                    dispatched_at: ts,
                    last_green_sha,
                    last_green_run_id,
                };
                let summary = format_deploy_coverage_summary(&plan.coverage);
                ctx.note(&format!("self-heal: {summary}"));
                log(
                    Some(key),
                    &format!("deploy reconcile (A): {summary} on {base} (once per sha, BR#6179)"),
                );
            }
        }
    }
    *base_class = reconcile_base_verdict_with_deploy_coverage(base_class, &plan.coverage, required);
    let base_state = build_base_state_with_coverage(base_class, required, pass_merged, Some(&plan), &cancelled_ok, rerun_ok);
    if pass_merged == 0 {
        // Current main evidence is independent of candidate admission. Publish
        // it BEFORE any candidate fetch/check/repair can fail or take minutes,
        // and before the deploy observation's exact-tip guard reads the lane.
        // A failed publication ends this walk; a heartbeat cannot replace it.
        let mut facts = json!({ "repo": repo, "base": base, "base_state": base_state });
        if lane.get("queue").and_then(Value::as_array).map_or(false, |q| q.is_empty()) {
            facts["entries"] = json!([]);
        }
        ctx.mcp("train_queue_facts", facts)
            .map_err(|error| format!("base health publication failed before candidate admission: {error}"))?;
        let reportable: Vec<&DeployWorkflowRun> = wf_runs.iter().filter(|r|
            crate::train_gate::is_deploy_workflow_run(r, required) && r.head_sha.len() == 40 && r.html_url.is_some()
        ).collect();
        if reportable.iter().any(|r| r.head_sha == tip_sha) {
            if let Err(e) = ctx.mcp("train_observe_deploy", json!({ "repo": repo, "base": base,
                "observation": { "tip_sha": tip_sha, "observed_at": now_ms(), "runs": reportable } })) {
                log(Some(key), &format!("deployment observation not accepted: {}", trunc(&e, 600)));
            }
        }
    }
    Ok(base_state)
}

fn request_main_recovery_retry(ctx: &mut Ctx, lane: &Value, repo: &str, base: &str, head: &str) -> Option<Value> {
    let episodes = lane.pointer("/line/recoveries").and_then(Value::as_array)?;
    for view in episodes {
        let episode = view.get("episode")?;
        if vstr(episode, "head_sha") != Some(head) { continue; }
        let cause: crate::train_gate::RecoveryCause = serde_json::from_value(episode.get("cause")?.clone()).ok()?;
        if !matches!(cause, crate::train_gate::RecoveryCause::CheckFailure { .. }) { continue; }
        let stage = episode.get("stage")?;
        if !matches!(vstr(stage, "phase"), Some("diagnosing" | "repairing")) { continue; }
        let task = vstr(stage, "task_id")?;
        let attempt_id = format!("auto-main-retry:{head}");
        let command = json!({ "repo": repo, "base": base, "head_sha": head, "cause": cause,
            "event_id": format!("retry-request:{head}:{}", vstr(episode, "id").unwrap_or("")),
            "event": { "kind": "attempt_started", "task_id": task, "attempt_id": attempt_id,
                "attempt_kind": "retry", "action": "Re-run failed required workflows on main once",
                "next": "Read the actual rerun result; repeated failure requires diagnosis and repair" } });
        match ctx.mcp("train_recovery_event", command.clone()) {
            Ok(result) if result.get("authorized").and_then(Value::as_bool) == Some(true) => return Some(command),
            Ok(_) => log(None, "main retry not authorized: durable recovery budget or replay guard owns the next action"),
            Err(e) => log(None, &format!("main retry withheld: no durable authorization ({})", trunc(&e, 160))),
        }
    }
    None
}

/// BR#15528 — the merged-car pre-pass: stamp already-merged queued cars ON
/// SIGHT, at the very top of the lane tick, ungated by phase, burst cap,
/// settle window, or base verdict.
///
/// The wedge (2026-11-17, superpositional@main): the walk's already-merged
/// stamp sits deep inside the drain loop behind the burst-cap break, the
/// mid-drain tip-red early return, the scan budget, and the awaiting-CI arm —
/// during a base settle the whole tick returns at the awaiting-CI arm and the
/// loop is NEVER reached. 12 merged PRs rode the queue 13+ hours with ZERO
/// train_events rows (BR#14683: 11 accepted admissions, zero stamps), and
/// every accepted verify round re-queued its card onto the unstamped train.
///
/// Write-only bookkeeping: it stamps merges that ALREADY happened on GitHub,
/// it never merges anything, so it needs no phase gate. The hub's merged
/// handler is idempotent per (repo, pr, merge_sha) (BR#5151b dedupe) and its
/// `historical` guard keeps an old merge from hijacking the lane's live
/// settle phase — that guard needs the REAL merge time, so `merged_at` rides
/// every stamp from live `gh` facts (never "now"). Budget: ONE train_history
/// read (hub-side ledger, zero GitHub calls) + ≤12 gh pr_facts per tick;
/// already-stamped prs are skipped gh-free. Per-entry failures log and
/// continue — the pre-pass never fails the tick.
const MERGED_PRE_PASS_MAX_GH_CALLS: usize = 12;

fn merged_pre_pass(ctx: &mut Ctx, key: &str, repo: &str, base: &str, lane: &Value) {
    if !ctx.base_probe {
        return; // hermetic drills never shell out to gh
    }
    let mut wanted: Vec<(String, i64)> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for head in lane.get("queue").and_then(|v| v.as_array()).map(|q| q.as_slice()).unwrap_or(&[]) {
        let pr = head.get("pr").and_then(|v| v.as_i64()).unwrap_or(0);
        if pr > 0 && seen.insert(pr) {
            wanted.push((vstr(head, "id").unwrap_or("").to_string(), pr));
        }
    }
    if wanted.is_empty() {
        return;
    }
    let hist = match ctx.mcp("train_history", json!({ "repo": repo, "base": base, "kind": "merged", "limit": 200 })) {
        Ok(h) => h,
        Err(e) => {
            log(Some(key), &format!("merged pre-pass: train_history read failed — {} (retry next tick)", trunc(&e, 200)));
            return;
        }
    };
    let stamped: HashSet<i64> = hist
        .get("events")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|e| e.get("pr").and_then(|p| p.as_i64())).collect())
        .unwrap_or_default();
    let mut budget = MERGED_PRE_PASS_MAX_GH_CALLS;
    let mut stamped_now: usize = 0;
    for (task_id, pr) in wanted {
        if budget == 0 {
            log(Some(key), &format!("merged pre-pass: {pr} — per-tick gh budget spent; the rest ride the next tick"));
            break;
        }
        if stamped.contains(&pr) {
            continue;
        }
        budget -= 1;
        let facts = match ctx.pr_facts(repo, pr) {
            Ok(f) => f,
            Err(e) => {
                log(Some(key), &format!("merged pre-pass: PR #{pr} read failed — {} (retry next tick)", trunc(&e, 200)));
                continue;
            }
        };
        if vstr(&facts, "state") != Some("MERGED") || facts.pointer("/mergeCommit/oid").is_none() {
            continue; // open / closed / unreadable — the normal walk owns it
        }
        // GitHub's own merge wall-clock — the hub's `historical` guard reads
        // it to keep a stale stamp from hijacking the lane's live settle.
        let merged_at = match github_merge_time(&facts) {
            Some(t) => t,
            None => {
                log(Some(key), &format!("merged pre-pass: PR #{pr} merged but GitHub returned no merge time — skipping (never stamp without it)"));
                continue;
            }
        };
        renew_lease(ctx, repo, base);
        let ev = json!({
            "repo": repo, "base": base, "kind": "merged", "pr": pr,
            "merge_sha": facts.pointer("/mergeCommit/oid"), "head_sha": vstr(&facts, "headRefOid"),
            "merged_at": merged_at, "task_id": task_id, "signer": ctx.holder,
            "reason": "reconcile pre-pass: already-merged queued car stamped on sight (BR#15528)",
        });
        match ctx.mcp("train_event", ev) {
            Ok(_) => {
                stamped_now += 1;
                ctx.note(&format!("reconcile pre-pass: stamped already-merged PR #{pr}"));
                log(Some(key), &format!("merged pre-pass: PR #{pr} was already merged — stamped from live GitHub, continuing"));
            }
            Err(e) => {
                log(Some(key), &format!("merged pre-pass: PR #{pr} stamp refused — {} (retry next tick)", trunc(&e, 200)));
            }
        }
    }
    if stamped_now > 0 {
        log(Some(key), &format!("merged pre-pass: {stamped_now} already-merged queued car(s) stamped (BR#15528)"));
    }
}

fn drive_lane_inner(ctx: &mut Ctx, lane: &Value, key: &str, repo: &str, base: &str, _typical_ms: u64, burst_cap: u32) -> Result<(), String> {
    let required = lane_required_workflows(lane);
    // BR#15528: the pre-pass runs before EVERY phase arm — the wedge was the
    // awaiting-CI/settle window consuming whole ticks before the queue walk.
    merged_pre_pass(ctx, key, repo, base, lane);
    // ---- 2026-11-02 BYPASS + RERUN legs (Ray: "I keep answering B and nothing
    // happens — it's broken"): the answered alarm ask IS the authority. The
    // hub's askAnswer stamps `meta.lane.bypass_merge {pr}` (a BYPASS answer on
    // the base-red alarm ask — the option carries the cure PR's number — or
    // "Merge the cure now" on the root-fix fast-lane ask) and
    // `meta.lane.rerun_failed` (a RETRY answer). Nothing consumed them before:
    // the answer was recorded, the question closed, and the next red tick
    // filed a fresh identical ask — the human answered B forever in a loop.
    //
    // bypass: merge the named PR OUT OF TURN, ahead of the queue, onto the
    // red/stopped base. This is the circular cure's ONLY machine path: its own
    // deploy-health check can never pass while the line it fixes is held, so
    // the normal gate would refuse it forever. Runs BEFORE the stop arm for
    // exactly that reason. The merged event carries `bypass: true` so
    // provenance shows the lane was cured by an answered ask, and the ack
    // (bypass_consumed) rides the queue_facts stamp.
    //
    // rerun: re-run the base tip's failing checks (`gh run rerun`) — a
    // transient red (internet weather, flaky check) clears on the next run.
    // Both stamps are consumed + acked through queue_facts, one per episode. ----
    let bypass_pr = lane
        .get("bypass_merge")
        .and_then(|b| b.get("pr"))
        .and_then(|v| v.as_i64())
        .filter(|p| *p > 0);
    let rerun_requested = has_rerun_request(lane);
    if let Some(bpr) = bypass_pr {
        renew_lease(ctx, repo, base);
        let facts = ctx.pr_facts(repo, bpr);
        let ack = |ctx: &mut Ctx, outcome: &str| -> Result<(), String> {
            ctx.mcp(
                "train_queue_facts",
                json!({ "repo": repo, "base": base, "bypass_consumed": outcome }),
            )
            .map(|_| ())
        };
        // New owner requests only observe the exact reviewed head. They never
        // turn a DONE acknowledgement into delayed merge permission.
        let owner_request = lane.pointer("/bypass_merge/kind").and_then(Value::as_str) == Some("owner_merge");
        if owner_request && facts.as_ref().ok().is_some_and(|f|
            vstr(f, "headRefOid") != lane.pointer("/bypass_merge/head_sha").and_then(Value::as_str)) {
            ack(ctx, "stale owner request: PR head changed; fresh review and request required")?;
            return Ok(());
        }
        match facts.as_ref().map(|f| {
            (
                vstr(f, "state").unwrap_or("").to_string(),
                f.pointer("/mergeCommit/oid").and_then(|v| v.as_str()).map(String::from),
                vstr(f, "headRefOid").unwrap_or("").to_string(),
            )
        }) {
            Ok((state, Some(merge_sha), head_sha)) if state == "MERGED" => {
                // BR#6390: the human merged it themselves (the HUMAN GATE's
                // DONE) — stamp the merged event so the lane settles on the
                // cure (awaiting-ci on this sha, provenance, the episode
                // phase flips to cure_pr_merged_awaiting_ci and any straggler
                // ask auto-closes). Consuming the stamp WITHOUT the event left
                // external merges invisible to the episode state.
                ctx.tick_landed += 1;
                ctx.mcp(
                    "train_event",
                    json!({
                        "repo": repo, "base": base, "kind": "merged", "pr": bpr,
                        "merge_sha": merge_sha, "head_sha": head_sha,
                        "merged_at": facts.as_ref().ok().and_then(github_merge_time),
                        "signer": ctx.holder, "bypass": true,
                        "reason": "bypass-merge (merged-elsewhere) — the human landed the cure out of turn via the answered HUMAN GATE ask; stamping the merged event so the lane settles on it",
                    }),
                )?;
                ack(ctx, "merged-elsewhere")?;
                ctx.note(&format!("bypass: PR #{bpr} already MERGED by the human ({}) — merged event stamped, authorization consumed", &merge_sha[..merge_sha.len().min(9)]));
                log(Some(key), &format!("bypass: PR #{bpr} already merged by the human as {} — merged event stamped, stamp consumed", &merge_sha[..merge_sha.len().min(9)]));
            }
            Ok((state, _, _)) if state == "CLOSED" => {
                ack(ctx, "closed")?;
                log(Some(key), &format!("bypass: PR #{bpr} is CLOSED — authorization consumed (nothing to merge)"));
            }
            Ok((_, _, _)) if owner_request => {
                let (live_base, _) = ctx.base_tip_facts(repo, base)?;
                let requested_base = lane.pointer("/bypass_merge/base_sha").and_then(Value::as_str);
                if requested_base != Some(live_base.as_str()) ||
                    classify_base_check_runs(&ctx.check_runs(repo, &live_base), &required).verdict == MainVerdict::Green {
                    ack(ctx, "owner request superseded: base changed or recovered; resume normal lane reconciliation")?;
                    return Ok(());
                }
                ctx.note(&format!("PR #{bpr}: waiting to observe the owner's exact-head merge; DONE grants no automatic bypass"));
                return Ok(());
            }
            Ok((_, _, _)) if facts.as_ref().ok().and_then(pr_hold).is_some() => {
                log(Some(key), &format!("bypass: PR #{bpr} is not ready for review/merge; leaving it untouched"));
            }
            Ok((_, _, head_sha)) => {
                // BR#6390 DONE grace: the human clicked DONE ("I merged it") —
                // GitHub may lag the click by seconds, or the click landed a
                // hair early. Give the authorization a 10-minute window where
                // the tick only WATCHES (no merge attempt, stamp kept); the
                // next tick after the merge lands takes the MERGED arm above.
                // Past the window, the pre-existing behavior applies: try the
                // machine merge (plain, then --admin), else consume with the
                // needs-human receipt.
                let stamped_at = lane
                    .pointer("/bypass_merge/at")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let grace_ms = 10 * 60 * 1000i64;
                if stamped_at > 0 && (now_ms() as i64 - stamped_at) < grace_ms {
                    ctx.note(&format!("bypass: PR #{bpr} authorized (DONE) — watching for the human's merge (stamp held, grace {}s left)", ((grace_ms - (now_ms() as i64 - stamped_at)) / 1000).max(0)));
                    log(Some(key), &format!("bypass: PR #{bpr} authorized (DONE) and still open — holding the stamp inside the 10m DONE grace; no merge attempt this tick"));
                } else {
                // open: land it out of turn with the BR#5376 method fallback
                // (squash → rebase → merge, remembered per repo) — a policy
                // mismatch must ride the landing path, not loop.
                let methods: Vec<String> = effective_merge_methods(ctx, repo, base)?.iter().map(|m| m.name().to_string()).collect();
                let mut landed_sha: Option<String> = None;
                let mut refusal: Option<String> = None;
                ctx.tick_attempted = true;
                for m in &methods {
                    match ctx.sh("gh", &["pr", "merge", &bpr.to_string(), "--repo", repo, method_flag_for(m)]) {
                        Ok(_) => {}
                        Err(e) => {
                            if is_merge_method_refusal(&e) {
                                refusal = Some(e);
                                continue;
                            }
                            // BR#6012: branch protection refuses plain `gh pr merge` on a
                            // circular red-base gate (`BLOCKED`). Try `--admin` in case the
                            // gateway token holds admin; if not, report that human `--admin`
                            // is required instead of pretending the machine could bypass.
                            match ctx.sh("gh", &["pr", "merge", &bpr.to_string(), "--repo", repo, method_flag_for(m), "--admin"]) {
                                Ok(_) => {}
                                Err(admin_err) => {
                                    if is_merge_method_refusal(&admin_err) {
                                        refusal = Some(admin_err);
                                        continue;
                                    }
                                    refusal = Some(format!("{e} (--admin also refused: {admin_err})"));
                                    break; // non-method refusal: branch protection et al — never loop
                                }
                            }
                        }
                    }
                    // claimed ok — verify from live facts, never trust the exit code
                    if let Ok(f2) = ctx.pr_facts(repo, bpr) {
                        if let Some(oid) = f2.pointer("/mergeCommit/oid").and_then(|v| v.as_str()) {
                            landed_sha = Some(oid.to_string());
                        }
                    }
                    if landed_sha.is_some() {
                        ctx.method_sub.insert(repo.to_string(), m.clone());
                        break;
                    }
                }
                match landed_sha {
                    Some(merge_sha) => {
                        ctx.tick_landed += 1;
                        ctx.mcp(
                            "train_event",
                            json!({
                                "repo": repo, "base": base, "kind": "merged", "pr": bpr,
                                "merge_sha": merge_sha, "head_sha": head_sha,
                                "signer": ctx.holder, "bypass": true,
                                "reason": "bypass-merge — human-authorized out-of-turn merge (the answered alarm ask); the circular cure lands ahead of the queue",
                            }),
                        )?;
                        ack(ctx, "merged")?;
                        ctx.note(&format!("bypass: PR #{bpr} merged out of turn ({}) — authorization consumed", &merge_sha[..merge_sha.len().min(9)]));
                        log(Some(key), &format!("bypass: PR #{bpr} MERGED out of turn as {} — the answered ask landed the cure", &merge_sha[..merge_sha.len().min(9)]));
                    }
                    None => {
                        let why = refusal.unwrap_or_else(|| "gh pr merge reported ok but no mergeCommit — DO NOT trust this tick".into());
                        ack(ctx, &format!("refused (needs human --admin: gh pr merge {bpr} --repo {repo} --admin --squash): {}", trunc(&why, 160)))?;
                        log(Some(key), &format!("bypass: PR #{bpr} merge refused — needs human --admin (`gh pr merge {bpr} --repo {repo} --admin --squash`), reason on the lane card: {}", trunc(&why, 160)));
                    }
                }
                }
            }
            Err(e) => {
                log(Some(key), &format!("bypass: PR #{bpr} facts unreadable — retrying next tick: {}", trunc(&e, 200)));
            }
        }
    }
    if rerun_requested {
        renew_lease(ctx, repo, base);
        let base_sha = ctx.sh("gh", &["api", &format!("repos/{repo}/commits/{base}"), "--jq", ".sha"])?;
        let v = classify_base_check_runs(&ctx.check_runs(repo, &base_sha), &required);
        // the red verdict carries urls (`…/actions/runs/<id>/job/<job_id>`) — rerun by workflow run id
        let reds: Vec<(i64, &str)> = v
            .red
            .iter()
            .filter_map(|r| {
                let id = extract_actions_run_id(&r.url)?;
                Some((id, r.name.as_str()))
            })
            .collect();
        if reds.is_empty() {
            let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "rerun_consumed": "nothing-red" }));
            log(Some(key), "rerun: nothing red on the base tip — stamp consumed");
        } else {
            let mut rerun_ok = 0;
            for (id, name) in &reds {
                if ctx.sh("gh", &["run", "rerun", &id.to_string(), "--repo", repo]).is_ok() {
                    rerun_ok += 1;
                } else {
                    log(Some(key), &format!("rerun: gh run rerun {id} ({name}) failed — partial"));
                }
            }
            let outcome = if rerun_ok == reds.len() { "issued".to_string() } else { format!("partial: {rerun_ok}/{}", reds.len()) };
            let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "rerun_consumed": outcome }));
            log(Some(key), &format!("rerun: re-ran {} failing check(s) on the base tip — stamp consumed ({outcome})", reds.len()));
        }
    }
    // ---- BR#5633 awaiting-park sweep: every parked card gets its machine
    // exit EVERY tick, before any arm that can return early — verdicts
    // lapse exactly while the lane is stopped / mid-settle, the states the
    // walk never reaches (bridge#364: 10 cars parked dead since Oct 30).
    // See the block comment at awaiting_sweep for the three hub outcomes. ----
    awaiting_sweep(ctx, key, repo, base, lane);

    // ---- stop-the-line arm: main is RED and the lane is stopped ----
    if !lane.get("stop").map(|s| s.is_null()).unwrap_or(true) {
        let stop = lane.get("stop").unwrap();
        let stop_sha = vstr(stop, "sha").unwrap_or("");
        log(Some(key), &format!("line stopped — {} @ {}", vstr(stop, "reason").unwrap_or("?"), &stop_sha[..stop_sha.len().min(9)]));
        let (base_sha, base_age_secs) = ctx.base_tip_facts(repo, base)?;
        let base_runs = ctx.check_runs(repo, &base_sha);
        let mut v = classify_base_check_runs(&base_runs, &required);
        let observed = reconcile_base_deploy(ctx, lane, key, repo, base, &base_sha, base_age_secs, &mut v, &required, 0)?;
        let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "base_state": observed }));
        if v.verdict == MainVerdict::Green {
            renew_lease(ctx, repo, base);
            ctx.train_lease(repo, base, "release", json!({ "line_green": true }))?;
            log(Some(key), "main green again — stop cleared, lane released");
            return Ok(());
        }
        // BR#5190 root-fix fast lane: while the line holds, a bound root-fix
        // card at the queue head falls through to the walk below — the gate
        // sees base red + the cure's head and either fast-tracks the merge
        // (head green) or opens the human fast-lane ask (the circular
        // deploy-health class). Without this carve-out the stop arm returned
        // before the queue walk, so the fast lane was unreachable exactly
        // when it mattered. The bisect walk is PARKED while the cure is in
        // flight — its state lives hub-side (stop.bisect) and resumes once
        // the fix lands or the head stops being the cure.
        if root_fix_head_under_stop(lane) {
            log(Some(key), "root-fix card heads the queue — fast lane under stop: falling through to the walk (bisect parked, BR#5190)");
        } else {
            // BR#4934 red-settle bisect: a burst stop pre-stamps stop.bisect —
            // drive the walk ONE step per tick while the line holds (state
            // hub-side, crash-safe: any executor picks it up mid-flight).
            // GH#480: the walk runs ONLY on a CONFIRMED required-check
            // failure — this tick's live base-tip classification. A stop
            // whose evidence is unconfirmed (checks_unconfirmed: CI
            // unknown/overdue — including persisted legacy stops that still
            // carry a pre-#480 bisect record) parks the walk whole: no
            // ancestor probes, no probe re-runs, no culprit naming while no
            // failed required check is established. The record survives
            // untouched (crash-safe); the walk resumes the moment the
            // classification confirms red, and the green release above
            // still clears the stop normally.
            let stop_kind = vstr(stop, "kind").unwrap_or("").to_string();
            if v.verdict != MainVerdict::Red {
                // GH#480 (half 1): this tick's live base-tip classification is
                // the only failure confirmation. Unsettled/Settling/Empty —
                // CI absent, pending or overdue — is NOT a red verdict: no
                // ancestor probes, no probe re-runs, no culprit naming off
                // evidence that never arrived. The record survives untouched
                // (crash-safe); the walk resumes the moment the classification
                // confirms red, and the green release above still clears the
                // stop normally.
                log(Some(key), "bisect parked — base red unconfirmed (GH#480): no probes, no re-runs, no culprit while the required checks are absent/pending/overdue");
            } else if stop_kind == "checks_unconfirmed" {
                // GH#480 (half 2): a stop RECORDED as checks_unconfirmed never
                // walks, even once a later red confirms live — a bisect record
                // on such a stop is pre-#480 bug state (the post-#480 hub never
                // stamps one), and probing the old pass to attribute a LATER
                // confirmed red mis-blames its merges. The hub's train.bisect
                // gate rejects the stamps too; parking here keeps the executor
                // from dispatching a single gh probe re-run first. The root-fix
                // card and the green release own the recovery.
                log(Some(key), "bisect parked — checks_unconfirmed stop never walks (GH#480): the pre-#480 bisect record is inert; root-fix card and green release own the recovery");
            } else {
                match bisect_step(ctx, key, repo, base, stop, &required) {
                    Ok(()) => {}
                    Err(e) => log(Some(key), &format!("bisect step error: {}", trunc(&e, 200))),
                }
            }
            // Rapid self-heal on a non-bisect red stop: auto-rerun failing
            // required workflow runs ONCE per (lane, base_sha) so transient/race
            // failures (e.g. Post-Deploy Smoke 300s race) heal automatically.
            let has_bisect = stop.get("bisect").filter(|b| !b.is_null()).is_some();
            let auto_key = format!("{key}:{base_sha}");
            if v.verdict == MainVerdict::Red && !has_bisect && !rerun_requested && !base_sha.is_empty() && !ctx.auto_rerun_shas.contains(&auto_key) {
                ctx.auto_rerun_shas.insert(auto_key);
                let retry = request_main_recovery_retry(ctx, lane, repo, base, &base_sha);
                let mut auto_rerun_ok = 0usize;
                let mut seen_run_ids = HashSet::new();
                for r in &v.red {
                    if retry.is_none() { break; }
                    if let Some(run_id) = extract_actions_run_id(&r.url) {
                        if !seen_run_ids.insert(run_id.clone()) { continue; }
                        if ctx.sh("gh", &["run", "rerun", &run_id.to_string(), "--repo", repo]).is_ok() {
                            auto_rerun_ok += 1;
                        }
                    }
                }
                if let Some(mut command) = retry {
                    let attempt_id = command.pointer("/event/attempt_id").cloned().unwrap_or(Value::Null);
                    let task_id = command.pointer("/event/task_id").cloned().unwrap_or(Value::Null);
                    command["event_id"] = json!(format!("auto-retry-result:{base_sha}"));
                    command["event"] = json!({ "kind": "attempt_finished", "task_id": task_id, "attempt_id": attempt_id,
                        "outcome": if auto_rerun_ok > 0 { "delivered" } else { "failed" },
                        "summary": format!("Dispatched {auto_rerun_ok} required-workflow rerun(s); recovery not yet verified"),
                        "receipts": [], "next": "Observe the actual workflow result; diagnose and repair if the same cause remains" });
                    if let Err(e) = ctx.mcp("train_recovery_event", command) { log(Some(key), &format!("recovery outcome recording failed: {}", trunc(&e, 200))); }
                }
                if auto_rerun_ok > 0 {
                    log(Some(key), &format!("self-heal: auto-dispatched rerun for {auto_rerun_ok} failing required workflow(s) on stopped tip {}", &base_sha[..base_sha.len().min(9)]));
                }
            }
            // BR#6012 stopped-lane self-healing & live base_state refresh:
            // (a) Keep queue_facts.base_state fresh while stopped so the UI banner
            //     reflects live failing/pending checks instead of a stale stop.failing
            //     snapshot from hours ago. When base_sha reads Empty (e.g. a hotfix
            //     merged onto main and its deploy workflow is queued behind stop_sha's
            //     concurrency lock), fall back to stop_sha's live check-runs.
            // (b) Run settle_window_rebase over the held queue so any queued PR that
            //     became CONFLICTING against moved main (e.g. PR #2800 after #2817)
            //     is immediately trial-merged and bounced (`kind: "bounced"`,
            //     `bounce_kind: "conflict"`, `conflict_files`) — the hub parks it
            //     TYPED conflicting (BR#6348: queue-visible, bounded budget, loud
            //     alarm at expiry; the mechanical rebase leg owns the exit) instead
            //     of churning it through the pool.
            if ctx.base_probe {
                let mut effective_v = if v.verdict == MainVerdict::Empty && !stop_sha.is_empty() && stop_sha != base_sha {
                    let stop_runs = ctx.check_runs(repo, stop_sha);
                    let sv = classify_base_check_runs(&stop_runs, &required);
                    if sv.verdict != MainVerdict::Empty { sv } else { v.clone() }
                } else {
                    v.clone()
                };
                let live_base_state = reconcile_base_deploy(ctx, lane, key, repo, base, &base_sha, base_age_secs, &mut effective_v, &required, 0)?;
                let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "base_state": live_base_state }));
                let _ = settle_window_rebase(ctx, key, repo, base, lane, PreparationMode::ProbeConflicts);
            }
            let reds = v.red.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ");
            let hold_msg = format!("main still {}{} — holding", v.verdict.as_str(), if reds.is_empty() { String::new() } else { format!(" (red: {reds})") });
            ctx.note(&hold_msg);
            renew_lease(ctx, repo, base);
            log(Some(key), &hold_msg);
            return Ok(());
        }
    }

    // ---- post-stop residue: the stop cleared (main green again) but the
    // in-flight record is the broken merge commit — never poll it toward a
    // landing. The culprit card was bounced at stop time; lane is idle.
    // BR#5190: runs ONLY when the stop is actually gone — a live stop that
    // fell through above (root-fix head) must not read as residue. ----
    if lane.get("stop").map(|s| s.is_null()).unwrap_or(true)
        && lane.pointer("/currently/phase").and_then(|p| p.as_str()) == Some("stopped")
    {
        log(Some(key), "stop cleared — stale in-flight record; lane idle (culprit card re-enters via verify)");
        release_if_idle(ctx, key, repo, base)?;
        return Ok(());
    }

    // ---- awaiting-CI arm: poll the merge commit, HUB decides ----
    if lane.pointer("/currently/phase").and_then(|p| p.as_str()) == Some("awaiting-ci") {
        let cur = lane.get("currently").unwrap();
        let cur_pr = cur.get("pr").and_then(|v| v.as_i64()).unwrap_or(0);
        let merge_sha = cur.get("merge_sha").and_then(|v| v.as_str()).unwrap_or("").to_string();
        // reconcile first: the recorded merge sha must actually be on base —
        // a lane that says merged for a sha git can't find is a crashed
        // executor's half-truth; bounce the card instead of polling forever.
        ctx.sh("git", &["fetch", "--quiet", "origin", base])?;
        // BR#3935: a locally-unreadable ancestry (bad object, shallow clone)
        // must not fake "not on base" — it defers to the reconcile below,
        // which double-checks live pr_facts before bouncing or recovering.
        let on_base = !merge_sha.is_empty() && ctx.is_ancestor(&merge_sha, &format!("origin/{base}")).unwrap_or(false);
        if !on_base {
            renew_lease(ctx, repo, base);
            let facts = ctx.pr_facts(repo, cur_pr).ok();
            if facts.as_ref().and_then(|f| vstr(f, "state")) != Some("MERGED") {
                ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "bounced", "pr": cur_pr, "task_id": cur.get("task_id").filter(|v| !v.is_null()), "reason": "reconcile: the lane's recorded merge never landed on base (executor crashed mid-merge) — fix-forward and re-queue" }))?;
                ctx.note(&format!("reconcile: bounced PR #{cur_pr} (recorded merge never landed on {base})"));
                log(Some(key), &format!("reconcile: recorded merge {} not on base — PR #{cur_pr} bounced", &merge_sha[..merge_sha.len().min(9)]));
                return Ok(());
            }
            // merged on GitHub but the event never fired — recover by stamping now
            ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "merged", "pr": cur_pr, "merge_sha": facts.as_ref().and_then(|f| f.pointer("/mergeCommit/oid")).and_then(|v| v.as_str()).unwrap_or(&merge_sha), "head_sha": facts.as_ref().and_then(|f| vstr(f, "headRefOid")), "merged_at": facts.as_ref().and_then(github_merge_time), "task_id": cur.get("task_id").filter(|v| !v.is_null()), "signer": ctx.holder, "reason": "reconcile: merge happened but the train event was lost — stamped from live GitHub" }))?;
            ctx.note(&format!("reconcile: stamped lost merged event for PR #{cur_pr}"));
            log(Some(key), &format!("reconcile: PR #{cur_pr} merged on GitHub, event recovered"));
        }
        renew_lease(ctx, repo, base);
        let mut runs = ctx.check_runs(repo, &merge_sha);
        if ctx.base_probe {
            if let Ok((live_base_sha, live_base_age_secs)) = ctx.base_tip_facts(repo, base) {
                let live_runs = if live_base_sha == merge_sha {
                    runs.clone()
                } else {
                    ctx.check_runs(repo, &live_base_sha)
                };
                let mut live_base_class = classify_base_check_runs(&live_runs, &required);
                let live_base_state = reconcile_base_deploy(ctx, lane, key, repo, base, &live_base_sha, live_base_age_secs, &mut live_base_class, &required, 0)?;
                let proven_descendant = live_base_sha != merge_sha && ctx.is_ancestor(&merge_sha, &live_base_sha).unwrap_or(false);
                if proven_descendant && live_base_class.verdict == MainVerdict::Red
                    && sole_required_workflow_file(&required).is_some() && root_fix_head_under_stop(lane)
                {
                    // Reconciliation published the exact current workflow observations.
                    // Let the hub prove the cancelled ancestor and stop the current
                    // red base before the stale batch can hold its root fix again.
                    let current_ci = ctx.mcp("train_ci", json!({
                        "repo": repo, "base": base, "sha": live_base_sha, "checks": [],
                        "descendants_of_merge": [merge_sha, live_base_sha],
                        "stop_on_applied_descendant_failure": true,
                    }))?;
                    if vstr(&current_ci, "decided") == Some("stopped") {
                        return Ok(());
                    }
                }
                let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "base_state": live_base_state }));
                // If merge_sha's own runs are all completed with a cancelled required run
                // or missing/startup_failure required runs (superseded because a hotfix
                // live_base_sha was pushed on top of merge_sha), judge the settle from
                // live_base_sha's runs instead of hanging on merge_sha.
                if settle_from_descendant_ci(proven_descendant, &runs, &required) {
                    runs = live_runs;
                }
            }
        }
        // BR#4934: the settle feed carries executor-fed git ancestry — the
        // pass's earlier merge shas verified on base — so the hub can close
        // the pass's parked cards on a green verdict (BR#3516: no hub
        // GitHub calls; BR#3935: unreadable shas are excluded, never faked).
        let mut ci_body = json!({ "repo": repo, "base": base, "sha": merge_sha, "checks": runs });
        // The hub keeps these immutable ancestry proofs on this exact merge
        // SHA until it settles. A repeat poll must not depend on train_history
        // or another fetch when the previous feed already succeeded.
        if !cur.get("burst_ancestors").is_some_and(Value::is_array) {
            let ancestors = settle_ancestors(ctx, repo, base, &merge_sha)?;
            if !ancestors.is_empty() {
                ci_body.as_object_mut().unwrap().insert("ancestors_of_settled".into(), json!(ancestors));
            }
        }
        let ci = ctx.mcp("train_ci", ci_body)?;
        ctx.note(&format!("CI poll on {}: {}", &merge_sha[..merge_sha.len().min(9)], vstr(&ci, "decided").unwrap_or("?")));
        let pend = ci.get("pending").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let missing = ci.get("missing").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        log(
            Some(key),
            &format!(
                "CI poll on {}: {}{}{}",
                &merge_sha[..merge_sha.len().min(9)],
                vstr(&ci, "decided").unwrap_or("?"),
                if pend.is_empty() { String::new() } else { format!(" (pending: {pend})") },
                if missing.is_empty() { String::new() } else { format!(" (missing: {missing})") }
            ),
        );
        if vstr(&ci, "decided") == Some("pending") {
            let merged_at = cur.get("merged_at").and_then(|v| v.as_u64()).unwrap_or_else(now_ms);
            // BR#5829: the bound countdown reads the LANE's typical-CI value
            // (served on the train_status row) — the hardcoded 20-min default
            // logged "~60m" on a lane the hub fail-closes at 30 (10-min
            // typical): the executor advertised a bound twice as long as the
            // one that actually fires.
            let typical_min = lane.get("ci_typical_minutes").and_then(|v| v.as_u64()).unwrap_or(TRAIN_CI_TYPICAL_MINUTES);
            let left = (typical_min * TRAIN_CI_BOUND_MULTIPLIER * 60_000) as i128 - (now_ms() as i128 - merged_at as i128);
            if left > 0 {
                log(Some(key), &format!("fail-closed bound in ~{}m", (left / 60_000).max(1)));
            }
            let cur_merged = cur.get("burst_merged").and_then(|v| v.as_u64()).unwrap_or(1).min(u32::MAX as u64) as u32;
            let cur_task = vstr(cur, "task_id").unwrap_or("");
            let has_other_queued = lane
                .get("queue")
                .and_then(|q| q.as_array())
                .map(|q| q.iter().any(|item| vstr(item, "id").unwrap_or("") != cur_task && item.get("pr").and_then(|v| v.as_i64()) != Some(cur_pr)))
                .unwrap_or(false);
            if (burst_cap == 0 || cur_merged < burst_cap) && has_other_queued {
                log(Some(key), &format!("awaiting-ci with batch slot open ({cur_merged}/{}) — checking remaining queued PRs to merge into this batch before settling CI", if burst_cap == 0 { "∞".to_string() } else { burst_cap.to_string() }));
            } else {
                settle_window_rebase(ctx, key, repo, base, lane, PreparationMode::Prepare)?;
                return Ok(());
            }
        } else {
            // Prepare reviewed heads and dispatch conflicts while this batch settles.
            settle_window_rebase(ctx, key, repo, base, lane, PreparationMode::Prepare)?;
            return Ok(());
        }
    }

    // ---- drain arm (idle, or mid-pass "bursting"): THREE phases (BR#4996,
    // Ray ruling 2026-10-29, amending the BR#4934 burst-drain). PHASE A
    // classifies a bounded window of the derived queue without landing anything:
    // gate-clean heads become batch candidates; Skip/Note entries are
    // skipped past. Repairs apply to their own card only; read failures are
    // recorded without discarding ready work. PHASE B selects the batch: the maximal set of
    // MUTUALLY non-conflicting candidates (select_batch — file-set
    // intersection, merge-tree-confirmed, BR#3935 fail-closed; queue order
    // = landing order, oldest-first; burst_max caps the batch). PHASE C
    // lands the batch back-to-back with NO settle between members — the
    // per-member merge leg law is unchanged — and the pass runs exactly
    // ONE settle wait, on the FINAL merge commit. The pass state is the
    // HUB's (currently.phase/​burst_*), never executor-local — crash-safe.
    // A PERMANENTLY unlandable entry must NOT starve the lane (BR#3935): a
    // leg with no PR stamp is BOUNCED off the hub — the card leaves the
    // derived queue that tick (BR#5753, the self-heal); a CLOSED PR or an
    // entry with no unlanded leg on this lane is logged and classification
    // advances to the next entry. A red
    // pass sha (tip classify, re-checked before EACH member) stops the
    // line IMMEDIATELY (GH#2261) — it never waits for the settle; earlier
    // pass-sha reds surface at the settle (and its bisect, if the settle
    // lands red). A merge refused mid-batch soft-breaks: the landed prefix
    // settles, the refused member waits for the next pass (a fresh pass —
    // pass_merged == 0 — keeps the loud tick error).
    let cur = lane.get("currently").filter(|c| !c.is_null());
    let cur_phase = lane.pointer("/currently/phase").and_then(|p| p.as_str());
    let from_awaiting_ci = cur_phase == Some("awaiting-ci");
    let bursting = cur_phase == Some("bursting") || from_awaiting_ci;
    let mut pass_merged: u32 = if bursting {
        cur.and_then(|c| c.get("burst_merged")).and_then(|v| v.as_u64()).unwrap_or(if from_awaiting_ci { 1 } else { 0 }).min(u32::MAX as u64) as u32
    } else {
        0
    };
    let initial_pass_merged = pass_merged;
    let mut tip_sha: String = if bursting {
        cur.and_then(|c| c.get("merge_sha")).and_then(|v| v.as_str()).unwrap_or("").to_string()
    } else {
        String::new()
    };
    let queue = lane.get("queue").and_then(|q| q.as_array()).cloned().unwrap_or_default();
    // BR#5114: per-entry gate verdicts in walk (rank) order — stamped onto
    // the lane at the end of the walk; the panel renders them as the queue
    // block row (ready blocks = the current batch, Ray 2026-10-30: "we
    // merge what we can in batches").
    let mut qfacts: Vec<serde_json::Value> = Vec::new();
    if queue.is_empty() {
        // BR#4688: an escalated card is DE-QUEUED, so empty-queue is the
        // escalation state's normal shape — the expiry sweep MUST run here,
        // not only after a queue walk.
        close_expired_escalations(ctx, lane, key, repo, base)?;
        if pass_merged > 0 {
            // A bursting lane still owes its settle. Idle health observation
            // below must never replace the merge-commit settle protocol.
            burst_settle_feed(ctx, key, repo, base, &tip_sha, pass_merged)?;
            return Ok(());
        }
    }
    let mut candidates: Vec<BatchCandidate> = Vec::new();
    // BR#5265 Fix B + Fix A: ONE base read per walk, hoisted before the
    // loop (the old lazy base_cache re-fetched per gate-reaching entry —
    // same values, wasted calls) — classified SCOPED to the lane's
    // required workflows when configured (Fix B: nightly/battery reds
    // never park the train). Health observation precedes queue admission:
    // an empty merge queue must never stop monitoring main (BR#6901).
    // The observation is stamped whole into the queue_facts
    // payload (Fix A) so the hub renders a loud BLOCKED lane + files the
    // ONE-per-episode human alarm ask while cars are held.
    let required: Vec<String> = lane
        .get("required_workflows")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let (probed_base_sha, probed_base_age_secs, mut base_class) = if !ctx.base_probe {
        // BR#5265 fix-up (verify bounce, CI run 41261611797 — the PR's own
        // drills failed in CI): the hoisted read is HERMETIC — the drills
        // (base_probe=false) never shell out to gh; the Unsettled stamp
        // names why. In production it also DEGRADES instead of erroring:
        // a gh flake used to `?`-error the walk before the first card
        // fetch (no gate, no stamp, no queue_facts — the lane stayed
        // fake-busy). Now it stamps Unsettled with the failure NAMED and
        // walks on — the gate still refuses to merge onto a non-green
        // destination (leg 3), so the fail-closed law holds; the lane just
        // says WHY it holds.
        (
            String::new(),
            0u64,
            CheckVerdict { verdict: MainVerdict::Unsettled, red: vec![], settling: vec![], unsettled: vec!["base read skipped (hermetic)".to_string()], external: vec![], green: 0, alarm: None, gate: None },
        )
    } else {
        match ctx.base_tip_facts(repo, base).map(|(base_sha, age_secs)| {
            let runs = ctx.check_runs(repo, &base_sha);
            (base_sha, age_secs, runs)
        }) {
            Ok((base_sha, age_secs, runs)) => (base_sha, age_secs, classify_base_check_runs(&runs, &required)),
            Err(e) => (
                String::new(),
                0u64,
                CheckVerdict { verdict: MainVerdict::Unsettled, red: vec![], settling: vec![], unsettled: vec![format!("base read failed: {}", trunc(&e, 120))], external: vec![], green: 0, alarm: None, gate: None },
            ),
        }
    };
    let base_state = reconcile_base_deploy(
        ctx,
        lane,
        key,
        repo,
        base,
        &probed_base_sha,
        probed_base_age_secs,
        &mut base_class,
        &required,
        if from_awaiting_ci { 0 } else { pass_merged },
    )?;
    if let Some(ref alarm) = base_class.alarm {
        log(Some(key), &format!("base check alarm (BR#5674 P1): {alarm}"));
    }
    if queue.is_empty() {
        // Publish before releasing the lease, even when main is pending or
        // failed. Propagate delivery failure; a heartbeat is not a health
        // observation and must not be reported as one.
        if !ctx.base_probe || probed_base_sha.is_empty() {
            ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "entries": [], "base_state": base_state }))?;
        }
        let msg = format!("idle main-health observation: {}", base_class.verdict.as_str());
        ctx.note(&msg);
        log(Some(key), &msg);
        release_if_idle(ctx, key, repo, base)?;
        return Ok(());
    }
    if from_awaiting_ci && base_class.verdict == MainVerdict::Red {
        let _ = ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "base_state": base_state }));
        log(Some(key), "awaiting-ci: base tip is RED — holding batch continuation until base is green");
        return Ok(());
    }
    let previous_scan = lane.pointer("/queue_facts/scan").cloned()
        .and_then(|value| serde_json::from_value::<QueueScan>(value).ok()).unwrap_or(QueueScan::Complete);
    let scan_order = queue_scan_order(&queue, &previous_scan);
    let mut visited = Vec::new();
    let mut retired_deploy_gate = None;
    let ready_limit = if burst_cap == 0 { 10 } else { (burst_cap as usize).min(10) };
    ctx.operation_deadline = Some(Instant::now() + SCAN_BUDGET);
    for &qi in &scan_order {
        // BR#15528 (loud skips): a bounded scan that stops BEFORE the queue's
        // end must NAME the entry it never reached — a silent stop here was
        // indistinguishable from "the walk looked at everything", which is
        // exactly how the already-merged-car stamp gap stayed invisible for
        // days. The next pass resumes from this entry (queue_scan_order), so
        // naming it is honest, not alarmist.
        if visited.len() >= SCAN_MAX_ENTRIES || candidates.len() >= ready_limit
            || !ctx.operation_budget(SCAN_BUDGET).is_ok_and(|remaining| remaining >= CARD_FIRST_ATTEMPT) {
            log(Some(key), &format!(
                "scan window reached BEFORE queue[{qi}] of {} (visited {}, {} ready candidate(s)) — this entry and everything past it is NOT classified this tick; the next pass resumes here (BR#15528)",
                queue.len(), visited.len(), candidates.len()
            ));
            break;
        }
        let head = &queue[qi];
        visited.push(qi);
        // BR#4934 cap: at burst_max merges per pass the drain settles even
        // with clean heads queued (drain_burst_decision: Settle, not Drain).
        if pass_merged > 0 && drain_burst_decision(pass_merged, burst_cap, true, false) != DrainDecision::Drain {
            log(Some(key), &format!(
                "burst cap {} reached after {} merge(s) — settling the pass on {}",
                if burst_cap == 0 { "∞".to_string() } else { burst_cap.to_string() },
                pass_merged,
                &tip_sha[..tip_sha.len().min(9)]
            ));
            break;
        }
        // BR#4934 mid-drain tip check: before each merge, classify the pass
        // tip's fed checks — RED stops the line immediately (GH#2261 law);
        // pending/green keeps draining (destination-green is the settle's).
        if pass_merged > 0 && !tip_sha.is_empty() {
            let tip_runs = ctx.check_runs(repo, &tip_sha);
            if classify_base_check_runs(&tip_runs, &required).verdict == MainVerdict::Red {
                ctx.operation_deadline = None;
                renew_lease(ctx, repo, base);
                ctx.mcp("train_ci", json!({ "repo": repo, "base": base, "sha": tip_sha, "checks": tip_runs }))?;
                ctx.note(&format!("burst drain: pass tip {} RED — stop fed (GH#2261)", &tip_sha[..tip_sha.len().min(9)]));
                log(Some(key), &format!("burst drain: pass tip {} went RED — stop-the-line fed, drain aborted", &tip_sha[..tip_sha.len().min(9)]));
                return Ok(());
            }
        }
        let head_id = vstr(head, "id").unwrap_or("").to_string();
        // A read or repair for one card must not discard other ready cards.
        // Keep failures inside this entry; merge writes remain outside this
        // boundary and still require their own first-hand reconciliation.
        let checked = (|| -> Result<(), String> {
        let card = ctx.mcp("get_artefact", json!({ "id": head_id }))?;
        let card_meta = card.get("meta").cloned().unwrap_or(json!({}));
        let card_status = card.get("status").and_then(|v| v.as_str()).map(String::from);
        // BR#4694: the canary fixture rides the real lane, but its events are
        // ledger-tagged and its mechanical failures never page a human.
        let canary = card_is_canary(&card);
        // BR#3659: the card is a LIST of legs (meta.prs; meta.pr stays the first
        // for legacy readers). THIS lane drives the first UNLANDED, UNPARKED
        // leg whose repo is this lane's — BR#4934: a leg stamped awaiting-ci
        // is PARKED on this pass (its merge is in; the settle owns it) and
        // must never re-gate as if unmerged.
        let legs = train_legs(&card_meta);
        // "On this lane" is repo AND base — a leg without a base stamp
        // defaults to "main" (the card-stamp convention), the exact scoping
        // the hub's derived queue uses (core.ts trainLegsRemaining,
        // BR#4977). Without the base half, a second base's leg on this repo
        // could be classified (and driven) by the wrong lane's walk; with it,
        // an entry whose legs all target other bases is honestly "no unlanded
        // leg on this lane" below. (BR#5753 walk half.)
        // BR#22592 reap: a leg is resolved for lane purposes when it is
        // landed, receipt-settled (orphaned awaiting-ci merge receipt past
        // the settle window — the all-resolved-line deadlock) or dead (the
        // hub's terminal closed-unmerged stamp). None of the three can ever
        // drive on this lane again; counting them as unlanded held the line
        // forever with every car resolved.
        let now_ms_i64 = now_ms() as i64;
        let leg_resolved = |leg: &TrainLeg| {
            crate::train_gate::train_leg_landed(&card_meta, leg)
                || crate::train_gate::train_leg_receipt_settled(&card_meta, leg, now_ms_i64)
                || crate::train_gate::train_leg_state(&card_meta, leg) == Some("dead")
        };
        let lane_legs: Vec<usize> = legs
            .iter()
            .enumerate()
            .filter(|(_, leg)| {
                leg.repo == repo
                    && leg.base.as_deref().unwrap_or("main") == base
                    && !leg_resolved(leg)
            })
            .map(|(i, _)| i)
            .collect();
        if lane_legs.is_empty() {
            // Crash-window reconcile: every leg landed but the card never closed
            // (executor died between the last merge and train:landed) — re-stamp
            // the last leg so the hub's landed flow runs. BR#22592: the same
            // rescue now covers receipt-settled legs (merge stamped, settle
            // never came) — the dedupe-safe merged re-stamp replays the landed
            // close; and a dead-only card honestly advances (its exit is the
            // hub's dead-leg policy, a merged re-stamp would fabricate a sha).
            let all_resolved = !legs.is_empty() && legs.iter().all(|l| leg_resolved(l));
            let last_resolved = legs.iter().rev().find(|l| {
                crate::train_gate::train_leg_landed(&card_meta, l)
                    || crate::train_gate::train_leg_receipt_settled(&card_meta, l, now_ms_i64)
            });
            if all_resolved && last_resolved.map(|l| l.repo == repo).unwrap_or(false) && card_status.as_deref() == Some("blocked") {
                let last = last_resolved.unwrap();
                let receipt_settled = crate::train_gate::train_leg_receipt_settled(&card_meta, last, now_ms_i64)
                    && !crate::train_gate::train_leg_landed(&card_meta, last);
                renew_lease(ctx, repo, base);
                let mut ev = json!({
                    "repo": repo, "base": base, "kind": "merged", "pr": last.number,
                    "merge_sha": card_meta.pointer(&format!("/merge_train/legs/{}/merge_sha", last.number)).and_then(|v| v.as_str())
                        .or_else(|| card_meta.pointer("/merge_train/merge_sha").and_then(|v| v.as_str())),
                    "merged_at": card_meta.pointer(&format!("/merge_train/legs/{}/merged_at", last.number))
                        .or_else(|| card_meta.pointer("/merge_train/merged_at")),
                    "task_id": head_id, "signer": ctx.holder,
                    "reason": if receipt_settled {
                        format!("reconcile: all legs receipt-settled but the card never closed (orphaned awaiting-ci receipt past the settle window, BR#22592) — receipt re-stamped")
                    } else {
                        "reconcile: all legs landed but the card never closed (crash between merge and landed) — re-stamped".to_string()
                    },
                });
                stamp_canary(&mut ev, canary);
                ctx.mcp("train_event", ev)?;
                qfacts.push(json!({ "id": head_id, "pr": last.number, "cls": "blocked", "resolved": true, "resolved_why": "receipt-settled — merged reconcile re-fired" }));
                ctx.note(&format!("reconcile: re-stamped resolved card {head_id}"));
                log(Some(key), &format!("reconcile: card {head_id} all legs resolved — re-stamped PR #{} for the landed close", last.number));
                return Ok(());
            }
            if all_resolved {
                // BR#22592: resolved but no receipted/landed leg on this repo
                // (dead-only card, or the receipts live on a sibling lane) —
                // never a silent zombie: the reap is named, the hub's
                // de-admission drops the entry within one tick.
                log(Some(key), &format!("queue[{qi}] {head_id} has no unresolved leg on this lane — resolved car reaped, advancing (hub owns the card exit; BR#22592)"));
                return Ok(());
            }
            // BR#3935: this entry can never drive on this lane — advance.
            // BR#5753: this stays an ADVANCE, not a bounce — post-BR#4977 the
            // hub's derived queue only lists cards with an unlanded leg on
            // THIS repo+base, so a static no-lane-leg entry cannot persist in
            // lane.queue (the snapshot re-derives within one tick). A firing
            // here is mid-tick drift, and the card may legitimately ride a
            // SIBLING lane via its other unlanded legs — a hub bounce here
            // would yank it off that lane's queue.
            log(Some(key), &format!("queue[{qi}] {head_id} has no unlanded leg on this lane ({} leg(s) cited) — advancing to the next queue entry", legs.len()));
            return Ok(());
        }
        // BR#4934 parked filter: advance past awaiting-ci legs to the first
        // leg this tick can actually drive; ALL parked → the pass settle
        // owns the card, advance.
        let drive_idx = lane_legs.iter().find(|&&i| train_leg_state(&card_meta, &legs[i]) != Some("awaiting-ci"));
        let leg_idx = match drive_idx {
            Some(&i) => i,
            None => {
                log(Some(key), &format!("queue[{qi}] {head_id} is parked awaiting-ci on this lane — the pass settle owns it, advancing"));
                return Ok(());
            }
        };
        let leg = legs[leg_idx].clone();
        let leg_number = leg_idx + 1;
        let pr = leg.number;
        if pr == 0 || leg.repo.is_empty() {
            // BR#5753: a stamp-less leg can NEVER drive — and the old
            // advance-only path left the card in the hub's derived queue
            // FOREVER: the hub keeps matching the leg on repo+base+unlanded
            // regardless of its missing number, so the entry re-derived into
            // lane.queue every tick, a silent zombie inflating queue.length.
            // Un-queue it on the hub: the audited impl bounce (train:bounced,
            // gate class) stamps merge_train.state = "bounced" and flips the
            // card blocked → in_progress with the fix-up brief — impl
            // re-stamps the PR binding, re-verifies, re-queues. The bounce
            // needs pr > 0: the card's own merge_train stamp supplies it
            // (the hub's laneQueue SQL only queues cards with
            // merge_train.pr > 0, falling back to any stamped leg). When
            // even that is missing the entry is not hub-queueable anymore —
            // snapshot drift: advance and let the snapshot re-derive.
            let bounce_pr = card_meta
                .pointer("/merge_train/pr")
                .and_then(|v| v.as_i64())
                .filter(|&n| n > 0)
                .or_else(|| legs.iter().map(|l| l.number).find(|&n| n > 0))
                .unwrap_or(0);
            if bounce_pr > 0 {
                renew_lease(ctx, repo, base);
                let defect = format!(
                    "queue entry leg {leg_number} on this lane carries no PR stamp (number 0 / empty repo) — the entry can never drive or land (BR#5753); re-stamp the card's PR binding (meta.prs leg), re-verify, re-queue"
                );
                ctx.mcp("train_event", json!({
                    "repo": repo, "base": base, "kind": "bounced", "pr": bounce_pr, "task_id": head_id,
                    "reason": defect, "bounce_kind": "gate",
                }))?;
                ctx.note(&format!("bounced {head_id} (gate, stamp-less) — leg {leg_number} carries no PR stamp; lane.queue self-heals this tick"));
                log(Some(key), &format!("queue[{qi}] {head_id} leg {leg_number} carries no PR stamp — bounced off the hub (impl re-stamps the binding, re-verifies, re-queues; BR#5753)"));
                return Ok(());
            }
            // BR#3935 (fail-open residue): no bounceable pr stamp at all —
            // advance (the hub audit owns the convention violation).
            log(Some(key), &format!("queue[{qi}] {head_id} leg {leg_number} carries no PR stamp and no bounceable train stamp — advancing to the next queue entry (verify convention violation; see hub audit)"));
            return Ok(());
        }
        let facts = ctx.pr_facts(repo, pr)?;
        if vstr(&facts, "state") == Some("MERGED") && facts.pointer("/mergeCommit/oid").is_some() {
            // reconcile: merged on GitHub, no train event (crash between merge and
            // event) — preserve GitHub's actual merge time so an older receipt
            // cannot replace settlement on a newer merge.
            let merged_at = github_merge_time(&facts)
                .ok_or_else(|| format!("PR #{pr} was merged, but GitHub did not return its merge time"))?;
            renew_lease(ctx, repo, base);
            ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "merged", "pr": pr, "merge_sha": facts.pointer("/mergeCommit/oid"), "head_sha": vstr(&facts, "headRefOid"), "merged_at": merged_at, "task_id": head_id, "signer": ctx.holder, "reason": "reconcile: PR already merged on GitHub — event stamped from live state" }))?;
            ctx.note(&format!("reconcile: stamped already-merged PR #{pr}"));
            log(Some(key), &format!("reconcile: PR #{pr} was already merged — stamped, continuing walk"));
            return Ok(());
        }
        if let Some(hold) = pr_hold(&facts) {
            qfacts.push(pr_hold_fact(&head_id, pr, hold));
            log(Some(key), &format!("PR #{pr}: {}; checking other changes", hold.as_str()));
            return Ok(());
        }
        // An unanswered mergeability check is a wait, never a conflict.
        // Leave it until the next pass instead of sleeping ahead of ready work.
        if vstr(&facts, "state") == Some("OPEN") && !mergeability_definitive(&facts) {
            qfacts.push(json!({ "id": head_id, "pr": pr, "cls": "waiting" }));
            log(Some(key), &format!("PR #{pr}: GitHub is still checking whether it can merge; checking other changes meanwhile"));
            return Ok(());
        }
        // BR#5639 ghost car + BR#3935/BR#5897 lineage, fail-closed
        // (BR#5911 F3): a leg whose live PR state is not OPEN can NEVER be
        // a batch candidate — the 2026-11-03 incident reached batch `ready`
        // while binding CLOSED PR #2659 (real leg #2759). The old
        // `== CLOSED` shape let non-CLOSED fall-throughs (MERGED without a
        // mergeCommit, an unreadable state) sail into the gate. Only a live
        // OPEN read passes; everything else stamps cls:"blocked" so the
        // hub never counts an unlandable PR as ready/green, and advances —
        // the card stays for the humans, the queue is not held.
        if !crate::train_gate::pr_state_is_batch_candidate(vstr(&facts, "state")) {
            let st = vstr(&facts, "state").unwrap_or("(unreadable)");
            // BR#22592 reap: a CLOSED-unmerged leg is resolved-dead — it can
            // NEVER land, so the old cls-blocked advance held the line
            // forever (the hub re-admits the card every tick, the entry
            // re-derives into lane.queue eternally). Report the terminal
            // observation hub-side: a gate bounce carrying dead_leg evidence.
            // The HUB stays the policy point — it stamps the leg terminal
            // dead idempotently and only flips unprotected cards; protected
            // ownership (interactive holds, bound waits) is never yanked.
            if vstr(&facts, "state") == Some("CLOSED") && facts.pointer("/mergeCommit/oid").is_none() {
                renew_lease(ctx, repo, base);
                let defect = format!(
                    "PR #{pr} is CLOSED without merging (live GitHub state) — the leg can never land on this lane (BR#22592); re-deliver: reopen the PR or open a fresh one, re-verify, re-queue"
                );
                ctx.mcp("train_event", json!({
                    "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": head_id,
                    "reason": defect, "bounce_kind": "gate", "dead_leg": true, "live_state": st,
                }))?;
                qfacts.push(json!({ "id": head_id, "pr": pr, "cls": "blocked", "resolved": true, "resolved_why": "closed-unmerged — dead leg reported, hub owns the exit" }));
                ctx.note(&format!("reaped {head_id}: PR #{pr} closed unmerged — dead leg reported"));
                log(Some(key), &format!("queue[{qi}] {head_id} PR #{pr} is CLOSED unmerged — resolved-dead, reported hub-side (gate bounce with dead_leg evidence; BR#22592), advancing to the next queue entry"));
                return Ok(());
            }
            qfacts.push(json!({ "id": head_id, "pr": pr, "cls": "blocked" }));
            log(Some(key), &format!("queue[{qi}] {head_id} PR #{pr} live state is {st} (not OPEN) — unlandable, never a batch candidate, advancing to the next queue entry (card stays for the humans)"));
            return Ok(());
        }
        // BR#23699: a queued car whose LIVE PR base branch is not the lane
        // base is STACKED. GitHub reports it MERGEABLE/CLEAN against its
        // stacked parent, so every downstream gate reads it "ready" — but
        // the write boundary (candidate_ready_to_land) defers it on
        // baseRefName != base forever, silently: local log only, zero hub
        // events, zero merge attempts, so the BR#5376 stall tracker reads
        // the tick as idle and never fires. That is exactly the 2026-11-29
        // superpositional@main receipt: PR #4190 stacked on
        // fix/overlay-wire-phase2a and #4191 on phase3 read fake-busy
        // "checking review, signatures and CI" for 705 minutes with the
        // starve banner as the only signal. Classify it loudly HERE — the
        // scan owns admission truth, and the entry is NOT a batch
        // candidate on this lane until the parent lands (GitHub
        // auto-retargets when the parent's branch is deleted) or the PR
        // is retargeted (gh pr edit --base). An unreadable/absent
        // baseRefName stays fail-open to the old behavior; the write
        // boundary remains the backstop either way.
        let live_base = vstr(&facts, "baseRefName").unwrap_or("").to_string();
        if !live_base.is_empty() && live_base != base {
            qfacts.push(json!({
                "id": head_id, "pr": pr, "cls": "stacked",
                "note": format!(
                    "PR #{pr} targets {live_base}, not {base} (stacked base) — land its parent PR, then retarget (gh pr edit {pr} --base {base}) or delete the merged parent branch so GitHub retargets"
                ),
            }));
            log(Some(key), &format!(
                "queue[{qi}] PR #{pr} ({head_id}) STACKED — live base branch {live_base} ≠ lane base {base}; not a batch candidate on this lane (BR#23699); exit: land the parent / retarget"
            ));
            return Ok(());
        }
        let head_sha = vstr(&facts, "headRefOid").unwrap_or("").to_string();
        // BR#4996: the lane's base sha + verdict are read ONCE per
        // classification walk, LAZILY — only an entry that reaches the gate
        // pays the read (the BR#3935 advance paths stay gh-free), and every
        // candidate gates on the same base truth: the REAL verdict while the
        // pass hasn't landed (BR#3009: the pass's FIRST landing still gates
        // on it), FORCED green mid-pass (destination-green is the pass
        // settle's, BR#4934 — the per-member tip RED check owns the stop).
        // BR#5190: the base's failing check NAMES ride the gate too — the
        // root-fix fast lane matches the circular deploy-health class off
        // them (the receipt names the red the fix cures). BR#5265: the
        // verdict is the hoisted per-walk read (scoped, Fix B) — mid-drain
        // composes with base FORCED green (BR#4934).
        let (gate_base, base_red_names) = if pass_merged > 0 {
            (MainVerdict::Green, Vec::new())
        } else {
            (
                base_class.verdict.clone(),
                base_class.red.iter().map(|r| r.name.clone()).collect(),
            )
        };
        // BR#5190: the candidate IS the main-breakage fix iff it is the
        // bound root-fix card (tags + meta.root_fix binding) — the executor
        // mirror of the hub's isRootFixCard. The WHOLE card rides (tags live
        // on the card row, the binding under meta.root_fix).
        let root_fix = head.get("root_fix").and_then(Value::as_bool) == Some(true)
            && root_fix_matches_base(&card, &probed_base_sha);
        // BR#5880 (live incident, tick 2026-11-03T21:23:47Z): every gate
        // DECISION reads the LIVE check-runs for THIS head sha — the
        // paginated ctx.check_runs() fetch above, this tick — never a
        // cached, panel, or prior-tick value. The incident shape: the
        // self-heal cited Nov-2 red runs on PR #2707's head while that
        // head's latest run was SUCCESS (id 126074493096, 17:07Z) — the
        // classification newest-wins law (aeae01cd2) plus this live-read
        // rule make the cited-verdict-must-be-the-live-verdict invariant:
        // a cache may speed renders, it must never feed a merge or
        // self-heal decision.
        let mut head_checks = ctx.check_runs(repo, &head_sha);
        if gate_base == MainVerdict::Green && head_checks.iter().any(|check| check.name.eq_ignore_ascii_case(RETIRED_SP_DEPLOY_GATE)) {
            let retired = *retired_deploy_gate.get_or_insert_with(|| sp_deploy_gate_retired(ctx, repo, base, &probed_base_sha));
            omit_retired_deploy_gate(&mut head_checks, retired);
        }
        let commits = ctx.pr_commits(repo, pr);
        // BR#4689 L1.4: an uncovered head earns ONE mechanical-carry probe —
        // a content-preserving rebase (same patch-ids) carries the verdict
        // instead of bouncing into a re-verify + review re-ask cascade.
        let mechanical_move = if verdict_covers_head_leg(Some(&leg), &head_sha) {
            None
        } else {
            probe_mechanical_move(ctx, pr, base, &leg, &head_sha)
        };
        // BR#5883: the tip's whole-tip gate predicate (the `main-green gate`
        // judge) is green iff the hoisted scoped verdict is Green with NO
        // gate qualifier attached — walk-start truth, never composed with
        // the mid-drain forced green (a stale gate re-run must rest on the
        // gate's own predicate, not on the burst's pass-green fiction).
        let base_gate_green = base_class.verdict == MainVerdict::Green && base_class.gate.is_none();
        // BR#4687 (L1.2): branch provenance for the behind pre-clear — the
        // PR's commit author logins against the worker allowlist. One extra
        // read-only gh call, fetched only when the state could be behind
        // (the only provenance-sensitive state) to keep the common tick's
        // gh budget unchanged.
        let merge_state = vstr(&facts, "mergeStateStatus").unwrap_or("").to_lowercase();
        let train_owned_branch = if merge_state == "behind" {
            let logins = ctx.pr_commit_logins(repo, pr);
            let owned = branch_is_worker_authored(&logins, &ctx.worker_identities);
            if !owned {
                log(
                    Some(key),
                    &format!(
                        "PR #{pr} is behind but NOT worker-authored ({} commit author(s)) — the bounce goes to its owner; the train does not move human branches",
                        logins.len()
                    ),
                );
            }
            owned
        } else {
            false
        };
        let gate = decide_train_gate(crate::train_gate::TrainGateInput {
            pr_number: pr,
            head_sha: &head_sha,
            card_meta: &card_meta,
            card_status: card_status.as_deref(),
            base_verdict: gate_base.clone(),
            mergeable: facts.get("mergeable").and_then(|v| v.as_bool()),
            merge_state_status: vstr(&facts, "mergeStateStatus").map(String::from),
            commits: &commits,
            head_checks: &head_checks,
            leg_number: Some(leg_number),
            mechanical_move,
            root_fix,
            base_red_names: &base_red_names,
            base_gate_green,
            train_owned_branch,
        });
        // BR#6348: a car ALREADY parked TYPED conflicting is a clock, not a
        // bounce. The hub's conflict bounce parks it (merge_train.state =
        // "conflicting") IN the derived queue on a bounded budget with a
        // loud alarm at expiry; re-verdicting it every tick would bounce-
        // storm the ledger (the #279 ×31 class) and end this walk behind a
        // car whose exit is the mechanical rebase leg, not a re-bounce.
        // Convert the repeat conflicting verdict to a Skip: the walk
        // advances (the queue is not held), and the queue_facts stamp below
        // keeps cls "conflict" so the panel + starvation accounting still
        // see the car. The FIRST conflicting verdict still bounces — that
        // establishes the typed park with the trial-merge file list.
        let gate = match gate {
            MergeAction::Bounce { bounce_kind: crate::train_gate::BounceKind::Conflict, defect }
                if conflict_already_parked(&card_meta, repo, base, pr, &head_sha) =>
            {
                log(Some(key), &format!("queue[{qi}] PR #{pr} ({head_id}) already parked TYPED conflicting — skip (the bounded clock + budget alarm own the exit, BR#6348)"));
                MergeAction::Skip { reason: format!("parked conflicting (BR#6348) — the typed clock + budget alarm own the exit; {defect}") }
            }
            g => g,
        };
        let (kind, detail) = match &gate {
            MergeAction::Merge { .. } => ("merge", String::new()),
            MergeAction::CloseSuperseded { reason } => ("close_superseded", format!(" — {reason}")),
            MergeAction::Bounce { defect, bounce_kind } => ("bounce", format!(" [{}] — {defect}", bounce_kind.as_str())),
            MergeAction::Note { reason } => ("note", format!(" — {reason}")),
            MergeAction::Skip { reason } => ("skip", format!(" — {reason}")),
            MergeAction::HumanLeg { reason } => ("human_leg", format!(" — {reason}")),
            MergeAction::RootFixBypass { reason } => ("root_fix_bypass", format!(" — {reason}")),
            MergeAction::Carry { from_head, to_head, .. } => (
                "carry",
                format!(" — mechanical head move {}→{} (same patch-ids): verdict carries", &from_head[..from_head.len().min(9)], &to_head[..to_head.len().min(9)]),
            ),
            MergeAction::RerunGate { reason } => ("rerun_gate", format!(" — {reason}")),
        };
        log(Some(key), &format!("queue[{qi}] PR #{pr} ({head_id}): gate → {kind}{detail}"));
        let ready_on_own_head = if gate_base != MainVerdict::Green && matches!(&gate, MergeAction::Skip { reason } if reason.starts_with("base main ")) {
            matches!(
                decide_train_gate(crate::train_gate::TrainGateInput {
                    pr_number: pr,
                    head_sha: &head_sha,
                    card_meta: &card_meta,
                    card_status: card_status.as_deref(),
                    base_verdict: MainVerdict::Green,
                    mergeable: facts.get("mergeable").and_then(|v| v.as_bool()),
                    merge_state_status: vstr(&facts, "mergeStateStatus").map(String::from),
                    commits: &commits,
                    head_checks: &head_checks,
                    leg_number: Some(leg_number),
                    mechanical_move: None,
                    root_fix,
                    base_red_names: &[],
                    // simulated green base ⇒ the qualifier-free green tip the
                    // BR#5883 field encodes (RerunGate ≠ Merge, so the
                    // ready_on_own_head predicate reads identically either way)
                    base_gate_green: true,
                    train_owned_branch,
                }),
                MergeAction::Merge { .. }
            )
        } else {
            false
        };
        qfacts.push(json!({ "id": head_id, "pr": pr, "cls": match &gate {
            MergeAction::Merge { .. } => "ready",
            MergeAction::Bounce { bounce_kind, .. } => match bounce_kind {
                crate::train_gate::BounceKind::Conflict => "conflict",
                crate::train_gate::BounceKind::Coverage => "needs-review",
                _ => "blocked",
            },
            MergeAction::Skip { reason } => if reason.contains("no accepted verify") {
                "needs-review"
            } else if reason.contains("parked conflicting (BR#6348)") {
                // BR#6348: a parked conflicting car stays honestly conflict-
                // classed in the queue block — not "waiting"
                "conflict"
            } else if ready_on_own_head {
                "ready"
            } else {
                "waiting"
            },
            MergeAction::RerunGate { .. } => "waiting",
            _ => "blocked",
        } }));
        if !probed_base_sha.is_empty() && verdict_covers_head_leg(Some(&leg), &head_sha)
            && facts.get("mergeable").and_then(Value::as_bool) == Some(true)
        {
            qfacts.last_mut().unwrap()["readiness"] = json!({
                "phase": "reviewed", "observed_at": now_ms(), "head_sha": head_sha, "base_sha": probed_base_sha
            });
        }
        let head_verdict = crate::train_gate::classify_head_checks(&head_checks);
        if matches!(&gate, MergeAction::Note { .. }) && !head_verdict.red.is_empty() {
            qfacts.last_mut().unwrap()["repair"] = json!({ "kind": "head_checks", "head_sha": head_sha,
                "checks": head_verdict.red.iter().map(|r| json!({ "name": r.name, "url": r.url })).collect::<Vec<_>>() });
        }
        if matches!(&gate, MergeAction::Note { .. }) && head_verdict.red.is_empty() && merge_state == "blocked" {
            qfacts.last_mut().unwrap()["repair"] = json!({ "kind": "head_checks", "head_sha": head_sha,
                "checks": [{ "name": "GitHub branch policy remains BLOCKED", "url": format!("https://github.com/{repo}/pull/{pr}") }] });
        }

        // Individual repairs do not end the window or discard ready work.
        // Writes remain serialized under the lane lease. The identity gate
        // (BR#3181) is enforced at each write boundary: the close arm
        // below, and the batch landing (phase C).
        match gate {
            MergeAction::Skip { reason } | MergeAction::Note { reason } => {
                // BR#4996: a transient no-op means THIS head isn't landable —
                // it no longer settles the pass or ends the walk (the BR#4934
                // behavior starved a whole batch behind one skipped head).
                // The walk classifies past it; the pass still settles exactly
                // once, on the final merge of the batch (phase C tail).
                ctx.note(&format!("PR #{pr} ({head_id}) not ready — {reason}; continuing to the next queued PR"));
                log(Some(key), &format!("queue[{qi}] PR #{pr} ({head_id}) not ready — advancing (the queue is not held)"));
                return Ok(());
            }
            MergeAction::RerunGate { reason } => {
                // STALE DEPLOY-HEALTH SELF-HEAL (2026-11-02 Ray directive —
                // "the train already runs; the system aggressively
                // self-heals"): the red is entirely the deploy-health class on
                // a GREEN base — a verdict stamped against a superseded main
                // deploy. Dispatch the re-run (check-runs rerequest, the same
                // write the bisect re-run leg uses) and treat the entry as a
                // clock: the next tick reads the fresh run green → merge, or
                // honestly red → the standing law owns it. Once the rerequest
                // is accepted the check goes in-flight (conclusion null →
                // unsettled → Skip), so this arm fires once, never a storm.
                if !ctx.write_allowed() {
                    log(Some(key), &format!("IDENTITY GATE: gate re-run dispatch for PR #{pr} withheld — gh is NOT a worker-class credential (BR#3181); a worker gateway heals the stale red"));
                } else {
                    // BR#5880: the dispatch set uses the SAME newest-wins law
                    // as the verdict that fired this arm (latest judge run per
                    // check name) — re-requesting a SUPERSEDED red (an older
                    // run of a name whose latest is green) would re-open a
                    // healed check and flip the head back to unsettled next
                    // tick. Never the raw historical list.
                    let stale = latest_red_deploy_health_runs(&head_checks);
                    // BR#9268: with the producer split the head can read red
                    // purely on the PUBLISHED gate report (`/runs/{id}`) —
                    // the native job's judge is green. A published check run
                    // is a report; re-requesting it re-executes nothing (the
                    // BR#9081 no-op burn) and there is no red native job to
                    // re-run. That is NOT a stall: the publisher's next run
                    // republishes the verdict, and GitHub holds the car
                    // BLOCKED in the meantime — the arm advances as a waiting
                    // clock, quietly. An UNCLASSIFIED red judge is payload
                    // drift — fail-closed and loud (BR#5911 law).
                    if stale.is_empty() {
                        let reports = crate::train_gate::red_report_gate_judges(&head_checks);
                        if reports.iter().any(|(_, _, unclassified)| *unclassified) {
                            let names = reports.iter().map(|(n, _, _)| n.clone()).collect::<Vec<_>>().join(", ");
                            let fact = self_heal_stall_fact(reports.len(), 0, Some("unclassified red gate judge — cannot identify the producer from its URL (fail-closed)"));
                            if let (Some(fact), Some(entry)) = (fact, qfacts.last_mut()) {
                                entry.as_object_mut().map(|o| o.insert("self_heal_stalled".into(), fact.clone()));
                                entry["repair"] = json!({ "kind": "head_checks", "head_sha": head_sha,
                                    "checks": reports.iter().map(|(n, u, _)| json!({ "name": n, "url": u })).collect::<Vec<_>>() });
                            }
                            ctx.note(&format!("SELF-HEAL STALLED on PR #{pr}: unclassified red gate judge(s) {names} — producer not identifiable from the URL (fail-closed)"));
                            log(Some(key), &format!("ERROR — queue[{qi}] PR #{pr} self-heal STALLED: red gate judge(s) unclassified — payload drift, never dispatched on a guess (BR#9268)"));
                        } else if !reports.is_empty() {
                            let names = reports.iter().map(|(n, _, _)| n.clone()).collect::<Vec<_>>().join(", ");
                            ctx.note(&format!("PR #{pr}: red is the published gate report ({names}) — the publisher republishes it; no native gate job is red to re-run"));
                            log(Some(key), &format!("queue[{qi}] PR #{pr} published gate report is the red — waiting on the publisher (no dispatch, BR#9268)"));
                        }
                        // the entry is a clock (waiting), never a defect: advance
                        return Ok(());
                    }
                    let mut dispatched = 0usize;
                    let mut last_err: Option<String> = None;
                    for r in &stale {
                        // BR#5911 (F2): "classified fixable, dispatched 0" is a
                        // loud contradiction, never a quiet no-op — the 5h
                        // silent self-heal loop on PR #2707 dispatched 0 re-runs
                        // every tick while logging success-shaped lines. The
                        // failure is CAPTURED per attempt and, when nothing
                        // dispatched, escalated: error-level log + a
                        // self_heal_stalled stamp on this entry's queue_facts
                        // (the hub panel and the starvation duty read it).
                        // BR#8824: the stale deploy-health self-heal is a
                        // STALE DESTINATION retry — the red was stamped
                        // against a destination that has since recovered.
                        // The hub validates the current canonical green
                        // coverage and scopes the budget to the coverage
                        // receipt; the ordinary [task, head, obligation]
                        // hold is never weakened by this purpose.
                        let attempt = dispatch_check_retry(ctx, repo, base, &head_id, &head_sha, r, CheckRetryPurpose::StaleDestinationGate { pr });
                        match attempt {
                            Ok(_) => dispatched += 1,
                            Err(e) => last_err = Some(trunc(&e, 240)),
                        }
                    }
                    renew_lease(ctx, repo, base);
                    // BR#5911 (F2): RerunGate firing already proves the
                    // classification found ≥1 healable red — dispatched == 0
                    // (gh rerun failed, or the dispatch set resolved no run
                    // ids) is therefore always a loud contradiction, never a
                    // quiet no-op. The 5h silent loop on PR #2707 logged
                    // success-shaped "dispatched 0" lines every tick.
                    if let Some(fact) = self_heal_stall_fact(stale.len(), dispatched, last_err.as_deref()) {
                        // the stall stamp rides THIS tick's entry — the next
                        // walk rebuilds the entries, so a tick that dispatches
                        // cleanly drops it (self-clearing, same law as the
                        // whole-row stalled field).
                        if let Some(entry) = qfacts.last_mut() {
                            entry.as_object_mut().map(|o| o.insert("self_heal_stalled".into(), fact.clone()));
                            entry["repair"] = json!({ "kind": "head_checks", "head_sha": head_sha,
                                "checks": stale.iter().map(|r| json!({ "name": r.name, "url": r.html_url.clone().unwrap_or_default() })).collect::<Vec<_>>() });
                        }
                        let err_note = last_err.as_deref().unwrap_or("(no run resolved — dispatch set was empty against a red verdict)");
                        ctx.note(&format!("SELF-HEAL STALLED on PR #{pr}: classified healable red(s), dispatched 0 — {err_note}"));
                        log(Some(key), &format!("ERROR — queue[{qi}] PR #{pr} self-heal STALLED: dispatch set resolved {reds} run(s), 0 re-run(s) dispatched ({err_note}); stamped self_heal_stalled into queue_facts (BR#5911)", reds = stale.len()));
                    } else {
                        let err_suffix = match last_err.as_deref() {
                            Some(e) => format!(" (partial: {e})"),
                            None => String::new(),
                        };
                        ctx.note(&format!("self-heal: dispatched {dispatched} stale gate re-run(s) on PR #{pr} — {reason}"));
                        log(Some(key), &format!("queue[{qi}] PR #{pr} self-heal: {dispatched} stale deploy-health gate re-run(s) dispatched on a green base — polling next tick{err_suffix}"));
                    }
                }
                // the entry is a clock (waiting), never a defect: advance —
                // the queue is not held by a stale red
                return Ok(());
            }
            MergeAction::RootFixBypass { reason } => {
                // Persist exact reviewed-head evidence before the shared hub
                // resolver files the one durable owner request and UI action.
                qfacts.last_mut().unwrap()["bypass"] = json!({ "kind": "bypass_required",
                    "base_sha": probed_base_sha, "head_sha": head_sha });
                renew_lease(ctx, repo, base);
                ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base,
                    "entries": qfacts, "base_state": base_state }))?;
                ctx.note(&format!("root-fix bypass evidence saved for PR #{pr}: {reason}"));
                return Ok(());
            }
            MergeAction::HumanLeg { reason } => {
                // Signing/merge defects are repair work. The executor must
                // identify a concrete missing permission before asking a human.
                // BR#4694: the canary NEVER files a human leg — a mechanical
                // defect in a synthetic fixture pages its own watcher (red
                // alarm to the sink), not a human; filing here would double-page.
                if canary {
                    renew_lease(ctx, repo, base);
                    ctx.note(&format!("canary human-leg withheld: {reason}"));
                    log(Some(key), &format!("CANARY: human leg withheld ({reason}) — the train-canary watcher owns the alarm"));
                    qfacts.push(json!({ "id": head_id, "pr": pr, "cls": "waiting" }));
                    return Ok(());
                }
                renew_lease(ctx, repo, base);
                ctx.mcp("ask_agent", json!({
                    "route": { "kind": "executor_coordination", "task_id": head_id },
                    "question": format!("Can the repair executor resolve the signing or merge prerequisite for PR #{pr} in {repo}?"),
                    "reason": reason,
                    "options": ["Bridge executor repairs the demonstrated prerequisite", "Bridge executor identifies a concrete missing permission and requests it explicitly"],
                }))?;
                ctx.note(&format!("requested prerequisite repair for {head_id}"));
                log(Some(key), &format!("executor coordination filed: {reason}"));
                return Ok(());
            }
            MergeAction::CloseSuperseded { reason } => {
                // identity gate at the write boundary (BR#3181)
                if !ctx.write_allowed() {
                    ctx.note("identity gate: write leg withheld");
                    log(Some(key), &format!("IDENTITY GATE: close leg for PR #{pr} withheld — gh is NOT a worker-class credential (BR#3181); lease released for a worker gateway"));
                    return Ok(());
                }
                renew_lease(ctx, repo, base);
                ctx.sh("gh", &["pr", "close", &pr.to_string(), "--repo", repo, "--comment", &trunc(&reason, 240)])?;
                ctx.note(&format!("closed superseded PR #{pr}"));
                log(Some(key), &format!("PR #{pr} closed (superseded card)"));
                return Ok(());
            }
            MergeAction::Carry { from_head, to_head, evidence, receipt } => {
                renew_lease(ctx, repo, base);
                // Stamp the carry; the hub rejects a non-contiguous chain.
                // Defer this PR only, retaining independent ready work. The merge itself
                // re-gates next tick on the now-covered head: no bounce, no
                // re-verify duty, no review re-ask (BR#4689 L1.4).
                let ev = json!({
                    "repo": repo, "base": base, "kind": "carried", "pr": pr, "task_id": head_id,
                    "head_sha": head_sha, "from_head": from_head, "evidence": evidence,
                    "reason": receipt, "signer": ctx.holder,
                });
                if let Err(e) = ctx.mcp("train_event", ev) {
                    log(Some(key), &format!("PR #{pr} carry stamp FAILED ({e}) — the head stays uncovered this tick; next tick re-probes"));
                    ctx.note(&format!("carry stamp failed for PR #{pr}"));
                    return Ok(());
                }
                ctx.note(&format!("carried verdict across mechanical head move PR #{pr} {from_head}→{to_head}"));
                log(
                    Some(key),
                    &format!(
                        "queue[{qi}] PR #{pr} head moved mechanically {f}→{t} (same patch-ids) — verdict carried as a new chain leg (BR#4689 L1.4); merge re-gates next tick",
                        f = &from_head[..from_head.len().min(9)],
                        t = &to_head[..to_head.len().min(9)],
                    ),
                );
                return Ok(());
            }
            MergeAction::Bounce { defect, bounce_kind } => {
                renew_lease(ctx, repo, base);
                // BR#4066: the bounce NAMES ITS KIND and the event carries it —
                // the hub renders per-kind copy. Trial-merge ONLY a conflict-class
                // bounce: a coverage bounce (head moved past the verdict) has no
                // conflicts to enumerate and a gate defect already names the
                // truth — trial-merging those manufactured the "conflicts with
                // its base (no file list supplied)" lie the hub used to render.
                let trial = if bounce_kind == crate::train_gate::BounceKind::Conflict {
                    // BR#3935: fetch the head explicitly — merge-tree cannot be
                    // trusted to distinguish a conflict from a bad object.
                    // BR#23913: the sha-pinned head-branch fallback rides here
                    // too (a pull-ref-less PR must be trial-mergeable, not
                    // excluded forever).
                    ctx.fetch_pr_head_verified(pr, vstr(&facts, "headRefName"), Some(&head_sha))?;
                    Some(ctx.trial_merge(base, &head_sha)?)
                } else {
                    None
                };
                let (clean, files) = trial.unwrap_or((true, vec![]));
                let event_kind = crate::train_gate::bounce_event_kind(&bounce_kind, clean, files.len());
                let merge_state = vstr(&facts, "mergeStateStatus").unwrap_or("").to_string();
                let mut ev = json!({
                    "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": head_id,
                    "head_sha": head_sha, "reason": defect,
                    "bounce_kind": event_kind,
                    "merge_state_status": merge_state,
                });
                if event_kind == "conflict" {
                    ev.as_object_mut().unwrap().insert("conflict_files".into(), json!(files));
                }
                stamp_canary(&mut ev, canary);
                let reply = ctx.mcp("train_event", ev)?;
                if reply.get("ignored").is_some() || reply["already_parked"] == true {
                    log(Some(key), &format!("PR #{pr}: no new bounce; continuing the queue"));
                    return Ok(());
                }
                ctx.note(&format!("bounced PR #{pr} [{}] — {}", event_kind, trunc(&defect, 120)));
                let files_note = match event_kind {
                    "conflict" => format!("conflicts in {} file(s): {}{}", files.len(), files.iter().take(5).cloned().collect::<Vec<_>>().join(", "), if files.len() > 5 { ", …" } else { "" }),
                    "coverage" => "head moved past the accepted verdict — the verify pool re-verifies at the new head".to_string(),
                    _ => defect.clone(),
                };
                log(Some(key), &format!("PR #{pr} bounced ({event_kind}) — {files_note}"));
                return Ok(());
            }
            MergeAction::Merge { .. } => {
                // PHASE A (BR#4996): gate-clean — this head becomes a batch
                // candidate; the landing is phase C (one batch selection,
                // then back-to-back with no settle between members). The
                // per-member merge leg is Ray's 2026-10-30 law (mergeable ⇒
                // merge directly; update-branch only on strict-protection
                // refusal), applied at the phase C write boundary below.
                // BR#4694: the canary flag rides the candidate — phase C
                // stamps the merged ledger event canary=true (metrics
                // exclude it); gate-time bounces are stamped above.
                candidates.push(BatchCandidate {
                    qi,
                    head_id: head_id.clone(),
                    pr,
                    head_sha: head_sha.clone(),
                    root_fix,
                    canary,
                    head_ref: vstr(&facts, "headRefName").map(|s| s.to_string()),
                });
                return Ok(());
            }
        }
        })();
        if let Err(error) = checked {
            let lower = error.to_lowercase();
            if lower.contains("403") || lower.contains("permission") || lower.contains("not authorized") {
                ctx.operation_deadline = None;
                return Err(error);
            }
            if let Some(entry) = qfacts.iter_mut().find(|entry| entry["id"] == head_id) {
                entry["cls"] = json!("waiting");
                entry["error"] = json!(trunc(&error, 240));
            } else {
                qfacts.push(json!({ "id": head_id, "cls": "waiting", "error": trunc(&error, 240) }));
            }
            ctx.note(&format!("Could not check {head_id}; continuing other ready changes"));
            log(Some(key), &format!("Could not check {head_id}: {}; other ready changes can continue", trunc(&error, 240)));
        }
    }
    ctx.operation_deadline = None;
    let mut scan = if visited.len() == queue.len() { QueueScan::Complete } else {
        visited.last().map(|&qi| QueueScan::Checking { after_id: vstr(&queue[qi], "id").unwrap_or("").to_string() })
            .unwrap_or(previous_scan)
    };
    // Unvisited entries are waiting for a fresh check, never implicitly ready
    // from a previous pass. Keep the public facts and batch in queue rank order.
    for entry in &queue {
        let id = vstr(entry, "id").unwrap_or("");
        if !qfacts.iter().any(|fact| fact["id"].as_str() == Some(id)) {
            qfacts.push(json!({ "id": id, "cls": "waiting" }));
        }
    }
    qfacts.sort_by_key(|fact| queue.iter().position(|entry| entry["id"] == fact["id"]).unwrap_or(usize::MAX));
    // BR#5114: stamp this walk's per-entry verdicts (rank order preserved —
    // collected as the walk touched them) so the panel's queue blocks show
    // the truth of this pass: which entries are ready (the next batch) and
    // which wait/leave. One write per tick; failures never break the tick.
    // BR#5265: the stamp now rides whenever CARS ARE QUEUED (not only when
    // ---- PHASE B (BR#4996 + BR#5658): select the batch — the maximal set of
    // MUTUALLY non-conflicting candidates, queue order = landing order.
    // Conflict pairs come from the candidates' changed-file sets (merge-base
    // diff), then each intersecting pair is CONFIRMED head-vs-head with
    // merge-tree (BR#3935 fail-closed: a probe that cannot run counts as
    // conflicting, and a candidate whose file set cannot be computed is
    // excluded as not-known-clean — select_batch's clean[i] == false law).
    // Computed before the queue_facts stamp so conflict_pairs ([pr_a, pr_b])
    // ride the stamp and the hub can partition the backlog into sequential
    // merge batches (Batch 1 | Batch 2 | …).
    let mut batch: Vec<usize> = Vec::new();
    let mut conflict_pairs_prs: Vec<[i64; 2]> = Vec::new();
    let mut batch_deferred_log: Option<String> = None;
    let mut batch_selected_log: Option<(usize, String)> = None;
    if !candidates.is_empty() {
        ctx.operation_deadline = Some(Instant::now() + SCAN_BUDGET);
        let mut last_file_check = None;
        let mut clean: Vec<bool> = vec![true; candidates.len()];
        let mut file_sets: Vec<crate::train_gate::FileSet> = Vec::with_capacity(candidates.len());
        for (i, c) in candidates.iter().enumerate() {
            if ctx.operation_budget(SCAN_BUDGET).is_ok() { last_file_check = Some(c.head_id.clone()); }
            match ctx.pr_file_set(base, c.pr, &c.head_sha, c.head_ref.as_deref()) {
                Ok(set) => file_sets.push(set),
                Err(e) => {
                    log(Some(key), &format!("batch: PR #{} file set unreadable ({}) — excluded from the batch as not-known-clean (BR#3935 fail-closed)", c.pr, trunc(&e, 160)));
                    clean[i] = false;
                    file_sets.push(crate::train_gate::FileSet::new());
                }
            }
        }
        let mut conflict_pairs: Vec<(usize, usize)> = Vec::new();
        for (i, j) in crate::train_gate::conflicts_from_file_sets(&file_sets) {
            match ctx.heads_conflict(&candidates[i].head_sha, &candidates[j].head_sha) {
                Ok(true) => {
                    conflict_pairs.push((i, j));
                    conflict_pairs_prs.push([candidates[i].pr, candidates[j].pr]);
                }
                Ok(false) => {}
                Err(e) => {
                    log(Some(key), &format!("batch: PR #{} × #{} conflict probe unreadable ({}) — pair counted CONFLICTING (BR#3935 fail-closed)", candidates[i].pr, candidates[j].pr, trunc(&e, 160)));
                    conflict_pairs.push((i, j));
                    conflict_pairs_prs.push([candidates[i].pr, candidates[j].pr]);
                }
            }
        }
        if ctx.operation_budget(SCAN_BUDGET).is_err() {
            if let Some(after_id) = last_file_check { scan = QueueScan::Checking { after_id }; }
        }
        ctx.operation_deadline = None;
        batch = crate::train_gate::select_batch(&clean, &conflict_pairs, if burst_cap == 0 { usize::MAX } else { burst_cap as usize });
        batch.sort_by_key(|&i| candidates[i].qi);
        for &i in &batch {
            let c = &candidates[i];
            if let Some(entry) = qfacts.iter_mut().find(|entry| {
                vstr(entry, "id") == Some(c.head_id.as_str())
                    && entry.get("pr").and_then(Value::as_i64) == Some(c.pr)
                    && entry.pointer("/readiness/head_sha").and_then(Value::as_str) == Some(c.head_sha.as_str())
            }) {
                entry["readiness"]["phase"] = json!("eligible");
            }
        }
        if batch.len() < candidates.len() {
            let dropped: Vec<String> = candidates
                .iter()
                .enumerate()
                .filter(|(i, _)| !batch.contains(i))
                .map(|(_, c)| format!("PR #{} (queue[{}])", c.pr, c.qi))
                .collect();
            batch_deferred_log = Some(format!("batch selection: {} of {} candidate(s) — deferred to the next pass: {}", batch.len(), candidates.len(), dropped.join(", ")));
        }
        let batch_ids: Vec<String> = batch.iter().map(|&i| format!("PR #{} [{}]", candidates[i].pr, candidates[i].head_id)).collect();
        batch_selected_log = Some((batch.len(), batch_ids.join(", ")));
    }

    // BR#5265: the stamp now rides whenever CARS ARE QUEUED (not only when
    // the walk produced verdicts — entries can short-circuit pre-gate) and
    // carries base_state (Fix A): the hub renders the lane BLOCKED with
    // the base red names + files the one-per-episode human alarm ask.
    if !queue.is_empty() {
        // BR#5376: an ACTIVE stall episode rides the stamp — the hub renders
        // the loud STALLED lane/banner off it (freshness-guarded, same law as
        // base_state); the next stamp after a landing omits it, which clears
        // the state by itself.
        let mut qf = json!({ "repo": repo, "base": base, "entries": qfacts, "base_state": base_state, "scan": scan });
        if !conflict_pairs_prs.is_empty() {
            qf.as_object_mut().unwrap().insert("conflict_pairs".into(), json!(conflict_pairs_prs));
        }
        if ctx.stall.get(key).is_some_and(|st| !st.members.is_empty() && st.members.iter().all(|pr|
            qfacts.iter().any(|entry| entry["pr"].as_i64() == Some(*pr) && entry.get("pr_hold").is_some()))) {
            ctx.stall.remove(key);
        }
        if let Some(st) = ctx.stall.get(key) {
            qf.as_object_mut().unwrap().insert(
                "stalled".into(),
                json!({
                    "batch": st.members,
                    "ticks": st.ticks,
                    "since": st.since_ms,
                    "for_ms": now_ms().saturating_sub(st.since_ms),
                    "last_error": st.last_error,
                }),
            );
        }
        ctx.mcp("train_queue_facts", qf)?;
        // BR#5376: the ONE-per-episode stall alarm — fired under the walk's
        // lease (the handler requires it), only when a previous settle
        // crossed the threshold. The hub renders the STALLED banner and
        // files the alarm ask off this event + the stamp above.
        if let Some(ev) = stall_fire_check(ctx, key, repo, base) {
            ctx.mcp("train_event", ev)?;
        }
    }

    if let Some(msg) = batch_deferred_log {
        log(Some(key), &msg);
    }
    if let Some((n_sel, ids_str)) = batch_selected_log {
        ctx.note(&format!("batch selected: {} member(s) — landing back-to-back", n_sel));
        log(Some(key), &format!("batch (BR#4996): {} mutually non-conflicting member(s), landing in queue order: {}", n_sel, ids_str));
    }

    // identity gate at the write boundary (BR#3181): the batch's merge legs
    // execute only under the worker-class credential — checked ONCE, before
    // the first write.
    if !batch.is_empty() && !ctx.write_allowed() {
        ctx.note("identity gate: write leg withheld");
        log(Some(key), &format!("IDENTITY GATE: batch merge legs ({} PR(s)) withheld — gh is NOT a worker-class credential (BR#3181); lease released for a worker gateway", batch.len()));
        release_if_idle(ctx, key, repo, base)?;
        return Ok(());
    }

    // ---- PHASE C (BR#4996): land exact reviewed heads back-to-back, with
    // no settle between members. A native up-to-date refusal may trigger
    // strict branch repair. Before EACH member: the burst cap (drain_burst_decision) and
    // the mid-drain tip RED classify (GH#2261). A refused merge
    // soft-breaks: pass_merged > 0 settles the landed prefix and ends the
    // tick; pass_merged == 0 keeps the loud tick error. Every merged event
    // carries batch_members — the batch composition in landing order (the
    // hub sanitizes it; do.ts).
    let batch_prs: Vec<i64> = batch.iter().map(|&i| candidates[i].pr).collect();
    ctx.tick_batch = batch_prs.clone();
    if !batch.is_empty() {
        let allowed_methods = effective_merge_methods(ctx, repo, base)?;
        let selected_method = allowed_methods[0].name();
        ctx.method_sub.insert(repo.to_string(), selected_method.to_string());
    }
    'batch: for (bi, &ci) in batch.iter().enumerate() {
        let cand = &candidates[ci];
        let head_id = cand.head_id.as_str();
        let pr = cand.pr;
        let head_sha = cand.head_sha.as_str();
        if !renew_lease(ctx, repo, base) { return Err("Cannot renew permission to merge; no further writes".into()); }
        ctx.operation_deadline = Some(Instant::now() + Duration::from_secs(60));
        let expected_tip = if pass_merged > initial_pass_merged { &tip_sha } else { &probed_base_sha };
        let mut recheck_delays = [1, 2, 4].into_iter().map(Duration::from_secs);
        let mut waited_for_mergeability = false;
        let ready = loop {
            let mut exact_own_prefix = false;
            let mut landing_base = if pass_merged > 0 { MainVerdict::Green } else { base_class.verdict.clone() };
            let mut landing_red = base_class.red.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
            if ctx.base_probe {
                let (sha, age) = ctx.base_tip_facts(repo, base)?;
                let checks = ctx.read_check_runs(repo, &sha);
                let complete = matches!(&checks, CheckRunRead::Complete(_));
                let runs = checks.into_runs();
                let mut live = classify_base_check_runs(&runs, &required);
                if !complete {
                    ctx.operation_deadline = None;
                    log(Some(key), "GitHub did not return complete main check evidence; stopping further merges");
                    break 'batch;
                }
                exact_own_prefix = complete && pass_merged > 0 && sha == tip_sha;
                if !exact_own_prefix {
                    // A workflow filename can be required without appearing
                    // as any job's check-run name. Reconcile the same workflow
                    // evidence used at selection before admitting a repair or
                    // an ordinary landing. Keep this pre-write probe read-only.
                    let (plan, _) = read_deploy_plan(ctx, repo, base, &sha, age, &live, &required, None);
                    live = reconcile_base_verdict_with_deploy_coverage(&live, &plan.coverage, &required);
                }
                // The exact tip we just landed can have no required contexts yet.
                // Only a complete GitHub read can distinguish that from an outage.
                // BR#14088: under the settling law the just-landed prefix's
                // in-flight required checks read SETTLING — the same
                // still-running class as Unsettled/Empty (the pass settle
                // owns destination-green, BR#4934).
                let own_batch_still_running = exact_own_prefix && matches!(live.verdict, MainVerdict::Settling | MainVerdict::Unsettled | MainVerdict::Empty);
                if own_batch_still_running && live.verdict == MainVerdict::Empty {
                    log(Some(key), "No required checks on our exact batch tip yet; continuing selected members");
                }
                let matching_root_fix = cand.root_fix && sha == probed_base_sha && live.verdict == MainVerdict::Red;
                if live.verdict != MainVerdict::Green && !own_batch_still_running && !matching_root_fix {
                    ctx.operation_deadline = None;
                    reconcile_base_deploy(ctx, lane, key, repo, base, &sha, age, &mut live, &required, 0)?;
                    if pass_merged > 0 && sha == tip_sha && live.verdict == MainVerdict::Red {
                        ctx.mcp("train_ci", json!({ "repo": repo, "base": base, "sha": sha, "checks": runs }))?;
                        return Ok(());
                    }
                    log(Some(key), "Main has not passed its current checks; stopping further merges");
                    break 'batch;
                }
                // Batch selection belongs to the exact starting tip and any
                // prefix this executor landed. An unrelated advance needs a new
                // scan; it does not require rewriting independently green heads.
                if sha != *expected_tip {
                    ctx.operation_deadline = None;
                    log(Some(key), "Main changed outside the selected batch; rescan against the new tip");
                    break 'batch;
                }
                landing_red = live.red.iter().map(|r| r.name.clone()).collect();
                landing_base = if own_batch_still_running { MainVerdict::Green } else { live.verdict };
            }
            let ready = candidate_ready_to_land(ctx, repo, base, cand, landing_base, &landing_red, expected_tip);
            let Ok(BatchCandidateReadiness::Recomputing(reason)) = &ready else { break ready; };
            if !exact_own_prefix { break ready; }
            let Some(delay) = recheck_delays.next() else { break ready; };
            if !ctx.operation_budget(Duration::from_secs(60)).is_ok_and(|remaining| remaining > delay) {
                break ready;
            }
            log(Some(key), &format!("PR #{pr}: {reason}; rechecking in {}s", delay.as_secs()));
            std::thread::sleep(delay);
            if !renew_lease(ctx, repo, base) {
                ctx.operation_deadline = None;
                return Err("Cannot renew permission during candidate recheck; no further writes".into());
            }
            // Repeat the live base and candidate guards after each wait.
            waited_for_mergeability = true;
        };
        if waited_for_mergeability && matches!(&ready, Ok(BatchCandidateReadiness::Ready)) {
            let (live_tip, _) = ctx.base_tip_facts(repo, base)?;
            if live_tip != *expected_tip {
                ctx.operation_deadline = None;
                log(Some(key), "Main changed outside the selected batch during candidate recheck; rescan against the new tip");
                break;
            }
        }
        ctx.operation_deadline = None;
        let publish_hold = |ctx: &mut Ctx, qfacts: &mut Vec<Value>, hold: PrHold| -> Result<(), String> {
            if let Some(entry) = qfacts.iter_mut().find(|entry| entry["id"].as_str() == Some(head_id)) {
                *entry = pr_hold_fact(head_id, pr, hold);
            }
            log(Some(key), &format!("PR #{pr}: {}; continuing batch", hold.as_str()));
            // Keep the prior scan's base and completeness fence; the late
            // observation refines this member, not the whole batch.
            let mut update = json!({ "repo": repo, "base": base,
                "entries": qfacts, "base_state": base_state, "scan": scan });
            if let Some(st) = ctx.stall.get(key).filter(|st| st.members.iter().any(|member|
                !qfacts.iter().any(|entry| entry["pr"].as_i64() == Some(*member) && entry.get("pr_hold").is_some()))) {
                update["stalled"] = json!({ "batch": st.members, "ticks": st.ticks, "since": st.since_ms,
                    "for_ms": now_ms().saturating_sub(st.since_ms), "last_error": st.last_error });
            }
            ctx.mcp("train_queue_facts", update)?;
            Ok(())
        };
        match ready {
            Ok(BatchCandidateReadiness::Ready) => {},
            Ok(BatchCandidateReadiness::Held(hold)) => {
                publish_hold(ctx, &mut qfacts, hold)?;
                continue;
            }
            Ok(BatchCandidateReadiness::Deferred(reason) | BatchCandidateReadiness::Recomputing(reason)) => {
                // BR#23699: record the deferral reason for the stall tracker —
                // a batch where every member defers (no gh attempt) must stall
                // LOUDLY with its real reason, not read as an idle tick.
                if ctx.tick_error.is_none() {
                    ctx.tick_deferred = Some(trunc(&reason, 240).to_string());
                }
                log(Some(key), &format!("PR #{pr}: {} — leaving it for a fresh check and continuing other changes", trunc(&reason, 240)));
                continue;
            }
            Err(error) => {
                log(Some(key), &format!("PR #{pr}: could not recheck its review and tests ({}); checking other changes", trunc(&error, 240)));
                continue;
            }
        }
        // BR#4934 cap: at burst_max merges per pass the drain settles even
        // with batch members left (drain_burst_decision: Settle, not Drain).
        if pass_merged > 0 && drain_burst_decision(pass_merged, burst_cap, true, false) != DrainDecision::Drain {
            log(Some(key), &format!(
                "burst cap {} reached after {} merge(s) — settling the pass on {}",
                if burst_cap == 0 { "∞".to_string() } else { burst_cap.to_string() },
                pass_merged,
                &tip_sha[..tip_sha.len().min(9)]
            ));
            break;
        }
        // BR#4934 mid-drain tip check: before each member, classify the pass
        // tip's fed checks — RED stops the line immediately (GH#2261 law);
        // pending/green keeps landing (destination-green is the settle's).
        if pass_merged > 0 && !tip_sha.is_empty() {
            let tip_checks = ctx.read_check_runs(repo, &tip_sha);
            let complete = matches!(&tip_checks, CheckRunRead::Complete(_));
            let tip_runs = tip_checks.into_runs();
            if classify_base_check_runs(&tip_runs, &required).verdict == MainVerdict::Red {
                renew_lease(ctx, repo, base);
                ctx.mcp("train_ci", json!({ "repo": repo, "base": base, "sha": tip_sha, "checks": tip_runs }))?;
                ctx.note(&format!("batch drain: pass tip {} RED — stop fed (GH#2261)", &tip_sha[..tip_sha.len().min(9)]));
                log(Some(key), &format!("batch drain: pass tip {} went RED — stop-the-line fed, batch aborted", &tip_sha[..tip_sha.len().min(9)]));
                return Ok(());
            }
            if !complete {
                log(Some(key), "GitHub did not return complete batch tip checks; stopping further merges");
                break;
            }
        }
        if !renew_lease(ctx, repo, base) { return Err("Cannot renew permission immediately before merging; no further writes".into()); }
        // BR#5376: a remembered working method (the repo refused the
        // configured one earlier) goes straight there — no wasted refusal
        // per member.
        let method_flag = match ctx.method_sub.get(repo) {
            Some(m) => method_flag_for(m),
            None => method_flag_for(&ctx.method),
        };
        let prior_attempted = ctx.tick_attempted;
        ctx.tick_attempted = true;
        macro_rules! merge_result {
            ($attempt:expr) => {
                match reconcile_merge_command(ctx, repo, pr, head_sha, $attempt)? {
                    MergeCommandResult::ObservedMerged => Ok(()),
                    MergeCommandResult::KnownRefusal(reason) => Err(reason),
                    MergeCommandResult::Held(hold) => {
                        ctx.tick_attempted = prior_attempted;
                        publish_hold(ctx, &mut qfacts, hold)?;
                        continue 'batch;
                    }
                }
            };
        }
        let attempted = ctx.sh("gh", &["pr", "merge", &pr.to_string(), "--repo", repo, method_flag, "--match-head-commit", head_sha]);
        let mut merge_res = merge_result!(attempted);
        if merge_res.is_err() && cand.root_fix {
            let attempted = ctx.sh("gh", &["pr", "merge", &pr.to_string(), "--repo", repo, method_flag, "--admin", "--match-head-commit", head_sha]);
            merge_res = merge_result!(attempted);
        }
        if pass_merged > 0 {
            for wait_secs in [3u64, 5, 8] {
                let is_transient_post_merge = match &merge_res {
                    Err(e) => {
                        let l = e.to_lowercase();
                        l.contains("base branch was modified")
                            || l.contains("try the merge again")
                            || l.contains("pull request is not mergeable")
                    }
                    Ok(_) => false,
                };
                if !is_transient_post_merge {
                    break;
                }
                renew_lease(ctx, repo, base);
                std::thread::sleep(Duration::from_secs(wait_secs));
                renew_lease(ctx, repo, base);
                let attempted = ctx.sh("gh", &["pr", "merge", &pr.to_string(), "--repo", repo, method_flag, "--match-head-commit", head_sha]);
                merge_res = merge_result!(attempted);
            }
        }
        if let Err(err) = merge_res {
            let low = err.to_lowercase();
            if low.contains("not up to date") || low.contains("out of date") || low.contains("head branch is behind") {
                // strict protection wants the branch current — the one case
                // the machine rebase exists for. But the refusal can be
                // PHANTOM (BR#5252, PR #332 episode 2026-10-31: an
                // out-of-date-shaped error on a 0-behind MERGEABLE/CLEAN
                // head) — the legs below are judged from LOCAL ground truth,
                // never the gh text, and the bounce rides the BR#4066
                // refinement so a lying file-less "conflict" can never fire.
                ctx.sh("git", &["fetch", "--quiet", "origin", base])?;
                // BR#23913: the sha-pinned head-branch fallback rides the
                // strict-refusal repair fetch too (the candidate carries the
                // PR's live headRefName from gate time).
                ctx.fetch_pr_head_verified(pr, cand.head_ref.as_deref(), Some(head_sha))?;
                // BR#3935: ancestry is three-valued — a cannot-read fails the
                // tick closed (retry next tick), never a silent `behind`
                // (the lying-bounce ingredient).
                let zero_behind = ctx.is_ancestor(&format!("origin/{base}"), head_sha)?;
                let (clean, tm_files) = ctx.trial_merge(base, head_sha)?;
                match merge_refusal_fallback(zero_behind, clean, &tm_files) {
                    RefusalFallback::UpdateBranch => {
                        let base_sha = ctx.sh("git", &["rev-parse", &format!("origin/{base}")])?.trim().to_string();
                        if !expected_tip.is_empty() && base_sha != *expected_tip {
                            log(Some(key), "Main changed before strict branch repair; rescan against the new tip");
                            break;
                        }
                        let repair = match integrate_after_strict_refusal(ctx, repo, base, cand, base_sha) {
                            Ok(repair) => repair,
                            Err(error) => {
                                log(Some(key), &format!("PR #{pr}: strict branch repair needs a fresh read ({}); checking other changes", trunc(&error, 240)));
                                continue;
                            }
                        };
                        if let Some(entry) = qfacts.iter_mut().find(|entry| entry["id"] == head_id) {
                            match repair {
                                StrictBranchRepair::RepairDispatched => entry["cls"] = json!("blocked"),
                                StrictBranchRepair::AwaitingCi { base_sha, head_sha } => {
                                    entry["cls"] = json!("waiting");
                                    entry["integration"] = json!({ "phase": "awaiting_ci", "base_sha": base_sha, "head_sha": head_sha });
                                }
                            }
                        }
                        ctx.mcp("train_queue_facts", json!({ "repo": repo, "base": base, "entries": qfacts, "base_state": base_state }))?;
                        log(Some(key), &format!("PR #{pr}: handled GitHub's up-to-date refusal; continuing independent batch members"));
                        continue;
                    }
                    RefusalFallback::ConflictBounce => {
                        // BR#4066: the event kind is REFINED from the
                        // trial-merge ground truth, same as the generic Bounce
                        // arm. BR#5252 (c): the raw gh refusal rides the
                        // event — diagnosis needs no archaeology.
                        let conflict_reason = format!("base {base} advanced into the PR's files; mechanical conflict recovery must resolve them before fresh review");
                        let event_kind = crate::train_gate::bounce_event_kind(&crate::train_gate::BounceKind::Conflict, clean, tm_files.len());
                        let mut ev = json!({
                            "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": head_id, "head_sha": head_sha,
                            "bounce_kind": event_kind, "defect": conflict_reason, "reason": conflict_reason,
                            "gh_refusal": trunc(&err, 300),
                        });
                        if event_kind == "conflict" {
                            ev.as_object_mut().unwrap().insert("conflict_files".into(), json!(tm_files));
                        }
                        let reply = ctx.mcp("train_event", ev)?;
                        if reply.get("ignored").is_some() || reply["already_parked"] == true {
                            log(Some(key), &format!("PR #{pr}: no new conflict bounce; continuing batch"));
                            continue;
                        }
                        ctx.note(&format!("bounced PR #{pr} [{event_kind}] — {}", trunc(&conflict_reason, 120)));
                        let files_note = format!("conflicts in {} file(s): {}{}", tm_files.len(), tm_files.iter().take(5).cloned().collect::<Vec<_>>().join(", "), if tm_files.len() > 5 { ", …" } else { "" });
                        log(Some(key), &format!("PR #{pr} bounced ({event_kind}) — {files_note}; continuing batch"));
                        continue;
                    }
                    RefusalFallback::StaleOrInfra => {
                        // BR#5252 (b): a file-less not-clean read (real text
                        // conflicts always enumerate paths) or a not-clean
                        // read on a 0-behind head (merge-base == base tip —
                        // conflict is structurally impossible) is
                        // stale-or-infra garbage, NOT a conflict. NO bounce —
                        // the PR stays queued and the next tick re-reads
                        // mergeable fresh (the PR #332 episode bounced here
                        // and burned 2 dispatches + a watchdog cycle).
                        ctx.note(&format!(
                            "PR #{pr}: gh merge refused as out-of-date but the local read disagrees ({}{}) — phantom/stale refusal (BR#5252), no bounce; retrying next tick. gh: {}",
                            if clean { "trial merge clean" } else { "trial merge not-clean, 0 conflict files" },
                            if zero_behind { "; head is 0 behind (base tip ∈ ancestry)" } else { "" },
                            trunc(&err, 200)
                        ));
                        log(Some(key), &format!("PR #{pr}: phantom merge refusal (BR#5252) — no bounce, continuing batch"));
                        continue;
                    }
                }
            }
            // BR#5376: a merge-METHOD refusal ("Merge commits are not allowed
            // on this repository.") is a repo-policy mismatch, not a PR
            // defect — GitHub refuses the mutation even when REST still reads
            // the flag true (the 2026-10-30 → 11-01 sp outage: 945+ refused
            // attempts over 5 days, zero hub events). Fall back to an allowed
            // method (squash first — Ray's 2026-10-30 law) and LAND the
            // member; the refusal that precedes it is the episode's receipt.
            if is_merge_method_refusal(&err) {
                match method_fallback_merge(ctx, key, repo, base, pr, head_sha, &err) {
                    Ok(()) => {
                        // landed via the fallback — control falls through to
                        // the post-merge verification below.
                    }
                    Err(fb_err) => {
                        // every allowed method refused — the combined error
                        // feeds the tick error → the stall tracker → the
                        // alarm ask. Bouncing would be wrong: the PR is fine,
                        // the executor's method book is stale.
                        return Err(format!("{}; merge-method fallback also failed: {}", trunc(&err, 240), trunc(&fb_err, 240)));
                    }
                }
            } else {
                // BR#4996 soft-break: a refused merge mid-batch must not fail the
                // whole tick — continue to the remaining batch members and settle
                // at the end of the batch.
                if pass_merged > 0 || bi + 1 < batch.len() {
                    log(Some(key), &format!("batch soft-skip: gh pr merge refused PR #{pr} ({}) — continuing to remaining batch members", trunc(&err, 200)));
                    continue;
                }
                return Err(err);
            }
        }
        let merged = ctx.pr_facts(repo, pr)?;
        let merge_sha = merged.pointer("/mergeCommit/oid").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if vstr(&merged, "state") != Some("MERGED") || merge_sha.is_empty() {
            return Err(format!(
                "gh pr merge reported ok but PR #{pr} is {} with no mergeCommit — DO NOT trust this tick; investigate",
                vstr(&merged, "state").unwrap_or("?")
            ));
        }
        // BR#4934/BR#4996: the burst pass rides the merged event — count
        // INCLUDES this merge; batch_members carries the batch composition
        // in landing order. The settle comes later as the pass's single
        // settle feed (the hub flips bursting → awaiting-ci on the first
        // settle poll, not here).
        pass_merged = pass_merged.saturating_add(1);
        ctx.tick_landed += 1;
        // BR#5190: the event carries root_fix so the hub knows the
        // lane was cured by this landing (settle copy + fast receipt).
        let mut merged_ev = json!({
            "repo": repo, "base": base, "kind": "merged", "pr": pr, "merge_sha": merge_sha, "head_sha": head_sha, "task_id": head_id, "signer": ctx.holder,
            "burst_merged": pass_merged, "burst_cap": burst_cap, "burst_settling": false,
            "batch_members": batch_prs,
        });
        if cand.root_fix {
            merged_ev.as_object_mut().unwrap().insert("root_fix".into(), json!(true));
        }
        // BR#4694: canary fixtures stamp their landing canary=true — the
        // metrics filter excludes them from merges/h; a missing key means
        // "not canary" to legacy hubs.
        stamp_canary(&mut merged_ev, cand.canary);
        ctx.mcp("train_event", merged_ev)?;
        tip_sha = merge_sha.clone();
        // BR#5190: the fast-track receipt rides the merged note when this
        // landing IS the cure (root_fix wired into the event above).
        let fast_note = if cand.root_fix { " — ROOT-FIX FAST-TRACK (BR#5189): the cure is in flight; the line greens when its CI settles" } else { "" };
        ctx.note(&format!("merged PR #{pr} as {}{}", &tip_sha[..tip_sha.len().min(9)], fast_note));
        log(
            Some(key),
            &format!(
                "PR #{pr} merged as {} — batch member {}/{} ({pass_merged} merged this pass, cap {}): no settle between members{fast_note}",
                &tip_sha[..tip_sha.len().min(9)],
                bi + 1,
                batch.len(),
                if burst_cap == 0 { "unlimited".to_string() } else { burst_cap.to_string() }
            ),
        );
        // THE DRAIN (BR#4934, batched by BR#4996): the next batch member is
        // landed in the SAME tick — the loop continues.
    }
    // the batch ended: if a pass drained this tick — or a mid-pass tick
    // found nothing more to land — it settles NOW: exactly ONE settle wait
    // per drain pass, on the FINAL merge commit (BR#4934, unchanged).
    // Otherwise the lane is honestly idle.
    if pass_merged > 0 && !tip_sha.is_empty() {
        if from_awaiting_ci && pass_merged == initial_pass_merged {
            settle_window_rebase(ctx, key, repo, base, lane, PreparationMode::Prepare)?;
            return Ok(());
        }
        burst_settle_feed(ctx, key, repo, base, &tip_sha, pass_merged)?;
        return Ok(());
    }
    // ---- bounce-budget escalations (BR#4688): EXPIRED owner clocks close
    // the PR with reason (BR#3312 disposition). ----
    close_expired_escalations(ctx, lane, key, repo, base)?;
    // every entry was walked and none could act — the lane is honestly idle
    release_if_idle(ctx, key, repo, base)?;
    Ok(())
}

/// BR#4934 settle feed: the pass's ONE settle wait, entered when the drain
/// ends (queue empty of clean heads / burst_max reached). Feeds the tip's
/// checks + executor-fed ancestry; the HUB classifies and flips bursting →
/// awaiting-ci on this first settle poll.
fn burst_settle_feed(ctx: &mut Ctx, key: &str, repo: &str, base: &str, tip_sha: &str, pass_merged: u32) -> Result<(), String> {
    renew_lease(ctx, repo, base);
    let ancestors = settle_ancestors(ctx, repo, base, tip_sha)?;
    let tip_runs = ctx.check_runs(repo, tip_sha);
    let mut body = json!({ "repo": repo, "base": base, "sha": tip_sha, "checks": tip_runs });
    if !ancestors.is_empty() {
        body.as_object_mut().unwrap().insert("ancestors_of_settled".into(), json!(ancestors));
    }
    let ci = ctx.mcp("train_ci", body)?;
    ctx.note(&format!("burst settle on {}: {}", &tip_sha[..tip_sha.len().min(9)], vstr(&ci, "decided").unwrap_or("?")));
    log(
        Some(key),
        &format!(
            "burst settle: pass of {pass_merged} merge(s) settles on {} — hub decides{}",
            &tip_sha[..tip_sha.len().min(9)],
            if ancestors.is_empty() { String::new() } else { format!(" ({} fed ancestor(s))", ancestors.len()) }
        ),
    );
    Ok(())
}

/// BR#4934: the pass's earlier merge shas (provenance ledger, BR#3287),
/// verified on-base — executor-fed ancestry for the hub's burst-park closes
/// (the hub holds no VCS creds, BR#3516). Three-valued law (BR#3935): a sha
/// git cannot read is EXCLUDED, never faked as ancestor-or-not. Bounded at
/// 50 verifications per settle.
fn settle_ancestors(ctx: &mut Ctx, repo: &str, base: &str, tip_sha: &str) -> Result<Vec<String>, String> {
    ctx.sh("git", &["fetch", "--quiet", "origin", base])?;
    let hist = ctx.mcp("train_history", json!({ "repo": repo, "base": base, "kind": "merged", "limit": 200 }))?;
    let tip = tip_sha.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for e in hist.get("events").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        if out.len() >= 50 {
            break;
        }
        let sha = e.get("merge_sha").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        if sha.len() < 7 || sha == tip || out.contains(&sha) {
            continue;
        }
        if ctx.is_ancestor(&sha, &tip).unwrap_or(false) {
            out.push(sha);
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreparationMode {
    ProbeConflicts,
    Prepare,
}

fn conflict_already_parked(meta: &Value, repo: &str, base: &str, pr: i64, head: &str) -> bool {
    let park = &meta["merge_train"];
    vstr(park, "state") == Some("conflicting")
        && vstr(park, "repo") == Some(repo)
        && park["pr"].as_i64() == Some(pr)
        && vstr(park, "conflicting_base").unwrap_or(base) == base
        && vstr(park, "conflicting_head").unwrap_or(head) == head
}

/// Prepare the next batch during settlement. Dispatch confirmed conflicts
/// and integrate one clean, reviewed worker branch per pass so its new checks
/// can run alongside the current deployment.
fn settle_window_rebase(ctx: &mut Ctx, key: &str, repo: &str, base: &str, lane: &Value, mode: PreparationMode) -> Result<(), String> {
    let previous_deadline = ctx.operation_deadline.replace(Instant::now() + SCAN_BUDGET);
    let result = prepare_next_batch(ctx, key, repo, base, lane, mode);
    ctx.operation_deadline = previous_deadline;
    result
}

fn prepare_next_batch(ctx: &mut Ctx, key: &str, repo: &str, base: &str, lane: &Value, mode: PreparationMode) -> Result<(), String> {
    let queue = lane.get("queue").and_then(|q| q.as_array()).cloned().unwrap_or_default();
    let mut update_attempted = false;
    if queue.is_empty() { return Ok(()); }
    ctx.sh("git", &["fetch", "--quiet", "origin", base])?;
    let base_sha = ctx.sh("git", &["rev-parse", "--verify", &format!("origin/{base}^{{commit}}")])?;
    let order = queue_scan_order(&queue, ctx.preparation_scan.get(key).unwrap_or(&QueueScan::Complete));
    for qi in order.into_iter().take(SCAN_MAX_ENTRIES) {
        if ctx.operation_budget(SCAN_BUDGET).is_err() { break; }
        let head_id = vstr(&queue[qi], "id").unwrap_or("").to_string();
        if head_id.is_empty() {
            continue;
        }
        ctx.preparation_scan.insert(key.into(), QueueScan::Checking { after_id: head_id.clone() });
        let Ok(card) = ctx.mcp("get_artefact", json!({ "id": head_id })) else {
            log(Some(key), &format!("Could not inspect {head_id} while preparing the next batch"));
            continue;
        };
        if card.get("status").and_then(|v| v.as_str()) != Some("blocked") {
            continue;
        }
        let card_meta = card.get("meta").cloned().unwrap_or(json!({}));
        let legs = train_legs(&card_meta);
        let leg = legs
            .iter()
            .enumerate()
            .find(|(_, l)| l.repo == repo && l.base.as_deref().unwrap_or("main") == base && !train_leg_landed(&card_meta, l) && train_leg_state(&card_meta, l) != Some("awaiting-ci"))
            .map(|(i, l)| (i + 1, l.clone()));
        let (leg_number, leg) = match leg {
            Some(x) => x,
            None => continue,
        };
        let pr = leg.number;
        if pr == 0 {
            continue;
        }
        let Ok(facts) = ctx.pr_facts(repo, pr) else {
            log(Some(key), &format!("Could not read PR #{pr} while preparing the next batch"));
            continue;
        };
        if vstr(&facts, "state") != Some("OPEN") || vstr(&facts, "baseRefName") != Some(base)
            || pr_hold(&facts).is_some() {
            continue;
        }
        let head_sha = vstr(&facts, "headRefOid").unwrap_or("").to_lowercase();
        if head_sha.is_empty() || conflict_already_parked(&card_meta, repo, base, pr, &head_sha) {
            continue;
        }
        // behind: base tip is NOT an ancestor of the head
        // BR#23913: the sha-pinned head-branch fallback — the Nov-30 PR
        // #4208 shape (refs/pull/<n>/head genuinely absent, the head branch
        // present at exactly the PR's headRefOid) parked here FOREVER:
        // every probe failed the pull-ref fetch and skipped. The fallback
        // admits the branch only at the exact pinned head.
        if let Err(error) = ctx.fetch_pr_head_verified(pr, vstr(&facts, "headRefName"), Some(&head_sha)) {
            log(Some(key), &format!("Could not fetch PR #{pr}: {}", trunc(&error, 120)));
            continue;
        }
        if ctx.is_ancestor(&base_sha, &head_sha).unwrap_or(true) {
            continue;
        }
        // coverage extends, never created: the verdict must cover the head
        // AS IT IS now (stamp/carry) — an uncovered head is verify's business
        if !verdict_covers_head_leg(Some(&leg), &head_sha) {
            log(Some(key), &format!("settle-window probe: queue[{qi}] {head_id} leg {leg_number} uncovered at head — verify owns it, skipping"));
            continue;
        }
        let Ok((clean, files)) = ctx.trial_merge_at(&base_sha, &head_sha) else {
            log(Some(key), &format!("Could not trial-merge PR #{pr} while preparing the next batch"));
            continue;
        };
        if !clean {
            // BR#5252: the same decision law as the merge-refusal arm — a
            // file-less not-clean read is structurally impossible for a real
            // text conflict (merge-tree --name-only always lists paths), so
            // it is stale-or-infra garbage: NO bounce, the probe just skips
            // and the next tick re-reads. (A 0-behind head cannot reach here
            // — the ancestry skip above excludes it.)
            if files.is_empty() {
                log(Some(key), &format!("settle-window probe: PR #{pr} not-clean with NO conflict files — stale/infra read (BR#5252), skipping the probe without a bounce"));
                continue;
            }
            // BR#4066 refinement rides here too — one law, both implementations.
            let event_kind = crate::train_gate::bounce_event_kind(&crate::train_gate::BounceKind::Conflict, clean, files.len());
            let reason = format!("settle-window probe (BR#4934): base {base} advanced into the PR's files; mechanical conflict recovery must resolve them before fresh review");
            let mut ev = json!({ "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": head_id, "head_sha": head_sha, "bounce_kind": event_kind, "reason": reason });
            if event_kind == "conflict" {
                ev.as_object_mut().unwrap().insert("conflict_files".into(), json!(files));
            }
            match ctx.mcp("train_event", ev) {
                Ok(reply) if reply.get("ignored").is_some() => log(Some(key), &format!("settle-window probe: stale conflict observation ignored for PR #{pr}")),
                Ok(_) => log(Some(key), &format!("settle-window probe: PR #{pr} conflicts ({} file(s)) — recorded for mechanical recovery", files.len())),
                Err(error) => log(Some(key), &format!("Could not dispatch conflict repair for PR #{pr}: {}", trunc(&error, 120))),
            }
            continue;
        }
        if update_attempted || mode == PreparationMode::ProbeConflicts {
            continue;
        }
        let pending = &lane["branch_updates"][pr.to_string()];
        if pending["head_sha"].as_str() == Some(&head_sha) && pending["expires_at"].as_u64().is_some_and(|expires| expires > now_ms()) {
            continue;
        }
        // GitHub checks the exact accepted head at the write boundary. The
        // update can finish asynchronously; the regular gate proves any
        // changed head mechanically and checks its own CI before admission.
        match request_branch_update(ctx, repo, base, pr, &head_sha) {
            Ok(BranchUpdate::NotWorkerOwned) => continue,
            Ok(BranchUpdate::Requested) => {
                let note = format!("PR #{pr} branch update requested — waiting for the new head and checks");
                ctx.note(&note);
                log(Some(key), &note);
            }
            Ok(BranchUpdate::Unconfirmed(error)) => {
                let note = format!("PR #{pr} branch update needs a fresh read — {}", trunc(&error, 120));
                ctx.note(&note);
                log(Some(key), &note);
            }
            Err(error) => {
                log(Some(key), &format!("Could not prepare PR #{pr}: {}", trunc(&error, 120)));
                continue;
            }
        }
        update_attempted = true;
        renew_lease_with_preparation(ctx, repo, base, Some(BranchPreparation { pr, head_sha, phase: BranchPreparationPhase::Observing }));
    }
    Ok(())
}

/// BR#4934 red-settle bisect driver — ONE step per tick while the line is
/// stopped on a burst-red settle. All walk state lives hub-side
/// (stop.bisect.steps/pass/culprit), crash-safe. Walk order: the pass's
/// intermediate merge shas OLDEST→NEWEST; the first RED probe names the ONE
/// culprit (train_bisect bounces it and re-parks the final card); all-green
/// probes pin the final card; an unreadable or bound-stalled probe stamps
/// inconclusive and the pass bounces oldest-first, one per tick. GitHub
/// re-run dispatch (check-runs rerequest) is a WRITE — worker-class only.
fn bisect_step(ctx: &mut Ctx, key: &str, repo: &str, base: &str, stop: &Value, required: &[String]) -> Result<(), String> {
    let bisect = match stop.get("bisect").filter(|b| !b.is_null()) {
        Some(b) => b,
        None => return Ok(()), // legacy stop — nothing to bisect
    };
    if bisect.get("culprit_task").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
        || bisect.get("inconclusive").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        log(Some(key), "bisect settled — holding the stop until main is green again");
        return Ok(());
    }
    let step_verdict = |steps: &Value, sha: &str| -> Option<String> {
        steps.get(sha).map(|v| {
            if v.is_string() {
                v.as_str().unwrap_or("").to_string()
            } else {
                v.get("verdict").and_then(|x| x.as_str()).unwrap_or("").to_string()
            }
        })
    };
    let steps = bisect.get("steps").cloned().unwrap_or(json!({}));
    // an inconclusive probe anywhere → the whole walk failed: bounce the
    // pass's still-queued cards OLDEST-FIRST, one per tick, then stamp it
    let inconclusive = steps.as_object().map(|m| {
        m.values().any(|v| {
            let s = if v.is_string() { v.as_str().unwrap_or("").to_string() } else { v.get("verdict").and_then(|x| x.as_str()).unwrap_or("").to_string() };
            s == "inconclusive"
        })
    }).unwrap_or(false);
    let pass_merged = bisect.pointer("/pass/merged").and_then(|v| v.as_u64()).unwrap_or(0).min(200) as usize;
    let hist = ctx.mcp("train_history", json!({ "repo": repo, "base": base, "kind": "merged", "limit": 200 }))?;
    let events = hist.get("events").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut pass: Vec<(String, String, i64)> = Vec::new(); // (sha, task_id, pr), newest first
    for e in &events {
        if pass.len() >= pass_merged.max(1) {
            break;
        }
        let sha = e.get("merge_sha").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        if sha.len() < 7 {
            continue;
        }
        pass.push((sha, e.get("task_id").and_then(|v| v.as_str()).unwrap_or("").to_string(), e.get("pr").and_then(|v| v.as_i64()).unwrap_or(0)));
    }
    if pass.len() < 2 {
        log(Some(key), "bisect: the pass has no intermediate merges — the stop-bounced card owns the red; holding");
        return Ok(());
    }
    let (final_sha, final_task, _) = pass[0].clone();
    let inters: Vec<(String, String, i64)> = pass[1..].iter().rev().cloned().collect(); // oldest → newest
    if inconclusive {
        for (sha, task, pr) in &inters {
            if task.is_empty() {
                continue;
            }
            let card = ctx.mcp("get_artefact", json!({ "id": task }))?;
            if card.get("status").and_then(|v| v.as_str()) != Some("blocked") {
                continue; // already bounced (or closed) — sweep advances
            }
            renew_lease(ctx, repo, base);
            ctx.mcp("train_event", json!({
                "repo": repo, "base": base, "kind": "bounced", "pr": pr, "task_id": task,
                "bounce_kind": "coverage",
                "reason": format!("bisect inconclusive (BR#4934): the red settle's per-sha probes could not name one culprit — this pass card (merge {}) re-verifies and re-queues (oldest-first sweep)", &sha[..sha.len().min(9)]),
            }))?;
            ctx.note(&format!("bisect inconclusive: bounced pass card {task} (oldest-first sweep)"));
            log(Some(key), &format!("bisect inconclusive: PR #{pr} ({}) bounced — re-verify, re-queue (one per tick)", &sha[..sha.len().min(9)]));
            return Ok(());
        }
        renew_lease(ctx, repo, base);
        ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "inconclusive": true }))?;
        log(Some(key), "bisect inconclusive: pass fully swept — stamped on the lane stop");
        return Ok(());
    }
    // the walk: first intermediate without a stamped verdict
    let target = inters.iter().find(|(sha, _, _)| step_verdict(&steps, sha).is_none()).cloned();
    let (sha, task, pr) = match target {
        Some(t) => t,
        None => {
            // every intermediate probed GREEN → the culprit is the final
            // card (already stop-bounced — this just pins the verdict)
            renew_lease(ctx, repo, base);
            ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "culprit_task": final_task, "culprit_sha": final_sha }))?;
            ctx.note(&format!("bisect: all intermediates green — culprit pinned to final card {final_task}"));
            log(Some(key), &format!("bisect: intermediates all green — culprit = the final merge {}", &final_sha[..final_sha.len().min(9)]));
            return Ok(());
        }
    };
    let runs = ctx.check_runs(repo, &sha);
    match classify_base_check_runs(&runs, required).verdict {
        MainVerdict::Red => {
            renew_lease(ctx, repo, base);
            ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "step": { "sha": sha, "verdict": "red" }, "culprit_task": task, "culprit_sha": sha }))?;
            ctx.note(&format!("bisect: {} RED — culprit {task}", &sha[..sha.len().min(9)]));
            log(Some(key), &format!("bisect: intermediate {} RED — ONE culprit named: {task} (PR #{pr})", &sha[..sha.len().min(9)]));
        }
        MainVerdict::Green => {
            renew_lease(ctx, repo, base);
            ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "step": { "sha": sha, "verdict": "green" } }))?;
            log(Some(key), &format!("bisect: intermediate {} green — walk advances next tick", &sha[..sha.len().min(9)]));
        }
        _ => {
            // unsettled: dispatch a re-run once, then hold for the bound;
            // stalled past the CI bound → inconclusive (the sweep takes over)
            let bound_ms = TRAIN_CI_BOUND_MULTIPLIER * TRAIN_CI_TYPICAL_MINUTES * 60_000;
            match step_verdict(&steps, &sha).as_deref() {
                Some("dispatched") => {
                    let at = steps.get(&sha).and_then(|v| v.get("at")).and_then(|x| x.as_u64()).unwrap_or(0);
                    if at > 0 && now_ms().saturating_sub(at) > bound_ms {
                        renew_lease(ctx, repo, base);
                        ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "step": { "sha": sha, "verdict": "inconclusive" } }))?;
                        log(Some(key), &format!("bisect: probe {} unsettled past the CI bound — inconclusive, pass sweeps oldest-first", &sha[..sha.len().min(9)]));
                    } else {
                        log(Some(key), &format!("bisect: probe {} re-run in flight — bound in ~{}m", &sha[..sha.len().min(9)], ((bound_ms - now_ms().saturating_sub(at)) / 60_000).max(1)));
                    }
                }
                _ => {
                    if !ctx.write_allowed() {
                        log(Some(key), "IDENTITY GATE: bisect re-run dispatch withheld — gh is NOT a worker-class credential (BR#3181)");
                        return Ok(());
                    }
                    renew_lease(ctx, repo, base);
                    let mut seen = std::collections::HashSet::new();
                    let mut dispatched = 0usize;
                    for r in &runs {
                        if !seen.insert(r.name.clone()) {
                            continue; // newest run per name only
                        }
                        // BR#8824: a bisect probe re-runs to judge THIS merge
                        // sha — an ordinary head check; its budget stays
                        // permanent regardless of destination recovery.
                        let ok = dispatch_check_retry(ctx, repo, base, &task, &sha, r, CheckRetryPurpose::OrdinaryHeadCheck).is_ok();
                        if ok {
                            dispatched += 1;
                        }
                    }
                    if dispatched == 0 {
                        // no runs to re-run (workflows never ran on this sha) —
                        // the walk cannot classify it
                        ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "step": { "sha": sha, "verdict": "inconclusive" } }))?;
                        log(Some(key), &format!("bisect: probe {} has no re-runnable checks — inconclusive", &sha[..sha.len().min(9)]));
                    } else {
                        ctx.mcp("train_bisect", json!({ "repo": repo, "base": base, "step": { "sha": sha, "verdict": "dispatched" } }))?;
                        ctx.note(&format!("bisect: dispatched {dispatched} re-run(s) on {}", &sha[..sha.len().min(9)]));
                        log(Some(key), &format!("bisect: dispatched {dispatched} re-run(s) on {} — polling next tick", &sha[..sha.len().min(9)]));
                    }
                }
            }
        }
    }
    Ok(())
}

/// The gh-capable hand for BR#4688 expiry: closes each EXPIRED bounce-budget
/// escalation's PR with the hub-composed reason (BR#3312 disposition). The
/// hub composes the law text (close_reason on the snapshot) and owns the
/// ledger; this leg is the hand — never a personal identity (drive_lane gated
/// write_allowed above). Idempotent: an already-closed/merged PR is reported
/// for board reconciliation, never re-closed; a failed state probe defers to
/// the next tick.
fn close_expired_escalations(ctx: &mut Ctx, lane: &Value, key: &str, repo: &str, base: &str) -> Result<(), String> {
    for esc in lane.get("escalations").and_then(|v| v.as_array()).map(|a| a.as_slice()).unwrap_or(&[]) {
        if !esc.get("expired").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some(esc_pr) = esc.get("pr").and_then(|v| v.as_i64()) else { continue };
        let Some(esc_task) = esc.get("task_id").and_then(|v| v.as_str()).map(String::from) else { continue };
        let reason = vstr(esc, "close_reason")
            .unwrap_or("Bounce-budget expiry (BR#4688): the escalation clock lapsed unanswered — closing per the BR#3312 disposition; the card survives as the record. Revive: re-open once the work resumes.")
            .to_string();
        let state = match ctx.sh("gh", &["pr", "view", &esc_pr.to_string(), "--repo", repo, "--json", "state", "--jq", ".state"]) {
            Ok(s) => s.trim().to_string(),
            Err(_) => String::new(),
        };
        if state.is_empty() {
            log(Some(key), &format!("escalation: PR #{esc_pr} state probe failed — deferring the expiry close to the next tick"));
            continue;
        }
        renew_lease(ctx, repo, base);
        if state == "OPEN" {
            log(Some(key), &format!("escalation expired: PR #{esc_pr} ({esc_task}) — closing with reason (BR#4688)"));
            ctx.sh("gh", &["pr", "close", &esc_pr.to_string(), "--repo", repo, "--comment", &trunc(&reason, 240)])?;
            ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "escalation_closed", "pr": esc_pr, "task_id": esc_task, "reason": reason }))?;
            ctx.note(&format!("escalation_closed: PR #{esc_pr} closed with reason (bounce budget, BR#4688)"));
        } else {
            ctx.mcp("train_event", json!({ "repo": repo, "base": base, "kind": "escalation_closed", "pr": esc_pr, "task_id": esc_task, "reason": format!("PR already {state} on GitHub — board reconciliation for the expired bounce-budget escalation (BR#4688)") }))?;
            ctx.note(&format!("escalation_closed (reconcile): PR #{esc_pr} was already {state}"));
        }
    }
    Ok(())
}

/// One tick: train_status → driveLane per lane (the hub COMPUTES the queue —
/// CRITICAL first, FIFO — the executor consumes it in order, never re-derives).
fn tick(ctx: &mut Ctx) -> Result<(), String> {
    let status_body = match &ctx.lane_filter {
        Some(l) => json!({ "repo": l.split('@').next().unwrap_or("") }),
        None => json!({}),
    };
    let st = ctx.mcp("train_status", status_body)?;
    let lanes = st.get("lanes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if lanes.is_empty() {
        log(None, "no lanes configured — seed one via train_lane or the train_lane setting");
    }
    for lane in &lanes {
        let key = vstr(lane, "lane").unwrap_or("").to_string();
        if let Some(f) = &ctx.lane_filter {
            if &key != f {
                continue;
            }
        }
        // Daemon allowlist (MERGE_TRAIN_LANES): empty = every lane the hub
        // reports; otherwise only the named `repo@base` lanes (BR#4104).
        if !ctx.lane_allow.is_empty() && !ctx.lane_allow.iter().any(|a| a == &key) {
            continue;
        }
        // BR#4977 lane lifecycle: the hub marks a RETIRED lane (its lane card
        // is done/superseded — "never tick again"). BR#5186 splits the two
        // worlds that refusal conflates, on the executor's first-hand probe
        // (the hub holds no VCS credentials, BR#3507):
        //   - base GONE on the remote (the BR#4772 drill-residue class, a
        //     deliberate retirement) → the refusal stands, skip (no lease
        //     traffic, no hub meta writes, no workdir spin-up);
        //   - base LIVE → the closure was an ERRONEOUS close (the BR#5130
        //     class that killed BR#3648 + BR#5050 off stale provenance): a
        //     lane card is infrastructure, its death must not kill a live
        //     repo's lane. Ask the hub to reseed v(N+1) (base_live rides the
        //     ask) and drive the fresh card in this same tick;
        //   - no probe signal (gh absent / network / auth) → fail-closed,
        //     the refusal stands — a flaky environment never reseeds on a
        //     guess.
        if lane.get("retired").and_then(|v| v.as_bool()).unwrap_or(false) {
            let (repo, base) = key.split_once('@').map(|(r, b)| (r.to_string(), b.to_string())).unwrap_or_default();
            if repo.is_empty() || base.is_empty() {
                log(Some(&key), "lane retired (lane card closed) — malformed lane key, skipping (BR#4977)");
                continue;
            }
            match probe_base_on_remote(ctx, &repo, &base) {
                BaseProbe::Live => match reseed_lane(ctx, &repo, &base) {
                    Ok(fresh) => {
                        log(
                            Some(&key),
                            &format!(
                                "all lane cards terminal but base `{base}` is live on the remote — auto-reseeded {} (BR#5186), driving it now",
                                vstr(&fresh, "card").unwrap_or("?")
                            ),
                        );
                        drive_lane(ctx, &fresh);
                    }
                    Err(e) => log(Some(&key), &format!("reseed refused — the BR#4977 retirement stands this tick: {}", trunc(&e, 200))),
                },
                BaseProbe::Missing => log(Some(&key), &format!("base branch `{base}` missing on the remote — lane retired, skipping (BR#4977)")),
                BaseProbe::NoSignal => log(Some(&key), "lane retired (lane card closed) — base probe returned no signal (gh absent / network / auth); the BR#4977 refusal stands, no reseed on a guess (BR#5186)"),
            }
            continue;
        }
        // BR#4754: remember the lane card — the one-per-episode token-rot
        // note lands there when a blind episode self-heals.
        if let Some(c) = lane.get("card").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            ctx.last_lane_card = Some(c.to_string());
        }
        // Daemon mode resolves the workdir per lane from the managed clone
        // cache (or the MERGE_TRAIN_WORKDIR override) before driving it.
        if ctx.in_process {
            let repo = key.split('@').next().unwrap_or("").to_string();
            if let Err(e) = ctx.workdir_for(&repo) {
                log(Some(&key), &format!("workdir unavailable — lane skipped this tick: {}", trunc(&e, 200)));
                continue;
            }
        }
        if let Some(q) = lane.get("queue").and_then(|v| v.as_array()) {
            let list = q
                .iter()
                .map(|c| format!("{}{}", vstr(c, "id").unwrap_or(""), if vstr(c, "priority") == Some("critical") { "!" } else { "" }))
                .collect::<Vec<_>>()
                .join(" → ");
            if !list.is_empty() {
                log(Some(&key), &format!("queue: {list}"));
            }
        }
        drive_lane(ctx, lane);
    }
    Ok(())
}

/// Entry: `bridge train [--once] [--lane repo@base] [--interval secs] [--method merge|squash|rebase] [--allow-empty-workflows]`.
pub fn run(args: &[String]) -> i32 {
    // standalone CLI form: stdout logging (journald/nohup capture both, and
    // `> train.log` users expect stdout) — the in-process daemon leg keeps
    // the stderr default, beside the dispatch loop's lines.
    prefer_stdout(true);
    let mut ctx = match Ctx::resolve(args) {
        Ok(c) => c,
        Err(e) => {
            emit("train", "", &format!("fatal: {e}"));
            return 1;
        }
    };
    if ctx.allow_empty_workflows {
        // BR#4691: the empty-config override is loud at startup and stamped on
        // every lane card it leases — never a silent hole.
        log(None, "EMPTY-CONFIG OVERRIDE active (--allow-empty-workflows) — unconfigured lanes will be leased with the risk acknowledged (stamped on the lane card)");
    }
    if let Err(e) = ctx.preflight(true) {
        emit("train", "", &format!("fatal: {e}"));
        return 1;
    }
    if ctx.once {
        return once_run(&mut ctx);
    }
    let mut heal = crate::dispatch::AuthHeal::new();
    let mut blind: Option<BlindStreak> = None;
    loop {
        let started = now_ms();
        match tick(&mut ctx) {
            Ok(()) => {
                heal.on_hub_accepted();
                // BR#4754: a blind episode just ended — report it once so the
                // board learns WHY the lane went quiet (the token-rot class),
                // not just that it did.
                if let Some(s) = blind.take() {
                    if s.ticks >= BLIND_NOTE_MIN_TICKS {
                        board_note_token_rot(&mut ctx, &s);
                    }
                }
            }
            Err(e) => {
                log(None, &format!("tick failed: {}", trunc(&e, 300)));
                if crate::dispatch::classify_hub_error(&e) == crate::dispatch::HubErrClass::Auth {
                    let s = blind.get_or_insert(BlindStreak { since_ms: now_ms(), ticks: 0 });
                    s.ticks += 1;
                    if on_tick_auth_failure(&mut ctx, &mut heal, &e) == AuthOutcome::Park {
                        // BR#4754: fail LOUDLY and exit non-zero — a supervisor
                        // (systemd/launchd/nohup loop) restarts a fresh process
                        // that re-resolves the store and re-runs the ladder with
                        // a clean slate; the pre-fix loop instead ticked blindly
                        // forever (1,684 silent failures on the super lane).
                        let (since, ticks) = match blind.as_ref() {
                            Some(b) => (b.since_ms, b.ticks),
                            None => (now_ms(), 0),
                        };
                        log(
                            None,
                            &format!(
                                "TOKEN-BLIND — EXITING (exit 1): the hub rejected this executor's credential for {} tick(s) since {} and the auth ladder (store reload + principal re-vend) failed {} consecutive runs. A supervisor restart picks up fresh credentials; if the principal itself is dead, the operator must re-pair (`bridge pair <hub-url>`).",
                                ticks,
                                iso(since),
                                heal.streak,
                            ),
                        );
                        return 1;
                    }
                }
            }
        }
        let spent = now_ms() - started;
        std::thread::sleep(Duration::from_millis(ctx.interval_ms.saturating_sub(spent).max(1000)));
    }
}

/// `--once`: one tick, one ladder attempt on an auth-class failure (cron
/// re-runs pick up the healed pairing). Exit 0 on a clean tick, else 1.
fn once_run(ctx: &mut Ctx) -> i32 {
    match tick(ctx) {
        Ok(()) => 0,
        Err(e) => {
            log(None, &format!("tick failed: {}", trunc(&e, 300)));
            if crate::dispatch::classify_hub_error(&e) == crate::dispatch::HubErrClass::Auth {
                log(None, "auth-class failure — one ladder attempt before giving up");
                if try_auth_ladder(ctx, &mut crate::dispatch::AuthHeal::new()) {
                    return match tick(ctx) {
                        Ok(()) => 0,
                        Err(e2) => {
                            log(None, &format!("tick failed after re-vend: {}", trunc(&e2, 300)));
                            1
                        }
                    };
                }
            }
            1
        }
    }
}

/// BR#4754 — a token-rot episode: consecutive auth-class tick failures since
/// `since_ms`. Cleared by the first successful tick (which also fires the
/// one-per-episode board note once the episode is worth naming).
struct BlindStreak {
    since_ms: u64,
    ticks: u32,
}

/// A blind episode shorter than this is a hiccup (a single rotated mid-flight
/// tick), not an outage — it does not earn a board note.
const BLIND_NOTE_MIN_TICKS: u32 = 3;

/// What the daemon loop should do after an auth-classified tick failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthOutcome {
    /// stay in the loop (ladder attempted or paced out)
    Continue,
    /// the ladder is exhausted — exit loudly (standalone daemon only)
    Park,
}

/// Shared auth failure path for BOTH daemon loops: the caller has already
/// classified the error auth-class and streaked it; this paces (the hub
/// rate-limits /api/token/repair at 6/h per row — an unpaced ladder in a 45s
/// loop would burn the mint budget in minutes) and attempts the ladder when
/// due. Returns Park when AUTH_PARK_ATTEMPTS consecutive ladder runs failed.
fn on_tick_auth_failure(ctx: &mut Ctx, heal: &mut crate::dispatch::AuthHeal, e: &str) -> AuthOutcome {
    if crate::dispatch::classify_hub_error(e) != crate::dispatch::HubErrClass::Auth {
        return AuthOutcome::Continue;
    }
    match heal.on_auth_failure(std::time::Instant::now()) {
        crate::dispatch::HealStep::Wait => AuthOutcome::Continue,
        crate::dispatch::HealStep::Attempt => {
            if try_auth_ladder(ctx, heal) {
                AuthOutcome::Continue
            } else if heal.streak >= crate::dispatch::AUTH_PARK_ATTEMPTS {
                AuthOutcome::Park
            } else {
                AuthOutcome::Continue
            }
        }
    }
}

/// One run of the BR#4754 auth ladder when a hub call comes back
/// auth-rejected. True = the ctx now carries a fresh pairing.
/// `Ok`/`Err` reasons are logged by the caller — never swallowed (the 2026-10-27
/// incidents: "repair failed" with zero why).
fn try_auth_ladder(ctx: &mut Ctx, heal: &mut crate::dispatch::AuthHeal) -> bool {
    match auth_ladder_with(&ctx.hub, &ctx.token, &|| crate::dispatch::DispatchConfig::resolve()) {
        Ok((hub, token)) => {
            ctx.hub = hub;
            ctx.token = token;
            heal.on_repair_success();
            log(None, "hub rejected the stored token — the auth ladder re-vended the pairing; re-ticking");
            true
        }
        Err(why) => {
            log(
                None,
                &format!(
                    "auth ladder failed (attempt {}/{}): {}",
                    heal.streak,
                    crate::dispatch::AUTH_PARK_ATTEMPTS,
                    trunc(&why.join("; "), 240)
                ),
            );
            false
        }
    }
}

/// BR#4754 — the train executor's auth self-heal ladder (the BR#4113
/// ladder's train-leg twin). A token-blind daemon cannot ask the hub for
/// ANYTHING under the dead bearer — but the repair route authenticates by
/// PRINCIPAL (the durable device credential, BR#2711 §2), so self-heal is
/// possible while fully blind: (1) reload the store — another process on
/// this device (the runner's dispatch loop) may have re-vended the token;
/// (2) agent-plane re-vend by principal (`repair_by_principal` —
/// headless-safe, and it PERSISTS the fresh secret to the store so a
/// supervisor-restarted process resolves it directly). The human-plane leg
/// is desktop-only by design. Returns the fresh (hub, token) to adopt.
/// The store leg is injected (see `auth_ladder_with`) so unit tests stay
/// machine-independent.
fn auth_ladder_with(
    prev_url: &str,
    prev_token: &str,
    store: &dyn Fn() -> Option<crate::dispatch::DispatchConfig>,
) -> Result<(String, String), Vec<String>> {
    let mut failures: Vec<String> = Vec::new();
    match store() {
        Some(fresh) if !fresh.token.is_empty() && fresh.token != prev_token => {
            return Ok((fresh.url, fresh.token));
        }
        Some(_) => failures.push("store token unchanged".into()),
        None => failures.push("no resolvable config in the store".into()),
    }
    let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(30)).build() {
        Ok(c) => c,
        Err(e) => {
            failures.push(format!("repair client build failed: {e}"));
            return Err(failures);
        }
    };
    match crate::dispatch::repair_by_principal(&client, prev_url) {
        Ok(cfg) => Ok((cfg.url, cfg.token)),
        Err(e) => {
            failures.push(format!("principal repair: {e}"));
            Err(failures)
        }
    }
}

/// BR#4754 — the board-visible half of the token-rot fix. A token-blind
/// daemon is board-MUTE by construction (every hub write needs the bearer
/// the hub just rejected), so the alarm cannot fire mid-blind; what CAN
/// reach the board is the retroactive note once the ladder heals: one
/// log_progress per episode on the lane card naming the class, the window,
/// and the remedy — so the board holds the CAUSE, not just a lease-less lane.
fn board_note_token_rot(ctx: &mut Ctx, streak: &BlindStreak) {
    let Some(card) = ctx.last_lane_card.clone() else {
        return;
    };
    let did = format!(
        "token-rot episode: {} tick(s) failed 'unknown auth token' since {} — the executor self-healed via the auth ladder (store reload / principal re-vend, BR#4754) and the lane tick resumed",
        streak.ticks,
        iso(streak.since_ms)
    );
    if let Err(e) = ctx.mcp("log_progress", json!({ "id": card, "did": did, "will": "none — the executor is ticking again", "sentiment": "neutral" })) {
        log(None, &format!("token-rot board note failed (non-fatal): {}", trunc(&e, 160)));
    }
}

// ===========================================================================
// Gateway-native leg (BR#4104) — the daemon IS an opportunistic executor.
// Spawned beside the dispatch loop in dispatch::run_loop (one dispatch core
// shared by the desktop gateway and the headless `bridge` runner). Replaces
// the hand-installed systemd unit: any gateway on a stock build contends the
// lane lease, first-to-lease wins, binary updates ride the normal deploy
// path, and the identity law is enforced at the write boundary.
// ===========================================================================

/// What the daemon leg carries from the runner. Spawn-time snapshot of the
/// pairing; the per-tick `ctx_for_daemon` re-resolves the pairing so gateway
/// token rotations self-heal within one tick.
pub struct DaemonTrainConfig {
    pub hub: String,
    pub token: String,
    pub holder: String,
    pub session: String,
    pub interval_ms: u64,
    pub method: String,
    /// Lane allowlist (`repo@base`). Empty = every lane the hub reports.
    pub lanes: Vec<String>,
    pub workdir_override: Option<String>,
    pub enabled: bool,
    /// BR#4170: the read-only reconcile leg (board↔GitHub). On by default;
    /// RECONCILE_ENABLED=0 turns it off independently of the train leg.
    pub reconcile_enabled: bool,
    pub reconcile_interval_ms: u64,
    /// BR#4658: the proxy verification probe leg (read-only gh for
    /// run_success / pr_checks_green typed-await parks). On by default;
    /// PROXY_PROBES_ENABLED=0 turns it off independently.
    pub probes_enabled: bool,
    /// BR#4806: the event-driven wake leg (SSE subscription to the hub's
    /// `lane.queued` broadcast). On by default; MERGE_TRAIN_EVENTS=0 turns
    /// it off independently — the poll cadence remains the fallback.
    pub events_enabled: bool,
}

impl DaemonTrainConfig {
    pub fn from_runner(hub: &str, token: &str, label: Option<&str>) -> Self {
        let ident = label.map(|l| l.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(short_host);
        let interval_secs: u64 = std::env::var("MERGE_TRAIN_INTERVAL_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(45);
        let reconcile_secs: u64 = std::env::var("RECONCILE_INTERVAL_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(1800);
        Self {
            hub: hub.trim_end_matches('/').to_string(),
            token: token.to_string(),
            holder: std::env::var("MERGE_TRAIN_HOLDER").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("merge-train@{ident}")),
            session: format!("merge-train@{ident}"),
            interval_ms: clamp_interval_secs(interval_secs) * 1000,
            method: std::env::var("MERGE_TRAIN_METHOD").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "merge".into()),
            lanes: parse_identities(&std::env::var("MERGE_TRAIN_LANES").unwrap_or_default()),
            workdir_override: std::env::var("MERGE_TRAIN_WORKDIR").ok().filter(|s| !s.is_empty()),
            enabled: env_enabled(std::env::var("MERGE_TRAIN_ENABLED").ok()),
            reconcile_enabled: env_enabled(std::env::var("RECONCILE_ENABLED").ok()),
            reconcile_interval_ms: clamp_reconcile_interval_secs(reconcile_secs) * 1000,
            probes_enabled: env_enabled(std::env::var("PROXY_PROBES_ENABLED").ok()),
            // BR#4806 event-driven tick: subscribe to the hub's `lane.queued`
            // broadcast and tick on arrival. MERGE_TRAIN_EVENTS=0 turns the
            // subscription off independently (the kill-the-event-path drill)
            // — the 45s poll cadence is the fallback and stays untouched.
            events_enabled: env_enabled(std::env::var("MERGE_TRAIN_EVENTS").ok()),
        }
    }
}

/// Spawn the in-process train leg beside the dispatch loop. The leg inherits
/// the pairing and the stop flag, runs on its own thread (a tick may take
/// seconds — the dispatch loop must not stall behind it), and NEVER kills its
/// host: panics are caught per tick, auth failures rebuild the pairing, and
/// errors just log — the 5-minute lease TTL is the designed fail-closed.
pub fn spawn_daemon_leg(hub: &str, token: &str, label: Option<&str>, stop: std::sync::Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    let cfg = DaemonTrainConfig::from_runner(hub, token, label);
    if !cfg.enabled {
        emit(
            "train",
            "",
            "gateway train leg disabled (MERGE_TRAIN_ENABLED=0) — not spawning",
        );
        return None;
    }
    // BR#4806: the event-driven wake leg (best-effort; spawn failure or
    // MERGE_TRAIN_EVENTS=0 leaves the daemon poll-only — today's behaviour)
    if cfg.events_enabled {
        spawn_wake_leg(stop.clone());
    } else {
        emit("train", "", "train wake leg disabled (MERGE_TRAIN_EVENTS=0) — poll cadence only");
    }
    let spawned = std::thread::Builder::new().name("merge-train".into()).spawn(move || daemon_loop(cfg, stop));
    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => { emit("train", "", &format!("failed to spawn gateway train leg: {e}")); None }
    }
}

// ===========================================================================
// Event-driven tick (BR#4806) — the hub broadcasts `lane.queued {repo, base,
// depth}` on its push channel when a lane's derived queue transitions
// empty → non-empty; a subscribed gateway wakes and runs ONE tick on arrival.
// The tick itself is UNCHANGED: the same CAS lease acquire (a push+poll
// double-fire serializes — the second acquirer stands down), the same
// identity gate (BR#3181), the same proof-of-progress renewal (BR#4129).
// The poll cadence stays as the fallback: a missed event degrades to
// today's 45s pick-up, and MERGE_TRAIN_EVENTS=0 kills the subscription for
// the kill-the-event-path drill. Transport: the hub's SSE flavor of the
// push channel (/api/kb/sse — the same audit-event frames the browser WS
// carries), read with plain reqwest blocking so the vendored module needs
// NO new dependency in either crate.
// ===========================================================================

/// Wake flag: the SSE leg sets it when `lane.queued` names a lane this
/// daemon serves; the daemon loop's sleep slices check it and break out to
/// a tick immediately. Plain AtomicBool — std only.
static TRAIN_WAKE: AtomicBool = AtomicBool::new(false);

/// Request a tick now. Returns false when a wake was ALREADY pending — the
/// pending tick covers this event too (a burst of lane.queued collapses to
/// one tick; the tick itself re-reads live queue state from the hub).
fn request_wake() -> bool {
    !TRAIN_WAKE.swap(true, Ordering::Relaxed)
}

/// Drain the flag — true means a tick was requested since the last drain.
fn drain_wake() -> bool {
    TRAIN_WAKE.swap(false, Ordering::Relaxed)
}

/// One SSE `data:` line → wake decision. The frame shape matches the WS
/// push channel exactly: `{"type":"kb.event","event":{"op":..., "detail":
/// {…}}}`. Only `lane.queued` frames for a lane this daemon serves (the
/// MERGE_TRAIN_LANES allowlist, empty = every lane) wake the tick — every
/// other audit event on this channel is board traffic, not a wake.
fn sse_wake_on_frame(line: &str, lane_allow: &[String]) -> bool {
    let data = match line.strip_prefix("data:") {
        Some(d) => d.trim(),
        None => return false,
    };
    let v: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => return false, // keepalives (`: ping`) never reach here; junk is ignored
    };
    if v.get("type").and_then(|t| t.as_str()) != Some("kb.event") {
        return false;
    }
    let ev = match v.get("event") {
        Some(e) => e,
        None => return false,
    };
    if ev.get("op").and_then(|o| o.as_str()) != Some("lane.queued") {
        return false;
    }
    let detail = ev.get("detail").cloned().unwrap_or(Value::Null);
    let repo = detail.get("repo").and_then(|r| r.as_str()).unwrap_or("");
    if repo.is_empty() {
        return false;
    }
    let base = detail.get("base").and_then(|b| b.as_str()).unwrap_or("main");
    if !lane_allow.is_empty() && !lane_allow.iter().any(|a| a == &format!("{repo}@{base}")) {
        return false;
    }
    true
}

/// The wake leg: subscribe to the hub's SSE push channel and set the wake
/// flag on `lane.queued`. Runs beside the daemon loop until `stop`; every
/// failure backs off (5s doubling to 60s) and reconnects — the event path
/// may be dead for hours without the poll cadence ever noticing, by design.
fn wake_leg_loop(stop: std::sync::Arc<AtomicBool>) {
    let mut backoff = Duration::from_secs(5);
    // Connection generation (the keepalive watchdog, BR#4806): reqwest's
    // blocking client exposes no read timeout, so the parent WATCHES the
    // reader instead. The hub pings the stream on its 60s alarm; silence
    // past 150s (two missed pings + margin) means the connection is dead
    // (hub restart, network break). The parent bumps the generation and
    // redials; the stalled reader — blocked in a read that ALWAYS unblocks
    // eventually (CF idle bounds / TCP retransmit timeouts) — finds a stale
    // generation on wake and exits WITHOUT redialing. Bounded: at most one
    // zombie reader per dead connection, and none of them ever re-dials.
    let gen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // pairing re-resolved per attempt — token rotations self-heal here
        // exactly as they do in ctx_for_daemon (BR#4104's law)
        let (hub, token) = match crate::dispatch::DispatchConfig::resolve() {
            Some(p) if !p.url.trim().is_empty() && !p.token.trim().is_empty() => (p.url, p.token),
            _ => (String::new(), String::new()),
        };
        if hub.trim().is_empty() || token.trim().is_empty() {
            std::thread::sleep(backoff);
            continue;
        }
        let hub = hub.trim_end_matches('/').to_string();
        // NO total timeout on this client — the stream must stay open
        // indefinitely between frames; liveness is the watchdog above.
        let client = match reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                log(None, &format!("wake leg client build failed: {}", trunc(&e.to_string(), 160)));
                std::thread::sleep(backoff);
                continue;
            }
        };
        let lane_allow = parse_identities(&std::env::var("MERGE_TRAIN_LANES").unwrap_or_default());
        let resp = client
            .get(format!("{hub}/api/kb/sse"))
            .header("authorization", format!("Bearer {token}"))
            .header("accept", "text/event-stream")
            .send();
        let resp = match resp {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let code = r.status();
                let _ = r.error_for_status();
                log(None, &format!("wake leg dial failed ({code}) — retrying in {}s", backoff.as_secs()));
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
            Err(e) => {
                log(None, &format!("wake leg unreachable: {} — retrying in {}s", trunc(&e.to_string(), 160), backoff.as_secs()));
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        backoff = Duration::from_secs(5);
        log(None, &format!("wake leg subscribed — {hub}/api/kb/sse (lane.queued → tick, poll cadence stays as fallback)"));
        let cur = gen.load(Ordering::Relaxed);
        let (beat_tx, beat_rx) = std::sync::mpsc::channel::<()>();
        let gen_r = gen.clone();
        let stop_r = stop.clone();
        // the reader owns the response — line-oriented SSE over a BufReader
        // (blocking Response implements std::io::Read; no async runtime, no
        // new dependency in the vendored module)
        let reader = std::thread::Builder::new().name("train-wake-read".into()).spawn(move || {
            let mut stream = std::io::BufReader::new(resp);
            loop {
                let mut line = String::new();
                match stream.read_line(&mut line) {
                    Ok(0) => break, // stream closed — parent redials
                    Ok(_) => {
                        if stop_r.load(Ordering::Relaxed) || gen_r.load(Ordering::Relaxed) != cur {
                            break; // stopped, or the watchdog replaced this generation
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.starts_with(':') {
                            let _ = beat_tx.send(()); // keepalive comment — alive
                            continue;
                        }
                        if sse_wake_on_frame(trimmed, &lane_allow) {
                            let woke = request_wake();
                            if woke {
                                log(None, "lane.queued wake — ticking now (event-driven, BR#4806; CAS lease serializes with any concurrent poll tick)");
                            }
                        }
                        let _ = beat_tx.send(()); // any frame counts as alive
                    }
                    Err(_) => break,
                }
            }
            let _ = beat_tx.send(()); // final signal — the parent must not sit out the full silent window on a clean close
        });
        if let Err(e) = reader {
            log(None, &format!("wake leg reader spawn failed: {e} — retrying"));
            std::thread::sleep(backoff);
            continue;
        }
        loop {
            match beat_rx.recv_timeout(Duration::from_secs(150)) {
                Ok(()) => {
                    if stop.load(Ordering::Relaxed) || gen.load(Ordering::Relaxed) != cur {
                        break;
                    }
                    // alive — keep watching (Disconnected arrives next on a
                    // clean close, ending this watch immediately)
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    gen.fetch_add(1, Ordering::Relaxed); // stale reader exits, never redials
                    log(None, "wake leg stream silent >150s (keepalive lost) — redialing");
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // the stream broke: back off briefly so a hub restart cycle doesn't
        // spin the redial, then reconnect
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Spawn the wake leg beside the daemon (shared stop flag). The leg is
/// best-effort by construction: spawn failure logs and the daemon stays
/// poll-only — identical to today's behaviour.
fn spawn_wake_leg(stop: std::sync::Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("train-wake".into()).spawn(move || wake_leg_loop(stop));
    if let Err(e) = spawned {
        emit("train", "", &format!("failed to spawn train wake leg (poll cadence unaffected): {e}"));
    }
}

/// Fresh Ctx for the daemon leg: pairing re-resolved (token rotations picked
/// up), env knobs re-read, in-process semantics on.
fn ctx_for_daemon(cfg: &DaemonTrainConfig) -> Result<Ctx, String> {
    // Re-resolve the pairing first — a rotated gateway token lands in the
    // keychain/config; the spawn-time snapshot is the fallback.
    let (hub, token) = match crate::dispatch::DispatchConfig::resolve() {
        Some(p) if !p.url.trim().is_empty() && !p.token.trim().is_empty() => (p.url, p.token),
        _ => (cfg.hub.clone(), cfg.token.clone()),
    };
    if hub.trim().is_empty() || token.trim().is_empty() {
        return Err("no pairing — the gateway leg needs `bridge pair` (or a signed-in desktop app)".into());
    }
    Ok(Ctx {
        operation_deadline: None,
            preparation_scan: HashMap::new(),
        http: reqwest::blocking::Client::builder().timeout(RPC_TIMEOUT).build().map_err(|e| e.to_string())?,
        hub: hub.trim_end_matches('/').to_string(),
        token,
        holder: cfg.holder.clone(),
        interval_ms: cfg.interval_ms,
        method: cfg.method.clone(),
        workdir: cfg.workdir_override.clone().unwrap_or_else(|| ".".into()),
        lane_filter: None,
        once: false,
        allow_empty_workflows: false,
        rpc_id: 0,
        in_process: true,
        session: cfg.session.clone(),
        worker_identities: worker_identities_from_env(),
        identity: None,
        identity_probed_ms: 0,
        identity_announced: None,
        demoted: None,
        skip_log_ms: 0,
        lane_allow: cfg.lanes.clone(),
        workdir_override: cfg.workdir_override.clone(),
        base_probe: true,
        base_probe_stub: None,
        last_action: "gateway leg tick".into(),
        last_action_ms: now_ms(),
        stall: std::collections::HashMap::new(),
        method_sub: std::collections::HashMap::new(),
        tick_batch: Vec::new(),
        tick_attempted: false,
        tick_landed: 0,
        tick_error: None,
        tick_deferred: None,
        auto_rerun_shas: std::collections::HashSet::new(),
        auto_deploy_dispatched_shas: std::collections::HashMap::new(),
        cancelled_redundant_runs: std::collections::HashSet::new(),
        apply_proof_by_attempt: std::collections::HashMap::new(),
        rerun_failed_runs: std::collections::HashSet::new(),
        #[cfg(test)]
        sh_mock: None,
        last_lane_card: None,
    })
}

fn daemon_loop(cfg: DaemonTrainConfig, stop: std::sync::Arc<AtomicBool>) {
    // stream default (stderr) already matches this leg — see logging.rs
    log(
        None,
        &format!(
            "gateway train leg up — holder={} interval={}s lanes={} reconcile={} probes={} (in-process, identity-gated per BR#3181)",
            cfg.holder,
            cfg.interval_ms / 1000,
            if cfg.lanes.is_empty() { "all".to_string() } else { cfg.lanes.join(",") },
            if cfg.reconcile_enabled { format!("on/{}s", cfg.reconcile_interval_ms / 1000) } else { "off".to_string() },
            if cfg.probes_enabled { "on".to_string() } else { "off".to_string() },
        ),
    );
    let mut ctx = match ctx_for_daemon(&cfg) {
        Ok(c) => c,
        Err(e) => {
            log(None, &format!("leg idle — {e}"));
            return;
        }
    };
    let mut preflighted = false;
    let mut failures: u32 = 0;
    let mut ticks: u64 = 0;
    // BR#4754: the same paced auth ladder the standalone daemon runs —
    // role:"train" nodes have NO dispatch loop, so this leg is the only
    // thing that can re-vend a rotated pairing on those hosts.
    let mut heal = crate::dispatch::AuthHeal::new();
    let mut blind: Option<BlindStreak> = None;
    let mut last_reconcile: Option<std::time::Instant> = None;
    loop {
        // sleep in small slices so stop is responsive (same law as run_loop)
        // — and so a `lane.queued` wake (BR#4806) breaks out to a tick
        // immediately instead of waiting out the poll interval
        let wake = std::time::Instant::now() + Duration::from_millis(cfg.interval_ms);
        let mut woken = false;
        while std::time::Instant::now() < wake {
            if stop.load(Ordering::Relaxed) {
                log(None, "gateway train leg stopping");
                return;
            }
            if drain_wake() {
                woken = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if stop.load(Ordering::Relaxed) {
            log(None, "gateway train leg stopping");
            return;
        }
        if woken {
            log(None, "event wake — running a tick ahead of the poll cadence (BR#4806)");
        }
        ticks += 1;
        // Proactively re-resolve the pairing every ~30 ticks (~22 min at the
        // default cadence) so token rotations never surface as 401 churn.
        if ticks % 30 == 0 {
            if let Ok(fresh) = ctx_for_daemon(&cfg) {
                ctx = fresh;
            }
        }
        if !preflighted {
            match ctx.preflight(false) {
                Ok(()) => {
                    preflighted = true;
                    failures = 0;
                    log(None, "gateway train leg preflight ok — contending lanes");
                }
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures % 20 == 0 {
                        log(None, &format!("preflight not satisfied (attempt {}) — standing down until it is: {}", failures, trunc(&e, 200)));
                    }
                    continue;
                }
            }
        }
        // A panicking tick must not kill the leg (or its host): catch, log
        // loudly, continue — the lease TTL reconciles any half-state.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick(&mut ctx)));
        match result {
            Ok(Ok(())) => {
                heal.on_hub_accepted();
                // BR#4754: a blind episode just ended — name it on the lane
                // card (once per episode) so the board holds the CAUSE.
                if let Some(s) = blind.take() {
                    if s.ticks >= BLIND_NOTE_MIN_TICKS {
                        board_note_token_rot(&mut ctx, &s);
                    }
                }
            }
            Ok(Err(e)) => {
                failures += 1;
                // BR#4754: the old sniff (`e.contains("401")`) missed the
                // JSON-RPC shape the hub actually returns for a dead token
                // ("unknown auth token" — no HTTP status in the string), so a
                // rotated pairing stayed broken here too on role:"train"
                // nodes (no dispatch loop to refresh the store). Classified
                // + paced ladder now; the leg NEVER exits its host.
                if crate::dispatch::classify_hub_error(&e) == crate::dispatch::HubErrClass::Auth {
                    let s = blind.get_or_insert(BlindStreak { since_ms: now_ms(), ticks: 0 });
                    s.ticks += 1;
                    if on_tick_auth_failure(&mut ctx, &mut heal, &e) == AuthOutcome::Park {
                        // the leg itself survives — it just stops hammering
                        // the ladder; the capped cadence keeps retrying (the
                        // dispatch loop's park path owns the loud surface)
                        log(None, "auth ladder exhausted — the train leg keeps ticking on the capped cadence (host loop owns the park/alarm surface)");
                    }
                }
                log(None, &format!("tick failed: {}", trunc(&e, 300)));
            }
            Err(p) => {
                let msg = p.downcast_ref::<String>().cloned().unwrap_or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()).unwrap_or_else(|| "panic".into()));
                log(None, &format!("tick PANIC (leg survives): {}", trunc(&msg, 300)));
            }
        }
        // BR#4170: the read-only board↔GitHub reconcile leg — its own cadence
        // beside the train tick, same survivability rules (a panicking pass
        // must not kill the leg; the hub owns every decision and mutation).
        if cfg.reconcile_enabled {
            let due = last_reconcile
                .map(|t| t.elapsed() >= Duration::from_millis(cfg.reconcile_interval_ms))
                .unwrap_or(true);
            if due {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reconcile_pass(&mut ctx)));
                match r {
                    Ok(Ok(lines)) => {
                        last_reconcile = Some(std::time::Instant::now());
                        for l in lines {
                            log(None, &l);
                        }
                    }
                    Ok(Err(e)) => log(None, &format!("[reconcile] pass failed (retries next cadence): {}", trunc(&e, 300))),
                    Err(p) => {
                        let msg = p.downcast_ref::<String>().cloned().unwrap_or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()).unwrap_or_else(|| "panic".into()));
                        log(None, &format!("[reconcile] pass PANIC (leg survives): {}", trunc(&msg, 300)));
                    }
                }
            }
        }
        // BR#4658: the proxy verification probe leg — read-only gh checks the
        // hub cannot make (it holds no VCS credentials), giving non-train
        // typed-await parks (run_success / pr_checks_green) their machine
        // closer. Runs every tick (one cheap poll; gh only when probes are
        // pending); same survivability rules as the reconcile leg.
        if cfg.probes_enabled {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| proxy_probe_pass(&mut ctx)));
            match r {
                Ok(Ok(lines)) => {
                    for l in lines {
                        log(None, &l);
                    }
                }
                Ok(Err(e)) => log(None, &format!("[probe] pass failed (retries next tick): {}", trunc(&e, 300))),
                Err(p) => {
                    let msg = p.downcast_ref::<String>().cloned().unwrap_or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()).unwrap_or_else(|| "panic".into()));
                    log(None, &format!("[probe] pass PANIC (leg survives): {}", trunc(&msg, 300)));
                }
            }
        }
        if failures > 0 {
            failures = failures.saturating_sub(1); // a completed tick heals the breaker
        }
    }
}

/// BR#4170 — one reconcile pass: for each repo the hub's schedule lists, run
/// the read-only `gh pr list` and feed the observations to the hub. The
/// DAEMON only observes the BOARD (identity read-only; it never writes the
/// board) — the HUB runs the join, decides, mutates, and alarms
/// (reconcile.report). BR#5106 adds the one GitHub-write family this leg may
/// make: the per-PR status labels (bridge:merge-ready / bridge:wip),
/// identity-gated like every other write leg (BR#3181) and derived from the
/// hub's queue, never from the executor's own judgement.
fn reconcile_pass(ctx: &mut Ctx) -> Result<Vec<String>, String> {
    let schedule = ctx.mcp("reconcile_schedule", json!({}))?;
    if schedule.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(vec!["[reconcile] disabled by hub schedule — skipping".into()]);
    }
    let repos: Vec<String> = schedule
        .get("repos")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).filter(|s| !s.trim().is_empty()).collect())
        .unwrap_or_default();
    if repos.is_empty() {
        return Ok(vec!["[reconcile] hub schedule lists no repos — skipping".into()]);
    }
    let mut lines = Vec::new();
    for repo in repos {
        // `gh pr list` is the observation (accepted BR#3499/BR#3507 — the
        // gateway holds no board authority and the hub holds no VCS
        // credentials); the ONLY write this leg may make is the BR#5106
        // label family, identity-gated below.
        // Reconcile needs decision metadata, never review body text.
        let review_facts = "map(.reviews |= map({author: {login: .author.login}, state, commit: {oid: .commit.oid}, submittedAt}))";
        let rows = match ctx.gh_json(&[
            "pr", "list", "--repo", &repo, "--state", "open", "--limit", "200",
            "--json", "number,title,reviewDecision,mergeable,mergeStateStatus,headRefOid,headRefName,updatedAt,isDraft,state,labels,reviews",
            "--jq", review_facts,
        ]) {
            Ok(r) => r,
            Err(e) if e.contains("502") || e.contains("504") || e.contains("Bad Gateway") || e.contains("timeout") => {
                ctx.gh_json(&[
                    "pr", "list", "--repo", &repo, "--state", "open", "--limit", "100",
                    "--json", "number,title,reviewDecision,mergeable,mergeStateStatus,headRefOid,headRefName,updatedAt,isDraft,state,labels,reviews",
                    "--jq", review_facts,
                ])?
            }
            Err(e) => return Err(e),
        };
        // BR#6384: the merged feed rides ADDITIVELY beside the open list —
        // best-effort by construction (a gh failure here shrinks the report
        // to the open feed alone and can never fail the pass; the observed-
        // merge close just waits for the next cycle).
        let merged_rows = ctx
            .gh_json(&[
                "pr", "list", "--repo", &repo, "--state", "merged", "--limit", "50",
                "--json", "number,title,state,mergeCommit,headRefOid,headRefName,updatedAt",
            ])
            .unwrap_or(Value::Array(Vec::new()));
        // BR#22592 (closed-observed reap): the closed-unmerged feed rides
        // additively too — same best-effort contract. gh MIXES merged rows
        // into --state closed; concat_pr_rows keeps CLOSED-state rows only.
        // limit 100 (vs the merged feed's 50): the wedged cars can be days
        // old and every merge since their creation crowds the closed list;
        // the walk's dead-leg stamp remains the card-level backstop.
        let closed_rows = ctx
            .gh_json(&[
                "pr", "list", "--repo", &repo, "--state", "closed", "--limit", "100",
                "--json", "number,title,state,headRefOid,headRefName,updatedAt",
            ])
            .unwrap_or(Value::Array(Vec::new()));
        let payload = concat_pr_rows(&pr_payload(&rows), &merged_rows, &closed_rows);
        // BR#5106: the PR status labels (bridge:merge-ready / bridge:wip) are
        // GitHub WRITES — identity-gated exactly like merge legs (BR#3181,
        // the BR#3516 split): a worker-class credential stamps them from the
        // hub's derived queue; a personally-authed gateway skips LOUDLY.
        // Labels ride the OPEN list only (a merged PR's label is history).
        let mut report = json!({ "repo": repo, "prs": payload });
        if ctx.write_allowed() {
            let (changes, events, errors) = sync_pr_labels(ctx, &repo, &rows);
            for e in &errors {
                log(None, &format!("[labels] {repo}: {e}"));
            }
            if !events.is_empty() {
                report["labels"] = Value::Array(events);
            }
            lines.push(format!(
                "[labels] {repo}: {} label transition(s){}",
                changes,
                if errors.is_empty() { String::new() } else { format!(", {} error(s) — non-fatal", errors.len()) }
            ));
        } else {
            lines.push(format!("[labels] {repo}: will not label PRs — gh is not a worker-class credential (BR#3181/BR#5106); label sync skipped loudly"));
        }
        let res = ctx.mcp("reconcile_report", report)?;
        let line = res.get("line").and_then(|v| v.as_str()).unwrap_or("(no accounting line)");
        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        lines.push(format!("[reconcile] {repo}: {line}{}", if ok { String::new() } else { " — ALARM routed to the sink".to_string() }));
    }
    Ok(lines)
}

/// Pass the `gh pr list` rows through to the hub unchanged (the hub
/// normalizes and drops junk rows) — the daemon never decides what a PR is.
fn pr_payload(rows: &Value) -> Value {
    match rows {
        Value::Array(a) => Value::Array(a.iter().filter(|r| r.is_object()).cloned().collect()),
        _ => Value::Array(Vec::new()),
    }
}

/// BR#6384 — the merge-state classifier for a pr_merged probe (pure —
/// unit-testable). MERGED with a citable mergeCommit is Satisfied (the
/// mergeCommit rides head_sha — for the merge atom the merge IS the awaited
/// fact, so the hub's expected-head law is inert: pr_merged probes carry
/// expected_head NULL by construction); CLOSED without a merge is a
/// negative observation, OPEN still awaits delivery, and inconsistent or
/// unreadable rows remain transient.
fn classify_pr_merge_state(state: &str, merge_commit: &str, url: &str) -> ProbeVerdict {
    match state.to_ascii_uppercase().as_str() {
        "MERGED" => {
            let sha = merge_commit.trim().to_ascii_lowercase();
            let citable = sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit());
            if citable {
                ProbeVerdict::Satisfied {
                    receipt: url.to_string(),
                    head_sha: sha,
                    conclusion: "merged".into(),
                    contexts: Vec::new(),
                }
            } else {
                ProbeVerdict::Transient {
                    error: "PR reads MERGED but carries no citable mergeCommit — no receipt, park stands".into(),
                }
            }
        }
        "CLOSED" if merge_commit.is_empty() => ProbeVerdict::Conclusive {
            error: "PR state CLOSED — unmerged".into(),
            receipt: url.to_string(),
            conclusion: "closed".into(),
        },
        "OPEN" => ProbeVerdict::OpenPr { receipt: url.to_string() },
        _ => ProbeVerdict::Transient { error: format!("PR state {state:?} — not merged yet") },
    }
}

/// BR#6384 — the merged feed is ADDITIVE: the open list stays the source of
/// record and the merged rows append beside it (each carrying state MERGED +
/// mergeCommit), so the hub's observed-merge close sees out-of-band merges
/// without redefining what an open PR is. Junk drops (non-objects, invalid
/// numbers, non-MERGED rows — the daemon never ships garbage it can see),
/// and gh's mergeCommit OBJECT shape flattens to the oid STRING the hub's
/// row contract names. Pure; best-effort by construction — an upstream
/// failure leaves the caller feeding the open feed alone.
fn concat_pr_rows(open: &Value, merged: &Value, closed: &Value) -> Value {
    let mut out: Vec<Value> = match open {
        Value::Array(a) => a.iter().filter(|r| r.is_object()).cloned().collect(),
        _ => Vec::new(),
    };
    if let Value::Array(a) = merged {
        for r in a {
            let number = r.get("number").and_then(|v| v.as_i64()).unwrap_or(0);
            let merged_row = r.is_object()
                && number > 0
                && vstr(r, "state").map(|s| s.eq_ignore_ascii_case("MERGED")).unwrap_or(false);
            if !merged_row {
                continue;
            }
            let mut row = r.clone();
            // gh emits mergeCommit as {"oid": "<sha>"} — flatten to the
            // string the hub's normalizePr contract reads.
            if let Some(oid) = r.pointer("/mergeCommit/oid").and_then(|v| v.as_str()) {
                row["mergeCommit"] = json!(oid);
            }
            out.push(row);
        }
    }
    // BR#22592 (closed-observed reap): the closed-unmerged feed rides
    // ADDITIVELY beside the open+merged lists — the board's own
    // CLOSED-unmerged observation, delivered by the lease-free reconcile
    // pass so the hub's queue reap never waits for a lease-holding walk
    // binary. `gh pr list --state closed` MIXES merged and closed rows
    // (merged PRs are closed on GitHub); this arm keeps CLOSED-state rows
    // only — the MERGED half rides the merged feed above. A CLOSED row
    // carries no mergeCommit; the hub's normalizePr contract writes the
    // gh receipt itself. Best-effort by construction like the merged arm:
    // a gh failure shrinks the report to the open+merged feeds alone.
    if let Value::Array(a) = closed {
        for r in a {
            let number = r.get("number").and_then(|v| v.as_i64()).unwrap_or(0);
            let closed_row = r.is_object()
                && number > 0
                && vstr(r, "state").map(|s| s.eq_ignore_ascii_case("CLOSED")).unwrap_or(false);
            if !closed_row {
                continue;
            }
            out.push(row_clone_without_merge_commit(r));
        }
    }
    Value::Array(out)
}

/// Clone a feed row for the closed arm, guaranteeing no mergeCommit rides a
/// CLOSED-unmerged observation (the MERGED receipt field is meaningless
/// there and must not be laundered into the hub's outcome rows).
fn row_clone_without_merge_commit(r: &Value) -> Value {
    let mut row = r.clone();
    if let Some(obj) = row.as_object_mut() {
        obj.remove("mergeCommit");
    }
    row
}

// ===========================================================================
// BR#5106 — PR status labels (bridge:merge-ready / bridge:wip)
//
// Ray, 2026-10-30: the GitHub PR list view should carry the bridge truth per
// PR. During each reconcile pass every OPEN PR on a lane repo gets exactly
// one label from the bridge:* family: merge-ready when it sits in the lane's
// DERIVED queue (verdict covers the live head, gate-clean — the BR#4068
// "one click from landed" state), wip otherwise (unbound / bounced /
// conflicted / stale verdict / draft). The queue is the hub's verdict — the
// executor never self-certifies; it reads train_status and stamps GitHub
// accordingly (the BR#3516 split: the hub holds no VCS credentials, the
// executor holds no board authority). Transitions ride the reconcile_report
// the pass already sends; the hub audits each as pr_label_synced.
// ===========================================================================

/// The family, fixed colors + descriptions so the list view reads at a
/// glance. Extensible: a new state = a new spec entry + a mapping arm.
const BRIDGE_LABEL_MERGE_READY: (&str, &str, &str) = (
    "bridge:merge-ready",
    "0E8A16",
    "merge train: verdict covers head, gate-clean — one click from landed",
);
const BRIDGE_LABEL_WIP: (&str, &str, &str) = (
    "bridge:wip",
    "FBCA04",
    "merge train: open but not queued (unbound / bounced / conflicted / stale verdict / draft)",
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeLabel {
    MergeReady,
    Wip,
}

impl BridgeLabel {
    fn spec(self) -> (&'static str, &'static str, &'static str) {
        match self {
            BridgeLabel::MergeReady => BRIDGE_LABEL_MERGE_READY,
            BridgeLabel::Wip => BRIDGE_LABEL_WIP,
        }
    }
    fn name(self) -> &'static str {
        self.spec().0
    }
    /// The whole family — the per-repo creation set and the exactly-one
    /// strip-set.
    fn family() -> [&'static str; 2] {
        [BRIDGE_LABEL_MERGE_READY.0, BRIDGE_LABEL_WIP.0]
    }
}

/// Pure state mapping (the labeler's whole decision surface, unit-tested):
/// queued → merge-ready; every other OPEN PR (drafts ALWAYS wip) → wip;
/// anything not open → None (closed/merged PRs are never labeled).
fn desired_bridge_label(state: &str, is_draft: bool, queued: bool) -> Option<BridgeLabel> {
    if !state.eq_ignore_ascii_case("open") {
        return None;
    }
    if is_draft {
        return Some(BridgeLabel::Wip);
    }
    Some(if queued { BridgeLabel::MergeReady } else { BridgeLabel::Wip })
}

/// Pure apply plan: Noop when the desired label is present and no sibling
/// family label is (unchanged = ZERO gh calls — never API-spam); otherwise
/// add the desired label and strip every other family member present
/// (exactly one bridge:* label at a time).
enum LabelAction {
    Noop,
    Apply { add: &'static str, remove: Vec<&'static str> },
}

fn label_action(current: &[String], desired: BridgeLabel) -> LabelAction {
    let wanted = desired.name();
    let has = |n: &str| current.iter().any(|c| c == n);
    let remove: Vec<&'static str> = BridgeLabel::family().into_iter().filter(|n| *n != wanted && has(n)).collect();
    if has(wanted) && remove.is_empty() {
        LabelAction::Noop
    } else {
        LabelAction::Apply { add: wanted, remove }
    }
}

/// The family labels a repo still lacks — created on first use, per repo.
fn missing_bridge_labels(have: &[String]) -> Vec<&'static str> {
    BridgeLabel::family().into_iter().filter(|n| !have.iter().any(|h| h == n)).collect()
}

/// One repo's label sync inside the reconcile pass. Returns (transitions,
/// events for the hub audit, non-fatal error lines). The queue comes from
/// train_status (the hub's derived verdict, BR#4079); if that read fails,
/// NOTHING is labeled — a blind stamp would lie. Per-PR gh failures are
/// logged and skipped: labeling is never fatal to the tick.
fn sync_pr_labels(ctx: &mut Ctx, repo: &str, rows: &Value) -> (usize, Vec<Value>, Vec<String>) {
    let mut events = Vec::new();
    let mut errors = Vec::new();
    let empty: Vec<Value> = Vec::new();
    let rows: &[Value] = rows.as_array().map(|a| a.as_slice()).unwrap_or(&empty);
    let st = match ctx.mcp("train_status", json!({ "repo": repo })) {
        Ok(v) => v,
        Err(e) => return (0, events, vec![format!("train_status failed — no labels applied (a blind stamp would lie): {}", trunc(&e, 200))]),
    };
    let queued: Vec<i64> = st
        .get("lanes")
        .and_then(|v| v.as_array())
        .map(|lanes| {
            lanes
                .iter()
                .filter_map(|l| l.get("queue").and_then(|q| q.as_array()))
                .flatten()
                .filter_map(|c| c.get("pr").and_then(|p| p.as_i64()))
                .filter(|n| *n > 0)
                .collect()
        })
        .unwrap_or_default();
    let is_queued = |n: i64| queued.contains(&n);

    // Repo label inventory — the family is created on first use, per repo.
    let mut have: Vec<String> = match ctx.gh_json(&["label", "list", "--repo", repo, "--limit", "200", "--json", "name"]) {
        Ok(v) => v
            .as_array()
            .map(|a| a.iter().filter_map(|r| r.get("name").and_then(|n| n.as_str()).map(String::from)).collect())
            .unwrap_or_default(),
        Err(e) => return (0, events, vec![format!("gh label list failed — no labels applied: {}", trunc(&e, 200))]),
    };
    for want in missing_bridge_labels(&have) {
        let (name, color, desc) = if want == BRIDGE_LABEL_MERGE_READY.0 {
            BRIDGE_LABEL_MERGE_READY
        } else {
            BRIDGE_LABEL_WIP
        };
        if let Err(e) = ctx.sh("gh", &["label", "create", name, "--repo", repo, "--color", color, "--description", desc]) {
            let e = trunc(&e, 200);
            // another writer may have created it mid-pass — tolerate only that
            if !e.to_ascii_lowercase().contains("already exists") {
                errors.push(format!("label create {name} failed: {e}"));
                continue;
            }
        }
        have.push(name.to_string());
    }

    let mut changes = 0usize;
    for row in rows {
        let n = match row.get("number").and_then(|v| v.as_i64()) {
            Some(n) if n > 0 => n,
            _ => continue,
        };
        let state = vstr(row, "state").unwrap_or("");
        let is_draft = row.get("isDraft").and_then(|v| v.as_bool()).unwrap_or(false);
        let desired = match desired_bridge_label(state, is_draft, is_queued(n)) {
            Some(d) => d,
            None => continue, // not open — skip (the pass lists open only; defensive)
        };
        let current: Vec<String> = row
            .get("labels")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|l| l.get("name").and_then(|x| x.as_str()).map(String::from)).collect())
            .unwrap_or_default();
        let prev: Option<&'static str> = BridgeLabel::family().into_iter().find(|f| current.iter().any(|c| c == f));
        let (add, remove) = match label_action(&current, desired) {
            LabelAction::Noop => continue,
            LabelAction::Apply { add, remove } => (add, remove),
        };
        let pr_num = n.to_string();
        let mut args: Vec<&str> = vec!["pr", "edit", &pr_num, "--repo", repo, "--add-label", add];
        for r in remove {
            args.push("--remove-label");
            args.push(r);
        }
        match ctx.sh("gh", &args) {
            Ok(_) => {
                changes += 1;
                ctx.note(&format!("pr_label_synced {repo}#{n}: {} → {}", prev.unwrap_or("(none)"), add));
                events.push(json!({ "pr": n, "from": prev.map(Value::from).unwrap_or(Value::Null), "to": add }));
                log(None, &format!("[labels] {repo}#{n}: {} → {}", prev.unwrap_or("(none)"), add));
            }
            Err(e) => errors.push(format!("#{n}: label apply failed: {}", trunc(&e, 200))),
        }
    }
    (changes, events, errors)
}

// ===========================================================================
// BR#4658 — the proxy verification probe leg. Non-train typed-await parks
// (run_success / pr_checks_green) had NO machine closer: the hub holds no
// VCS credentials (BR#3516), so its proxy sweep could never verify the gate
// (specimen BR#3621 — the run concluded SUCCESS and the card sat blocked
// ~60h past its exit). The sweep enqueues probes; THIS leg (beside the
// reconcile leg) runs the read-only gh command each probe names and feeds
// the verdict back through proxy_verify. The DAEMON only observes; the HUB
// decides (head law BR#3409, the proxy_verified event, the flip). Every gh
// call here is read-only — the same class as the reconcile leg, never
// identity-gated (BR#3181 gates WRITE legs only).
// ===========================================================================

/// What one probe observation means (pure — unit-testable). The mapping to
/// proxy_verify payloads lives in proxy_probe_pass; this enum is the whole
/// decision surface the executor owns.
#[derive(Debug, PartialEq)]
enum ProbeVerdict {
    /// The gate fired — feed ok=true with the evidence URL.
    /// BR#18328: `contexts` carries the observed check names+states
    /// ("NAME=STATE") so the hub can prove every DECLARED required context
    /// of a durable external-CI wait actually ran and settled; empty for
    /// non-rollup probes (older hubs ignore the extra payload field).
    Satisfied { receipt: String, head_sha: String, conclusion: String, contexts: Vec<String> },
    /// The gate conclusively did NOT fire (run failed/cancelled, checks red)
    /// — feed ok=false conclusive=true; the hub stamps a negative
    /// proxy_verified and the park stands (BR#3409 fail-closed).
    Conclusive { error: String, receipt: String, conclusion: String },
    /// A successful PR read with no terminal outcome. The hub paces another
    /// read without spending the transient failure budget.
    OpenPr { receipt: String },
    /// Nothing decidable yet (gh error, run in flight, checks pending) —
    /// feed ok=false transient; the hub backs off, attempt-capped.
    Transient { error: String },
}

/// gh emits run conclusions uppercase; SUCCESS is the only green. The
/// terminal-failure classes are conclusive (a re-poll will not change them);
/// everything else (empty, in-progress classes) stays transient.
fn classify_run_conclusion(conclusion: &str, url: &str, head_sha: &str) -> ProbeVerdict {
    match conclusion.to_ascii_uppercase().as_str() {
        "SUCCESS" => ProbeVerdict::Satisfied {
            receipt: url.to_string(),
            head_sha: head_sha.to_string(),
            conclusion: "success".into(),
            contexts: Vec::new(),
        },
        "FAILURE" | "CANCELLED" | "TIMED_OUT" | "STARTUP_FAILURE" | "ACTION_REQUIRED" => ProbeVerdict::Conclusive {
            error: format!("run concluded {conclusion}"),
            receipt: url.to_string(),
            conclusion: conclusion.to_ascii_lowercase(),
        },
        _ => ProbeVerdict::Transient { error: format!("run not concluded yet (conclusion {conclusion:?})") },
    }
}

/// The newer_than form: "a run NEWER than <id> concluded success" — scan the
/// run list (newest first) for any qualifying row; none yet = transient (a
/// future run may still satisfy; one failed newer run does not falsify).
fn classify_run_list(rows: &[Value], newer_than: &str) -> ProbeVerdict {
    let floor: u64 = newer_than.parse().unwrap_or(0);
    for r in rows {
        let id = r.get("databaseId").and_then(|v| v.as_u64()).unwrap_or(0);
        let conclusion = r.get("conclusion").and_then(|v| v.as_str()).unwrap_or("");
        if id > floor && conclusion.eq_ignore_ascii_case("success") {
            return ProbeVerdict::Satisfied {
                receipt: r.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                head_sha: r.get("headSha").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                conclusion: "success".into(),
                contexts: Vec::new(),
            };
        }
    }
    ProbeVerdict::Transient { error: format!("no successful run newer than {newer_than} yet") }
}

/// GitHub's PR rollup reports checks on the current head. Apply the same
/// external-check exemptions as the train and require at least one observed
/// non-exempt check before accepting the recovery prerequisite.
fn classify_rollup(rollup: &[Value], url: &str, head_sha: &str) -> ProbeVerdict {
    let mut failed: Vec<String> = Vec::new();
    let mut external: Vec<String> = Vec::new();
    // BR#18328: every observed check name+state, exempt entries included —
    // the hub proves its declared required contexts against this list.
    let mut observed: Vec<String> = Vec::new();
    let mut pending = 0usize;
    let mut applicable = 0usize;
    for e in rollup {
        let state = ["conclusion", "state", "status"]
            .iter()
            .filter_map(|field| vstr(e, field))
            .find(|state| !state.is_empty())
            .unwrap_or("unknown")
            .to_ascii_uppercase();
        let name = vstr(e, "name").or_else(|| vstr(e, "context")).unwrap_or("?");
        observed.push(format!("{name}={state}"));
        if crate::train_gate::is_exempt_check_name(name) {
            if !matches!(state.as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED") {
                external.push(format!("{name}={state}"));
            }
            continue;
        }
        applicable += 1;
        match state.as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "STARTUP_FAILURE" | "ACTION_REQUIRED" => {
                failed.push(format!("{name}={state}"));
            }
            _ => pending += 1,
        }
    }
    if applicable == 0 {
        return ProbeVerdict::Transient { error: "no non-exempt checks reported on the PR yet".into() };
    }
    if let Some(first) = failed.first() {
        let more = if failed.len() > 1 { format!(" (+{} more)", failed.len() - 1) } else { String::new() };
        return ProbeVerdict::Conclusive {
            error: format!("checks failing: {first}{more}"),
            receipt: url.to_string(),
            conclusion: "failing".into(),
        };
    }
    if pending > 0 {
        return ProbeVerdict::Transient { error: format!("checks pending ({pending} of {applicable} not concluded)") };
    }
    if let Some(first) = external.first() {
        // green-modulo-externals: satisfied, and the verdict NAMES what was
        // exempted (BR#6568 — the atom passes, the receipt still speaks)
        let more = if external.len() > 1 { format!(" (+{} more)", external.len() - 1) } else { String::new() };
        return ProbeVerdict::Satisfied {
            receipt: url.to_string(),
            head_sha: head_sha.to_string(),
            conclusion: format!("checks green (exempt external: {first}{more})"),
            contexts: observed,
        };
    }
    ProbeVerdict::Satisfied { receipt: url.to_string(), head_sha: head_sha.to_string(), conclusion: "checks green".into(), contexts: observed }
}

/// Run the read-only gh observation for one probe — the only GitHub I/O on
/// this leg. gh errors surface as Err → reported transient (the hub backs
/// off; nothing here ever fabricates a verdict).
fn observe_probe(ctx: &Ctx, repo: &str, kind: &str, p: &Value) -> Result<ProbeVerdict, String> {
    match kind {
        "run_success" => {
            if let Some(run_id) = vstr(p, "run_id").filter(|s| !s.is_empty()) {
                let v = ctx.gh_json(&["run", "view", run_id, "--repo", repo, "--json", "conclusion,headSha,url"])?;
                Ok(classify_run_conclusion(
                    vstr(&v, "conclusion").unwrap_or(""),
                    vstr(&v, "url").unwrap_or(""),
                    vstr(&v, "headSha").unwrap_or(""),
                ))
            } else if let Some(newer) = vstr(p, "newer_than").filter(|s| !s.is_empty()) {
                let v = ctx.gh_json(&["run", "list", "--repo", repo, "--limit", "30", "--json", "databaseId,conclusion,headSha,url"])?;
                let rows = v.as_array().cloned().unwrap_or_default();
                Ok(classify_run_list(&rows, newer))
            } else {
                Ok(ProbeVerdict::Transient { error: "probe names neither run_id nor newer_than".into() })
            }
        }
        "pr_checks_green" => {
            let pr = p.get("pr").and_then(|v| v.as_i64()).unwrap_or(0);
            if pr <= 0 {
                return Ok(ProbeVerdict::Transient { error: "probe carries no PR number".into() });
            }
            let v = ctx.gh_json(&["pr", "view", &pr.to_string(), "--repo", repo, "--json", "headRefOid,statusCheckRollup,url"])?;
            let rollup = v.get("statusCheckRollup").and_then(|x| x.as_array()).cloned().unwrap_or_default();
            Ok(classify_rollup(
                &rollup,
                vstr(&v, "url").unwrap_or(""),
                vstr(&v, "headRefOid").unwrap_or(""),
            ))
        }
        "pr_merged" => {
            // BR#6384: the merge atom is probe-backed — gh pr view answers
            // state + mergeCommit with one read-only call; the classifier
            // maps it (Satisfied rides the mergeCommit as the head receipt).
            let pr = p.get("pr").and_then(|v| v.as_i64()).unwrap_or(0);
            if pr <= 0 {
                return Ok(ProbeVerdict::Transient { error: "probe carries no PR number".into() });
            }
            let v = ctx.gh_json(&["pr", "view", &pr.to_string(), "--repo", repo, "--json", "state,mergeCommit,url"])?;
            Ok(classify_pr_merge_state(
                vstr(&v, "state").unwrap_or(""),
                v.get("mergeCommit").and_then(|m| m.get("oid")).and_then(|o| o.as_str()).unwrap_or(""),
                vstr(&v, "url").unwrap_or(""),
            ))
        }
        other => Ok(ProbeVerdict::Transient { error: format!("unknown probe kind {other}") }),
    }
}

/// Map one probe observation to its proxy_verify payload (pure — the report
/// contract in one place). An Err observation maps to a transient report.
fn probe_report_body(key: &str, observed: Result<ProbeVerdict, String>) -> Value {
    let mut body = json!({ "key": key });
    match observed {
        Ok(ProbeVerdict::Satisfied { receipt, head_sha, conclusion, contexts }) => {
            body["ok"] = json!(true);
            body["receipt"] = json!(receipt);
            body["head_sha"] = json!(head_sha);
            body["conclusion"] = json!(conclusion);
            // BR#18328 — the observed check names+states; the hub proves a
            // durable external wait's declared contexts against this list.
            if !contexts.is_empty() {
                body["contexts"] = json!(contexts);
            }
            // BR#25054 — a merged pr_merged verdict rides the mergeCommit as
            // head_sha (BR#6384: the merge IS the awaited fact); cite it as
            // merge_sha too so the hub's delivery_pr_outcomes row carries the
            // merge half first-hand instead of leaving it NULL for the walk
            // or reconcile cycle (older hubs ignore the extra field, same
            // as contexts above).
            if conclusion == "merged" {
                body["merge_sha"] = json!(head_sha);
            }
        }
        Ok(ProbeVerdict::Conclusive { error, receipt, conclusion }) => {
            body["ok"] = json!(false);
            body["conclusive"] = json!(true);
            body["error"] = json!(error);
            body["receipt"] = json!(receipt);
            body["conclusion"] = json!(conclusion);
        }
        Ok(ProbeVerdict::OpenPr { receipt }) => {
            body["ok"] = json!(false);
            body["receipt"] = json!(receipt);
            body["conclusion"] = json!("open");
            // A hub from before BR#17771 understands the old error shape.
            body["error"] = json!("PR state \"OPEN\" — not merged yet");
        }
        Ok(ProbeVerdict::Transient { error }) => {
            body["ok"] = json!(false);
            body["error"] = json!(error);
        }
        Err(e) => {
            body["ok"] = json!(false);
            body["error"] = json!(trunc(&e, 300));
        }
    }
    body
}

/// One probe pass: poll the hub's queue, observe each probe first-hand, feed
/// the verdict back. Errors NEVER fabricate satisfaction — a gh failure is
/// reported transient and the hub retries on its own backoff.
fn proxy_probe_pass(ctx: &mut Ctx) -> Result<Vec<String>, String> {
    let res = ctx.mcp("proxy_probes", json!({}))?;
    let probes = res.get("probes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut lines = Vec::new();
    for p in &probes {
        let key = vstr(p, "key").unwrap_or("").to_string();
        let repo = vstr(p, "repo").unwrap_or("").to_string();
        let kind = vstr(p, "kind").unwrap_or("").to_string();
        if key.is_empty() || repo.is_empty() {
            continue;
        }
        let body = probe_report_body(&key, observe_probe(ctx, &repo, &kind, p));
        match ctx.mcp("proxy_verify", body) {
            Ok(rep) => {
                let verdict = rep.get("verdict").and_then(|v| v.as_str()).unwrap_or("?");
                lines.push(format!("[probe] {key}: {verdict}"));
            }
            Err(e) => {
                // the hub kept the probe (it is still ours to report next
                // tick) — log, never fabricate, never retry in-pass
                log(Some(&key), &format!("proxy_verify refused (hub retains the probe): {}", trunc(&e, 200)));
            }
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    #[test]
    fn effective_branch_rules_override_repo_merge_flags() {
        let repo = json!({"allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": true});
        // Exact live #2513 incident: repo flags all true; the effective
        // ruleset permits only squash/rebase and enforces linear history.
        let rules = json!([
            {"type": "pull_request", "parameters": {"allowed_merge_methods": ["squash", "rebase"]}},
            {"type": "required_linear_history"}
        ]);
        assert_eq!(policy_merge_methods(&repo, &rules, "merge").unwrap(), vec![MergeMethod::Squash, MergeMethod::Rebase]);
        assert_eq!(policy_merge_methods(&repo, &rules, "rebase").unwrap()[0], MergeMethod::Rebase);
        assert_eq!(policy_merge_methods(&repo, &json!([]), "merge").unwrap()[0], MergeMethod::Merge);
        // Every applicable rule intersects; policy never widens another rule.
        let rules = json!([
            {"type": "pull_request", "parameters": {"allowed_merge_methods": ["merge"]}},
            {"type": "required_linear_history"}
        ]);
        assert!(policy_merge_methods(&repo, &rules, "merge").is_err());
        assert!(policy_merge_methods(&repo, &json!({"message": "Forbidden"}), "merge").is_err());
        assert!(policy_merge_methods(&json!({}), &json!([]), "merge").is_err());
        let repo = json!({"allow_merge_commit": false, "allow_squash_merge": false, "allow_rebase_merge": true});
        assert_eq!(policy_merge_methods(&repo, &json!([]), "squash").unwrap(), vec![MergeMethod::Rebase]);
    }
    use super::*;
    use std::collections::VecDeque;
    use std::io::{Read, Write as IoWrite};
    use std::sync::Mutex;

    // ---- BR#5376: the batch-stall tracker + merge-method fallback laws ----

    const T0: u64 = 1_790_000_000_000;

    fn stall(threshold: u32) -> (Vec<i64>, bool, u32) {
        (vec![2679, 2676, 2432], true, threshold)
    }

    #[test]
    fn stall_never_starts_without_a_batch_br5376_br23699() {
        let (batch, _attempted, th) = stall(3);
        // no batch → idle, never stalled
        assert_eq!(stall_next(None, &[], 0, "", T0, th).0, None);
        // any landing resets (or never starts) the episode — progress is the
        // anti-alarm
        let (next, fire) = stall_next(None, &batch, 1, "", T0, th);
        assert_eq!(next, None);
        assert!(!fire);
    }

    #[test]
    fn stall_counts_the_silent_all_deferred_arm_br23699() {
        // BR#23699 receipt: a non-empty batch where every member DEFERRED
        // before any gh attempt (stacked/retargeted base, closed PR, moved
        // head) reads as a land-0 tick — the 2026-11-29 superpositional@main
        // starvation counted these as idle for 705 minutes.
        let (batch, _attempted, th) = stall(3);
        let reason = "PR #4190 targets fix/overlay-wire-phase2a, not main (stacked/retargeted base) — land its parent PR, then retarget";
        let (s1, f1) = stall_next(None, &batch, 0, reason, T0, th);
        let s1 = s1.unwrap();
        assert!(!f1);
        assert_eq!(s1.ticks, 1);
        assert_eq!(s1.last_error, reason);
        let (s2, f2) = stall_next(Some(&s1), &batch, 0, reason, T0 + 45_000, th);
        assert!(!f2);
        let (s3, f3) = stall_next(Some(&s2.unwrap()), &batch, 0, reason, T0 + 90_000, th);
        assert!(f3, "threshold crossing fires on the silent arm too");
        assert!(s3.unwrap().fired);
    }

    #[test]
    fn stall_accumulates_and_fires_exactly_once_per_episode_br5376() {
        let (batch, _attempted, th) = stall(3);
        let (s1, f1) = stall_next(None, &batch, 0, "refused: not allowed", T0, th);
        let s1 = s1.unwrap();
        assert!(!f1);
        assert_eq!(s1.ticks, 1);
        assert_eq!(s1.since_ms, T0);
        assert_eq!(s1.last_error, "refused: not allowed");
        let (s2, f2) = stall_next(Some(&s1), &batch, 0, "refused: not allowed", T0 + 45_000, th);
        let s2 = s2.unwrap();
        assert!(!f2);
        assert_eq!(s2.ticks, 2);
        assert_eq!(s2.since_ms, T0, "episode start never re-inits");
        let (s3, f3) = stall_next(Some(&s2), &batch, 0, "refused: not allowed", T0 + 90_000, th);
        let s3 = s3.unwrap();
        assert!(f3, "threshold crossing fires");
        assert!(s3.fired, "the episode remembers its own alarm");
        // a REPEAT crossing never re-fires — one event per episode
        let (_s4, f4) = stall_next(Some(&s3), &batch, 0, "refused: not allowed", T0 + 135_000, th);
        assert!(!f4);
    }

    #[test]
    fn stall_resets_the_moment_anything_lands_br5376() {
        let (batch, _attempted, th) = stall(3);
        let (s1, _) = stall_next(None, &batch, 0, "e", T0, th);
        let s1 = s1.unwrap();
        let (s2, f2) = stall_next(Some(&s1), &batch, 2, "e", T0 + 45_000, th);
        assert_eq!(s2, None, "a landed prefix settles the episode");
        assert!(!f2);
    }

    // ---- BR#5633: the awaiting-park sweep decision (bridge#364) ----

    fn open_pr_at(head: &str) -> Value {
        json!({ "state": "OPEN", "headRefOid": head, "mergeable": true, "mergeStateStatus": "CLEAN" })
    }

    const SWEEP_HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// The covered-head case: an OPEN parked card with no prior sweep stamp
    /// (or a stamp from a DIFFERENT head) is re-asserted through the audited
    /// bounce path — the hub then re-queues it (verdict covers the live
    /// head) or bounces it to impl for a fresh verify. Either way the park
    /// has its machine exit.
    #[test]
    fn awaiting_sweep_reasserts_an_open_card_br5633() {
        let a = awaiting_sweep_action("BR#1", 2518, Ok(&open_pr_at(SWEEP_HEAD)), None);
        assert_eq!(a, SweepAction::Reassert { task: "BR#1".into(), pr: 2518, head_sha: SWEEP_HEAD.into() });
        // a stamp at a DIFFERENT head never rate-limits — live facts moved
        let stamp = json!({ "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "outcome": "awaiting_park", "at": T0 });
        let a = awaiting_sweep_action("BR#1", 2518, Ok(&open_pr_at(SWEEP_HEAD)), Some(&stamp));
        assert!(matches!(a, SweepAction::Reassert { .. }));
    }

    /// The pr-closed case: MERGED/CLOSED PRs are skipped entirely — the
    /// landed/close path owns those cards; the sweep never speaks for them.
    #[test]
    fn awaiting_sweep_skips_non_open_prs_br5633() {
        for state in ["MERGED", "CLOSED"] {
            let facts = json!({ "state": state, "headRefOid": SWEEP_HEAD });
            let a = awaiting_sweep_action("BR#1", 2518, Ok(&facts), None);
            assert!(matches!(a, SweepAction::Skip { why, .. } if why.contains("landed/close")), "{state} must skip to the landed/close path");
        }
    }

    /// The unchanged-human-leg case: a card the hub re-parked (awaiting_park
    /// outcome) at the SAME head is rate-limited — one event per
    /// (card, head), never one per tick. Any other outcome at the same head
    /// re-asserts (the card should have LEFT the awaiting set; if it did
    /// not, it must not strand).
    #[test]
    fn awaiting_sweep_rate_limits_the_settled_human_leg_park_br5633() {
        let stamp = json!({ "head": SWEEP_HEAD, "outcome": "awaiting_park", "at": T0 });
        let a = awaiting_sweep_action("BR#1", 2518, Ok(&open_pr_at(SWEEP_HEAD)), Some(&stamp));
        assert!(matches!(a, SweepAction::Skip { why, .. } if why.contains("rate-limited")));
        for outcome in ["machine_requeue", "impl_bounce"] {
            let stamp = json!({ "head": SWEEP_HEAD, "outcome": outcome, "at": T0 });
            let a = awaiting_sweep_action("BR#1", 2518, Ok(&open_pr_at(SWEEP_HEAD)), Some(&stamp));
            assert!(matches!(a, SweepAction::Reassert { .. }), "{outcome} at an unchanged head must re-assert, not strand");
        }
    }

    /// Unreadable live facts and headless OPEN PRs fail closed: skip with no
    /// stamp, retry next tick — the sweep never asserts a head it did not
    /// read.
    #[test]
    fn awaiting_sweep_fails_closed_on_unreadable_facts_br5633() {
        let a = awaiting_sweep_action("BR#1", 2518, Err("gh: connection reset"), None);
        assert!(matches!(a, SweepAction::Skip { why, .. } if why.contains("retry next tick")));
        let headless = json!({ "state": "OPEN", "headRefOid": "" });
        let a = awaiting_sweep_action("BR#1", 2518, Ok(&headless), None);
        assert!(matches!(a, SweepAction::Skip { why, .. } if why.contains("fail closed")));
    }

    /// The wire contract: the sweep's bounce event mirrors the executor's
    /// real coverage-bounce shape, and its reason carries NONE of the
    /// human-leg vocabulary (the hub classifies a re-asserted park on the
    /// card's STORED defect/conflict files — a marker that named a human leg
    /// would strand every machine-lapsed park back into the park).
    #[test]
    fn awaiting_sweep_bounce_event_mirrors_the_real_coverage_bounce_br5633() {
        let ev = awaiting_sweep_bounce_event("state-vector/superpositional", "main", "BR#4711", 2518, SWEEP_HEAD);
        assert_eq!(ev.get("kind").and_then(|v| v.as_str()), Some("bounced"));
        assert_eq!(ev.get("bounce_kind").and_then(|v| v.as_str()), Some("coverage"));
        assert_eq!(ev.get("task_id").and_then(|v| v.as_str()), Some("BR#4711"));
        assert_eq!(ev.get("pr").and_then(|v| v.as_i64()), Some(2518));
        assert_eq!(ev.get("head_sha").and_then(|v| v.as_str()), Some(SWEEP_HEAD));
        assert_eq!(ev.get("repo").and_then(|v| v.as_str()), Some("state-vector/superpositional"));
        assert_eq!(ev.get("base").and_then(|v| v.as_str()), Some("main"));
        let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        assert!(reason.to_lowercase().contains("awaiting sweep"), "the reason must carry the sweep marker the hub restores on");
        for banned in ["dismiss", "review", "approval", "signing environment", "key unavailable", "NO_USER", "conflict"] {
            assert!(!reason.to_lowercase().contains(&banned.to_lowercase()), "reason must not carry human-leg vocabulary: {banned}");
        }
    }

    #[test]
    fn merge_method_refusal_matches_githubs_exact_class_br5376() {
        // the 2026-10-30 → 11-01 sp outage text, verbatim from the executor log
        assert!(is_merge_method_refusal("GraphQL: Merge commits are not allowed on this repository. (mergePullRequest)"));
        assert!(is_merge_method_refusal("Squash merges are not allowed on this repository."));
        assert!(is_merge_method_refusal("Rebase merges are not allowed on this repository."));
        // BR#6673: the ruleset-era REST/gh refusal — ruleset 24656303 pins
        // allowed_merge_methods to squash+rebase (no bypass), so every
        // `gh pr merge --merge` attempt is refused with exactly this text
        assert!(is_merge_method_refusal(
            "Pull request state-vector/superpositional#2513 is not mergeable: the base branch policy prohibits the merge."
        ));
        // a PR defect or a permission refusal is NOT a method mismatch
        assert!(!is_merge_method_refusal("gh: permission denied"));
        assert!(!is_merge_method_refusal("Pull request is not up to date"));
        assert!(!is_merge_method_refusal(""));
    }

    #[test]
    fn refused_method_parse_and_fallback_order_br5376() {
        assert_eq!(refused_merge_method("GraphQL: Merge commits are not allowed on this repository. (mergePullRequest)"), Some("merge"));
        assert_eq!(refused_merge_method("Squash merges are not allowed on this repository."), Some("squash"));
        assert_eq!(refused_merge_method("gh: something else"), None);
        // BR#6673: the ruleset-era text names NO method — None is correct
        assert_eq!(
            refused_merge_method(
                "Pull request state-vector/superpositional#2513 is not mergeable: the base branch policy prohibits the merge."
            ),
            None
        );
        // sp class: configured merge refused → squash first (Ray's law), then rebase
        assert_eq!(
            merge_fallback_candidates("merge", Some("merge"), true),
            vec!["squash".to_string(), "rebase".to_string()]
        );
        // BR#6673 ruleset-era shape: the refusal names no method (None) but
        // the PRIMARY attempt was refused, so the configured method is still
        // skipped — squash first, then rebase (the standing sp landing shape)
        assert_eq!(
            merge_fallback_candidates("merge", None, true),
            vec!["squash".to_string(), "rebase".to_string()]
        );
        // a squash-configured lane refused squash → rebase, then merge
        assert_eq!(
            merge_fallback_candidates("squash", Some("squash"), true),
            vec!["rebase".to_string(), "merge".to_string()]
        );
        // the just-refused method never re-tries even when the primary
        // refusal came from a remembered sub-method
        assert_eq!(
            merge_fallback_candidates("merge", Some("squash"), false),
            vec!["rebase".to_string(), "merge".to_string()]
        );
    }

    #[test]
    fn method_flag_covers_all_three() {
        assert_eq!(method_flag_for("squash"), "--squash");
        assert_eq!(method_flag_for("rebase"), "--rebase");
        assert_eq!(method_flag_for("merge"), "--merge");
    }

    // ---- BR#5623: paginated check-run read — the base-green gate must see
    // past GitHub's default 30-entry page 1 ----

    fn filler_run(i: usize) -> Value {
        json!({
            "id": 1_000_000 + i as i64,
            "name": format!("Product surface canary (dev) #{i}"),
            "status": "completed",
            "conclusion": "success",
            "html_url": format!("https://github.example/run/{i}"),
        })
    }

    fn required_run(name: &str, id: i64) -> Value {
        json!({
            "id": id,
            "name": name,
            "status": "completed",
            "conclusion": "success",
            "html_url": format!("https://github.example/run/{id}"),
        })
    }

    const LANE_REQUIRED: [&str; 4] = [
        "deploy / Deploy to dev",
        "post-deploy / Post-Deploy Smoke",
        "post-deploy / DNS chain (front doors)",
        "post-deploy / Lodestar Storage Health",
    ];

    #[test]
    fn check_runs_pagination_finds_required_runs_past_page_one_br5623() {
        // The 2026-11-02 lane-death shape: a frozen tip with 100 scheduled
        // runs newer than the four lane-required deploy runs — page 1 (even
        // at per_page=100) holds only filler, the required runs live on
        // page 2. The old single-page read classified this exact shape as
        // verdict "empty" and blocked the lane for 10.6h.
        let page1: Vec<Value> = (0..100).map(filler_run).collect();
        let page2: Vec<Value> = LANE_REQUIRED
            .iter()
            .enumerate()
            .map(|(i, name)| required_run(name, 2_000_000 + i as i64))
            .collect();
        let runs = check_runs_from_pages(&[Some(page1), Some(page2)]);
        assert_eq!(runs.len(), 104, "both pages accumulated");
        let required: Vec<String> = LANE_REQUIRED.iter().map(|s| s.to_string()).collect();
        assert_eq!(classify_base_check_runs(&runs, &required).verdict, MainVerdict::Green);
    }

    #[test]
    fn retry_routes_workflow_and_job_ids_without_guessing_namespaces() {
        let workflows = workflow_startup_failures(&[json!({ "id": 41734497120i64, "workflow_id": 90,
            "run_attempt": 1, "name": "Deploy Health Branch Gate", "conclusion": "startup_failure", "status": "completed" })]);
        assert_eq!(check_retry_target("o/r", &workflows[0]).unwrap().endpoint("o/r"),
            "repos/o/r/actions/runs/41734497120/rerun");
        let checks = check_runs_from_pages(&[Some(vec![json!({ "id": 100, "name": "Deploy health (merge gate)",
            "check_suite": { "id": 3 }, "app": { "id": 1 }, "conclusion": "failure",
            "html_url": "https://github.com/o/r/actions/runs/200/job/300" })])]);
        assert_eq!(check_retry_target("o/r", &checks[0]).unwrap(), CheckRetryTarget::ActionsJob { id: 300 });
        assert!(check_retry_target("other/repo", &checks[0]).is_err());
        let untyped = check_runs_from_pages(&[Some(vec![json!({ "id": 41734497120i64, "name": "Gate", "conclusion": "failure" })])]);
        assert!(check_retry_target("o/r", &untyped[0]).is_err());
    }

    /// BR#9268: the dispatch aim is producer-typed. The live SP #3057 head
    /// shape: a native job and a GITHUB-ACTIONS-app published report share
    /// name/app/suite; only the URL shape separates them. The published
    /// shell is never rerequested (it re-executes nothing), an unclassified
    /// URL is never dispatched on a guess, and a third-party app's report
    /// still honors `check_run.rerequested`.
    #[test]
    fn retry_dispatch_aim_is_producer_typed_br9268() {
        let checks = check_runs_from_pages(&[Some(vec![
            json!({ "id": 128984021963i64, "name": "Deploy health (merge gate)", "check_suite": { "id": 115286627637i64 },
                "app": { "id": 15368 }, "conclusion": "failure",
                "html_url": "https://github.com/state-vector/superpositional/actions/runs/42563228107/job/128984021963" }),
            json!({ "id": 129034449798i64, "name": "Deploy health (merge gate)", "check_suite": { "id": 115286627637i64 },
                "app": { "id": 15368 }, "conclusion": "failure",
                "html_url": "https://github.com/state-vector/superpositional/runs/129034449798" }),
            json!({ "id": 129050000001i64, "name": "Superpositional", "check_suite": { "id": 115286699999i64 },
                "app": { "id": 9 }, "conclusion": "failure",
                "html_url": "https://github.com/state-vector/superpositional/runs/129050000001" }),
        ])]);
        assert_eq!(check_retry_target("state-vector/superpositional", &checks[0]).unwrap(),
            CheckRetryTarget::ActionsJob { id: 128984021963 });
        // The Actions app's published report: refuse — a report re-executes nothing.
        let err = check_retry_target("state-vector/superpositional", &checks[1]).unwrap_err();
        assert!(err.contains("report"), "refusal names the report: {err}");
        // A third-party app's published check run honors rerequested.
        assert_eq!(check_retry_target("state-vector/superpositional", &checks[2]).unwrap(),
            CheckRetryTarget::CheckRun { id: 129050000001 });
        // Unclassified URL: fail-closed, never dispatch on a guess.
        let unclass = check_runs_from_pages(&[Some(vec![json!({ "id": 130000000001i64, "name": "Deploy health (merge gate)",
            "check_suite": { "id": 3 }, "app": { "id": 15368 }, "conclusion": "failure", "html_url": "https://gitlab.com/x/y" })])]);
        let err = check_retry_target("state-vector/superpositional", &unclass[0]).unwrap_err();
        assert!(err.contains("fail-closed"), "refusal names fail-closed: {err}");
        // A native job observation stripped of its URL cannot be aimed — fail-closed.
        let no_url = check_runs_from_pages(&[Some(vec![json!({ "id": 130000000002i64, "name": "Deploy health (merge gate)",
            "check_suite": { "id": 3 }, "app": { "id": 15368 }, "conclusion": "failure" })])]);
        let err = check_retry_target("state-vector/superpositional", &no_url[0]).unwrap_err();
        assert!(err.contains("fail-closed"), "missing native URL refuses: {err}");
    }

    /// BR#9268: the reader derives the producer class from the provider URL
    /// shape at read time, so every downstream identity separates the live
    /// #3057 collision pair (same name, app 15368, suite).
    #[test]
    fn check_runs_reader_derives_producer_br9268() {
        let runs = check_runs_from_pages(&[Some(vec![
            json!({ "id": 128984021963i64, "name": "Deploy health (merge gate)", "check_suite": { "id": 115286627637i64 },
                "app": { "id": 15368 }, "conclusion": "failure",
                "html_url": "https://github.com/state-vector/superpositional/actions/runs/42563228107/job/128984021963" }),
            json!({ "id": 129034449798i64, "name": "Deploy health (merge gate)", "check_suite": { "id": 115286627637i64 },
                "app": { "id": 15368 }, "conclusion": "failure",
                "html_url": "https://github.com/state-vector/superpositional/runs/129034449798" }),
        ])]);
        assert_eq!(runs.len(), 2);
        assert!(matches!(runs[0].source, crate::train_gate::CheckSource::CheckRun { producer: crate::train_gate::CheckRunProducer::ActionsJob, .. }));
        assert!(matches!(runs[1].source, crate::train_gate::CheckSource::CheckRun { producer: crate::train_gate::CheckRunProducer::Published, .. }));
        // The reader's classification keeps the two obligations distinct:
        // each red judges its own class (both red here — the live sweep shape).
        let verdict = crate::train_gate::classify_head_checks(&runs);
        assert_eq!(verdict.verdict, MainVerdict::Red);
        assert_eq!(verdict.red.len(), 2, "native and published reds are independent obligations");
    }

    #[test]
    fn check_runs_fail_closed_on_a_failed_page_br5623() {
        // A None page (gh/parse failure) yields an EMPTY vec — never a
        // partial read. Downstream classifies empty as an "empty" verdict
        // and blocks the lane: the fail-closed direction is unchanged.
        let page1: Vec<Value> = (0..100).map(filler_run).collect();
        assert!(check_runs_from_pages(&[Some(page1), None]).is_empty());
        assert!(check_runs_from_pages(&[None]).is_empty());
        assert!(check_runs_from_pages(&[]).is_empty());
    }

    #[test]
    fn workflow_startup_failure_surfaces_red_on_base_and_pr_head_br6142() {
        // 2026-11-04 incident (BR#6142): PR #2707 added `actions: read` to
        // reusable deploy.yml without granting it on caller workflows. GitHub
        // Actions failed `PR` (on PR #2707) and `Deploy Dev` (on main 66c506a99)
        // with `conclusion: "startup_failure"` in `/actions/runs` and created
        // ZERO job entries in `/commits/{sha}/check-runs`.
        let wf_runs = vec![
            json!({
                "id": 41783432309i64,
                "name": "Deploy Dev",
                "status": "completed",
                "conclusion": "startup_failure",
                "html_url": "https://github.com/state-vector/superpositional/actions/runs/41783432309",
            }),
            // A workflow whose older startup_failure was superseded by a newer success must NOT report red
            json!({
                "id": 100i64,
                "name": "Deploy Health Branch Gate",
                "status": "completed",
                "conclusion": "startup_failure",
                "html_url": "https://github.com/state-vector/superpositional/actions/runs/100",
            }),
            json!({
                "id": 200i64,
                "name": "Deploy Health Branch Gate",
                "status": "completed",
                "conclusion": "success",
                "html_url": "https://github.com/state-vector/superpositional/actions/runs/200",
            }),
        ];
        let sf = workflow_startup_failures(&wf_runs);
        assert_eq!(sf.len(), 1);
        assert_eq!(sf[0].name, "Deploy Dev");
        assert_eq!(sf[0].conclusion.as_deref(), Some("startup_failure"));

        let mut base_runs = check_runs_from_pages(&[Some(vec![filler_run(1)])]);
        base_runs.extend(sf);
        let required: Vec<String> = LANE_REQUIRED.iter().map(|s| s.to_string()).collect();
        let base_verdict = classify_base_check_runs(&base_runs, &required);
        assert_eq!(base_verdict.verdict, MainVerdict::Red);
        assert_eq!(base_verdict.red.len(), 1);
        assert_eq!(base_verdict.red[0].name, "Deploy Dev");
        assert_eq!(base_verdict.red[0].conclusion, "startup_failure");
    }

    // ---- BR#5911 (F2): the self-heal stall fact — "classified fixable,
    // dispatched 0" is a loud contradiction, never a quiet no-op ----

    #[test]
    fn self_heal_stall_fact_fires_when_dispatched_zero_with_failures_br5911() {
        // gh rerun failed on every resolved run: the 5h no-op loop shape on
        // PR #2707 — classified healable, dispatched nothing, logged
        // success-shaped lines. The fact names the failure verbatim.
        let f = self_heal_stall_fact(2, 0, Some("gh: HttpError 403 — resource not accessible"));
        let f = f.expect("stalled: reds>=1, dispatched 0");
        assert_eq!(f["reds"], json!(2));
        assert_eq!(f["dispatched"], json!(0));
        assert_eq!(f["error"], json!("gh: HttpError 403 — resource not accessible"));
    }

    #[test]
    fn self_heal_stall_fact_fires_when_no_run_ids_resolved_br5911() {
        // The "resolves no run ids" cause: dispatch set empty against a red
        // verdict — still dispatched 0, still a contradiction, fact fires
        // with the no-ids error.
        let f = self_heal_stall_fact(0, 0, None).expect("stalled: no ids resolved, dispatched 0");
        assert_eq!(f["reds"], json!(0));
        assert_eq!(f["error"], json!("(no run resolved — dispatch set was empty against a red verdict)"));
    }

    #[test]
    fn self_heal_stall_fact_absent_when_dispatch_succeeded_br5911() {
        // Healthy and partial dispatches never stamp — partial failures ride
        // the normal log line's error suffix, and post-F1 the dispatch set
        // holds at most one run per check name, so a partial dispatch still
        // settles every name it re-requested; the missed name re-fires
        // RerunGate next tick (retry, not silence).
        assert!(self_heal_stall_fact(2, 2, None).is_none());
        assert!(self_heal_stall_fact(2, 1, Some("one job rerun failed")).is_none());
    }

    // ---- pure helpers: the identity law and its plumbing (BR#4104) ----

    #[test]
    fn identity_law_worker_class_by_allowlist() {
        let workers = vec!["detached-cody".to_string()];
        assert_eq!(classify_login("detached-cody", &workers), IdentityClass::Worker("detached-cody".into()));
        assert_eq!(classify_login("Detached-Cody", &workers), IdentityClass::Worker("Detached-Cody".into()));
        assert_eq!(classify_login("rayh", &workers), IdentityClass::Personal("rayh".into()));
        assert_eq!(classify_login("", &workers), IdentityClass::Unknown("".into()));
        assert_eq!(classify_login("  ", &workers), IdentityClass::Unknown("".into()));
    }

    #[test]
    fn identity_law_empty_allowlist_never_grants_writes() {
        // An empty allowlist classifies EVERY login personal — the law cannot
        // be bypassed by unsetting the env (BR#3181: merge as worker or not).
        let workers: Vec<String> = vec![];
        assert!(matches!(classify_login("detached-cody", &workers), IdentityClass::Personal(_)));
    }

    #[test]
    fn branch_provenance_worker_authored_fail_closed() {
        // BR#4687 (L1.2): the branch is machine-updatable iff EVERY commit was
        // authored by a worker-class identity — and every missing/blank/unknown
        // case fails closed to human-owned.
        let workers = vec!["detached-cody".to_string()];
        // all-worker authorship → the train owns the branch (case-insensitive)
        assert!(branch_is_worker_authored(&["detached-cody".into(), "Detached-Cody".into()], &workers));
        // ONE personal author → a protected human branch, never machine-moved
        assert!(!branch_is_worker_authored(&["detached-cody".into(), "rayh".into()], &workers));
        // empty logins (API hiccup) → fail-closed human-owned
        assert!(!branch_is_worker_authored(&[], &workers));
        // empty allowlist → every login personal → never owned
        assert!(!branch_is_worker_authored(&["detached-cody".into()], &vec![]));
        // blank/unknown login → not worker class → not owned
        assert!(!branch_is_worker_authored(&["".into()], &workers));
        assert!(!branch_is_worker_authored(&["ghost-login".into()], &workers));
    }

    #[test]
    fn intermediate_merge_without_ci_settles_only_from_proven_descendant() {
        let required = vec!["Test".to_string()];
        let run = |status: &str, conclusion: &str| MainCheckRun { id: 1, source: crate::train_gate::CheckSource::Unknown, name: "Test".into(), status: Some(status.into()),
            conclusion: Some(conclusion.into()), html_url: None };
        assert!(settle_from_descendant_ci(true, &[], &required));
        assert!(!settle_from_descendant_ci(false, &[], &required));
        assert!(!settle_from_descendant_ci(true, &[], &[]));
        assert!(!settle_from_descendant_ci(true, &[run("in_progress", "")], &required));
        assert!(!settle_from_descendant_ci(true, &[run("completed", "failure")], &required));
        assert!(!settle_from_descendant_ci(true, &[run("completed", "failure"), run("completed", "cancelled")], &required));
        assert!(!settle_from_descendant_ci(true, &[run("completed", "success")], &required));
        assert!(settle_from_descendant_ci(true, &[run("completed", "cancelled")], &required));
    }

    #[test]
    fn write_gate_allows_only_worker_class() {
        let hub = mock_hub(vec![]).0;
        let mut ctx = test_ctx(&hub);
        ctx.identity = Some(IdentityClass::Worker("detached-cody".into()));
        assert!(ctx.write_allowed());
        ctx.identity = Some(IdentityClass::Personal("rayh".into()));
        assert!(!ctx.write_allowed());
        // Unknown class is fail-closed at the classifier; a decided-Unknown
        // ctx re-probes (shells gh) so it is not asserted here.
    }

    #[test]
    fn parse_and_flags() {
        assert_eq!(parse_identities("a, b ,,c"), vec!["a", "b", "c"]);
        assert!(env_enabled(None));
        assert!(env_enabled(Some("1".into())));
        assert!(!env_enabled(Some("0".into())));
        assert!(!env_enabled(Some("false".into())));
        assert!(!env_enabled(Some(" off ".into())));
        assert_eq!(clamp_interval_secs(1), 5);
        assert_eq!(clamp_interval_secs(45), 45);
        assert_eq!(clamp_interval_secs(9_999), 240);
    }

    #[test]
    fn clone_cache_paths_are_contained() {
        let base = "/tmp/bridge-train-test";
        assert_eq!(cache_dir(base, "owner/repo"), PathBuf::from("/tmp/bridge-train-test/owner/repo"));
        assert_eq!(cache_dir(base, "owner/../repo"), PathBuf::from("/tmp/bridge-train-test/owner/repo"));
        assert_eq!(cache_dir(base, "a/b/c"), PathBuf::from("/tmp/bridge-train-test/a/b/c"));
    }

    // ---- BR#5106: the PR status labeler (pure decision surface) ----

    #[test]
    fn label_state_mapping_br5106() {
        // queued → merge-ready (the "one click from landed" state)
        assert_eq!(desired_bridge_label("OPEN", false, true), Some(BridgeLabel::MergeReady));
        // open but NOT queued (bounced / unbound / conflicted / stale verdict) → wip
        assert_eq!(desired_bridge_label("OPEN", false, false), Some(BridgeLabel::Wip));
        // drafts are ALWAYS wip — even while queued
        assert_eq!(desired_bridge_label("OPEN", true, true), Some(BridgeLabel::Wip));
        assert_eq!(desired_bridge_label("OPEN", true, false), Some(BridgeLabel::Wip));
    }

    #[test]
    fn label_closed_and_merged_never_labeled_br5106() {
        assert_eq!(desired_bridge_label("CLOSED", false, true), None);
        assert_eq!(desired_bridge_label("MERGED", false, true), None);
        assert_eq!(desired_bridge_label("", false, false), None);
    }

    #[test]
    fn label_one_label_invariant_br5106() {
        // a stale sibling is stripped when the desired label is applied —
        // exactly one bridge:* label at a time; non-family labels untouched
        match label_action(&["bridge:wip".into(), "bug".into()], BridgeLabel::MergeReady) {
            LabelAction::Apply { add, remove } => {
                assert_eq!(add, "bridge:merge-ready");
                assert_eq!(remove, vec!["bridge:wip"]);
            }
            _ => panic!("expected an apply"),
        }
        // no family label yet → add only
        match label_action(&["bug".into()], BridgeLabel::Wip) {
            LabelAction::Apply { add, remove } => {
                assert_eq!(add, "bridge:wip");
                assert!(remove.is_empty());
            }
            _ => panic!("expected an apply"),
        }
    }

    #[test]
    fn label_noop_when_unchanged_br5106() {
        // exact match → zero gh calls (never API-spam)
        assert!(matches!(label_action(&["bridge:merge-ready".into()], BridgeLabel::MergeReady), LabelAction::Noop));
        assert!(matches!(label_action(&["bridge:wip".into()], BridgeLabel::Wip), LabelAction::Noop));
        // non-family noise never triggers a write
        assert!(matches!(label_action(&["bug".into(), "bridge:merge-ready".into()], BridgeLabel::MergeReady), LabelAction::Noop));
    }

    #[test]
    fn label_creation_on_first_use_br5106() {
        // a fresh repo lacks the whole family — both created on first use
        assert_eq!(missing_bridge_labels(&[]), vec!["bridge:merge-ready", "bridge:wip"]);
        // a partially labeled repo creates only what it lacks
        assert_eq!(missing_bridge_labels(&["bridge:wip".to_string()]), vec!["bridge:merge-ready"]);
        assert!(missing_bridge_labels(&["bridge:merge-ready".into(), "bridge:wip".into()]).is_empty());
    }

    #[test]
    fn mergeability_definitive_keys_on_the_state_answer_br4685() {
        // unanswered: missing field / null / "" / unknown / UNKNOWN — GitHub
        // has not answered, poll (never bounce, never merge)
        assert!(!mergeability_definitive(&json!({ "state": "OPEN" })));
        assert!(!mergeability_definitive(&json!({ "mergeStateStatus": null })));
        assert!(!mergeability_definitive(&json!({ "mergeStateStatus": "" })));
        assert!(!mergeability_definitive(&json!({ "mergeStateStatus": "unknown" })));
        assert!(!mergeability_definitive(&json!({ "mergeStateStatus": "UNKNOWN" }))); // raw pre-normalization shape
        // definitive: any NAMED state answers — including the bad ones (the
        // gate owns those rows; polling is only for the unanswered class)
        for s in ["clean", "CLEAN", "dirty", "behind", "blocked", "unstable"] {
            assert!(mergeability_definitive(&json!({ "mergeStateStatus": s })), "answered: {s}");
        }
    }

    #[test]
    fn pr_merged_merged_with_merge_commit_is_satisfied_citing_it_br6384() {
        let v = classify_pr_merge_state("MERGED", "ABC123DEF4560000000000000000000000000000", "https://github.com/o/r/pull/9");
        match v {
            ProbeVerdict::Satisfied { receipt, head_sha, conclusion, .. } => {
                assert_eq!(head_sha, "abc123def4560000000000000000000000000000"); // the mergeCommit IS the head receipt
                assert_eq!(conclusion, "merged");
                assert_eq!(receipt, "https://github.com/o/r/pull/9");
            }
            other => panic!("expected Satisfied, got {other:?}"),
        }
    }

    #[test]
    fn pr_merged_report_cites_merge_sha_br25054() {
        // BR#25054 — the merged verdict's report carries the mergeCommit as
        // merge_sha (alongside head_sha per BR#6384) so the hub's
        // delivery_pr_outcomes row gets its merge half first-hand.
        let sha = "a".repeat(40);
        let merged = probe_report_body(
            "pr:o/r#9",
            Ok(ProbeVerdict::Satisfied {
                receipt: "https://github.com/o/r/pull/9".into(),
                head_sha: sha.clone(),
                conclusion: "merged".into(),
                contexts: Vec::new(),
            }),
        );
        assert_eq!(merged["merge_sha"].as_str().unwrap(), sha);
        assert_eq!(merged["head_sha"].as_str().unwrap(), sha);
        // a run-success satisfaction (checks green) never fabricates a merge sha
        let run = probe_report_body(
            "checks:o/r#9",
            Ok(ProbeVerdict::Satisfied {
                receipt: "https://github.com/o/r/actions/runs/1".into(),
                head_sha: sha.clone(),
                conclusion: "success".into(),
                contexts: Vec::new(),
            }),
        );
        assert!(run.get("merge_sha").is_none(), "run verdicts carry no merge sha");
    }

    #[test]
    fn pr_merged_closed_unmerged_is_conclusive_br6384() {
        let v = classify_pr_merge_state("CLOSED", "", "https://github.com/o/r/pull/10");
        match v {
            ProbeVerdict::Conclusive { error, conclusion, .. } => {
                assert!(error.contains("CLOSED"), "{error}");
                assert_eq!(conclusion, "closed");
            }
            other => panic!("expected Conclusive, got {other:?}"),
        }
    }

    #[test]
    fn pr_merged_distinguishes_open_from_an_unreadable_outcome_br17771() {
        let url = "https://github.com/o/r/pull/10";
        let open = classify_pr_merge_state("OPEN", "", url);
        assert_eq!(open, ProbeVerdict::OpenPr { receipt: url.into() });
        let body = probe_report_body("merged:o/r#10", Ok(open));
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["conclusion"], json!("open"));
        assert_eq!(body["receipt"], json!(url));
        assert!(body.get("conclusive").is_none());
        assert!(matches!(classify_pr_merge_state("CLOSED", "unexpected", url), ProbeVerdict::Transient { .. }));
        // junk sha on a MERGED row: no citable receipt — transient, never satisfied
        match classify_pr_merge_state("MERGED", "nope", "") {
            ProbeVerdict::Transient { .. } => {}
            other => panic!("expected Transient for junk sha, got {other:?}"),
        }
        match classify_pr_merge_state("MERGED", "", "") {
            ProbeVerdict::Transient { .. } => {}
            other => panic!("expected Transient for missing sha, got {other:?}"),
        }
    }

    #[test]
    fn concat_pr_rows_appends_merged_rows_and_drops_junk_br6384() {
        let open = json!([
            { "number": 1, "title": "open pr", "state": "OPEN" },
            "junk-string",
            { "noNumber": true }
        ]);
        let merged = json!([
            { "number": 2, "title": "merged pr", "state": "MERGED", "mergeCommit": { "oid": "f".repeat(40) } },
            { "number": 0, "title": "bad number", "state": "MERGED" },
            { "number": 3, "title": "closed pr", "state": "CLOSED" },
            { "number": "seven", "title": "string number", "state": "MERGED" }
        ]);
        let out = concat_pr_rows(&open, &merged, &json!([]));
        let rows = out.as_array().expect("array");
        // the daemon drops non-OBJECTS only (both sides) — number-level junk
        // is the hub's normalizePr contract; the merged side additionally
        // keeps MERGED rows with a positive number (the CLOSED row rides
        // the closed feed, not this one)
        assert_eq!(rows.len(), 3, "2 open objects + 1 valid merged row");
        assert_eq!(rows[0]["number"], 1);
        assert_eq!(rows[2]["number"], 2);
        assert_eq!(rows[2]["state"], "MERGED");
        // the gh object shape flattens to the string the hub contract reads
        assert_eq!(rows[2]["mergeCommit"], json!("f".repeat(40)));
        // a broken merged feed degrades to the open feed alone
        let open_only = concat_pr_rows(&pr_payload(&json!([{ "number": 5 }])), &json!(null), &json!(null));
        assert_eq!(open_only.as_array().unwrap().len(), 1);
    }

    #[test]
    fn concat_pr_rows_appends_closed_rows_br22592() {
        // gh's --state closed MIXES merged and closed-unmerged rows; only
        // CLOSED-state rows ride this arm (the MERGED half is the merged
        // feed's job — a merged PR must never be laundered in as a closed
        // observation, and a closed row must never carry a mergeCommit).
        let open = json!([{ "number": 1, "title": "open pr", "state": "OPEN" }]);
        let closed = json!([
            { "number": 4019, "title": "closed unmerged", "state": "CLOSED", "mergeCommit": { "oid": "f".repeat(40) } },
            { "number": 4054, "title": "merged (rides the merged feed)", "state": "MERGED" },
            { "number": 0, "title": "bad number", "state": "CLOSED" },
            { "number": "x", "title": "string number", "state": "CLOSED" },
            { "number": 9, "title": "no state" }
        ]);
        let out = concat_pr_rows(&open, &json!([]), &closed);
        let rows = out.as_array().expect("array");
        assert_eq!(rows.len(), 2, "1 open + 1 valid closed row");
        assert_eq!(rows[1]["number"], 4019);
        assert_eq!(rows[1]["state"], "CLOSED");
        // the MERGED receipt field never rides a CLOSED-unmerged observation
        assert!(rows[1].get("mergeCommit").is_none());
        // a broken closed feed degrades to the open+merged feeds alone
        let degraded = concat_pr_rows(&open, &json!([]), &json!(null));
        assert_eq!(degraded.as_array().unwrap().len(), 1);
    }

    #[test]
    fn poll_ladder_parses_and_defaults_br4685() {
        assert_eq!(parse_poll_secs("15,30,60"), vec![15, 30, 60]);
        assert_eq!(parse_poll_secs(" 5 , 10 "), vec![5, 10]);
        assert_eq!(parse_poll_secs("0,0,0"), vec![0, 0, 0]); // tests collapse the waits
        assert_eq!(parse_poll_secs(""), vec![15, 30, 60]); // never an empty ladder
        assert_eq!(parse_poll_secs("garbage"), vec![15, 30, 60]);
        assert_eq!(parse_poll_secs("garbage,,7"), vec![7]);
    }

    #[test]
    fn daemon_config_defaults_name_the_gateway() {
        let cfg = DaemonTrainConfig::from_runner("https://hub.example/", "tok", Some("mac-modem"));
        assert_eq!(cfg.hub, "https://hub.example");
        assert_eq!(cfg.holder, "merge-train@mac-modem");
        assert_eq!(cfg.session, "merge-train@mac-modem");
        assert_eq!(cfg.interval_ms, 45_000);
        assert!(cfg.enabled);
        assert!(cfg.lanes.is_empty());
        let nolabel = DaemonTrainConfig::from_runner("https://hub.example", "tok", None);
        assert!(nolabel.holder.starts_with("merge-train@"));
    }

    // ---- BR#4754: token rot is auth-class, heals through the ladder, and
    // ---- parks LOUDLY when the ladder is exhausted ----

    #[test]
    fn token_rot_jsonrpc_errors_classify_auth() {
        // The incident shape (1,684 consecutive super-lane failures): mcp()
        // wraps the hub's error TEXT and a rotted token carries no HTTP
        // status — the old `contains("401")` sniff and the status-prefix
        // classifier patterns both missed it.
        assert_eq!(
            crate::dispatch::classify_hub_error("hub rpc error (train_status): unknown auth token"),
            crate::dispatch::HubErrClass::Auth
        );
        assert_eq!(
            crate::dispatch::classify_hub_error("hub rpc error (train_lease): invalid auth token"),
            crate::dispatch::HubErrClass::Auth
        );
    }

    #[test]
    fn lane_lease_contention_stays_transient() {
        // NOT auth: the token is fine, another executor holds the lane.
        assert_eq!(
            crate::dispatch::classify_hub_error(
                "hub rpc error (train_lease): lane lease held live by merge-train@other — stand down this tick"
            ),
            crate::dispatch::HubErrClass::Transient
        );
    }

    #[test]
    fn auth_ladder_failure_names_every_failed_leg() {
        // Store leg injected to None (dev machines hold a REAL pairing — an
        // un-injected store leg makes this test machine-dependent), repair
        // leg aimed at a dead port: BOTH legs must be NAMED in the reasons —
        // never a bare "repair failed" (the 2026-10-27 class).
        let errs = auth_ladder_with("http://127.0.0.1:9", "sentinel-store-token", &||
            None::<crate::dispatch::DispatchConfig>)
            .expect_err("unreachable hub must fail the ladder");
        let joined = errs.join("; ");
        assert!(joined.contains("no resolvable config in the store"), "names the store leg: {joined}");
        assert!(joined.contains("principal repair:"), "names the principal-repair leg: {joined}");
    }

    #[test]
    fn auth_ladder_adopts_a_changed_store_token() {
        // Leg 1: another process (the runner's dispatch loop) re-vended the
        // store token — the ladder adopts it WITHOUT hitting the repair route.
        let fresh = crate::dispatch::DispatchConfig {
            url: "https://hub.example".into(),
            token: "fresh-from-store".into(),
            ..crate::dispatch::default_config()
        };
        let (hub, token) = auth_ladder_with("https://hub.example", "stale-snapshot", &move || {
            Some(fresh.clone())
        })
        .expect("a changed store token is a completed ladder");
        assert_eq!(token, "fresh-from-store");
        assert_eq!(hub, "https://hub.example");
    }

    #[test]
    fn both_daemon_loops_wire_the_ladder_and_park_loudly() {
        // Source-scan pin (the dispatch.rs convention): the standalone run()
        // loop AND the in-process daemon loop must classify auth errors,
        // run the injected ladder, pace it, and the standalone must exit
        // non-zero when the ladder is exhausted — a regression to the silent
        // tick-forever loop is the exact Oct-29 incident.
        let src = include_str!("train.rs");
        for needle in [
            "fn auth_ladder_with",
            "fn on_tick_auth_failure",
            "AuthOutcome::Park",
            "TOKEN-BLIND — EXITING (exit 1)",
            "fn board_note_token_rot",
            "BLIND_NOTE_MIN_TICKS",
        ] {
            assert!(src.contains(needle), "BR#4754 machinery missing: {needle}");
        }
    }

    // ---- the gate law, restated: writes flow only through worker creds ----

    #[test]
    fn progress_renewal_rides_the_seam() {
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease renewed" })),
        ]);
        let mut ctx = test_ctx(&hub);
        ctx.note("merged PR #7 as abc1234");
        assert!(renew_lease(&mut ctx, "state-vector/bridge", "main"));
        let bodies = calls.lock().unwrap().clone();
        let args = call_args(&bodies[0]);
        let progress = args.get("progress").unwrap();
        assert_eq!(progress.get("progress").and_then(|v| v.as_str()), Some("merged PR #7 as abc1234"));
        assert!(progress.get("progress_age_ms").and_then(|v| v.as_u64()).is_some());
    }

    // ---- mock hub: JSON-RPC over HTTP, scripted responses ----

    type Script = Vec<Result<Value, String>>;

    fn ok(v: Value) -> Result<Value, String> {
        Ok(v)
    }

    /// Spawns a one-thread JSON-RPC mock. Returns (base_url, recorded calls).
    /// Each recorded call is the full `params` object of the tools/call.
    fn mock_hub(script: Script) -> (String, std::sync::Arc<Mutex<Vec<Value>>>) {
        let script = Mutex::new(VecDeque::from(script));
        mock_hub_with(move |_| script.lock().unwrap().pop_front().unwrap_or_else(|| Err("mock script exhausted".into())))
    }

    fn mock_hub_with(handler: impl Fn(&Value) -> Result<Value, String> + Send + 'static) -> (String, std::sync::Arc<Mutex<Vec<Value>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let calls: std::sync::Arc<Mutex<Vec<Value>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
        let calls_t = calls.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut buf = vec![0u8; 16 * 1024];
                let mut raw = Vec::new();
                let mut header_end = 0usize;
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                        header_end = pos + 4;
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().ok()))
                            .flatten()
                            .unwrap_or(0);
                        if raw.len() >= header_end + len {
                            break;
                        }
                    }
                }
                let body = String::from_utf8_lossy(&raw[header_end..]).to_string();
                let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                calls_t.lock().unwrap().push(params.clone());
                let payload = match handler(&params) {
                    Ok(v) => json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": v.to_string() }], "isError": false } }),
                    Err(msg) => json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32000, "message": msg } }),
                };
                let payload = payload.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (url, calls)
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn signature_fixture(args: &[&str], rows: Value) -> String {
        if args.contains(&"--slurp") {
            let page: Vec<Value> = rows.as_array().unwrap().iter().map(|row| json!({
                "sha": row["sha"], "author": { "login": row["login"] }, "commit": { "verification": { "verified": row["verified"] } }
            })).collect();
            json!([page]).to_string()
        } else { rows.to_string() }
    }

    fn test_ctx(hub: &str) -> Ctx {
        Ctx {
            operation_deadline: None,
            preparation_scan: HashMap::new(),
            http: reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap(),
            hub: hub.to_string(),
            token: "test-token".into(),
            holder: "merge-train@test".into(),
            interval_ms: 45_000,
            method: "merge".into(),
            workdir: ".".into(),
            lane_filter: None,
            once: false,
            allow_empty_workflows: false,
            rpc_id: 0,
            in_process: true,
            session: "merge-train@test".into(),
            worker_identities: vec!["detached-cody".into()],
            identity: Some(IdentityClass::Worker("detached-cody".into())), // test ctx: pre-classified worker — no live gh probe
            identity_probed_ms: now_ms(),
            identity_announced: None,
            demoted: None,
            skip_log_ms: 0,
            lane_allow: vec![],
            workdir_override: None,
            base_probe: false, // hermetic drills — the base probe shells out to gh
            base_probe_stub: None,
            last_action: "test".into(),
            last_action_ms: now_ms(),
            stall: std::collections::HashMap::new(),
            method_sub: std::collections::HashMap::new(),
            tick_batch: Vec::new(),
            tick_attempted: false,
            tick_landed: 0,
            tick_error: None,
            tick_deferred: None,
            auto_rerun_shas: std::collections::HashSet::new(),
            auto_deploy_dispatched_shas: std::collections::HashMap::new(),
            cancelled_redundant_runs: std::collections::HashSet::new(),
            apply_proof_by_attempt: std::collections::HashMap::new(),
            rerun_failed_runs: std::collections::HashSet::new(),
            #[cfg(test)]
            sh_mock: None,
            last_lane_card: None,
        }
    }

    /// BR#27348 field shape (superpositional@main, 2026-12-09..11): the
    /// exact-tip page is newest-first and holds only scheduled runs — the
    /// covering deploy run sits ~300 runs further back, so coverage read
    /// "uncovered" on a green, deployed tip and the lane starved for 62h.
    #[test]
    fn workflow_runs_recovers_the_tips_deploy_run_from_outside_the_newest_100_window_br27348() {
        let mut ctx = test_ctx("http://hub.test");
        let tip = "9165788c2e851797c8ea774c7f24a6f7ffc7e05b";
        let required: Vec<String> = ["deploy / Deploy to dev", "post-deploy / Post-Deploy Smoke"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        ctx.sh_mock = Some(std::sync::Arc::new(move |_, args| {
            let endpoint = args.iter().find(|a| a.starts_with("repos/")).copied().unwrap_or("").to_string();
            let run = |id: i64, name: &str, path: &str, sha: &str, event: &str, conclusion: &str| {
                json!({
                    "id": id, "run_attempt": 1, "name": name, "path": path, "head_sha": sha, "event": event,
                    "status": "completed", "conclusion": conclusion,
                    "html_url": format!("https://github.com/o/r/actions/runs/{id}"),
                })
            };
            if endpoint.contains("actions/runs?branch=main") {
                return Some(Ok(json!([run(900, "Staging census (dev)", ".github/workflows/census.yml", "older", "schedule", "success")]).to_string()));
            }
            if endpoint.contains("actions/runs?head_sha=")
                && !endpoint.contains("event=push")
                && !endpoint.contains("event=workflow_dispatch")
            {
                // the newest-100 exact-tip page: scheduled filler only
                return Some(Ok(json!([run(901, "Product surface canary (dev)", ".github/workflows/canary.yml", tip, "schedule", "success")]).to_string()));
            }
            if endpoint.contains("actions/workflows/deploy-dev.yml/runs") {
                return Some(Ok(json!([run(48366882225, "Deploy Dev", ".github/workflows/deploy-dev.yml", tip, "workflow_dispatch", "success")]).to_string()));
            }
            Some(Ok("[]".into()))
        }));
        let runs = ctx.workflow_runs("o/r", "main", tip, &required);
        let covering = runs
            .iter()
            .find(|r| r.head_sha == tip && is_deploy_workflow_run(r, &required))
            .expect("the tip's deploy run is recovered from outside the window");
        assert_eq!(covering.id, 48_366_882_225_i64);
        assert_eq!(covering.conclusion.as_deref(), Some("success"));
        assert!(tip_has_deploy_run(&runs, tip, &required));
    }

    #[test]
    fn workflow_runs_do_not_pay_for_recovery_when_the_window_already_covers_the_tip_br27348() {
        let mut ctx = test_ctx("http://hub.test");
        let tip = "a".repeat(40);
        let required: Vec<String> = ["deploy / Deploy to dev"].iter().map(|s| s.to_string()).collect();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&calls);
        let tip_owned = tip.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |_, args| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let endpoint = args.iter().find(|a| a.starts_with("repos/")).copied().unwrap_or("").to_string();
            if endpoint.contains("actions/runs?head_sha=") {
                return Some(Ok(json!([{ "id": 7, "run_attempt": 1, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": tip_owned, "event": "push", "status": "completed", "conclusion": "success", "html_url": "https://github.com/o/r/actions/runs/7" }]).to_string()));
            }
            Some(Ok("[]".into()))
        }));
        let runs = ctx.workflow_runs("o/r", "main", &tip, &required);
        assert!(tip_has_deploy_run(&runs, &tip, &required));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "branch page + exact-tip page only — no recovery reads");
    }

    #[test]
    fn an_expired_dispatch_record_no_longer_binds_br27348() {
        // the field shape: dispatched 17:52:11Z, the run went green 38 minutes
        // later, then aged out of the window under ~30h of scheduled runs.
        let dispatched = 1_796_838_731_656_u64;
        assert!(dispatch_still_binding(dispatched, dispatched + 38 * 60_000), "a dispatch inside the window still binds (once per tip)");
        assert!(!dispatch_still_binding(dispatched, dispatched + DEPLOY_REDISPATCH_AFTER_MS), "an expired dispatch frees the tip for one fresh dispatch");
        assert!(!dispatch_still_binding(0, dispatched), "no record never binds");
        assert!(!tip_has_deploy_run(&[], "tip", &[]));
    }

    /// BR#27348 follow-up: completeness gates every batch landing. A tip with
    /// more than 100 workflow runs (383 on the 2026-12-11 stall) must read
    /// Complete once every page is read; a failed page stays Incomplete.
    #[test]
    fn workflow_run_scan_pages_until_short_so_a_piled_tip_reads_complete_br27348() {
        fn filler(n: usize) -> Vec<Value> {
            (0..n)
                .map(|i| {
                    json!({
                        "id": 1_000_000 + i as i64, "name": "Staging census (dev)", "status": "completed",
                        "conclusion": "success", "workflow_id": 9, "run_attempt": 1,
                        "html_url": format!("https://github.com/o/r/actions/runs/{}", 1_000_000 + i),
                    })
                })
                .collect()
        }
        let sha = "b".repeat(40);
        let mut ctx = test_ctx("http://hub.test");
        ctx.sh_mock = Some(std::sync::Arc::new(move |_, args| {
            let endpoint = args.iter().find(|a| a.starts_with("repos/")).copied().unwrap_or("").to_string();
            if endpoint.contains("/check-runs?") {
                return Some(Ok(json!([{ "id": 5, "name": "Test", "status": "completed", "conclusion": "success" }]).to_string()));
            }
            // the LAST `page=` segment: `per_page=100` contains the same text
            let page: usize = endpoint.rsplit("page=").next().and_then(|p| p.parse().ok()).unwrap_or(1);
            Some(Ok(json!(if page < 3 { filler(100) } else { filler(83) }).to_string()))
        }));
        assert!(matches!(ctx.read_check_runs("o/r", &sha), CheckRunRead::Complete(_)));

        let mut broken = test_ctx("http://hub.test");
        broken.sh_mock = Some(std::sync::Arc::new(move |_, args| {
            let endpoint = args.iter().find(|a| a.starts_with("repos/")).copied().unwrap_or("").to_string();
            if endpoint.contains("/check-runs?") {
                return Some(Ok(json!([{ "id": 5, "name": "Test", "status": "completed", "conclusion": "success" }]).to_string()));
            }
            if endpoint.contains("page=2") {
                return Some(Err("gh: HTTP 502".into()));
            }
            Some(Ok(json!(filler(100)).to_string()))
        }));
        assert!(matches!(broken.read_check_runs("o/r", &sha), CheckRunRead::Incomplete(_)));
    }

    #[test]
    fn retired_superpositional_gate_requires_live_rules_and_retirement_ancestry() {
        let mut ctx = test_ctx("http://fixture.invalid");
        let repo = "state-vector/superpositional";
        let tip = "4447e53d822aada1f4e73a8fe76a1cec9bd9ebb4";
        let required = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let required_at_read = required.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |_, args| {
            let endpoint = args.get(1).copied().unwrap_or_default();
            if endpoint.ends_with("/rules/branches/main") {
                let context = if required_at_read.load(std::sync::atomic::Ordering::SeqCst) { RETIRED_SP_DEPLOY_GATE } else { "ci / Rust Tests" };
                return Some(Ok(json!([{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":context}]}}]).to_string()));
            }
            if endpoint.contains("/compare/") {
                let status = if endpoint.ends_with(tip) { "ahead" } else { "diverged" };
                return Some(Ok(json!({"status": status}).to_string()));
            }
            None
        }));
        assert!(sp_deploy_gate_retired(&ctx, repo, "main", tip));
        assert!(!sp_deploy_gate_retired(&ctx, repo, "main", "other-head"));
        assert!(!sp_deploy_gate_retired(&ctx, "org/other", "main", tip));
        required.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!sp_deploy_gate_retired(&ctx, repo, "main", tip));
    }

    fn lane() -> Value {
        json!({ "lane": "state-vector/bridge@main", "required_workflows": [], "queue": [ { "id": "BR#1" } ] })
    }

    /// A queue-head card with no PR stamp on this lane → the executor moves
    /// on and releases the lease (the minimal full-lane path that never
    /// shells out to gh/git).
    fn card_without_lane_legs() -> Value {
        json!({ "id": "BR#1", "status": "blocked", "meta": { "prs": [ { "repo": "some/other-repo", "number": 5 } ] } })
    }

    fn call_name(params: &Value) -> String {
        params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string()
    }

    fn call_args<'a>(params: &'a Value) -> &'a Value {
        params.get("arguments").unwrap_or(&Value::Null)
    }

    #[test]
    fn mechanical_card_read_requests_canonical_execution_view() {
        let card = card_without_lane_legs();
        let (hub, calls) = mock_hub(vec![ok(card.clone()), ok(json!({ "lanes": [] }))]);
        let mut ctx = test_ctx(&hub);
        assert_eq!(ctx.mcp("get_artefact", json!({ "id": "BR#1" })).unwrap(), card);
        ctx.mcp("train_status", json!({})).unwrap();
        let recorded = calls.lock().unwrap();
        assert_eq!(call_args(&recorded[0])["view"], "execution");
        assert!(call_args(&recorded[1]).get("view").is_none());
    }

    #[test]
    fn canonical_card_read_retries_one_transport_timeout() {
        let card = card_without_lane_legs();
        let expected = card.clone();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let (hub, calls) = mock_hub_with(move |_| {
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                std::thread::sleep(CARD_FIRST_ATTEMPT + Duration::from_millis(100));
            }
            ok(card.clone())
        });
        let mut ctx = test_ctx(&hub);
        assert_eq!(ctx.mcp("get_artefact", json!({ "id": "BR#1" })).unwrap(), expected);
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn final_candidate_read_does_not_restart_a_slow_success() {
        let card = card_without_lane_legs();
        let expected = card.clone();
        let (hub, calls) = mock_hub_with(move |_| {
            std::thread::sleep(CARD_FIRST_ATTEMPT + Duration::from_millis(100));
            ok(card.clone())
        });
        let mut ctx = test_ctx(&hub);
        assert_eq!(ctx.mcp_request("get_artefact", json!({ "id": "BR#1" }), McpRead::FinalCandidate).unwrap(), expected);
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(call_args(&recorded[0])["view"], "execution");
    }

    #[test]
    fn lease_contention_exactly_one_executor_proceeds() {
        // Two gateways contend one lane: the first acquires and drives the
        // tick; the second's acquire hits the hub CAS and it stands down
        // with ZERO further hub calls.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),                       // A: acquire
            ok(card_without_lane_legs()),                                                 // A: get_artefact
            ok(json!({ "ok": true })),                                                    // A: train_queue_facts (BR#5265 base_state stamp)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // A: release_if_idle status
            ok(json!({ "note": "lease released — idle" })),                               // A: release
            Err("lane lease held live by merge-train@other until 2026-10-28T00:00:00Z — stand down this tick".into()), // B: acquire CONFLICT
        ]);
        let mut a = test_ctx(&hub);
        let mut b = test_ctx(&hub);
        a.holder = "merge-train@a".into();
        b.holder = "merge-train@b".into();
        drive_lane(&mut a, &lane());
        drive_lane(&mut b, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        // BR#5265: the base_state stamp rides train_queue_facts whenever cars
        // are queued (even when the walk produced no verdicts — this card has
        // no unlanded legs), between the card fetch and release_if_idle; the
        // walk closes with release_if_idle's status + release, and B's only
        // hub call is the losing acquire.
        assert_eq!(names, vec!["train_lease", "get_artefact", "train_queue_facts", "train_status", "train_lease", "train_lease"]);
        // BR#4489: the acquire declares capability so the hub can starve-detect
        assert_eq!(call_args(&recorded[0]).get("merge_capable"), Some(&json!(true)));
        // B's only call is the failed acquire — it never touched the lane.
        let b_acquire = recorded.last().unwrap();
        assert_eq!(call_args(b_acquire).get("action").and_then(|v| v.as_str()), Some("acquire"));
        // and the loser's acquire still carries the hub-attributed session.
        assert_eq!(call_args(b_acquire).get("session").and_then(|v| v.as_str()), Some("merge-train@test"));
    }

    #[test]
    fn empty_config_refusal_is_a_throttled_skip_with_no_further_calls() {
        // BR#4691: the hub refuses an unconfigured lane at acquire ("lane
        // config refused: …"). No lease was granted, so the executor must NOT
        // release, must NOT drive the lane, and must make ZERO further hub
        // calls this lane-tick — the named reason stays visible (throttled).
        let (hub, calls) = mock_hub(vec![Err(
            "lane config refused: required_workflows is empty — the awaiting-CI phase would pass through unverified and a `landed` stamp would prove nothing (BR#4691). Configure the lane's real gate set (train_lane spec or the train_lane setting — enumerate from a recent green PR's checks), or pass allow_empty_workflows=true to acknowledge the risk explicitly.".into(),
        )]);
        let mut a = test_ctx(&hub);
        drive_lane(&mut a, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(names, vec!["train_lease"]);
        assert_eq!(call_args(&recorded[0]).get("action").and_then(|v| v.as_str()), Some("acquire"));
        // the refusal is not treated as a permission defect — no demotion
        assert!(a.demoted.is_none());
    }

    #[test]
    fn allow_empty_workflows_flag_rides_the_acquire_and_the_lane_drives() {
        // BR#4691: with --allow-empty-workflows the acquire carries the typed
        // override; the hub (mocked here) grants the lease and the tick
        // proceeds exactly like a configured lane.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — empty-config override acknowledged" })), // acquire
            ok(card_without_lane_legs()),                                                // get_artefact
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),                              // release
        ]);
        let mut a = test_ctx(&hub);
        a.allow_empty_workflows = true;
        drive_lane(&mut a, &lane());
        let recorded = calls.lock().unwrap();
        assert_eq!(call_args(&recorded[0]).get("allow_empty_workflows"), Some(&json!(true)));
        assert_eq!(call_args(&recorded[0]).get("merge_capable"), Some(&json!(true)));
    }

    #[test]
    fn takeover_within_ttl_after_holder_lapse() {
        // Tick 1: another live holder — stand down. Tick 2 (TTL lapsed): the
        // hub grants the lease and this executor drives the lane.
        let (hub, calls) = mock_hub(vec![
            Err("lane lease held live by merge-train@other until 2026-10-28T00:00:00Z — stand down this tick".into()), // tick 1: conflict
            ok(json!({ "note": "lease granted — prior holder merge-train@other lapsed" })),                            // tick 2: acquire
            ok(card_without_lane_legs()),                                                                              // tick 2: get_artefact
            ok(json!({ "ok": true })),                                                                                // tick 2: train_queue_facts (BR#5265 base_state stamp)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // tick 2: status
            ok(json!({ "note": "lease released — idle" })),                                                            // tick 2: release
        ]);
        let mut ctx = test_ctx(&hub);
        drive_lane(&mut ctx, &lane()); // stands down
        drive_lane(&mut ctx, &lane()); // takes over
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        // BR#5265: the takeover tick stamps base_state (queue_facts) before
        // release_if_idle — the walk always reports the base verdict now.
        assert_eq!(names, vec!["train_lease", "train_lease", "get_artefact", "train_queue_facts", "train_status", "train_lease"]);
        let acquire2 = call_args(&recorded[1]);
        assert_eq!(acquire2.get("action").and_then(|v| v.as_str()), Some("acquire"));
    }

    #[test]
    fn incapable_host_never_claims_the_lock_br4489() {
        // A personally-classed gateway does not even contend: zero hub calls,
        // the skip names itself (Ray's line), and no lease is taken.
        let (hub, calls) = mock_hub(vec![]);
        let mut ctx = test_ctx(&hub);
        ctx.identity = Some(IdentityClass::Personal("rayh".into()));
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        assert!(recorded.is_empty(), "incapable host must not touch the hub, got {:?}", recorded.iter().map(call_name).collect::<Vec<_>>());
        assert!(ctx.last_action.contains("cannot merge PRs"), "skip must be self-naming, got: {}", ctx.last_action);
    }

    #[test]
    fn queue_head_stampless_leg_bounces_off_the_hub_br5753() {
        // BR#5753: a queued card whose lane leg carries no PR stamp used to be
        // logged and advanced — the hub keeps matching that leg on
        // repo+base+unlanded, so the entry re-derived into lane.queue on every
        // tick, a silent zombie inflating queue.length forever. The walk now
        // bounces it off the hub (the audited impl bounce: train:bounced, gate
        // class) with the card's own merge_train.pr stamp, and the tick ends —
        // lane.queue self-heals within one tick.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(json!({ "id": "BR#1", "status": "blocked", "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 0 } ],
                "merge_train": { "pr": 7, "state": "queued" },
            } })),                                                    // get_artefact
            ok(json!({ "ok": true })),                                // renew_lease (bounce arm)
            ok(json!({ "ok": true })),                                // train_event bounced
            ok(json!({ "ok": true })),                                // publish checked entries and saved position
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(
            names,
            vec!["train_lease", "get_artefact", "train_lease", "train_event", "train_queue_facts", "train_status", "train_lease"],
            "the stamp-less arm must bounce and publish progress before releasing, got {:?}",
            names
        );
        let ev = call_args(&recorded[3]);
        assert_eq!(call_name(&recorded[3]), "train_event");
        assert_eq!(ev.get("kind"), Some(&json!("bounced")));
        assert_eq!(ev.get("pr"), Some(&json!(7)), "the bounce rides the card's own merge_train.pr stamp");
        assert_eq!(ev.get("task_id"), Some(&json!("BR#1")));
        assert_eq!(ev.get("bounce_kind"), Some(&json!("gate")));
        assert!(
            String::from(ev.get("reason").and_then(|v| v.as_str()).unwrap_or("")).contains("no PR stamp"),
            "the defect must name the stamp-less leg, got: {:?}",
            ev.get("reason")
        );
    }

    #[test]
    fn queue_head_stampless_leg_without_train_stamp_advances_br5753() {
        // Fail-open residue: a stamp-less leg on a card with NO bounceable
        // merge_train.pr / stamped leg anywhere cannot call train:bounced (the
        // hub requires pr > 0) — the walk advances instead of erroring the
        // tick (the entry is not hub-queueable anymore; snapshot drift).
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(json!({ "id": "BR#1", "status": "blocked", "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 0 } ],
            } })),                                                    // get_artefact
            ok(json!({ "ok": true })),                                // train_queue_facts (walk end)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(
            names,
            vec!["train_lease", "get_artefact", "train_queue_facts", "train_status", "train_lease"],
            "no bounceable stamp → advance (no train_event), got {:?}",
            names
        );
    }

    // ---------- BR#22592: the reap — resolved cars never hold the line ----------
    // The 2026-11-26 superpositional wedge: all four queued cars were RESOLVED
    // (one receipted-awaiting-ci since Nov 22, three live-closed PRs) and the
    // walk advanced past every one of them silently, forever. The parked
    // filter treats an awaiting-ci stamp as "the pass settle owns it" — but
    // the settle only runs when a pass lands something, and with every car
    // resolved nothing ever lands: a permanent deadlock. The reap law: a leg
    // is resolved for lane purposes when it is landed, receipt-settled
    // (awaiting-ci + merge_sha + merged_at older than the settle window) or
    // live-dead (PR closed unmerged) — and a resolved car must produce a
    // terminal hub event or a resolved fact, never a silent advance.

    fn receipt_leg_card(now: i64) -> Value {
        json!({
            "id": "BR#1", "status": "blocked",
            "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 30, "base": "main" } ],
                "merge_train": {
                    "pr": 30, "state": "awaiting-ci",
                    "legs": { "30": { "state": "awaiting-ci", "merge_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "merged_at": now - 20 * 60_000 } },
                },
            },
        })
    }

    #[test]
    fn receipt_settled_leg_reconciles_instead_of_parking_forever_br22592() {
        // The BR#18567/PR#3665 shape: the leg is stamped awaiting-ci WITH the
        // merge receipt (merge_sha + merged_at, Nov 22) but the settle never
        // came — every car resolved, so no pass ever landed again. The old
        // parked filter advanced silently on the stamp ("the pass settle owns
        // it"); the reap law reads the receipt as the merge being FACT and
        // re-fires the merged reconcile (dedupe-safe hub-side) so the landed
        // close path runs and the lane advances to the live candidate.
        let now = now_ms() as i64;
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(receipt_leg_card(now)),                                // get_artefact BR#1
            ok(json!({ "ok": true })),                                // renew_lease (reconcile arm)
            ok(json!({ "ok": true })),                                // train_event merged (reconcile)
            ok(json!({ "ok": true })),                                // publish checked entries
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert!(
            names.contains(&"train_event".to_string()),
            "a receipt-settled leg must re-fire the merged reconcile, got {:?}",
            names
        );
        let idx = names.iter().position(|n| n == "train_event").unwrap();
        let ev = call_args(&recorded[idx]);
        assert_eq!(ev.get("kind"), Some(&json!("merged")), "the reconcile rides the merged vocabulary, got {:?}", ev);
        assert_eq!(ev.get("pr"), Some(&json!(30)));
        assert_eq!(
            ev.get("merge_sha").and_then(|v| v.as_str()),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            "the re-stamp carries the STAMPED receipt sha, got {:?}",
            ev.get("merge_sha")
        );
        let reason = String::from(ev.get("reason").and_then(|v| v.as_str()).unwrap_or(""));
        assert!(reason.contains("receipt"), "the reason must name the receipt reap, got: {reason}");
    }

    #[test]
    fn closed_unmerged_leg_bounces_dead_and_stamps_resolved_br22592() {
        // The BR#20855/PR#3939 shape: a live pr_facts read says CLOSED with no
        // mergeCommit — the leg can NEVER land. The old path stamped cls
        // "blocked" and advanced ("card stays for the humans") — the hub kept
        // admitting the car, the line held it forever. The reap law reports
        // the terminal observation hub-side (a gate bounce carrying dead_leg
        // evidence; the HUB stays the policy point for the card flip) and the
        // published fact marks the car resolved.
        let gh = FakeGh::new("{\"number\":40,\"state\":\"CLOSED\",\"headRefOid\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\",\"mergeCommit\":null,\"mergedAt\":null,\"baseRefName\":\"main\",\"isDraft\":false,\"reviewDecision\":\"APPROVED\"}");
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(json!({ "id": "BR#1", "status": "blocked", "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 40, "base": "main" } ],
                "merge_train": { "pr": 40, "state": "queued" },
            } })),                                                    // get_artefact BR#1
            ok(json!({ "ok": true })),                                // renew_lease (dead-report arm)
            ok(json!({ "ok": true })),                                // train_event bounced (dead leg)
            ok(json!({ "ok": true })),                                // publish checked entries
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        let ev_idx = names
            .iter()
            .position(|n| n == "train_event")
            .unwrap_or_else(|| panic!("a live-dead leg must be reported hub-side, got {:?}", names));
        let ev = call_args(&recorded[ev_idx]);
        assert_eq!(ev.get("kind"), Some(&json!("bounced")));
        assert_eq!(ev.get("bounce_kind"), Some(&json!("gate")));
        assert_eq!(ev.get("pr"), Some(&json!(40)));
        assert_eq!(ev.get("dead_leg"), Some(&json!(true)), "the bounce must carry the dead-leg evidence, got {:?}", ev);
        let reason = String::from(ev.get("reason").and_then(|v| v.as_str()).unwrap_or(""));
        assert!(reason.to_lowercase().contains("closed"), "the defect must name the closed-unmerged state, got: {reason}");
        // The published fact must mark the car resolved — the conformance
        // reader (and the panel) must never see a dead car as a driving class.
        let pub_idx = names.iter().position(|n| n == "train_queue_facts").unwrap();
        let facts = call_args(&recorded[pub_idx]);
        let entry = facts
            .pointer("/entries")
            .and_then(|v| v.as_array())
            .and_then(|a| a.iter().find(|e| e.get("id").and_then(|i| i.as_str()) == Some("BR#1")))
            .unwrap_or_else(|| panic!("BR#1 must appear in the published facts, got {:?}", facts));
        assert_eq!(
            entry.get("resolved"),
            Some(&json!(true)),
            "the dead car's published fact must carry resolved:true, got {:?}",
            entry
        );
    }

    #[test]
    fn stacked_base_classifies_loudly_and_advances_br23699() {
        // The 2026-11-29 superpositional@main receipt: the lane's two held
        // cars were STACKED — live baseRefName fix/overlay-wire-phase2a /
        // fix/overlay-wire-phase3 ≠ lane base main. GitHub read them
        // MERGEABLE/CLEAN against their stacked parent, the scan admitted
        // them toward the batch, and the write boundary
        // (candidate_ready_to_land) Deferred them EVERY tick — local log
        // only, zero hub events, zero merge attempts — so the BR#5376 stall
        // tracker read the tick as idle and the lane read fake-busy
        // "checking review, signatures and CI" for 705 minutes. The scan
        // now classifies the car "stacked" with the named exit and
        // advances: no merge attempt, no bounce, the hub renders the hold.
        let gh = FakeGh::new("{\"number\":40,\"state\":\"OPEN\",\"headRefOid\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\",\"mergeCommit\":null,\"mergedAt\":null,\"baseRefName\":\"fix/overlay-wire-phase2a\",\"isDraft\":false,\"reviewDecision\":\"APPROVED\"}");
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(json!({ "id": "BR#1", "status": "in_progress", "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 40, "base": "main" } ],
                "merge_train": { "pr": 40, "state": "queued" },
            } })),                                                    // get_artefact BR#1
            ok(json!({ "ok": true })),                                // publish checked entries
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane(&mut ctx, &lane());
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert!(
            !names.iter().any(|n| n == "train_event"),
            "a stacked car is a loud classification, not a bounce — no train_event, got {:?}",
            names
        );
        let pub_idx = names.iter().position(|n| n == "train_queue_facts")
            .unwrap_or_else(|| panic!("the walk must publish its checked entries, got {:?}", names));
        let facts = call_args(&recorded[pub_idx]);
        let entry = facts
            .pointer("/entries")
            .and_then(|v| v.as_array())
            .and_then(|a| a.iter().find(|e| e.get("id").and_then(|i| i.as_str()) == Some("BR#1")))
            .unwrap_or_else(|| panic!("BR#1 must appear in the published facts, got {:?}", facts));
        assert_eq!(
            entry.get("cls"),
            Some(&json!("stacked")),
            "the live-base mismatch must classify stacked, got {:?}",
            entry
        );
        let note = String::from(entry.get("note").and_then(|v| v.as_str()).unwrap_or(""));
        assert!(
            note.contains("fix/overlay-wire-phase2a") && note.contains("retarget"),
            "the note must name the live base and the exit, got: {note}"
        );
    }

    #[test]
    fn no_resolved_car_rides_the_line_past_one_tick_br22592() {
        // CONFORMANCE (the mission guard): seed the line with the exact live
        // wedge — one receipt-settled car + one live-closed car — and drive
        // ONE tick. Every resolved car must have produced a terminal event or
        // a resolved:true fact. On the pre-fix walk both cars silently
        // advanced (awaiting-ci park / cls-blocked fall-through) and the line
        // wedged forever; this assertion is the regression tripwire for the
        // whole class.
        let now = now_ms() as i64;
        let gh = FakeGh::new("{\"number\":40,\"state\":\"CLOSED\",\"headRefOid\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\",\"mergeCommit\":null,\"mergedAt\":null,\"baseRefName\":\"main\",\"isDraft\":false,\"reviewDecision\":\"APPROVED\"}");
        let resolved_line = json!({
            "lane": "state-vector/bridge@main", "required_workflows": [],
            "queue": [
                { "id": "BR#1" },
                { "id": "BR#2" },
            ],
        });
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })),   // acquire
            ok(receipt_leg_card(now)),                                // get_artefact BR#1
            ok(json!({ "ok": true })),                                // renew_lease (reconcile arm)
            ok(json!({ "ok": true })),                                // train_event merged (reconcile)
            ok(json!({ "id": "BR#2", "status": "blocked", "meta": {
                "prs": [ { "repo": "state-vector/bridge", "number": 40, "base": "main" } ],
                "merge_train": { "pr": 40, "state": "queued" },
            } })),                                                    // get_artefact BR#2
            ok(json!({ "ok": true })),                                // renew_lease (dead-report arm)
            ok(json!({ "ok": true })),                                // train_event bounced (dead leg)
            ok(json!({ "ok": true })),                                // publish checked entries
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null, "stop": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })),           // release
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane(&mut ctx, &resolved_line);
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        let events: Vec<&Value> = names
            .iter()
            .enumerate()
            .filter(|(_, n)| **n == "train_event")
            .map(|(i, _)| call_args(&recorded[i]))
            .collect();
        let reconciled = events.iter().any(|ev| ev.get("kind") == Some(&json!("merged")) && ev.get("pr") == Some(&json!(30)));
        assert!(reconciled, "BR#1 (receipt-settled) must reconcile, events: {:?}", events);
        let bounced = events.iter().any(|ev| ev.get("kind") == Some(&json!("bounced")) && ev.get("pr") == Some(&json!(40)) && ev.get("dead_leg") == Some(&json!(true)));
        assert!(bounced, "BR#2 (live-closed) must report dead, events: {:?}", events);
        let pub_idx = names.iter().position(|n| n == "train_queue_facts").unwrap();
        let facts = call_args(&recorded[pub_idx]);
        let entries = facts.pointer("/entries").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for id in ["BR#1", "BR#2"] {
            let entry = entries.iter().find(|e| e.get("id").and_then(|i| i.as_str()) == Some(id))
                .unwrap_or_else(|| panic!("{id} must appear in the published facts, got {:?}", entries));
            assert_eq!(
                entry.get("resolved"),
                Some(&json!(true)),
                "conformance: {id} is resolved — its fact must say so after one tick, got {:?}",
                entry
            );
        }
    }

    #[test]
    fn tick_skips_a_retired_lane_before_any_traffic_br4977() {
        // The hub marks a retired lane (its lane card is done/superseded —
        // the base was deleted or the lane was deliberately closed, the
        // BR#4772 drill-residue class). The tick consumes the status snapshot
        // and NOTHING else: no lease, no release, no workdir spin-up — a
        // further mock request would exhaust the script loud.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "retired": true, "queue": [], "currently": null, "stop": null } ] })),
        ]);
        let mut ctx = test_ctx(&hub);
        tick(&mut ctx).unwrap();
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(names, vec!["train_status"], "a retired lane must not be leased or driven, got {:?}", names);
    }

    // ---------- BR#5186: all-terminal reseed — a live repo keeps its lane ----------
    // The BR#5130 incident shape (2026-10-30): reconcile closed the standing
    // lane card done off stale provenance; at 07:54Z the tick logged "lane
    // retired (lane card closed) — skipping" and bridge@main died for lack of
    // a card. These drills pin the tri-state law: base LIVE (executor probe)
    // ⇒ reseed + drive; base MISSING ⇒ the BR#4977 refusal stands; NO SIGNAL
    // ⇒ fail-closed, no reseed on a guess.

    fn base_probe_stub_live(_repo: &str, _base: &str) -> BaseProbe {
        BaseProbe::Live
    }
    fn base_probe_stub_missing(_repo: &str, _base: &str) -> BaseProbe {
        BaseProbe::Missing
    }
    fn base_probe_stub_no_signal(_repo: &str, _base: &str) -> BaseProbe {
        BaseProbe::NoSignal
    }

    #[test]
    fn all_terminal_lane_reseeds_and_drives_when_base_is_live_br5186() {
        // The exact call script the incident demanded: train_status (the one
        // visibly-retired row) → train_lane with base_live=true (the reseed
        // ask) → acquire (the fresh card's inherited config rides it) → the
        // BR#5114 empty-queue main-health publish (the fresh card's queue is
        // empty, so the walk stamps it before idling) → release_if_idle's
        // status + release. A further mock request would exhaust the script
        // loud.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "retired": true, "queue": [], "currently": null, "stop": null } ] })),
            // the op returns the raw SQL row — meta rides as a JSON string
            // (the parse the executor must survive)
            ok(json!({ "id": "BR#5199", "status": "blocked", "meta": json!({ "lane": { "repo": "state-vector/bridge", "base": "main", "required_workflows": ["Test"], "ci_typical_minutes": 17, "burst_max": 5, "key": "state-vector/bridge@main" }, "lease": null, "currently": null, "stop": null }).to_string() })),
            ok(json!({ "note": "lease granted — lane was free" })),
            // the BR#5114 empty-queue main-health observation publish
            ok(json!({ "ok": true })),
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "card": "BR#5199", "retired": false, "currently": null, "stop": null } ] })),
            ok(json!({ "note": "lease released — idle" })),
        ]);
        let mut ctx = test_ctx(&hub);
        ctx.base_probe_stub = Some(base_probe_stub_live);
        tick(&mut ctx).unwrap();
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(
            names,
            vec!["train_status", "train_lane", "train_lease", "train_queue_facts", "train_status", "train_lease"],
            "reseed + drive in one tick, got {:?}",
            names
        );
        let lane_args = call_args(&recorded[1]);
        assert_eq!(
            lane_args.get("base_live").and_then(|v| v.as_bool()),
            Some(true),
            "the reseed ask must carry the executor's first-hand live-base evidence"
        );
        let acquire_args = call_args(&recorded[2]);
        assert_eq!(
            acquire_args.get("required_workflows").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1),
            "the fresh card's inherited lane config must ride the acquire"
        );
    }

    #[test]
    fn deleted_base_keeps_the_retirement_no_reseed_br5186() {
        // The BR#4772 drill-residue class: the base branch is GONE. The probe
        // answers Missing — the BR#4977 refusal stands: no train_lane ask, the
        // tick consumes the snapshot and NOTHING else (a further mock request
        // would exhaust the script loud).
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "retired": true, "queue": [], "currently": null, "stop": null } ] })),
        ]);
        let mut ctx = test_ctx(&hub);
        ctx.base_probe_stub = Some(base_probe_stub_missing);
        tick(&mut ctx).unwrap();
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(names, vec!["train_status"], "a missing base is a real retirement — no reseed ask, got {:?}", names);
    }

    #[test]
    fn no_signal_probe_never_reseeds_br5186() {
        // gh absent / network down / auth broken: fail-closed — the refusal
        // stands and a flaky environment can never reseed on a guess.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "retired": true, "queue": [], "currently": null, "stop": null } ] })),
        ]);
        let mut ctx = test_ctx(&hub);
        ctx.base_probe_stub = Some(base_probe_stub_no_signal);
        tick(&mut ctx).unwrap();
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(names, vec!["train_status"], "no signal ⇒ no reseed, got {:?}", names);
    }

    #[test]
    fn not_found_is_the_only_missing_branch_signal_br4977() {
        // The base-existence probe retires a lane ONLY on gh's definitive
        // 404 — transient failures (auth, network, gh absent) fail open so a
        // flaky environment can never silently retire live lanes.
        assert!(not_found_err("gh api repos/o/r/branches/dead failed (exit status 1): gh: Not found (HTTP 404)"));
        assert!(!not_found_err("gh: To request access run `gh auth login`"));
        assert!(!not_found_err("dial tcp 1.2.3.4:443: connection refused"));
    }

    #[test]
    fn classify_login_pins_the_identity_law_br4489() {
        // The doctor and the claim-time gate share this decision point: a
        // worker-allowlist login is Worker, anything else (including case
        // variants and blanks) is Personal/Unknown — fail-closed.
        let ids = vec!["detached-cody".to_string()];
        assert_eq!(classify_login("detached-cody", &ids), IdentityClass::Worker("detached-cody".into()));
        assert_eq!(classify_login("  Detached-Cody ", &ids), IdentityClass::Worker("Detached-Cody".into()), "classification is case-insensitive, label preserved");
        assert_eq!(classify_login("rayh", &ids), IdentityClass::Personal("rayh".into()));
        assert!(matches!(classify_login("", &ids), IdentityClass::Unknown(_)), "empty probe → Unknown (fail-closed, re-probes)");
    }

    #[test]
    fn merge_403_self_demotes_for_the_process_lifetime_br4489() {
        // A permission refusal mid-drive: the lease is released IMMEDIATELY
        // (a demoted holder must not park the lane) and the very next tick
        // claims nothing — the demote outlives any gh re-classification.
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease granted — lane was free" })), // acquire
            Err("gh api repos/x/y/pulls/9: 403 Permission denied (resource not accessible by personal access token)".into()), // get_artefact refused
            ok(json!({ "note": "lease released — write refused" })), // release
        ]);
        let mut ctx = test_ctx(&hub);
        drive_lane(&mut ctx, &lane());
        assert!(ctx.demoted.is_some(), "403 must demote the host");
        drive_lane(&mut ctx, &lane()); // demoted: must not touch the hub at all
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(
            names,
            vec!["train_lease", "get_artefact", "train_lease"],
            "expected acquire → refused read → release, then ZERO calls from the demoted tick, got {names:?}"
        );
        let release = call_args(&recorded[2]);
        assert_eq!(release.get("action").and_then(|v| v.as_str()), Some("release"), "the demote must release the lease, not let it lapse");
    }

    #[test]
    fn identity_cache_reprobes_after_five_minutes_br4489() {
        // The ≤5-min cache, deterministically: the allowlist is a sentinel no
        // real gh login can match, so ANY probe classifies non-Worker. A fresh
        // Worker classification must stand WITHOUT probing; a stale one MUST
        // re-probe (and therefore refuse).
        let (hub, _calls) = mock_hub(vec![]);
        let mut ctx = test_ctx(&hub);
        ctx.worker_identities = vec!["test-only-no-such-worker".into()];
        ctx.identity = Some(IdentityClass::Worker("test-only-no-such-worker".into()));
        ctx.identity_probed_ms = now_ms();
        assert!(ctx.write_allowed(), "fresh classification is authoritative inside the window — a probe would have refused");
        ctx.identity_probed_ms = now_ms().saturating_sub(6 * 60_000);
        assert!(!ctx.write_allowed(), "outside the window the gate must re-probe gh (which cannot classify the sentinel as Worker)");
        assert!(ctx.identity_probed_ms >= now_ms().saturating_sub(5_000), "the re-probe must refresh the probe clock");
    }

    // ---------- BR#4694: the train canary ----------

    #[test]
    fn canary_card_detected_by_meta_or_tag_never_by_default() {
        // the canary stamps meta.canary=true on its fixture card; the
        // train-canary tag is the accepted alias. Anything else is NOT canary.
        assert!(card_is_canary(&json!({ "meta": { "canary": true } })));
        assert!(card_is_canary(&json!({ "tags": ["merge-train", "train-canary"], "meta": {} })));
        assert!(!card_is_canary(&json!({ "meta": { "canary": false } })), "explicit false is not canary");
        assert!(!card_is_canary(&json!({ "meta": {} })));
        assert!(!card_is_canary(&json!({})));
        assert!(!card_is_canary(&json!({ "tags": ["canary"] })), "the hub self-canary tag (BR#4177) must not trip the train canary");
    }

    #[test]
    fn canary_event_stamp_appears_only_when_canary() {
        let mut plain = json!({ "repo": "r", "kind": "merged", "pr": 7 });
        stamp_canary(&mut plain, false);
        assert!(plain.get("canary").is_none(), "a missing key means not-canary (legacy hubs + metrics filter key on presence)");
        let mut ev = json!({ "repo": "r", "kind": "merged", "pr": 7 });
        stamp_canary(&mut ev, true);
        assert_eq!(ev.get("canary"), Some(&json!(true)));
    }

    // ---------- BR#4170: the reconcile leg ----------

    #[test]
    fn reconcile_interval_clamp_bounds_and_default() {
        // the read-only leg may neither hammer GitHub nor go stale for a day
        assert_eq!(clamp_reconcile_interval_secs(1800), 1800);
        assert_eq!(clamp_reconcile_interval_secs(0), 300);
        assert_eq!(clamp_reconcile_interval_secs(299), 300);
        assert_eq!(clamp_reconcile_interval_secs(21_600), 21_600);
        assert_eq!(clamp_reconcile_interval_secs(u64::MAX), 21_600);
    }

    #[test]
    fn reconcile_config_defaults_on_with_30min_cadence() {
        // SEQUENTIAL env mutations (same-process tests share env): the two
        // from_runner reads below must never interleave with each other.
        // Absent env → the leg is ON (the invariant must not depend on the
        // gateway operator remembering it exists) at the default 1800s.
        std::env::remove_var("RECONCILE_ENABLED");
        let cfg = DaemonTrainConfig::from_runner("http://hub.test", "tok", Some("unit"));
        assert!(cfg.reconcile_enabled, "reconcile defaults ON");
        assert_eq!(cfg.reconcile_interval_ms, 1800 * 1000);
        // the off switch is independent of the train leg's
        std::env::set_var("RECONCILE_ENABLED", "0");
        let cfg = DaemonTrainConfig::from_runner("http://hub.test", "tok", Some("unit"));
        assert!(!cfg.reconcile_enabled);
        assert!(cfg.enabled, "train leg unaffected");
        std::env::remove_var("RECONCILE_ENABLED");
    }

    #[test]
    fn pr_payload_passes_rows_through_and_drops_junk() {
        // the daemon never decides what a PR is — objects ride unchanged,
        // everything else is dropped (the hub's normalizePr would too, but
        // the leg must not ship noise)
        let rows = json!([
            { "number": 7, "title": "x", "reviewDecision": "APPROVED" },
            "garbage",
            42,
            null,
            { "number": 9 }
        ]);
        let out = pr_payload(&rows);
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].get("number").and_then(|v| v.as_i64()), Some(7));
        assert_eq!(arr[1].get("number").and_then(|v| v.as_i64()), Some(9));
        // a non-array gh answer ships as an empty payload, never an error —
        // the hub's join decides what that means (a full missing sweep!)
        assert_eq!(pr_payload(&json!("oops")).as_array().unwrap().len(), 0);
    }

    // ---------- BR#3935: the local git plumbing is three-valued ----------

    /// A throwaway work clone with a bare `origin`, for the LOCAL git
    /// plumbing verdicts (trial_merge / is_ancestor / fetch_pr_head never
    /// touch the hub or gh). BR#3935 pins the three-valued law there:
    /// clean / conflict / git-FAILURE — the third is an Err, never a
    /// silently-folded verdict.
    struct Repo {
        dir: std::path::PathBuf,
        base_dir: std::path::PathBuf,
    }

    impl Repo {
        fn new(tag: &str) -> Repo {
            let base_dir = std::env::temp_dir().join(format!("br3935-{}-{}", tag, std::process::id()));
            let _ = std::fs::remove_dir_all(&base_dir);
            std::fs::create_dir_all(&base_dir).unwrap();
            let run = |dir: &std::path::Path, args: &[&str]| {
                let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
                assert!(out.status.success(), "git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr));
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            run(&base_dir, &["init", "-q", "--bare", "origin.git"]);
            let work = base_dir.join("work");
            run(&base_dir, &["init", "-q", "-b", "main", "work"]);
            run(&work, &["config", "user.email", "train@test"]);
            run(&work, &["config", "user.name", "train"]);
            // BR#5252: hermetic on signing machines — a global commit-gpgsign
            // (1Password SSH agent) breaks `git commit` in a non-interactive
            // test process; the fixture's commits must never sign.
            run(&work, &["config", "commit.gpgsign", "false"]);
            run(&work, &["remote", "add", "origin", base_dir.join("origin.git").to_str().unwrap()]);
            std::fs::write(work.join("f.txt"), "base line\n").unwrap();
            run(&work, &["add", "."]);
            run(&work, &["commit", "-q", "-m", "base"]);
            run(&work, &["push", "-q", "-u", "origin", "main"]);
            Repo { dir: work, base_dir }
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git").args(args).current_dir(&self.dir).output().unwrap();
            assert!(out.status.success(), "git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        /// New branch off main editing f.txt; returns the new head sha.
        fn side_commit(&self, branch: &str, content: &str) -> String {
            self.git(&["checkout", "-q", "-b", branch, "main"]);
            std::fs::write(self.dir.join("f.txt"), format!("{content}\n")).unwrap();
            self.git(&["commit", "-q", "-am", branch]);
            self.git(&["rev-parse", "HEAD"])
        }

        /// Advance main itself (f.txt), push; returns the new main head sha.
        fn advance_main(&self, content: &str) -> String {
            self.git(&["checkout", "-q", "main"]);
            std::fs::write(self.dir.join("f.txt"), format!("{content}\n")).unwrap();
            self.git(&["commit", "-q", "-am", "main advances"]);
            self.git(&["push", "-q", "origin", "main"]);
            self.git(&["rev-parse", "main"])
        }

        /// A Ctx for the LOCAL git-plumbing verdicts only: it never talks to
        /// the hub (trial_merge / is_ancestor / fetch_pr_head shell out to
        /// git in `workdir` and touch nothing else).
        fn ctx(&self) -> Ctx {
            Ctx {
                operation_deadline: None,
            preparation_scan: HashMap::new(),
                http: reqwest::blocking::Client::new(),
                hub: String::new(),
                token: String::new(),
                holder: String::new(),
                interval_ms: 45_000,
                method: "merge".into(),
                workdir: self.dir.to_string_lossy().to_string(),
                lane_filter: None,
                once: true,
                allow_empty_workflows: false,
                rpc_id: 0,
                in_process: false,
                session: String::new(),
                worker_identities: vec![],
                identity: None,
                identity_probed_ms: 0,
                identity_announced: None,
                demoted: None,
                skip_log_ms: 0,
                lane_allow: vec![],
                workdir_override: None,
                base_probe: false, // local git-plumbing verdicts only — no gh
                base_probe_stub: None,
                last_action: String::new(),
                last_action_ms: now_ms(),
                stall: std::collections::HashMap::new(),
                method_sub: std::collections::HashMap::new(),
                tick_batch: Vec::new(),
                tick_attempted: false,
                tick_landed: 0,
                tick_error: None,
                tick_deferred: None,
                auto_rerun_shas: std::collections::HashSet::new(),
                auto_deploy_dispatched_shas: std::collections::HashMap::new(),
                cancelled_redundant_runs: std::collections::HashSet::new(),
                apply_proof_by_attempt: std::collections::HashMap::new(),
                rerun_failed_runs: std::collections::HashSet::new(),
                #[cfg(test)]
                sh_mock: None,
                last_lane_card: None,
            }
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base_dir);
        }
    }

    #[test]
    fn saved_scan_uses_the_shared_contract_and_handles_queue_changes_br7736() {
        let fixture: Vec<Value> = serde_json::from_str(include_str!("../../../contracts/fixtures/train-scan.json")).unwrap();
        let queue = vec![json!({"id":"BR#1"}), json!({"id":"BR#2"}), json!({"id":"BR#3"})];
        for value in fixture {
            let scan: QueueScan = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(&scan).unwrap(), value);
            assert_eq!(queue_scan_order(&queue, &scan), if matches!(scan, QueueScan::Complete) {vec![0,1,2]} else {vec![2,0,1]});
            assert!(queue_scan_order(&[], &scan).is_empty());
        }
        assert_eq!(queue_scan_order(&queue, &QueueScan::Checking{after_id:"removed-task".into()}),vec![0,1,2]);
    }

    #[test]
    fn batch_progress_and_write_guards_survive_failures_br7736() {
        for scenario in [
            "lookup", "repair", "revoked", "main-red", "lost-reply", "unknown-reply",
            "restart", "historical", "stopped-root-fix", "stopped-stale-root-fix",
            "stopped-workflow-root-fix", "stopped-workflow-stale-root-fix",
            "stopped-workflow-retry", "stopped-workflow-branch-retry",
        ] {
            let repo = Repo::new(scenario);
            let head = repo.side_commit("ready", "reviewed change");
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/2/head"]);
            let base = repo.git(&["rev-parse", "main"]);
            let workflow_required = scenario.starts_with("stopped-workflow-");
            let stopped = workflow_required || matches!(scenario, "stopped-root-fix" | "stopped-stale-root-fix");
            let mut card = json!({ "id": "BR#2", "status": "blocked", "meta": {
                "prs": [{ "repo": "o/r", "number": 2, "head_sha_at_acceptance": head }],
                "merge_train": { "state": "queued", "pr": 2 }
            } });
            if stopped {
                card["tags"] = json!(["root-fix", "main-red"]);
                card["meta"]["root_fix"] = json!({
                    "repo": "o/r",
                    "head_sha": if scenario.contains("stale") { BOGUS_SHA } else { base.as_str() },
                });
            }
            let card_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reads = card_reads.clone();
            let (hub, calls) = mock_hub_with(move |params| {
                let args = call_args(params);
                match call_name(params).as_str() {
                    "get_artefact" if args["id"] == "BR#2" => {
                        let mut current = card.clone();
                        if scenario == "revoked" && reads.fetch_add(1, Ordering::SeqCst) > 0 {
                            current["meta"]["prs"][0]["head_sha_at_acceptance"] = json!(BOGUS_SHA);
                        }
                        Ok(current)
                    }
                    "get_artefact" if scenario == "repair" => Ok(json!({ "id": "BR#3", "status": "blocked", "meta": {
                        "prs": [{ "repo": "o/r", "number": 0 }], "merge_train": { "state": "queued", "pr": 3 }
                    } })),
                    "get_artefact" => Err("unrelated task lookup failed".into()),
                    "train_status" => Ok(json!({"lanes":[{"lane":"o/r@main","currently":null}]})),
                    "train_history" => Ok(json!({"events":[]})),
                    "train_ci" => Ok(json!({"decided":"pending"})),
                    "train_lease" | "train_queue_facts" | "train_event" | "train_observe_deploy" => Ok(json!({})),
                    other => panic!("unexpected hub operation {other}"),
                }
            });
            let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let write_count = writes.clone();
            let merged = std::sync::Arc::new(AtomicBool::new(false));
            let merged_c = merged.clone();
            let base_reads = std::sync::atomic::AtomicUsize::new(0);
            let mut ctx = test_ctx(&hub);
            ctx.workdir = repo.dir.to_string_lossy().to_string();
            ctx.base_probe = true;
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                if cmd != "gh" { return None; }
                if args.first() == Some(&"pr") {
                    if args[1] == "merge" {
                        write_count.fetch_add(1, Ordering::SeqCst);
                        merged_c.store(true, Ordering::SeqCst);
                        return Some(if matches!(scenario, "lost-reply" | "unknown-reply") { Err("reply was lost".into()) } else { Ok(String::new()) });
                    }
                    if scenario == "unknown-reply" && merged_c.load(Ordering::SeqCst) { return Some(Err("GitHub cannot be reached".into())); }
                    let done = merged_c.load(Ordering::SeqCst) || scenario == "historical";
                    if scenario == "historical" {
                        assert!(args.iter().any(|arg| arg.split(',').any(|field| field == "mergedAt")));
                    }
                    return Some(Ok(json!({ "state": if done { "MERGED" } else { "OPEN" }, "headRefOid": head,
                        "mergeable":"MERGEABLE", "mergeStateStatus":"CLEAN",
                        "mergedAt": if scenario == "historical" { Some("2026-10-23T22:12:57Z") } else { None },
                        "mergeCommit": if done { json!({"oid":head}) } else { Value::Null }
                    }).to_string()));
                }
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint == "repos/o/r" { return Some(Ok(json!({"allow_merge_commit":true,"allow_squash_merge":true,"allow_rebase_merge":true}).to_string())); }
                if endpoint.contains("/rules/branches/") { return Some(Ok("[]".into())); }
                if endpoint.ends_with("/commits/main") {
                    base_reads.fetch_add(1, Ordering::SeqCst);
                    return Some(Ok(json!({"sha":base,"committed_at":crate::logging::iso(now_ms())}).to_string()));
                }
                if endpoint.contains("/check-runs?") {
                    let red = endpoint.contains(&base)
                        && (stopped || (scenario == "main-red" && base_reads.load(Ordering::SeqCst) > 1));
                    // GitHub exposes a job name, never the workflow filename.
                    let name = if workflow_required && endpoint.contains(&base) {
                        "post-deploy / Lodestar Operational Health"
                    } else { "Test" };
                    return Some(Ok(json!([{"id":1,"name":name,"status":"completed","conclusion":if red {"failure"} else {"success"}}]).to_string()));
                }
                if endpoint.contains("/actions/runs?") {
                    if workflow_required {
                        let exact_tip_query = endpoint.contains("head_sha=");
                        let new_attempt = base_reads.load(Ordering::SeqCst) > 2
                            && match scenario {
                                "stopped-workflow-retry" => exact_tip_query,
                                "stopped-workflow-branch-retry" => !exact_tip_query,
                                _ => false,
                            };
                        return Some(Ok(json!([{"id":47252195871_i64,
                            "run_attempt":if new_attempt { 3 } else { 2 },"name":"Deploy Dev",
                            "path":".github/workflows/deploy-dev.yml","head_sha":base,
                            "event":"workflow_dispatch",
                            "status":if new_attempt { "in_progress" } else { "completed" },
                            "conclusion":if new_attempt { None } else { Some("failure") },
                            "html_url":"https://github.com/o/r/actions/runs/47252195871"}]).to_string()));
                    }
                    return Some(Ok("[]".into()));
                }
                if endpoint.ends_with("/pulls/2/commits") { return Some(Ok(signature_fixture(args, json!([{"sha":head,"verified":true}])))); }
                panic!("unexpected gh command {args:?}");
            }));
            let mut queue = vec![json!({"id":"BR#3"}), json!({"id":"BR#2"})];
            if scenario == "restart" {
                queue = (0..SCAN_MAX_ENTRIES + 1).map(|i| json!({"id":format!("BR#{}",100+i)})).collect();
                queue.push(json!({"id":"BR#2"}));
            }
            let required = if workflow_required { "deploy-dev.yml" } else { "Test" };
            let mut lane = json!({"queue":queue,"required_workflows":[required]});
            if stopped {
                lane["queue"][1]["root_fix"] = json!(true);
                lane["stop"] = json!({"kind":"base_red","sha":repo.git(&["rev-parse", "main"])});
                lane["currently"] = json!({"phase":"stopped","pr":1});
            }
            let mut result = drive_lane_inner(&mut ctx, &lane, "o/r@main", "o/r", "main", 60_000, 10);
            if scenario == "restart" {
                assert!(result.is_ok());
                assert_eq!(writes.load(Ordering::SeqCst), 0);
                let saved = calls.lock().unwrap().iter().filter(|p| call_name(p) == "train_queue_facts")
                    .last().map(|p| call_args(p)["scan"].clone()).unwrap();
                assert_eq!(saved, json!({"phase":"checking","after_id":format!("BR#{}",100+SCAN_MAX_ENTRIES-1)}));
                lane["queue_facts"] = json!({"scan":saved});
                let mut restarted = test_ctx(&hub);
                restarted.workdir = ctx.workdir.clone();
                restarted.base_probe = true;
                restarted.sh_mock = ctx.sh_mock.clone();
                result = drive_lane_inner(&mut restarted, &lane, "o/r@main", "o/r", "main", 60_000, 10);
            }
            if scenario == "unknown-reply" {
                assert!(result.unwrap_err().contains("Cannot establish whether"));
                assert_eq!(writes.load(Ordering::SeqCst), 1, "unknown write must never be repeated");
            } else {
                assert!(result.is_ok(), "{scenario}: {result:?}");
                let should_merge = !matches!(scenario, "revoked" | "main-red" | "historical"
                    | "stopped-stale-root-fix" | "stopped-workflow-stale-root-fix"
                    | "stopped-workflow-retry" | "stopped-workflow-branch-retry");
                assert_eq!(writes.load(Ordering::SeqCst), usize::from(should_merge), "{scenario}");
                let calls = calls.lock().unwrap();
                assert_eq!(calls.iter().any(|p| call_name(p) == "train_ci"), should_merge, "successful work still owes deployment checks");
                if scenario == "repair" { assert!(calls.iter().any(|p| call_name(p) == "train_event" && call_args(p)["kind"] == "bounced")); }
                if scenario == "main-red" { assert!(calls.iter().any(|p| call_name(p) == "train_queue_facts" && call_args(p).pointer("/base_state/verdict") == Some(&json!("red")))); }
                if scenario == "historical" {
                    let receipt = calls.iter().find(|p| call_name(p) == "train_event" && call_args(p)["kind"] == "merged").unwrap();
                    assert_eq!(call_args(receipt)["merged_at"], json!(1_792_793_577_000_u64));
                }
            }
        }
    }

    #[test]
    fn merged_pre_pass_stamps_unstamped_merged_cars_on_sight_br15528() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let merged_gh = |n: i64| {
            json!({
                "state": "MERGED", "headRefOid": format!("{n:040x}"),
                "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                "mergedAt": "2026-10-23T22:12:57Z",
                "mergeCommit": { "oid": format!("{n:039x}a") },
            })
            .to_string()
        };
        let open_gh = json!({
            "state": "OPEN", "headRefOid": "e".repeat(40),
            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "mergeCommit": Value::Null,
        })
        .to_string();

        // 1) an already-merged queued car is stamped from live GitHub with the
        //    REAL merge time; a second pass (ledger now shows the row) is
        //    gh-free and stamps nothing; an open pr is left to the walk.
        let stamps = Arc::new(AtomicUsize::new(0));
        let stamped_row = Arc::new(AtomicBool::new(false));
        let stamps_c = stamps.clone();
        let stamped_row_c = stamped_row.clone();
        let (hub, calls) = mock_hub_with(move |params| {
            match call_name(params).as_str() {
                "train_history" => {
                    if stamped_row_c.load(Ordering::SeqCst) {
                        Ok(json!({ "events": [ { "pr": 2, "kind": "merged" } ] }))
                    } else {
                        Ok(json!({ "events": [] }))
                    }
                }
                "train_event" => {
                    stamps_c.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({}))
                }
                "train_lease" => Ok(json!({})),
                other => panic!("unexpected hub operation {other}"),
            }
        });
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        ctx.sh_mock = Some(Arc::new(move |cmd, args| {
            if cmd != "gh" || args.first() != Some(&"pr") || args[1] != "view" {
                panic!("pre-pass must only gh pr view, got {cmd} {args:?}");
            }
            let pr: i64 = args[2].parse().unwrap();
            Some(Ok(if pr == 2 { merged_gh(pr) } else { open_gh.clone() }))
        }));
        let lane = json!({ "queue": [ { "id": "BR#2", "pr": 2 }, { "id": "BR#3", "pr": 3 } ] });
        merged_pre_pass(&mut ctx, "o/r@main", "o/r", "main", &lane);
        assert_eq!(stamps.load(Ordering::SeqCst), 1, "one merged car stamped");
        let ev = calls
            .lock()
            .unwrap()
            .iter()
            .find(|p| call_name(p) == "train_event")
            .map(|p| call_args(p).clone())
            .unwrap();
        assert_eq!(ev["kind"], json!("merged"));
        assert_eq!(ev["pr"], json!(2));
        assert_eq!(ev["base"], json!("main"));
        assert_eq!(ev["task_id"], json!("BR#2"));
        assert_eq!(ev["merged_at"], json!(1_792_793_577_000_u64), "the REAL merge time rides the stamp (hub historical guard)");
        stamped_row.store(true, Ordering::SeqCst);
        merged_pre_pass(&mut ctx, "o/r@main", "o/r", "main", &lane);
        assert_eq!(stamps.load(Ordering::SeqCst), 1, "the stamped ledger row skips the car gh-free — no duplicate event");

        // 2) the per-tick gh budget: 20 unstamped merged cars → exactly
        //    MERGED_PRE_PASS_MAX_GH_CALLS stamps; the rest ride the next tick.
        let stamps = Arc::new(AtomicUsize::new(0));
        let views = Arc::new(AtomicUsize::new(0));
        let views_c = views.clone();
        let stamps_c = stamps.clone();
        let (hub, _calls) = mock_hub_with(move |params| match call_name(params).as_str() {
            "train_history" => Ok(json!({ "events": [] })),
            "train_event" => {
                stamps_c.fetch_add(1, Ordering::SeqCst);
                Ok(json!({}))
            }
            "train_lease" => Ok(json!({})),
            other => panic!("unexpected hub operation {other}"),
        });
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        ctx.sh_mock = Some(Arc::new(move |cmd, args| {
            if cmd != "gh" || args.first() != Some(&"pr") || args[1] != "view" {
                panic!("pre-pass must only gh pr view, got {cmd} {args:?}");
            }
            views_c.fetch_add(1, Ordering::SeqCst);
            let pr: i64 = args[2].parse().unwrap();
            Some(Ok(merged_gh(pr)))
        }));
        let lane = json!({ "queue": (1..=20).map(|i| json!({ "id": format!("BR#{i}"), "pr": i })).collect::<Vec<_>>() });
        merged_pre_pass(&mut ctx, "o/r@main", "o/r", "main", &lane);
        assert_eq!(stamps.load(Ordering::SeqCst), MERGED_PRE_PASS_MAX_GH_CALLS);
        assert_eq!(views.load(Ordering::SeqCst), MERGED_PRE_PASS_MAX_GH_CALLS);

        // 3) hermetic drills (base_probe=false) make zero hub calls.
        let (hub, calls) = mock_hub_with(|_| panic!("pre-pass must be silent when base_probe is off"));
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = false;
        let lane = json!({ "queue": [ { "id": "BR#2", "pr": 2 } ] });
        merged_pre_pass(&mut ctx, "o/r@main", "o/r", "main", &lane);
        assert_eq!(calls.lock().unwrap().len(), 0);
    }

    #[test]
    fn reviewed_independent_heads_batch_without_rewrites_and_fence_main_changes() {
        use std::sync::atomic::AtomicUsize;

        for scenario in ["batch-green", "batch-red", "batch-external-advance", "batch-own-checks-starting",
            "batch-own-checks-unreadable", "batch-own-workflows-unreadable", "batch-starting-base-empty",
            "batch-recompute-recovers", "batch-recompute-never", "batch-recompute-head-changed",
            "batch-recompute-foreign-tip", "batch-recompute-read-error", "batch-recompute-red-check",
            "batch-recompute-incomplete-checks", "batch-recompute-red-tip"] {
            let red_after_first = scenario == "batch-red";
            let red_during_recompute = scenario == "batch-recompute-red-tip";
            let external_advance = scenario == "batch-external-advance";
            let repo = Repo::new(scenario);
            let first = repo.side_commit("first", "first reviewed change");
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
            repo.git(&["checkout", "-q", "main"]);
            std::fs::write(repo.dir.join("base-only.txt"), "independent main advance\n").unwrap();
            repo.git(&["add", "base-only.txt"]);
            repo.git(&["commit", "-qm", "main advances after first candidate CI"]);
            repo.git(&["push", "-q", "origin", "main"]);
            let base = repo.git(&["rev-parse", "HEAD"]);
            assert!(!repo.ctx().is_ancestor(&base, &first).unwrap());
            repo.git(&["checkout", "-qb", "second", &base]);
            std::fs::write(repo.dir.join("second.txt"), "second reviewed change\n").unwrap();
            repo.git(&["add", "second.txt"]);
            repo.git(&["commit", "-qm", "independent second change tested on the same base"]);
            let second = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/2/head"]);
            repo.git(&["checkout", "-qb", "third", &base]);
            std::fs::write(repo.dir.join("third.txt"), "third reviewed change\n").unwrap();
            repo.git(&["add", "third.txt"]);
            repo.git(&["commit", "-qm", "independent third reviewed change"]);
            let third = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/3/head"]);
            repo.git(&["checkout", "-q", "main"]);
            repo.git(&["merge", "--no-ff", "-qm", "first merge", "first"]);
            let first_merge = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["merge", "--no-ff", "-qm", "second merge", "second"]);
            let second_merge = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["merge", "--no-ff", "-qm", "third merge", "third"]);
            let third_merge = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["reset", "--hard", &base]);
            repo.git(&["commit", "--allow-empty", "-qm", "unrelated main advance during selection"]);
            let unrelated_tip = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["reset", "--hard", &base]);
            let heads = [first, second, third];
            let merge_shas = [first_merge, second_merge, third_merge];
            let queue = (1..=3).map(|i| json!({"id":format!("BR#{i}")})).collect::<Vec<_>>();
            let queue_c = queue.clone();
            let cards = heads.iter().enumerate().map(|(i, head)| json!({"id":format!("BR#{}",i+1),"status":"blocked","meta":{
                "prs":[{"repo":"o/r","number":i+1,"head_sha_at_acceptance":head}],"merge_train":{"state":"queued","pr":i+1}
            }})).collect::<Vec<_>>();
            let (hub, calls) = mock_hub_with(move |params| match call_name(params).as_str() {
                "get_artefact" => {
                    let i = call_args(params)["id"].as_str().unwrap().trim_start_matches("BR#").parse::<usize>().unwrap() - 1;
                    Ok(cards[i].clone())
                },
                "train_history" => Ok(json!({"events":[]})),
                "train_status" => Ok(json!({"lanes":[{"lane":"o/r@main","queue":queue_c}]})),
                "train_ci" => Ok(json!({"decided":if red_after_first || red_during_recompute {"stopped"} else {"pending"}})),
                "train_lease" | "train_queue_facts" | "train_event" => Ok(json!({})),
                other => panic!("unexpected hub command {other}"),
            });
            let landed = std::sync::Arc::new(Mutex::new(Vec::new()));
            let landed_c = landed.clone();
            let starting_base = base.clone();
            let current_base = Mutex::new(base);
            let base_reads = AtomicUsize::new(0);
            let post_merge_reads: [AtomicUsize; 3] = std::array::from_fn(|_| AtomicUsize::new(0));
            let dir = repo.dir.clone();
            let mut ctx = test_ctx(&hub);
            ctx.workdir = repo.dir.to_string_lossy().to_string();
            ctx.base_probe = true;
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                if cmd != "gh" { return None; }
                if args.first() == Some(&"pr") {
                    let i = args[2].parse::<usize>().unwrap()-1;
                    let merge_sha = &merge_shas[i];
                    if args[1] == "merge" {
                        assert!(args.contains(&"--match-head-commit") && args.contains(&heads[i].as_str()));
                        assert!(!args.contains(&"--admin"));
                        assert!(Command::new("git").args(["push","-q","origin",&format!("{merge_sha}:main")]).current_dir(&dir).status().unwrap().success());
                        landed_c.lock().unwrap().push(i+1);
                        *current_base.lock().unwrap() = merge_sha.clone();
                        return Some(Ok(String::new()));
                    }
                    let landed = landed_c.lock().unwrap();
                    let done = landed.contains(&(i+1));
                    if scenario.starts_with("batch-recompute-") && !done && !landed.is_empty() {
                        let read = post_merge_reads[i].fetch_add(1, Ordering::SeqCst);
                        if read == 0 || scenario == "batch-recompute-never" {
                            return Some(Ok(json!({"state":"OPEN","headRefOid":heads[i],
                                "mergeable":null,"mergeStateStatus":"UNKNOWN"}).to_string()));
                        }
                        if scenario == "batch-recompute-head-changed" {
                            return Some(Ok(json!({"state":"OPEN","headRefOid":"a".repeat(40),
                                "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN"}).to_string()));
                        }
                        if scenario == "batch-recompute-read-error" {
                            return Some(Err("GitHub PR read timed out".into()));
                        }
                    }
                    return Some(Ok(json!({"state":if done {"MERGED"} else {"OPEN"},"headRefOid":heads[i],
                        "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","mergeCommit":if done {json!({"oid":merge_sha})} else {Value::Null}}).to_string()));
                }
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint == "repos/o/r" { return Some(Ok(json!({"allow_merge_commit":true,"allow_squash_merge":true,"allow_rebase_merge":true}).to_string())); }
                if endpoint.contains("/rules/branches/") {
                    return Some(Ok(json!([{"type":"required_status_checks","parameters":{
                        "strict_required_status_checks_policy":false,"required_status_checks":[{"context":"Test"}]
                    }}]).to_string()));
                }
                assert!(!endpoint.ends_with("/update-branch"), "the batch must not rewrite an accepted head");
                if endpoint.ends_with("/commits/main") {
                    let moved = (external_advance && base_reads.fetch_add(1, Ordering::SeqCst) > 0)
                        || (scenario == "batch-recompute-foreign-tip" && post_merge_reads[1].load(Ordering::SeqCst) > 0);
                    let live_base = if moved { unrelated_tip.clone() } else { current_base.lock().unwrap().clone() };
                    return Some(Ok(json!({"sha":live_base,"committed_at":crate::logging::iso(now_ms())}).to_string()));
                }
                if endpoint.contains("/check-runs?") {
                    if endpoint.contains(&merge_shas[0]) {
                        match scenario {
                            "batch-own-checks-starting" | "batch-own-workflows-unreadable" =>
                                return Some(Ok(json!([{"id":2,"name":"Reasoning path scope","status":"queued","conclusion":null}]).to_string())),
                            "batch-own-checks-unreadable" => return Some(Err("GitHub check read timed out".into())),
                            _ => {},
                        }
                    }
                    if scenario == "batch-starting-base-empty" && endpoint.contains(&starting_base) {
                        return Some(Ok("[]".into()));
                    }
                    let red_tip = endpoint.contains(&merge_shas[0])
                        && (red_after_first || (red_during_recompute && post_merge_reads[1].load(Ordering::SeqCst) > 0));
                    let red_head = scenario == "batch-recompute-red-check" && heads.iter().enumerate().any(|(i, head)| {
                        endpoint.contains(head) && post_merge_reads[i].load(Ordering::SeqCst) >= 2
                    });
                    let red = red_tip || red_head;
                    return Some(Ok(json!([{"id":1,"name":"Test","status":"completed","conclusion":if red {"failure"} else {"success"}}]).to_string()));
                }
                if endpoint.contains("/actions/runs?") {
                    if (scenario == "batch-own-workflows-unreadable" && endpoint.contains(&merge_shas[0]))
                        || (scenario == "batch-recompute-incomplete-checks" && heads.iter().enumerate().any(|(i, head)| {
                            endpoint.contains(head) && post_merge_reads[i].load(Ordering::SeqCst) >= 2
                        })) {
                        return Some(Err("GitHub workflow read timed out".into()));
                    }
                    return Some(Ok("[]".into()));
                }
                if let Some(pr) = endpoint.strip_prefix("repos/o/r/pulls/").and_then(|path| path.strip_suffix("/commits")) {
                    let i = pr.parse::<usize>().unwrap() - 1;
                    return Some(Ok(signature_fixture(args, json!([{"sha":heads[i],"verified":true}]))));
                }
                panic!("unexpected gh command {args:?}");
            }));
            drive_lane_inner(&mut ctx, &json!({"queue":queue,"required_workflows":["Test"]}),
                "o/r@main","o/r","main",60_000,10).unwrap();
            let expected = match scenario {
                "batch-external-advance" | "batch-starting-base-empty" => vec![],
                "batch-red" | "batch-own-checks-unreadable" | "batch-own-workflows-unreadable"
                | "batch-recompute-never" | "batch-recompute-head-changed" | "batch-recompute-foreign-tip"
                | "batch-recompute-read-error" | "batch-recompute-red-check" | "batch-recompute-incomplete-checks"
                | "batch-recompute-red-tip" => vec![1],
                _ => vec![1, 2, 3],
            };
            assert_eq!(*landed.lock().unwrap(), expected, "{scenario}");
            let calls = calls.lock().unwrap();
            let receipts = calls.iter().filter(|p| call_name(p)=="train_event" && call_args(p)["kind"]=="merged").count();
            assert_eq!(receipts, expected.len());
            assert_eq!(calls.iter().filter(|p| call_name(p)=="train_ci").count(), usize::from(!expected.is_empty()),
                "one final deployment check for the landed batch");
        }
    }

    #[test]
    fn train_commands_drain_large_output_and_bound_descendants_br7736() {
        let mut output = Command::new("sh");
        output.args(["-c", "dd if=/dev/zero bs=262144 count=1 2>/dev/null"]);
        let result = train_command_output(output, Duration::from_secs(3)).unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), 256 * 1024);
        let mut hung = Command::new("sh");
        hung.args(["-c", "sleep 30 & wait"]);
        let started = Instant::now();
        assert!(train_command_output(hung, Duration::from_millis(100)).unwrap_err().contains("inspect GitHub"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn ready_candidate_survives_draft_review_hold_and_unrelated_lookup_failure() {
        let repo = Repo::new("unrelated-read-failure");
        let current = repo.side_commit("ready", "reviewed change");
        repo.git(&["push", "-q", "origin", "HEAD:refs/pull/2/head"]);
        let base = repo.git(&["rev-parse", "main"]);
        let card = json!({ "id": "BR#2", "status": "blocked", "meta": {
            "prs": [{ "repo": "o/r", "number": 2, "head_sha_at_acceptance": current }],
            "merge_train": { "state": "queued", "pr": 2 }
        } });
        let (hub, calls) = mock_hub_with(move |params| match call_name(params).as_str() {
            "get_artefact" if call_args(params)["id"] == "BR#2" => Ok(card.clone()),
            "get_artefact" if matches!(call_args(params)["id"].as_str(), Some("BR#4" | "BR#5")) => {
                let pr = if call_args(params)["id"] == "BR#4" { 4 } else { 5 };
                Ok(json!({ "status": "blocked", "meta": { "prs": [{"repo":"o/r", "number":pr}] } }))
            }
            "get_artefact" => Err("unrelated task lookup timed out".into()),
            "train_history" => Ok(json!({"events":[]})),
            "train_ci" => Ok(json!({"decided":"pending"})),
            "train_lease" | "train_queue_facts" | "train_event" => Ok(json!({})),
            other => panic!("unexpected hub command {other}"),
        });
        let mut ctx = test_ctx(&hub);
        ctx.workdir = repo.dir.to_string_lossy().to_string();
        ctx.base_probe = true;
        let merged = std::sync::Arc::new(AtomicBool::new(false));
        let merged_c = merged.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            if cmd != "gh" { return None; }
            if args.first() == Some(&"pr") {
                if args[1] == "merge" {
                    assert_eq!(args[2], "2");
                    merged_c.store(true, Ordering::SeqCst);
                    return Some(Ok(String::new()));
                }
                if matches!(args[2], "4" | "5") {
                    return Some(Ok(json!({"state":"OPEN", "headRefOid":current, "mergeable":"MERGEABLE",
                        "mergeStateStatus":"CLEAN", "isDraft":args[2] == "4",
                        "reviewDecision":if args[2] == "5" { "CHANGES_REQUESTED" } else { "" }}).to_string()));
                }
                let done = merged_c.load(Ordering::SeqCst);
                return Some(Ok(json!({ "state": if done { "MERGED" } else { "OPEN" },
                    "headRefOid": current, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                    "mergeCommit": if done { json!({ "oid": current }) } else { Value::Null }
                }).to_string()));
            }
            let endpoint = args.get(1).copied().unwrap_or("");
            if endpoint == "repos/o/r" { return Some(Ok(json!({ "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": true }).to_string())); }
            if endpoint.contains("/rules/branches/") { return Some(Ok("[]".into())); }
            if endpoint.ends_with("/commits/main") { return Some(Ok(json!({ "sha": base, "committed_at": crate::logging::iso(now_ms()) }).to_string())); }
            if endpoint.contains("/check-runs?") { return Some(Ok(json!([{ "id": 1, "name": "Test", "status": "completed", "conclusion": "success" }]).to_string())); }
            if endpoint.contains("/actions/runs?") { return Some(Ok("[]".into())); }
            if endpoint.ends_with("/pulls/2/commits") { return Some(Ok(signature_fixture(args, json!([{ "sha": current, "verified": true }])))); }
            panic!("unexpected gh command {args:?}");
        }));
        let result = drive_lane_inner(&mut ctx,
            &json!({ "required_workflows": ["Test"], "queue": [{ "id": "BR#4" }, { "id": "BR#5" }, { "id": "BR#2" }, { "id": "BR#3" }] }),
            "o/r@main", "o/r", "main", 60_000, 10);
        assert!(result.is_ok(), "unrelated task read discarded a ready PR: {result:?}");
        assert!(merged.load(Ordering::SeqCst), "ready PR must merge despite a later lookup failure");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().any(|c| call_name(c) == "train_event" && call_args(c)["kind"] == "merged"));
        assert!(calls.iter().any(|c| call_name(c) == "train_ci"), "the merged batch still owes its deployment checks");
        assert!(calls.iter().filter(|c| call_name(c) == "train_queue_facts").any(|c| {
            let facts = call_args(c);
            facts["entries"].as_array().is_some_and(|entries|
                entries.contains(&pr_hold_fact("BR#4", 4, PrHold::Draft)) &&
                entries.contains(&pr_hold_fact("BR#5", 5, PrHold::ChangesRequested)))
        }));
    }

    #[test]
    fn draft_race_after_write_gate_is_not_a_merge_failure() {
        let head = "a".repeat(40);
        let mut ctx = test_ctx("http://unused");
        let reported_head = head.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            assert_eq!(cmd, "gh");
            assert_eq!(&args[..2], &["pr", "view"]);
            Some(Ok(json!({"state":"OPEN", "headRefOid":reported_head, "isDraft":true}).to_string()))
        }));
        assert!(matches!(reconcile_merge_command(&ctx, "o/r", 4, &head, Err("merge refused".into())),
            Ok(MergeCommandResult::Held(PrHold::Draft))));
        assert!(reconcile_merge_command(&ctx, "o/r", 4, &"b".repeat(40), Err("merge refused".into())).is_err(),
            "a readback for another head cannot clear an ambiguous merge attempt");
    }

    #[test]
    fn settlement_prepares_a_reviewed_worker_head_and_dispatches_all_conflicts() {
        let repo = Repo::new("prepare-next-batch");
        let conflict_one = repo.side_commit("conflict-one", "first conflict");
        let conflict_two = repo.side_commit("conflict-two", "second conflict");
        repo.git(&["checkout", "-qb", "worker", "main"]);
        std::fs::write(repo.dir.join("worker.txt"), "worker change\n").unwrap();
        repo.git(&["add", "worker.txt"]);
        repo.git(&["commit", "-qm", "worker change"]);
        let clean = repo.git(&["rev-parse", "HEAD"]);
        for (pr, head) in [(1, &conflict_one), (2, &clean), (3, &conflict_two)] {
            repo.git(&["push", "-q", "origin", &format!("{head}:refs/pull/{pr}/head")]);
        }
        repo.git(&["push", "-q", "origin", &format!("{conflict_one}:refs/pull/5/head")]);
        repo.advance_main("base now conflicts");
        let heads = [conflict_one, clean, conflict_two];
        let cards = heads.clone();
        let (hub, calls) = mock_hub_with(move |params| match call_name(params).as_str() {
            "get_artefact" => {
                let id = call_args(params)["id"].as_str().unwrap();
                if id == "BR#4" { return Err("lookup unavailable".into()); }
                let pr = id.strip_prefix("BR#").unwrap().parse::<usize>().unwrap();
                if pr == 5 {
                    return Ok(json!({ "status": "blocked", "meta": {
                        "prs": [{ "repo": "o/r", "number": 5, "head_sha_at_acceptance": cards[0] }],
                        "merge_train": { "state": "conflicting", "repo": "o/r", "pr": 5,
                            "conflicting_base": "main", "conflicting_head": cards[0] }
                    } }));
                }
                Ok(json!({ "status": "blocked", "meta": {
                    "prs": [{ "repo": "o/r", "number": pr, "head_sha_at_acceptance": cards[pr - 1] }],
                    "merge_train": { "state": "queued", "pr": pr }
                } }))
            }
            "train_lease" | "train_event" => Ok(json!({})),
            other => panic!("unexpected hub command {other}"),
        });
        let mut ctx = test_ctx(&hub);
        ctx.workdir = repo.dir.to_string_lossy().to_string();
        let updated = std::sync::Arc::new(AtomicBool::new(false));
        let updated_in_mock = updated.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            if cmd != "gh" { return None; }
            if args[0] == "pr" {
                let pr = args[2].parse::<usize>().unwrap();
                return Some(Ok(json!({"state":"OPEN", "baseRefName":"main", "headRefOid": heads[if pr == 5 { 0 } else { pr - 1 }]}).to_string()));
            }
            if args[1].ends_with("/commits") {
                return Some(Ok(signature_fixture(args, json!([{ "sha": heads[1], "verified": true, "login": "detached-cody" }]))));
            }
            assert!(args[1].ends_with("/pulls/2/update-branch"));
            assert!(args.contains(&format!("expected_head_sha={}", heads[1]).as_str()));
            assert!(!updated_in_mock.swap(true, Ordering::SeqCst));
            Some(Ok("{}".into()))
        }));
        settle_window_rebase(&mut ctx, "o/r@main", "o/r", "main",
            &json!({"queue":[{"id":"BR#5"},{"id":"BR#1"},{"id":"BR#4"},{"id":"BR#2"},{"id":"BR#3"}]}), PreparationMode::Prepare).unwrap();
        assert!(updated.load(Ordering::SeqCst));
        let calls = calls.lock().unwrap();
        let conflicts: Vec<_> = calls.iter().filter(|c| call_name(c) == "train_event")
            .map(|c| call_args(c)["pr"].as_i64().unwrap()).collect();
        assert_eq!(conflicts, [1, 3]);
    }

    #[test]
    fn strict_refusal_repair_never_blocks_an_independent_candidate() {
        for worker_owned in [true, false] {
            let repo = Repo::new(if worker_owned { "batch-ci" } else { "batch-repair" });
            let stale = repo.side_commit("feature-one", "feature one");
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
            repo.git(&["checkout", "-q", "main"]);
            std::fs::write(repo.dir.join("base.txt"), "new base\n").unwrap();
            repo.git(&["add", "base.txt"]);
            repo.git(&["commit", "-qm", "base advances independently"]);
            repo.git(&["push", "-q", "origin", "main"]);
            let base = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["checkout", "-qb", "feature-two"]);
            std::fs::write(repo.dir.join("second.txt"), "independent feature\n").unwrap();
            repo.git(&["add", "second.txt"]);
            repo.git(&["commit", "-qm", "current candidate"]);
            let current = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["push", "-q", "origin", "HEAD:refs/pull/2/head"]);
            repo.git(&["checkout", "-q", "feature-one"]);
            repo.git(&["merge", "-q", "--no-edit", "main"]);
            let integrated = repo.git(&["rev-parse", "HEAD"]);
            let card = |pr: i64, head: &str| json!({ "id": format!("BR#{pr}"), "status": "blocked", "meta": {
                "prs": [{ "repo": "o/r", "number": pr, "head_sha_at_acceptance": head }], "merge_train": { "state": "queued", "pr": pr }
            } });
            let cards = [card(1, &stale), card(2, &current)];
            let (hub, calls) = mock_hub_with(move |params| match call_name(params).as_str() {
                "get_artefact" => Ok(cards[if call_args(params)["id"] == "BR#1" {0} else {1}].clone()),
                "train_history" => Ok(json!({"events":[]})),
                "train_ci" => Ok(json!({"decided":"pending"})),
                "train_lease" | "train_queue_facts" | "train_event" | "train_carry" => Ok(json!({})),
                other => panic!("unexpected hub command {other}"),
            });
            let mut ctx = test_ctx(&hub);
            ctx.workdir = repo.dir.to_string_lossy().to_string();
            ctx.base_probe = true;
            let refused = std::sync::Arc::new(AtomicBool::new(false));
            let refused_c = refused.clone();
            let merged = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let merged_c = merged.clone();
            let updated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let updated_c = updated.clone();
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                if cmd != "gh" { return None; }
                if args.first() == Some(&"pr") {
                    let pr = args[2];
                    if args[1] == "merge" {
                        if pr == "1" {
                            assert!(!updated_c.load(Ordering::SeqCst));
                            assert!(args.contains(&"--match-head-commit") && args.contains(&stale.as_str()));
                            refused_c.store(true, Ordering::SeqCst);
                            return Some(Err("Head branch is not up to date with the base branch".into()));
                        }
                        merged_c.store(true, Ordering::SeqCst);
                        return Some(Ok(String::new()));
                    }
                    let head = if pr == "2" { &current } else if updated_c.load(Ordering::SeqCst) { &integrated } else { &stale };
                    let done = pr == "2" && merged_c.load(Ordering::SeqCst);
                    return Some(Ok(json!({ "state": if done { "MERGED" } else { "OPEN" }, "headRefOid": head, "baseRefName": "main",
                        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "mergeCommit": if done { json!({ "oid": current }) } else { Value::Null }
                    }).to_string()));
                }
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint == "repos/o/r" { return Some(Ok(json!({ "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": true }).to_string())); }
                if endpoint.contains("/rules/branches/") { return Some(Ok(json!([{
                    "type":"required_status_checks","parameters":{"strict_required_status_checks_policy":true}
                }]).to_string())); }
                if endpoint.ends_with("/commits/main") { return Some(Ok(json!({ "sha": base, "committed_at": crate::logging::iso(now_ms()) }).to_string())); }
                if endpoint.contains("/check-runs?") { return Some(Ok(json!([{ "id": 1, "name": "Test", "status": "completed", "conclusion": "success" }]).to_string())); }
                if endpoint.contains("/actions/runs?") { return Some(Ok("[]".into())); }
                if endpoint.ends_with("/pulls/1/update-branch") {
                    assert!(refused_c.load(Ordering::SeqCst), "update requires an actual native refusal");
                    assert!(args.contains(&format!("expected_head_sha={stale}").as_str()));
                    updated_c.store(true, Ordering::SeqCst);
                    return Some(Ok("{}".into()));
                }
                if endpoint.contains("/pulls/") && endpoint.ends_with("/commits") {
                    return Some(Ok(signature_fixture(args, json!([{ "sha": if endpoint.contains("/pulls/2/") { &current } else if updated_c.load(Ordering::SeqCst) { &integrated } else { &stale }, "verified": true, "login": if worker_owned { "detached-cody" } else { "human" } }]))));
                }
                panic!("unexpected gh command {args:?}");
            }));
            drive_lane_inner(&mut ctx, &json!({ "required_workflows": ["Test"], "queue": [{ "id": "BR#1" }, { "id": "BR#2" }] }),
                "o/r@main", "o/r", "main", 60_000, 10).unwrap_or_else(|e| panic!("{e}; calls: {:?}", calls.lock().unwrap().iter().map(call_name).collect::<Vec<_>>()));
            assert!(refused.load(Ordering::SeqCst));
            assert_eq!(updated.load(Ordering::SeqCst), worker_owned);
            assert!(merged.load(Ordering::SeqCst), "one candidate's CI/repair hold starved the independent current candidate");
            let calls = calls.lock().unwrap();
            let held = calls.iter().filter(|c| call_name(c) == "train_queue_facts").last().map(call_args).unwrap();
            assert_eq!(held.pointer("/entries/0/cls"), Some(&json!(if worker_owned { "waiting" } else { "blocked" })));
            assert!(calls.iter().any(|c| call_name(c) == "train_event" && call_args(c)["kind"] == "merged" && call_args(c)["pr"] == 2));
            assert!(!calls.iter().any(|c| call_name(c) == "train_event" && call_args(c)["kind"] == "merged" && call_args(c)["pr"] == 1));
        }
    }

    #[test]
    fn signature_read_includes_later_pages_and_discards_incomplete_results() {
        let row = |n: u32, verified: bool| json!({ "sha": format!("{n:040x}"), "commit": { "verification": { "verified": verified } } });
        let page: Vec<Value> = (1..=30).map(|n| row(n, true)).collect();
        for (response, expected) in [
            (Ok(json!([page, [row(31, false), row(32, true)]]).to_string()), 32),
            (Ok(json!([[row(1, true)], {"error":"incomplete page"}]).to_string()), 0),
            (Err("GitHub page 2 failed".into()), 0),
        ] {
            let mut ctx = test_ctx("http://unused.invalid");
            ctx.sh_mock = Some(std::sync::Arc::new(move |_, args| {
                assert!(args.contains(&"--paginate") && args.contains(&"--slurp"));
                Some(response.clone())
            }));
            let commits = ctx.pr_commits("o/r", 1);
            assert_eq!(commits.len(), expected);
            if expected > 0 { assert!(!commits[30].1); assert_eq!(commits[31].0, format!("{:040x}",32)); }
        }
    }

    #[test]
    fn owner_done_never_merges_and_changed_evidence_spends_old_request() {
        for scenario in 0..4 {
            let (hub, calls) = mock_hub_with(|_| Ok(json!({})));
            let mut ctx = test_ctx(&hub);
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                assert_eq!(cmd, "gh");
                assert!(!args.contains(&"merge"), "owner DONE must never issue merge or admin commands");
                if args.first() == Some(&"pr") {
                    assert_eq!(args[1], "view");
                    return Some(Ok(json!({ "state": "OPEN", "headRefOid": if scenario == 1 { "d".repeat(40) } else { "c".repeat(40) } }).to_string()));
                }
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint.ends_with("/commits/main") {
                    return Some(Ok(json!({ "sha": if scenario == 2 { "e".repeat(40) } else { "b".repeat(40) }, "committed_at": crate::logging::iso(now_ms()) }).to_string()));
                }
                if endpoint.contains("/actions/runs?") { return Some(Ok("[]".into())); }
                if endpoint.contains("/check-runs?") {
                    return Some(Ok(json!([{ "id": 1, "name": "Test", "status": "completed", "conclusion": if scenario == 3 { "success" } else { "failure" } }]).to_string()));
                }
                panic!("unexpected gh command {args:?}");
            }));
            drive_lane_inner(&mut ctx, &json!({ "required_workflows": ["Test"], "bypass_merge": { "kind": "owner_merge", "pr": 1,
                "head_sha": "c".repeat(40), "base_sha": "b".repeat(40), "at": 1 } }), "o/r@main", "o/r", "main", 60_000, 10).unwrap();
            let calls = calls.lock().unwrap();
            assert_eq!(calls.iter().any(|c| call_name(c) == "train_queue_facts" && call_args(c).get("bypass_consumed").is_some()), scenario != 0);
            assert!(!calls.iter().any(|c| call_name(c) == "train_event"));
        }
    }

    #[test]
    fn native_strict_repair_of_a_clean_but_compile_broken_head_awaits_ci() {
        let repo = Repo::new("semantic-integration");
        std::fs::write(repo.dir.join("contracts.rs"), "pub struct Metadata { pub a: u8 }\n").unwrap();
        repo.git(&["add", "contracts.rs"]);
        repo.git(&["commit", "-qm", "contract"]);
        repo.git(&["checkout", "-qb", "feature"]);
        std::fs::write(repo.dir.join("main.rs"), "mod contracts; fn main() { let _ = contracts::Metadata { a: 1 }; }\n").unwrap();
        repo.git(&["add", "main.rs"]);
        repo.git(&["commit", "-qm", "old constructor"]);
        let old = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["push", "-q", "origin", "feature:refs/pull/7/head"]);
        repo.git(&["checkout", "-q", "main"]);
        std::fs::write(repo.dir.join("contracts.rs"), "pub struct Metadata { pub a: u8, pub b: u8 }\n").unwrap();
        repo.git(&["commit", "-qam", "new required field"]);
        repo.git(&["push", "-q", "origin", "main"]);
        let base = repo.git(&["rev-parse", "HEAD"]);
        assert!(repo.ctx().trial_merge("main", &old).unwrap().0, "file merge is clean");
        repo.git(&["merge", "-q", "--no-edit", "feature"]);
        let integrated = repo.git(&["rev-parse", "HEAD"]);
        let compile = Command::new("rustc").args(["main.rs", "-o", "probe"]).current_dir(&repo.dir).output().unwrap();
        assert!(!compile.status.success());
        assert!(String::from_utf8_lossy(&compile.stderr).contains("missing field `b`"));

        let (hub, calls) = mock_hub(vec![ok(json!({"ok": true})), ok(json!({"ok": true}))]);
        let mut ctx = test_ctx(&hub);
        ctx.workdir = repo.dir.to_string_lossy().to_string();
        ctx.worker_identities = vec!["worker".into()];
        let new_head = integrated.clone();
        let prior_head = old.clone();
        let branch_updated = std::sync::Arc::new(AtomicBool::new(false));
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            if cmd != "gh" { return None; }
            if args.get(1) == Some(&"repos/o/r/pulls/7/commits") {
                return Some(Ok(signature_fixture(args, json!([{"sha":prior_head,"verified":true,"login":"worker"}]))));
            }
            if args.get(1) == Some(&"repos/o/r/pulls/7/update-branch") {
                branch_updated.store(true, Ordering::SeqCst);
                return Some(Ok("{}".into()));
            }
            if args.first() == Some(&"pr") { return Some(Ok(json!({"state":"OPEN","baseRefName":"main","headRefOid":if branch_updated.load(Ordering::SeqCst) { &new_head } else { &prior_head },"mergeable":"MERGEABLE","mergeStateStatus":"BLOCKED"}).to_string())); }
            panic!("unexpected command {args:?}");
        }));
        let candidate = BatchCandidate { qi: 0, head_id: "BR#7".into(), pr: 7, head_sha: old.clone(), root_fix: false, canary: false, head_ref: None };
        assert_eq!(integrate_after_strict_refusal(&mut ctx, "o/r", "main", &candidate, base.clone()).unwrap(),
            StrictBranchRepair::AwaitingCi { base_sha: base, head_sha: integrated });
        let events = calls.lock().unwrap();
        assert!(events.iter().any(|c| call_name(c) == "train_carry"));
        assert!(!events.iter().any(|c| call_name(c) == "train_event"), "integration is not a merge receipt");
        assert_eq!(crate::train_gate::classify_head_checks(&[]).verdict, MainVerdict::Unsettled, "no fresh CI is never admission");
    }

    const BOGUS_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn ancestry_true_false_and_git_failure() {
        // BR#3935: merge-base exit 0/1 are the only bools; a bad object
        // (exit 128) is an Err — it used to read as `false` (behind=true),
        // the lying-bounce ingredient.
        let repo = Repo::new("anc");
        let base_sha = repo.git(&["rev-parse", "main"]);
        let main_tip = repo.advance_main("main line");
        let ctx = repo.ctx();
        assert_eq!(ctx.is_ancestor(&base_sha, &main_tip).unwrap(), true);
        assert_eq!(ctx.is_ancestor(&main_tip, &base_sha).unwrap(), false);
        assert!(ctx.is_ancestor(BOGUS_SHA, &main_tip).is_err());
    }

    #[test]
    fn trial_merge_clean_conflict_and_git_failure() {
        // BR#3935: merge-tree exit 1 is the ONLY conflict verdict; a git
        // failure (bad object) is an Err — it used to fold into clean=false
        // with an EMPTY conflict list (the lying bounce).
        let repo = Repo::new("tm");
        let ctx = repo.ctx();
        // a side branch edits the line main will also edit → divergent conflict
        let conflicting_sha = repo.side_commit("side", "side line");
        let main_tip = repo.advance_main("main line");
        // a branch touching a DIFFERENT file merges clean
        repo.git(&["checkout", "-q", "-b", "tidy", &main_tip]);
        std::fs::write(repo.dir.join("g.txt"), "elsewhere\n").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "tidy"]);
        let clean_sha = repo.git(&["rev-parse", "HEAD"]);
        let (clean, files) = ctx.trial_merge("main", &clean_sha).unwrap();
        assert!(clean, "disjoint edits must merge clean");
        assert!(files.is_empty());
        let (clean, files) = ctx.trial_merge("main", &conflicting_sha).unwrap();
        assert!(!clean, "same-line divergent edits must conflict");
        assert_eq!(files, vec!["f.txt"]);
        assert!(ctx.trial_merge("main", BOGUS_SHA).is_err(), "a git failure must not read as a conflict");
    }

    #[test]
    fn merge_refusal_fallback_law_br5252() {
        // The pure law (BR#5252): the trial-merge ground truth + the ancestry
        // read outrank the gh error text — a refusal arm bounce must survive
        // BOTH guards or it is not a conflict.
        use crate::train_gate::BounceKind;
        // A confirmed behind head that trials clean can use update-branch.
        assert!(matches!(merge_refusal_fallback(false, true, &[]), RefusalFallback::UpdateBranch));
        assert!(matches!(merge_refusal_fallback(true, true, &["f.txt".to_string()]), RefusalFallback::StaleOrInfra));
        // a real conflict: base tip NOT in the head's ancestry + files enumerated.
        assert!(matches!(merge_refusal_fallback(false, false, &["f.txt".to_string()]), RefusalFallback::ConflictBounce));
        // FILE-LESS not-clean read (the PR #332 episode's exact shape):
        // structurally impossible for a real text conflict — stale-or-infra,
        // NEVER a conflict bounce.
        assert!(matches!(merge_refusal_fallback(false, false, &[]), RefusalFallback::StaleOrInfra));
        // a 0-behind head (base tip ∈ ancestry) can NEVER bounce conflict —
        // even against a lying not-clean read with files.
        assert!(matches!(merge_refusal_fallback(true, false, &[]), RefusalFallback::StaleOrInfra));
        assert!(matches!(merge_refusal_fallback(true, false, &["f.txt".to_string()]), RefusalFallback::StaleOrInfra));
        // the two guards compose with the BR#4066 refinement: whatever the
        // event kind, a ConflictBounce only fires for enumerated files, and
        // the refinement lands every other conflict-class read as gate.
        assert_eq!(crate::train_gate::bounce_event_kind(&BounceKind::Conflict, false, 2), "conflict");
        assert_eq!(crate::train_gate::bounce_event_kind(&BounceKind::Conflict, false, 0), "gate");
        assert_eq!(crate::train_gate::bounce_event_kind(&BounceKind::Conflict, true, 0), "gate");
    }

    #[test]
    fn zero_behind_head_is_structurally_conflict_free_br5252() {
        // BR#5252 (d), pinned at the plumbing level: a head whose base tip is
        // its ANCESTOR (0 behind — the PR #332 episode's shape) trials CLEAN
        // and reads 0-behind, so the merge-refusal fallback treats the error
        // as stale. There is no conflict to bounce or branch to update.
        let repo = Repo::new("br5252");
        let ctx = repo.ctx();
        let side_sha = repo.side_commit("side", "side line"); // base NOT advanced → 0 behind
        let zero_behind = ctx.is_ancestor("origin/main", &side_sha).unwrap();
        assert!(zero_behind, "an unadvanced base tip must be the head's ancestor");
        let (clean, files) = ctx.trial_merge("main", &side_sha).unwrap();
        assert!(clean && files.is_empty(), "a 0-behind head cannot conflict with base");
        assert!(matches!(merge_refusal_fallback(zero_behind, clean, &files), RefusalFallback::StaleOrInfra));
        // the contrast: base advances → the SAME head is genuinely behind and
        // conflicts — files enumerate, and the law takes the conflict leg
        // (fail-closed stays).
        let _ = repo.advance_main("main line");
        assert!(!ctx.is_ancestor("origin/main", &side_sha).unwrap());
        let (clean2, files2) = ctx.trial_merge("main", &side_sha).unwrap();
        assert!(!clean2, "same-line divergent edits must conflict");
        assert_eq!(files2, vec!["f.txt"]);
        assert!(matches!(merge_refusal_fallback(false, clean2, &files2), RefusalFallback::ConflictBounce));
    }

    #[test]
    fn fetch_pr_head_pulls_the_pull_ref_into_the_object_store() {
        // BR#3935: a head authored "on another box" — reachable only behind
        // GitHub's refs/pull/<n>/head — is a bad object in a fresh clone.
        // merge-base used to exit 128 and read as behind=true; now the
        // plumbing fails closed (Err) until fetch_pr_head lands the object.
        let repo = Repo::new("fetch");
        let pr_head = repo.side_commit("pr7", "pr line");
        // publish ONLY the pull ref (GitHub-style: the head exists behind
        // refs/pull/<n>/head, no branch) — a local bare repo accepts the push
        repo.git(&["push", "-q", "origin", "pr7:refs/pull/7/head"]);
        // fresh clone via transport (--no-local: no hardlinked object store)
        let origin = repo.base_dir.join("origin.git");
        let fresh = repo.base_dir.join("fresh");
        let out = Command::new("git")
            .args(["clone", "-q", "--no-local", origin.to_str().unwrap(), "-b", "main", fresh.to_str().unwrap()])
            .current_dir(&repo.base_dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut ctx = repo.ctx();
        ctx.workdir = fresh.to_string_lossy().to_string();
        assert!(ctx.is_ancestor("main", &pr_head).is_err(), "an unfetched head must fail closed, not read as behind");
        ctx.fetch_pr_head(7).unwrap();
        assert_eq!(ctx.is_ancestor("main", &pr_head).unwrap(), true, "the fetched head must be a readable object");
    }

    #[test]
    fn pull_ref_less_prs_fetch_through_the_pinned_head_branch_br23913() {
        // BR#23913: the Nov-30 PR #4208 shape. GitHub GENUINELY lacks
        // refs/pull/<n>/head while refs/heads/<headRef> exists AT the PR's
        // headRefOid (the ref is missing; the object is reachable behind the
        // branch). The pull-ref fetch fails "couldn't find remote ref"; the
        // old law excluded the PR from the batch FOREVER. The fallback
        // fetches the head branch and admits it ONLY when it resolves to
        // the exact pinned head — content-identical, fail-closed preserved.
        let repo = Repo::new("fallback");
        let head_sha = repo.side_commit("test/br-23698-head", "pr line");
        // publish ONLY the head branch (the pull ref does not exist)
        repo.git(&["push", "-q", "origin", "test/br-23698-head"]);
        // fresh clone via transport (--no-local: no hardlinked object store)
        let origin = repo.base_dir.join("origin.git");
        let fresh = repo.base_dir.join("fresh");
        let out = Command::new("git")
            .args(["clone", "-q", "--no-local", "--single-branch", "--branch", "main", origin.to_str().unwrap(), fresh.to_str().unwrap()])
            .current_dir(&repo.base_dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut ctx = repo.ctx();
        ctx.workdir = fresh.to_string_lossy().to_string();
        // the head is a bad object in the fresh clone (fenced branch)
        assert!(ctx.is_ancestor("main", &head_sha).is_err(), "the unfetched head is a bad object in the fresh clone");
        // plain fetch (no pin): the pull ref is missing — the old fail-closed law
        let plain = ctx.fetch_pr_head(4208);
        assert!(plain.is_err(), "the missing pull ref still fails closed without a pin");
        // pinned fallback: the head branch resolves to the exact head — admitted
        ctx.fetch_pr_head_verified(4208, Some("test/br-23698-head"), Some(&head_sha)).unwrap();
        assert_eq!(ctx.is_ancestor("main", &head_sha).unwrap(), true, "the branch-fetched head is a readable object");
        // file sets (the batch fetch path) work through the fallback
        let files = ctx.pr_file_set("main", 4208, &head_sha, Some("test/br-23698-head")).unwrap();
        assert!(files.contains("f.txt") && files.len() == 1, "the batch file set is computable through the fallback: {files:?}");
    }

    #[test]
    fn a_moved_head_branch_is_refused_by_the_pinned_fallback_br23913() {
        // BR#23913 fail-closed preservation: the fallback admits the head
        // branch ONLY at the PR's exact live headRefOid. A branch that has
        // MOVED past the pin (or a branch that is not this PR's head) is
        // refused — content-identity is the whole authority of the fallback.
        let repo = Repo::new("moved");
        let pinned = repo.side_commit("test/pr-head", "pr line");
        repo.git(&["push", "-q", "origin", "test/pr-head"]);
        // the branch moves AFTER the PR facts were read (the pin is stale) —
        // HEAD is still on the branch; an empty commit advances it
        repo.git(&["commit", "-q", "--allow-empty", "-m", "branch advanced after the facts"]);
        let moved = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["push", "-q", "origin", "test/pr-head"]);
        assert_ne!(pinned, moved, "the fixture must genuinely move the branch");
        let origin = repo.base_dir.join("origin.git");
        let fresh = repo.base_dir.join("fresh");
        let out = Command::new("git")
            .args(["clone", "-q", "--no-local", origin.to_str().unwrap(), "-b", "main", fresh.to_str().unwrap()])
            .current_dir(&repo.base_dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut ctx = repo.ctx();
        ctx.workdir = fresh.to_string_lossy().to_string();
        let refused = ctx.fetch_pr_head_verified(9, Some("test/pr-head"), Some(&pinned));
        let message = refused.expect_err("a branch that no longer resolves to the pinned head must be refused");
        assert!(message.contains("not the PR's live head"), "the refusal names the pin mismatch: {message}");
        // a cross-repo-style absent branch keeps the plain missing-ref failure.
        let absent = ctx.fetch_pr_head_verified(9, Some("test/absent-branch"), Some(&pinned));
        assert!(absent.is_err(), "an absent head branch fails closed");
    }

    // ---- BR#4658: the probe verdict law (pure classifiers + report map) ----

    #[test]
    fn run_conclusion_success_is_the_only_green() {
        let v = classify_run_conclusion("success", "https://github.com/o/r/actions/runs/1", "ca18675f0f");
        assert!(matches!(v, ProbeVerdict::Satisfied { .. }));
        let v = classify_run_conclusion("SUCCESS", "https://github.com/o/r/actions/runs/1", "ca18675f0f");
        assert!(matches!(v, ProbeVerdict::Satisfied { .. }));
    }

    #[test]
    fn run_conclusion_terminal_failures_are_conclusive_never_transient() {
        for c in ["failure", "CANCELLED", "timed_out", "startup_failure", "action_required"] {
            let v = classify_run_conclusion(c, "https://github.com/o/r/actions/runs/2", "");
            assert!(matches!(v, ProbeVerdict::Conclusive { .. }), "{c} must be conclusive");
        }
    }

    #[test]
    fn run_in_flight_is_transient_never_a_verdict() {
        for c in ["", "in_progress", "queued", "unknown-future-class"] {
            let v = classify_run_conclusion(c, "https://github.com/o/r/actions/runs/3", "");
            assert!(matches!(v, ProbeVerdict::Transient { .. }), "{c:?} must stay transient (BR#3409: no fabricated verdict)");
        }
    }

    #[test]
    fn run_list_newer_than_finds_only_newer_success() {
        let rows = json!([
            { "databaseId": 500u64, "conclusion": "success", "headSha": "aaa", "url": "https://github.com/o/r/actions/runs/500" },
            { "databaseId": 400u64, "conclusion": "failure", "headSha": "bbb", "url": "https://github.com/o/r/actions/runs/400" },
            { "databaseId": 300u64, "conclusion": "success", "headSha": "ccc", "url": "https://github.com/o/r/actions/runs/300" }
        ]);
        let as_arr = rows.as_array().unwrap();
        // newer than 300: run 500 is a newer success → satisfied on IT
        let v = classify_run_list(as_arr, "300");
        match v {
            ProbeVerdict::Satisfied { receipt, head_sha, .. } => {
                assert!(receipt.ends_with("/500"));
                assert_eq!(head_sha, "aaa");
            }
            other => panic!("expected satisfied, got {other:?}"),
        }
        // newer than 500: nothing newer → transient (one failed newer run
        // does not falsify the gate — a future run may still satisfy)
        let v = classify_run_list(as_arr, "500");
        assert!(matches!(v, ProbeVerdict::Transient { .. }));
    }

    #[test]
    fn rollup_green_counts_neutral_and_skipped_as_green() {
        let rollup = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "Lint", "state": "NEUTRAL" },
            { "name": "Gen", "state": "SKIPPED" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        assert!(matches!(v, ProbeVerdict::Satisfied { .. }));
    }

    #[test]
    fn rollup_red_is_conclusive_and_names_the_failing_check() {
        let rollup = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "Rust Tests", "conclusion": "FAILURE" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        match v {
            ProbeVerdict::Conclusive { error, .. } => assert!(error.contains("Rust Tests=FAILURE")),
            other => panic!("expected conclusive, got {other:?}"),
        }
    }

    // ---- BR#18328: the satisfied verdict carries the observed check
    // names+states so the hub can prove a durable external-CI wait's
    // DECLARED required contexts actually ran and settled at the awaited
    // head; pending sets stay transient so the wait keeps holding. ----

    #[test]
    fn rollup_satisfied_carries_observed_contexts_for_durable_waits_br18328() {
        let pending_set = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "ci / Lodestar Scenarios", "state": "PENDING" }
        ]);
        assert!(matches!(
            classify_rollup(pending_set.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef"),
            ProbeVerdict::Transient { .. }
        ));
        let all_green = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "ci / Lodestar Scenarios", "conclusion": "SUCCESS" },
            { "name": "Superpositional", "state": "NEUTRAL" }
        ]);
        let v = classify_rollup(all_green.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        match &v {
            ProbeVerdict::Satisfied { contexts, .. } => {
                assert!(contexts.contains(&"Test=SUCCESS".to_string()));
                assert!(contexts.contains(&"ci / Lodestar Scenarios=SUCCESS".to_string()));
                assert!(contexts.contains(&"Superpositional=NEUTRAL".to_string()), "exempt entries ride too — the hub proves its declared set against the whole observation");
            }
            other => panic!("expected satisfied, got {other:?}"),
        }
        // the report body carries the observed contexts for the hub's coverage proof
        let body = probe_report_body("checks:o/r#9", Ok(v));
        let contexts = body["contexts"].as_array().expect("the contexts payload must ride the satisfied report");
        assert!(contexts.iter().any(|c| c == "ci / Lodestar Scenarios=SUCCESS"));
    }

    // ---- BR#6568: the probe path applies the BR#2267/BR#6001 external-check
    // exemption the head gate already applies — a degraded Superpositional
    // flow runner must not park a typed pr_checks_green await (live: PR
    // state-vector/bridge#323, BR#4694). ----

    #[test]
    fn rollup_exempt_external_failure_satisfies_and_names_the_external() {
        // the exact live specimen: required checks SUCCESS, only the exempt
        // external 'Superpositional' FAILURE → SATISFIED naming the external
        let rollup = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "CLI build (packages/cli)", "conclusion": "SUCCESS" },
            { "name": "main-green gate", "conclusion": "SUCCESS" },
            { "name": "Superpositional", "conclusion": "FAILURE" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        match v {
            ProbeVerdict::Satisfied { conclusion, head_sha, .. } => {
                assert!(conclusion.contains("Superpositional=FAILURE"), "verdict must name the exempt external, got: {conclusion}");
                assert_eq!(head_sha, "deadbeef");
            }
            other => panic!("expected satisfied (exempt external must not fail the atom), got {other:?}"),
        }
    }

    /// A fake `gh` scoped to one Ctx (never process-global PATH): logs calls,
    /// `pr view … --jq .state` with the scripted state, succeeds everything.
    struct FakeGh {
        dir: PathBuf,
        log: PathBuf,
    }
    impl FakeGh {
        fn new(state: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("br4688-gh-{}-{}", std::process::id(), now_ms()));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("gh.log");
            let gh = dir.join("gh");
            std::fs::write(
                &gh,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nif [ \"$1\" = pr ] && [ \"$2\" = view ]; then echo '{state}'; exit 0; fi\nexit 0\n",
                    log.display(),
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Self { dir, log }
        }
        fn attach(&self, ctx: &mut Ctx) {
            let bin = self.dir.join("gh");
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                if cmd != "gh" { return None; }
                let output = Command::new(&bin).args(args).output().map_err(|e| e.to_string());
                Some(output.and_then(|out| if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).trim().into()) }
                    else { Err(format!("fake gh failed: {}", out.status)) }))
            }));
        }
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(String::from).collect()
        }
    }
    impl Drop for FakeGh {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn rollup_exempt_external_failure_with_pending_stays_transient() {
        // fail-closed: exempting an external never greens an unsettled head
        let rollup = json!([
            { "name": "Test", "conclusion": null, "status": "IN_PROGRESS" },
            { "name": "Superpositional", "conclusion": "FAILURE" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "u", "");
        assert!(matches!(v, ProbeVerdict::Transient { .. }));
    }

    #[test]
    fn rollup_required_check_failure_beats_exempt_external_and_stays_conclusive() {
        let rollup = json!([
            { "name": "Test", "conclusion": "FAILURE" },
            { "name": "Superpositional", "conclusion": "FAILURE" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        match v {
            ProbeVerdict::Conclusive { error, .. } => {
                assert!(error.contains("Test=FAILURE"), "required red must gate, got: {error}");
                assert!(!error.contains("Superpositional"), "exempt external must not ride the gating error, got: {error}");
            }
            other => panic!("expected conclusive, got {other:?}"),
        }
    }

    #[test]
    fn rollup_pending_external_does_not_hold_settled_non_exempt_checks() {
        let rollup = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "CLI build (packages/cli)", "conclusion": "SUCCESS" },
            { "name": "Superpositional", "conclusion": "", "status": "IN_PROGRESS" }
        ]);
        let checks = rollup.as_array().unwrap();
        match classify_rollup(checks, "https://github.com/o/r/pull/9", "deadbeef") {
            ProbeVerdict::Satisfied { conclusion, .. } => assert!(conclusion.contains("Superpositional=IN_PROGRESS")),
            other => panic!("pending external must not hold settled checks: {other:?}"),
        }
        assert!(matches!(classify_rollup(&checks[2..], "u", ""), ProbeVerdict::Transient { .. }));
    }

    #[test]
    fn rollup_exempt_external_success_is_plain_green() {
        // no regression: the external succeeding keeps the plain green receipt
        let rollup = json!([
            { "name": "Test", "conclusion": "SUCCESS" },
            { "name": "Superpositional", "conclusion": "SUCCESS" }
        ]);
        let v = classify_rollup(rollup.as_array().unwrap(), "https://github.com/o/r/pull/9/checks", "deadbeef");
        match v {
            ProbeVerdict::Satisfied { conclusion, .. } => assert_eq!(conclusion, "checks green"),
            other => panic!("expected satisfied, got {other:?}"),
        }
    }

    #[test]
    fn rollup_pending_is_transient_and_empty_rollup_is_transient() {
        let rollup = json!([{ "name": "Test", "conclusion": null, "status": "IN_PROGRESS" }]);
        let v = classify_rollup(rollup.as_array().unwrap(), "u", "");
        assert!(matches!(v, ProbeVerdict::Transient { .. }));
        let v = classify_rollup(&[], "u", "");
        assert!(matches!(v, ProbeVerdict::Transient { .. }));
    }

    #[test]
    fn report_body_maps_the_three_verdicts_and_errors() {
        let sat = probe_report_body("run:o:r:1", Ok(ProbeVerdict::Satisfied { receipt: "https://github.com/o/r/actions/runs/1".into(), head_sha: "ca18675f0f".into(), conclusion: "success".into(), contexts: Vec::new() }));
        assert_eq!(sat["ok"], json!(true));
        assert!(sat["receipt"].as_str().unwrap().starts_with("https://github.com/"));
        let con = probe_report_body("checks:o/r#9", Ok(ProbeVerdict::Conclusive { error: "checks failing: Test=FAILURE".into(), receipt: "u".into(), conclusion: "failing".into() }));
        assert_eq!(con["ok"], json!(false));
        assert_eq!(con["conclusive"], json!(true));
        let tr = probe_report_body("run:o:r:3", Ok(ProbeVerdict::Transient { error: "run not concluded yet".into() }));
        assert_eq!(tr["ok"], json!(false));
        assert!(tr.get("conclusive").is_none(), "transient must NOT claim conclusiveness");
        let err = probe_report_body("run:o:r:4", Err("gh not authed".into()));
        assert_eq!(err["ok"], json!(false));
        assert_eq!(err["error"], json!("gh not authed"));
    }

    // ---- event-driven tick (BR#4806): the SSE wake leg ----

    /// The hub's push channel carries EVERY audit event; only a `lane.queued`
    /// frame naming a lane this daemon serves may wake a tick. Everything
    /// else — board traffic, other ops, junk, keepalives — is not a wake.
    #[test]
    fn sse_frames_wake_only_on_lane_queued_for_served_lanes() {
        let frame = |op: &str, repo: &str, base: &str| {
            format!(
                "data: {}",
                json!({ "type": "kb.event", "event": { "seq": 1, "op": op, "artefact_id": "BR#1", "detail": { "repo": repo, "base": base, "depth": 1 } } })
            )
        };
        let empty: Vec<String> = vec![];
        // the wake frame itself
        assert!(sse_wake_on_frame(&frame("lane.queued", "state-vector/bridge", "main"), &empty));
        // allowlist honoured (MERGE_TRAIN_LANES)
        let allow = vec!["state-vector/superpositional@main".to_string()];
        assert!(!sse_wake_on_frame(&frame("lane.queued", "state-vector/bridge", "main"), &allow));
        assert!(sse_wake_on_frame(&frame("lane.queued", "state-vector/superpositional", "main"), &allow));
        // every other op is board traffic, never a wake
        assert!(!sse_wake_on_frame(&frame("lane.starved", "state-vector/bridge", "main"), &empty));
        assert!(!sse_wake_on_frame(&frame("train_queued", "state-vector/bridge", "main"), &empty));
        // malformed / non-event frames are ignored, never panic
        assert!(!sse_wake_on_frame("data: not json", &empty));
        assert!(!sse_wake_on_frame("data: {\"type\":\"kb.board\",\"board\":{}}", &empty));
        assert!(!sse_wake_on_frame(": ping 1793273600000", &empty));
        assert!(!sse_wake_on_frame("retry: 5000", &empty));
        // a frame missing detail is dropped fail-closed (no repo → no wake)
        assert!(!sse_wake_on_frame("data: {\"type\":\"kb.event\",\"event\":{\"op\":\"lane.queued\"}}", &empty));
    }

    /// A burst of lane.queued events collapses to ONE wake: the first sets
    /// the flag, duplicates are no-ops, and the drain clears it exactly once.
    #[test]
    fn wake_flag_dedupes_bursts_and_drains_clean() {
        drain_wake(); // whatever a parallel test left — this test owns the flag
        assert!(request_wake(), "first request flips the flag");
        assert!(!request_wake(), "a pending wake dedupes the burst");
        assert!(drain_wake(), "the drain observes the request");
        assert!(!drain_wake(), "drain clears the flag");
        assert!(!drain_wake(), "a second drain is a no-op");
    }

    /// BR#4806 double-fire pin: push and poll can both wake a tick; the CAS
    /// lease serializes them — the second acquirer stands down with ZERO
    /// further hub calls (no renew, no release, no lane driving). Same seam
    /// the concurrent-gateway tests pin; this names the push+poll case.
    #[test]
    fn push_and_poll_double_fire_second_acquirer_stands_down() {
        let (hub, calls) = mock_hub(vec![
            // the poll-side tick already holds the live lease when the
            // push-woken tick races in for the acquire
            Err("lane lease held live by merge-train@test — standing down this tick".into()),
        ]);
        let mut pushed = test_ctx(&hub);
        pushed.identity = Some(IdentityClass::Worker("detached-cody".into()));
        drive_lane(&mut pushed, &lane());
        let recorded = calls.lock().unwrap();
        // exactly one call total — the losing acquire; the loser touched nothing
        assert_eq!(recorded.len(), 1, "a stood-down tick makes no further hub calls");
        let args = call_args(&recorded[0]);
        assert_eq!(args.get("action").and_then(|v| v.as_str()), Some("acquire"));
        assert_eq!(args.get("merge_capable"), Some(&json!(true)));
    }

    #[test]
    fn range_diff_parsing_all_pairs_or_substantive() {
        // BR#4689 L1.4: every line an `=` pair (and ≥1 line) = mechanical;
        // added / removed / rewritten rows = substantive; empty = nothing proved
        assert_eq!(range_diff_equal_pairs("1:  abc1234 = 2:  def5678 fix thing\n"), Some(1));
        assert_eq!(
            range_diff_equal_pairs("1:  abc1234 = 1:  abc1234 one\n2:  1111111 = 2:  2222222 two\n"),
            Some(2)
        );
        assert_eq!(range_diff_equal_pairs("1:  abc1234 ! 2:  def5678 rewritten\n"), None);
        assert_eq!(range_diff_equal_pairs("-:  ------- > 1:  abc1234 added\n"), None);
        assert_eq!(range_diff_equal_pairs("1:  abc1234 < -:  -------\n"), None);
        assert_eq!(range_diff_equal_pairs(""), None);
        assert_eq!(range_diff_equal_pairs("garbage without the shape\n"), None);
    }

    #[test]
    fn mechanical_rebase_proves_a_rebase_and_refuses_a_content_change() {
        // BR#4689 L1.4 against real git: the same patch rebased onto a moved
        // main proves mechanical (all-'=' range-diff); an amended commit
        // (different patch-id) is a substantive move; a bad object is an Err —
        // never a silent carry (fail-closed, the BR#3935 posture).
        let repo = Repo::new("mech");
        let ctx = repo.ctx();
        // the patch touches a NEW file — main's advance (f.txt) never overlaps
        repo.git(&["checkout", "-q", "-b", "pr8", "main"]);
        std::fs::write(repo.dir.join("g.txt"), "pr content\n").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "add g.txt"]);
        let old_head = repo.git(&["rev-parse", "HEAD"]);
        let _main_tip = repo.advance_main("main line");
        // the mechanical case: rebase onto the moved main — same patch-id, new head
        repo.git(&["checkout", "-q", "pr8"]);
        repo.git(&["rebase", "-q", "main"]);
        let new_head = repo.git(&["rev-parse", "HEAD"]);
        assert_ne!(old_head, new_head, "the rebase must have moved the head");
        let evidence = ctx
            .mechanical_rebase("origin/main", &old_head, &new_head)
            .expect("a content-preserving rebase must prove mechanical");
        assert!(evidence.contains("all '='"), "evidence names the proof: {evidence}");
        assert!(evidence.contains("1 patch-id pair(s)"));

        // the substantive case: amend the patch — different patch-id → never a carry
        std::fs::write(repo.dir.join("g.txt"), "pr content CHANGED\n").unwrap();
        repo.git(&["commit", "-q", "-am", "add g.txt v2"]);
        let changed_head = repo.git(&["rev-parse", "HEAD"]);
        assert!(
            ctx.mechanical_rebase("origin/main", &old_head, &changed_head).is_err(),
            "an authored content change must not prove mechanical"
        );

        // the unreadable case: a bad object is an Err, never a silent carry
        assert!(ctx.mechanical_rebase("origin/main", BOGUS_SHA, &new_head).is_err());
    }

    #[test]
    fn mechanical_rebase_uses_fetched_base_with_stale_or_missing_local_main() {
        let repo = Repo::new("mech-stale-base");
        let ctx = repo.ctx();
        let initial_base = repo.git(&["rev-parse", "main"]);
        repo.git(&["checkout", "-q", "-b", "pr-stale", "main"]);
        std::fs::write(repo.dir.join("feature.txt"), "unchanged PR patch\n").unwrap();
        repo.git(&["add", "feature.txt"]);
        repo.git(&["commit", "-q", "-m", "feature"]);
        let old_head = repo.git(&["rev-parse", "HEAD"]);
        let remote_base = repo.advance_main("unrelated main advance");
        // Match a gateway checkout: remote main advances, but local main
        // stays behind. The production lane passes "main" to the probe.
        repo.git(&["checkout", "-q", "pr-stale"]);
        repo.git(&["branch", "-f", "main", &initial_base]);
        repo.git(&["rebase", "-q", "origin/main"]);
        let rebased = repo.git(&["rev-parse", "HEAD"]);
        // Pin the real stale-base failure before exercising the fixed helper.
        let stale_diff = repo.git(&["range-diff", "--no-color", &format!("main..{old_head}"), &format!("main..{rebased}")]);
        assert!(range_diff_equal_pairs(&stale_diff).is_none(), "stale-base reproduction: {stale_diff}");
        let evidence = ctx.mechanical_rebase("main", &old_head, &rebased)
            .expect("an unchanged rebase must carry even when local main is stale");
        assert!(evidence.contains(&remote_base), "proof must bind the fetched commit: {evidence}");
        assert_eq!(repo.git(&["rev-parse", "main"]), initial_base, "proof must not modify the local branch");

        // Detached worktrees need no local main. Cover a merge-main update too.
        repo.git(&["checkout", "-q", "--detach", &old_head]);
        repo.git(&["branch", "-D", "main"]);
        repo.git(&["merge", "-q", "--no-edit", "origin/main"]);
        let merged = repo.git(&["rev-parse", "HEAD"]);
        ctx.mechanical_rebase("main", &old_head, &merged)
            .expect("machine-only merge update must carry without a local main branch");
        let old_tree = repo.git(&["rev-parse", &format!("{old_head}^{{tree}}")]);
        let changed_merge = repo.git(&["commit-tree", &old_tree, "-p", &old_head, "-p", &remote_base, "-m", "merge with an altered tree"]);
        assert!(ctx.mechanical_rebase("main", &old_head, &changed_merge).is_err());
        let flattened = ctx.mechanical_rebase("main", &merged, &rebased)
            .expect("flattening the exact same integrated tree should carry");
        assert!(flattened.contains("identical Git tree"));
        let changed_flatten = repo.git(&["commit-tree", &old_tree, "-p", &remote_base, "-m", "flattened with a different tree"]);
        assert!(ctx.mechanical_rebase("main", &merged, &changed_flatten).is_err());


        std::fs::write(repo.dir.join("feature.txt"), "authored change\n").unwrap();
        repo.git(&["commit", "-q", "-am", "change feature"]);
        let changed = repo.git(&["rev-parse", "HEAD"]);
        assert!(ctx.mechanical_rebase("main", &old_head, &changed).is_err(), "authored changes must still invalidate acceptance");
        repo.git(&["remote", "set-url", "origin", repo.base_dir.join("missing.git").to_str().unwrap()]);
        assert!(ctx.mechanical_rebase("main", &old_head, &rebased).is_err(), "failed fetch must not reuse cached proof");
    }

    #[test]
    fn rerun_failed_null_is_not_a_request_and_run_id_ignores_job_suffix_br5679() {
        assert!(!has_rerun_request(&json!({})));
        assert!(!has_rerun_request(&json!({ "rerun_failed": null })));
        assert!(has_rerun_request(&json!({ "rerun_failed": { "at": 1793680000000_i64 } })));
        assert_eq!(
            extract_actions_run_id("https://github.com/state-vector/superpositional/actions/runs/41576347395/job/125726311965"),
            Some(41576347395)
        );
        assert_eq!(
            extract_actions_run_id("https://github.com/state-vector/superpositional/actions/runs/41576347395"),
            Some(41576347395)
        );
        assert_eq!(extract_actions_run_id("https://github.example/run/999"), Some(999));
        assert_eq!(extract_actions_run_id("https://github.example/no-digits"), None);
    }

    #[test]
    fn stop_recovery_and_all_lane_arms_scope_to_required_workflows_br5679() {
        // Structural guard (BR#5679): train.rs production code must never call
        // unscoped `classify_main_check_runs(` — every base/stop/mid-drain/bisect
        // classification routes through `classify_base_check_runs(&runs, &required)`
        // so a non-required nightly failure (e.g. Guard Fixture Gate) cannot
        // trap a stopped lane after its required workflows recover green.
        let src = include_str!("train.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !prod.contains("classify_main_check_runs("),
            "train.rs production code must use classify_base_check_runs(&runs, &required), never unscoped classify_main_check_runs"
        );
    }

    #[test]
    fn gh480_unconfirmed_stop_never_walks_the_bisect_but_confirmed_red_still_does() {
        // GH#480: bisection, failure re-runs and code-culprit attribution ride
        // ONLY on a confirmed required-check failure. The stop record's kind
        // and this tick's live base-tip classification gate the walk together:
        // (a) a persisted checks_unconfirmed stop that still carries a
        //     pre-#480 bisect record parks EVEN on a live RED base — the
        //     record is overdue-evidence bug state, not a walk;
        // (b) a checks_unconfirmed stop with CI merely in flight parks too;
        // (c) a base_red stop walks the same live RED (regression guard:
        //     real confirmed failures still bisect, one step per tick).
        for (scenario, kind, base_conclusion) in [
            ("unconfirmed-red", "checks_unconfirmed", Some("failure")),
            ("unconfirmed-unknown", "checks_unconfirmed", None),
            ("base-red", "base_red", Some("failure")),
        ] {
            let base = "b".repeat(40);
            let m1 = "a".repeat(40); // the pass's oldest intermediate (the probe target)
            let m2 = "c".repeat(40); // the pass's final merge (the stopped settle)
            let lane = json!({
                "queue": [],
                "required_workflows": ["Test"],
                "currently": { "phase": "stopped", "pr": 1 },
                "stop": {
                    "kind": kind,
                    "sha": m2.clone(),
                    "reason": if kind == "checks_unconfirmed" { "CI unknown past the fail-closed bound (~3× typical)" } else { "required workflows RED: Test" },
                    "at": now_ms() - 90 * 60_000,
                    "pr": 1,
                    "failing": [],
                    // the persisted pre-#480 incident shape: a bisect record
                    // stamped on UNCONFIRMED evidence — inert to the walk
                    "bisect": { "pass": { "merged": 2, "cap": 10 }, "steps": {}, "culprit_task": null, "culprit_sha": null, "inconclusive": false },
                },
            });
            let (m1_hist, m2_hist) = (m1.clone(), m2.clone());
            let (hub, calls) = mock_hub_with(move |params| {
                match call_name(params).as_str() {
                    // the walk's pass history: newest first (the final = m2),
                    // so the oldest intermediate m1 is the first probe target
                    "train_history" => Ok(json!({ "events": [
                        { "merge_sha": m2_hist, "task_id": "BR#9002", "pr": 12 },
                        { "merge_sha": m1_hist, "task_id": "BR#9001", "pr": 11 },
                    ] })),
                    "train_lease" | "train_queue_facts" | "train_event" | "train_ci" | "train_bisect" => Ok(json!({})),
                    other => panic!("unexpected hub operation {other}"),
                }
            });
            let reran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let rerun_count = reran.clone();
            let mut ctx = test_ctx(&hub);
            ctx.base_probe = true;
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                if cmd != "gh" { return None; }
                if args.first() == Some(&"run") && args.get(1) == Some(&"rerun") {
                    rerun_count.fetch_add(1, Ordering::SeqCst);
                    return Some(Ok(String::new()));
                }
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint.ends_with("/commits/main") {
                    return Some(Ok(json!({ "sha": base, "committed_at": crate::logging::iso(now_ms()) }).to_string()));
                }
                if endpoint.contains("/check-runs?") {
                    // the base tip carries the scenario's live classification;
                    // any probe sha carries a REAL failed required check (a
                    // genuine culprit exists for the walk to name)
                    let conclusion = if endpoint.contains(&base) { base_conclusion } else { Some("failure") };
                    return Some(Ok(json!([
                        { "id": 1, "name": "Test",
                          "status": if conclusion.is_some() { "completed" } else { "in_progress" },
                          "conclusion": conclusion, "html_url": "https://example/ci/1" }
                    ]).to_string()));
                }
                if endpoint.contains("/actions/runs?") { return Some(Ok("[]".into())); }
                panic!("unexpected gh command {args:?}");
            }));
            let result = drive_lane_inner(&mut ctx, &lane, "o/r@main", "o/r", "main", 60_000, 10);
            assert!(result.is_ok(), "{scenario}: {result:?}");
            let bisect_calls = calls.lock().unwrap().iter()
                .filter(|p| call_name(p) == "train_bisect").count();
            let reruns = reran.load(Ordering::SeqCst);
            if scenario == "base-red" {
                assert_eq!(bisect_calls, 1, "{scenario}: a confirmed base_red stop walks one step per tick");
                let stamp = calls.lock().unwrap().iter()
                    .find(|p| call_name(p) == "train_bisect")
                    .map(|p| call_args(p).clone()).unwrap();
                assert_eq!(stamp["step"]["sha"], json!(m1));
                assert_eq!(stamp["step"]["verdict"], json!("red"));
                assert_eq!(stamp["culprit_task"], json!("BR#9001"));
                assert_eq!(stamp["culprit_sha"], json!(m1));
                assert_eq!(reruns, 0, "{scenario}: a completed-failure probe stamps — it never needs a re-run dispatch");
            } else {
                assert_eq!(bisect_calls, 0, "{scenario}: an unconfirmed stop never walks (GH#480)");
                assert_eq!(reruns, 0, "{scenario}: no probe re-runs off unconfirmed evidence (GH#480)");
            }
        }
    }

    #[test]
    fn base_state_annotates_empty_alarm_and_omits_it_mid_burst_br5674_p1() {
        let tip = vec![
            MainCheckRun { id: 1, source: crate::train_gate::CheckSource::Unknown, name: "Product surface canary (dev)".into(), status: Some("completed".into()), conclusion: Some("success".into()), html_url: None },
            MainCheckRun { id: 2, source: crate::train_gate::CheckSource::Unknown, name: "Nightly Release".into(), status: Some("completed".into()), conclusion: Some("success".into()), html_url: None },
        ];
        let required = vec!["deploy / Deploy to dev".to_string()];
        // N runs read, none matched required set → alarm on base_state
        let c_unmatched = classify_base_check_runs(&tip, &required);
        let bs_unmatched = build_base_state(&c_unmatched, &required, 0);
        assert_eq!(bs_unmatched.get("verdict").and_then(|v| v.as_str()), Some("empty"));
        assert_eq!(bs_unmatched.get("scoped_to_required").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            bs_unmatched.get("alarm").and_then(|v| v.as_str()),
            Some("2 runs read, none matched required set — check names/pagination")
        );
        // mid-burst (pass_merged > 0): BR#14088 — an unmatched/unread required
        // set is IN FLIGHT mid-drain, so the honest stamp reads SETTLING
        // (amber), never the old forced green; the empty-is-loud alarm still
        // does not ride the mid-burst stamp
        let bs_burst = build_base_state(&c_unmatched, &required, 1);
        assert_eq!(bs_burst.get("verdict").and_then(|v| v.as_str()), Some("settling"));
        assert!(bs_burst.get("alarm").is_none());
        // zero total runs on tip → sibling alarm
        let c_zero = classify_base_check_runs(&[], &required);
        let bs_zero = build_base_state(&c_zero, &required, 0);
        assert_eq!(bs_zero.get("verdict").and_then(|v| v.as_str()), Some("empty"));
        assert_eq!(
            bs_zero.get("alarm").and_then(|v| v.as_str()),
            Some("tip carries no check runs at all")
        );
    }

    #[test]
    fn base_state_stamps_the_gate_blocked_qualifier_br5883() {
        // The 2026-11-03 starve stamp: scoped green + `Deploy drift alarm`
        // red on the tip → base_state carries the qualifier whole (verdict
        // STAYS green — BR#5265 law — but a plain green is never certified).
        let tip = vec![
            MainCheckRun { id: 1, source: crate::train_gate::CheckSource::Unknown, name: "Test".into(), status: Some("completed".into()), conclusion: Some("success".into()), html_url: None },
            MainCheckRun { id: 2, source: crate::train_gate::CheckSource::Unknown, name: "Deploy drift alarm".into(), status: Some("completed".into()), conclusion: Some("failure".into()), html_url: Some("https://example.test/drift".into()) },
        ];
        let required = vec!["Test".to_string(), "main-green gate".to_string()];
        let c = classify_base_check_runs(&tip, &required);
        assert_eq!(c.verdict, MainVerdict::Green);
        let bs = build_base_state(&c, &required, 0);
        assert_eq!(bs.get("verdict").and_then(|v| v.as_str()), Some("green"));
        assert_eq!(bs.get("gate_blocked").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(bs.get("gate_verdict").and_then(|v| v.as_str()), Some("red"));
        assert_eq!(bs.pointer("/gate_red/0/name").and_then(|v| v.as_str()), Some("Deploy drift alarm"));
        assert_eq!(bs.pointer("/gate_red/0/url").and_then(|v| v.as_str()), Some("https://example.test/drift"));
        // honest green (no qualifier) → no gate fields on the stamp
        let tip_green = vec![
            MainCheckRun { id: 1, source: crate::train_gate::CheckSource::Unknown, name: "Test".into(), status: Some("completed".into()), conclusion: Some("success".into()), html_url: None },
            MainCheckRun { id: 2, source: crate::train_gate::CheckSource::Unknown, name: "Deploy drift alarm".into(), status: Some("completed".into()), conclusion: Some("success".into()), html_url: None },
        ];
        let bs_green = build_base_state(&classify_base_check_runs(&tip_green, &required), &required, 0);
        assert!(bs_green.get("gate_blocked").is_none());
        assert!(bs_green.get("gate_red").is_none());
        // mid-burst: forced green composes away the qualifier (the pass
        // settle owns destination-green, BR#4934)
        let bs_burst = build_base_state(&c, &required, 1);
        assert_eq!(bs_burst.get("verdict").and_then(|v| v.as_str()), Some("green"));
        assert!(bs_burst.get("gate_blocked").is_none());
    }

    #[test]
    fn recovery_retry_needs_durable_authorization_and_never_retries_known_capability_defects() {
        let head = "7".repeat(40);
        let lane = json!({ "line": { "recoveries": [{ "episode": { "id": "cause", "head_sha": head,
            "cause": { "kind": "check_failure", "check": "Deploy smoke" },
            "stage": { "phase": "diagnosing", "task_id": "BR#1" } } }] } });
        let (hub, calls) = mock_hub(vec![ok(json!({ "authorized": true }))]);
        let mut ctx = test_ctx(&hub);
        assert!(request_main_recovery_retry(&mut ctx, &lane, "o/r", "main", &head).is_some());
        assert_eq!(call_name(&calls.lock().unwrap()[0]), "train_recovery_event");
        let (refused, _) = mock_hub(vec![ok(json!({ "authorized": false }))]);
        assert!(request_main_recovery_retry(&mut test_ctx(&refused), &lane, "o/r", "main", &head).is_none());
        let known = json!({ "line": { "recoveries": [{ "episode": { "id": "cause", "head_sha": head,
            "cause": { "kind": "capability_unavailable", "check": "Deploy smoke", "scenario": "php-sql-injection", "capability": "callers", "scope": "User.php" },
            "stage": { "phase": "repairing", "task_id": "BR#1" } } }] } });
        let (untouched, calls) = mock_hub(vec![]);
        assert!(request_main_recovery_retry(&mut test_ctx(&untouched), &known, "o/r", "main", &head).is_none());
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn queued_base_health_is_published_before_observation_and_candidate_failure() {
        for reject_publication in [false, true] {
            let tip = "a".repeat(40);
            let (hub, calls) = mock_hub(if reject_publication {
                vec![Err("health publication unavailable".into())]
            } else {
                vec![ok(json!({})), ok(json!({})), Err("candidate fetch unavailable".into()),
                    ok(json!({})), ok(json!({"lanes":[{"lane":"o/r@main","currently":null}]})), ok(json!({}))]
            });
            let mut ctx = test_ctx(&hub);
            ctx.base_probe = true;
            let observed_tip = tip.clone();
            ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
                assert_eq!(cmd, "gh");
                let endpoint = args.get(1).copied().unwrap_or("");
                if endpoint.ends_with("/commits/main") {
                    return Some(Ok(json!({"sha":observed_tip,"committed_at":crate::logging::iso(now_ms())}).to_string()));
                }
                if endpoint.contains("/check-runs?") {
                    return Some(Ok(json!([{"name":"deploy / Deploy to dev","status":"completed","conclusion":"success"}]).to_string()));
                }
                if endpoint.contains("/actions/runs?") {
                    return Some(Ok(json!([{"id":100,"name":"Deploy Dev","path":".github/workflows/deploy-dev.yml",
                        "head_sha":observed_tip,"status":"completed","conclusion":"success",
                        "html_url":"https://github.com/o/r/actions/runs/100"}]).to_string()));
                }
                panic!("unexpected shell action: {cmd} {args:?}");
            }));
            let lane = json!({"queue":[{"id":"BR#1"}],"required_workflows":["deploy / Deploy to dev"],
                "queue_facts":{"base_state":{"tip_sha":"old"}}});
            let result = drive_lane_inner(&mut ctx, &lane, "o/r@main", "o/r", "main", 60_000, 10);
            let calls = calls.lock().unwrap();
            assert_eq!(call_name(&calls[0]), "train_queue_facts", "fresh main evidence must not wait behind candidate work");
            assert_eq!(call_args(&calls[0]).pointer("/base_state/tip_sha"), Some(&json!(tip)));
            if reject_publication {
                assert!(result.unwrap_err().contains("health publication unavailable"));
                assert_eq!(calls.len(), 1, "a failed publication must not admit observation or candidate work");
            } else {
                assert!(result.is_ok(), "one failed candidate must not discard published health");
                assert_eq!(calls.iter().map(call_name).collect::<Vec<_>>(), ["train_queue_facts", "train_observe_deploy", "get_artefact", "train_queue_facts", "train_status", "train_lease"]);
                assert!(call_args(&calls[3])["entries"][0]["error"].as_str().unwrap().contains("candidate fetch unavailable"));
                assert_eq!(call_args(&calls[1]).pointer("/observation/tip_sha"), Some(&json!(tip)));
            }
        }
    }

    #[test]
    fn cancelled_ancestor_hands_applied_red_to_the_hub_before_polling_old_ci() {
        let ancestor = "a".repeat(40);
        let tip = "b".repeat(40);
        let (hub, calls) = mock_hub(vec![ok(json!({})), ok(json!({})),
            ok(json!({})), ok(json!({ "decided": "stopped" }))]);
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        let old_sha = ancestor.clone();
        let tip_sha = tip.clone();
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            if cmd == "git" {
                assert!(matches!(args[0], "fetch" | "merge-base"));
                return Some(Ok(String::new()));
            }
            assert_eq!(cmd, "gh");
            let endpoint = args[1];
            let workflow = |id, sha: &str, conclusion| json!({
                "id": id, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml",
                "head_sha": sha, "run_attempt": 1, "status": "completed", "conclusion": conclusion,
                "html_url": format!("https://github.com/o/r/actions/runs/{id}"),
            });
            let output = if endpoint.ends_with("/commits/main") {
                json!({"sha":tip_sha,"committed_at":crate::logging::iso(now_ms())})
            } else if endpoint.contains("/check-runs?") {
                json!([])
            } else if endpoint.contains("head_sha=") && endpoint.contains(&old_sha) {
                json!([workflow(200, &old_sha, "cancelled")])
            } else if endpoint.contains("/actions/runs?") {
                json!([workflow(201, &tip_sha, "failure")])
            } else if endpoint.contains("/actions/runs/201/attempts/1/jobs?") {
                json!({"total_count":1,"jobs":[
                    {"name":"deploy / Deploy to dev","status":"completed","conclusion":"success"}
                ]})
            } else {
                panic!("unexpected shell action: {cmd} {args:?}");
            };
            Some(Ok(output.to_string()))
        }));
        let lane = json!({"required_workflows":["deploy-dev.yml"],"currently":
            {"phase":"awaiting-ci","pr":4416,"merge_sha":ancestor,"task_id":"BR#1"},
            "queue":[{"id":"BR#2","root_fix":true}]});
        drive_lane_inner(&mut ctx, &lane, "o/r@main", "o/r", "main", 60_000, 10).unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.iter().map(call_name).collect::<Vec<_>>(),
            ["train_lease", "train_queue_facts", "train_observe_deploy", "train_ci"]);
        let observed = call_args(&calls[2]).pointer("/observation/runs").unwrap().as_array().unwrap();
        assert!(observed.iter().any(|run| run["id"] == 201 && run["apply_job_conclusion"] == "success"));
        assert!(observed.iter().any(|run| run["id"] == 200 && run["conclusion"] == "cancelled"
            && run.get("apply_job_conclusion").is_none()));
        assert_eq!(call_args(&calls[3])["sha"], tip);
        assert_eq!(call_args(&calls[3])["descendants_of_merge"], json!([ancestor, tip]));
        assert_eq!(call_args(&calls[3])["stop_on_applied_descendant_failure"], true);
    }

    #[test]
    fn idle_lane_observes_pending_green_red_recovery_and_probe_failure_br6901() {
        let repo = "state-vector/superpositional";
        let key = "state-vector/superpositional@main";
        let tip = "a".repeat(40);
        let lane = json!({ "lane": key, "required_workflows": ["deploy / Deploy to dev"], "queue": [] });
        let idle = json!({ "lanes": [{ "lane": key, "queue": [], "currently": null, "stop": null }] });
        let mut script = Vec::new();
        for phase in 0..5 {
            if phase < 4 { script.push(ok(json!({ "ok": true }))); } // deployment observation
            script.extend([ok(json!({ "ok": true })), ok(idle.clone()), ok(json!({ "ok": true }))]);
        }
        let (hub, calls) = mock_hub(script);
        let phase = std::sync::Arc::new(Mutex::new(0usize));
        let p = phase.clone();
        let head = tip.clone();
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            assert_eq!(cmd, "gh", "idle health never needs git or a merge");
            let n = *p.lock().unwrap();
            let endpoint = args.get(1).copied().unwrap_or("");
            if endpoint.ends_with("/commits/main") {
                return Some(if n == 4 { Err("GitHub unavailable".into()) } else {
                    Ok(json!({ "sha": head, "committed_at": crate::logging::iso(now_ms()) }).to_string())
                });
            }
            let conclusion = match n { 0 => Value::Null, 2 => json!("failure"), _ => json!("success") };
            let status = if n == 0 { "in_progress" } else { "completed" };
            if endpoint.contains("/check-runs?") {
                return Some(Ok(json!([{ "id": 1, "name": "deploy / Deploy to dev", "status": status,
                    "conclusion": conclusion, "html_url": "https://github.com/state-vector/superpositional/actions/runs/100/job/1" }]).to_string()));
            }
            if endpoint.contains("/actions/runs?") {
                return Some(Ok(json!([{ "id": 100, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml",
                    "head_sha": head, "status": status, "conclusion": conclusion,
                    "html_url": "https://github.com/state-vector/superpositional/actions/runs/100" }]).to_string()));
            }
            panic!("unexpected shell operation: {cmd} {args:?}");
        }));
        for n in 0..5 {
            *phase.lock().unwrap() = n;
            drive_lane_inner(&mut ctx, &lane, key, repo, "main", 60_000, 10).unwrap();
        }
        let calls = calls.lock().unwrap();
        let facts: Vec<_> = calls.iter().filter(|c| call_name(c) == "train_queue_facts").map(call_args).collect();
        assert_eq!(facts.len(), 5, "every idle tick publishes a new health observation");
        let verdicts: Vec<_> = facts.iter().map(|f| f.pointer("/base_state/verdict").and_then(Value::as_str).unwrap()).collect();
        // BR#14088: phase 0's required deploy is IN FLIGHT (conclusion null) —
        // the honest verdict is SETTLING, never the old unsettled fold; the
        // settling names ride the stamp
        assert_eq!(verdicts, ["settling", "green", "red", "green", "unsettled"]);
        assert_eq!(facts[0].pointer("/base_state/settling/0").and_then(Value::as_str), Some("deploy / Deploy to dev"));
        assert!(facts.iter().all(|f| f.get("entries") == Some(&json!([]))));
        assert!(facts[4].pointer("/base_state/unsettled/0").unwrap().as_str().unwrap().contains("GitHub unavailable"));
        assert_eq!(calls.iter().filter(|c| call_name(c) == "train_observe_deploy").count(), 4);
        assert!(calls.iter().all(|c| !matches!(call_name(c).as_str(), "train_event" | "train_ci")), "health observation cannot merge or settle a card");
    }

    #[test]
    fn idle_dark_tip_dispatch_is_bounded_without_a_queued_pr_br6901() {
        let key = "state-vector/superpositional@main";
        let idle = json!({ "lanes": [{ "lane": key, "queue": [], "currently": null, "stop": null }] });
        let (hub, calls) = mock_hub(vec![
            ok(json!({})), ok(idle.clone()), ok(json!({})),
            ok(json!({})), ok(idle), ok(json!({})),
        ]);
        let dispatches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = dispatches.clone();
        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            assert_eq!(cmd, "gh");
            if args.first() == Some(&"workflow") {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Some(Ok(String::new()));
            }
            if args.get(1).unwrap().ends_with("/commits/main") {
                return Some(Ok(json!({ "sha": "b".repeat(40), "committed_at": crate::logging::iso(now_ms() - 600_000) }).to_string()));
            }
            Some(Ok("[]".into()))
        }));
        let lane = json!({ "queue": [], "required_workflows": ["deploy / Deploy to dev"] });
        for _ in 0..2 {
            drive_lane_inner(&mut ctx, &lane, key, "state-vector/superpositional", "main", 60_000, 10).unwrap();
        }
        assert_eq!(dispatches.load(std::sync::atomic::Ordering::SeqCst), 1);
        let calls = calls.lock().unwrap();
        let facts: Vec<_> = calls.iter().filter(|c| call_name(c) == "train_queue_facts").map(call_args).collect();
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(|f| f.pointer("/base_state/deploy_coverage/phase").and_then(Value::as_str) == Some("uncovered_dispatched")));
    }

    #[test]
    fn idle_lane_does_not_report_observation_success_when_publication_fails_br6901() {
        let (hub, calls) = mock_hub(vec![Err("storage unavailable".into())]);
        let mut ctx = test_ctx(&hub);
        let result = drive_lane_inner(&mut ctx, &json!({ "queue": [] }), "o/r@main", "o/r", "main", 60_000, 10);
        assert!(result.unwrap_err().contains("storage unavailable"));
        assert_eq!(calls.lock().unwrap().len(), 1, "do not release as successfully observed after a rejected publication");
        assert!(!ctx.last_action.contains("idle main-health observation"));
    }

    #[test]
    fn synthetic_dark_tip_drill_dispatches_once_cancels_redundant_and_merges_when_green_br6179() {
        // Synthetic dark-tip drill (BR#6179 Done-When):
        // - Tick 1 (dark tip 7f5efec2, 17m old, zero required check runs, only DHR ran):
        //   executor auto-dispatches `gh workflow run deploy-dev.yml --repo state-vector/superpositional --ref main`
        //   ONCE for 7f5efec2, stamps `deploy_coverage: { phase: "uncovered_dispatched", ... }`
        //   and `covered_by: ebbe1826...` in `train_queue_facts`, holds queued PR #2880 without bouncing.
        // - Tick 2 (dispatched run 41798951196 is in_progress + duplicate push run 41798949143 is queued
        //   for the SAME sha 7f5efec2): executor does NOT re-dispatch `deploy-dev.yml`, cancels the
        //   redundant queued run (`gh run cancel 41798949143`), stamps `cancelled_redundant_runs: [41798949143]`.
        // - Tick 3 (deploy + post-deploy jobs settle green on 7f5efec2): executor stamps
        //   `deploy_coverage: { phase: "covered", covered_by_sha: 7f5efec2... }` and merges PR #2880
        //   (`gh pr merge 2880` -> `train_event` `kind: "merged"`), zero human legs.
        let repo = "state-vector/superpositional";
        let dark_tip = "7f5efec26cc5b715ef0ff42eb8ebbf2da0fc1a6f";
        let prev_green = "ebbe182633c5351f5bcbc9cd6d4924659bd604a2";
        let pr_head = "9533e5ffbc0b3c94f420adb24fd58f1b297a137b";
        let merged_sha = "dd91af5f33c5351f5bcbc9cd6d4924659bd604a2";
        let required = vec![
            "deploy / Deploy to dev".to_string(),
            "post-deploy / Post-Deploy Smoke".to_string(),
            "post-deploy / DNS chain".to_string(),
            "post-deploy / Lodestar Storage Health".to_string(),
        ];
        let lane_val = json!({
            "lane": "state-vector/superpositional@main",
            "required_workflows": required,
            "queue": [{ "id": "BR#6165", "pr": 2880 }]
        });
        let card_val = json!({
            "id": "BR#6165",
            "status": "blocked",
            "meta": {
                "prs": [{
                    "repo": repo,
                    "number": 2880,
                    "head_sha_at_acceptance": pr_head
                }],
                "merge_train": { "pr": 2880, "state": "queued" }
            }
        });

        let (hub, calls) = mock_hub(vec![
            // ---- Tick 1 (dark tip -> auto-dispatch deploy-dev.yml, hold car) ----
            ok(json!({ "note": "lease granted" })),      // train_lease acquire
            ok(json!({ "events": [] })),                 // merged pre-pass ledger read (BR#15528)
            ok(json!({ "ok": true })),                   // fresh base facts before candidate work
            ok(card_val.clone()),                        // get_artefact BR#6165
            ok(json!({ "ok": true })),                   // train_queue_facts
            ok(json!({ "lanes": [{ "lane": "state-vector/superpositional@main", "queue": [{ "id": "BR#6165" }], "currently": null, "stop": null }] })), // release_if_idle status
            ok(json!({ "note": "lease released" })),     // train_lease release
            // ---- Tick 2 (in_progress + redundant queued -> cancel 41798949143, no 2nd dispatch) ----
            ok(json!({ "note": "lease granted" })),      // train_lease acquire
            ok(json!({ "events": [] })),                 // merged pre-pass ledger read (BR#15528)
            ok(json!({ "ok": true })),                   // fresh base facts before observation
            ok(json!({ "ok": true })),                   // independent deployment observation
            ok(card_val.clone()),                        // get_artefact BR#6165
            ok(json!({ "ok": true })),                   // train_queue_facts
            ok(json!({ "lanes": [{ "lane": "state-vector/superpositional@main", "queue": [{ "id": "BR#6165" }], "currently": null, "stop": null }] })), // release_if_idle status
            ok(json!({ "note": "lease released" })),     // train_lease release
            // ---- Tick 3 (base settled green -> PR #2880 merges, burst_settle_feed) ----
            ok(json!({ "note": "lease granted" })),      // train_lease acquire
            ok(json!({ "events": [] })),                 // merged pre-pass ledger read (BR#15528; pr still OPEN at this point)
            ok(json!({ "ok": true })),                   // fresh base facts before observation
            ok(json!({ "ok": true })),                   // independent deployment observation
            ok(card_val.clone()),                        // get_artefact BR#6165
            ok(json!({ "ok": true })),                   // train_queue_facts (ready)
            ok(json!({ "ok": true })),                   // renew before fresh checks
            ok(card_val.clone()),                        // fresh acceptance before merge
            ok(json!({ "ok": true })),                   // renew_lease (before merge)
            ok(json!({ "ok": true })),                   // train_event (merged)
            ok(json!({ "ok": true })),                   // renew_lease (burst_settle_feed)
            ok(json!({ "events": [] })),                 // settled ancestry ledger
            ok(json!({ "decided": "pending" })),         // train_ci (burst_settle_feed)
        ]);

        let tick_phase = std::sync::Arc::new(Mutex::new(1u32));
        let pr_merged_flag = std::sync::Arc::new(Mutex::new(false));
        let sh_log: std::sync::Arc<Mutex<Vec<String>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
        let tick_phase_c = tick_phase.clone();
        let pr_merged_c = pr_merged_flag.clone();
        let sh_log_c = sh_log.clone();

        let mut ctx = test_ctx(&hub);
        ctx.base_probe = true;
        ctx.identity = Some(IdentityClass::Worker("detached-cody".into()));
        ctx.sh_mock = Some(std::sync::Arc::new(move |cmd, args| {
            let line = format!("{cmd} {}", args.join(" "));
            sh_log_c.lock().unwrap().push(line.clone());
            let phase = *tick_phase_c.lock().unwrap();
            if cmd == "git" {
                return Some(Ok(if args == ["rev-parse", "origin/main"] {
                    dark_tip.to_string()
                } else {
                    String::new()
                }));
            }
            if cmd == "gh" {
                if args == ["api", "repos/state-vector/superpositional"] {
                    return Some(Ok(json!({"allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": true}).to_string()));
                }
                if args == ["api", "repos/state-vector/superpositional/rules/branches/main"] {
                    return Some(Ok(json!([{"type": "required_linear_history"}, {"type": "pull_request", "parameters": {"allowed_merge_methods": ["squash", "rebase"]}}]).to_string()));
                }
                if args.first() == Some(&"workflow") && args.get(1) == Some(&"run") {
                    return Some(Ok(String::new()));
                }
                if args.first() == Some(&"run") && args.get(1) == Some(&"cancel") {
                    return Some(Ok(String::new()));
                }
                if args.first() == Some(&"pr") && args.get(1) == Some(&"merge") {
                    assert!(args.contains(&"--squash"), "effective rules prohibit --merge even though repository flags allow it");
                    assert!(!args.contains(&"--admin"), "method selection must not bypass checks");
                    *pr_merged_c.lock().unwrap() = true;
                    return Some(Ok("merged".into()));
                }
                if args.first() == Some(&"pr") && args.get(1) == Some(&"view") {
                    let is_merged = *pr_merged_c.lock().unwrap();
                    return Some(Ok(if is_merged {
                        json!({
                            "number": 2880,
                            "headRefOid": pr_head,
                            "mergeable": "MERGEABLE",
                            "mergeStateStatus": "CLEAN",
                            "state": "MERGED",
                            "mergeCommit": { "oid": merged_sha },
                            "baseRefName": "main"
                        }).to_string()
                    } else {
                        json!({
                            "number": 2880,
                            "headRefOid": pr_head,
                            "mergeable": "MERGEABLE",
                            "mergeStateStatus": "CLEAN",
                            "state": "OPEN",
                            "mergeCommit": null,
                            "baseRefName": "main"
                        }).to_string()
                    }));
                }
                if args.first() == Some(&"api") {
                    let endpoint = args.get(1).copied().unwrap_or("");
                    if endpoint.ends_with("/commits/main") {
                        let committed_iso = crate::logging::iso(now_ms().saturating_sub(17 * 60_000));
                        return Some(Ok(json!({ "sha": dark_tip, "committed_at": committed_iso }).to_string()));
                    }
                    if endpoint.contains(&format!("/commits/{dark_tip}/check-runs")) {
                        return Some(Ok(match phase {
                            1 => json!([]).to_string(),
                            2 => json!([
                                { "id": 9001, "name": "deploy / Deploy to dev", "status": "in_progress", "conclusion": null, "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196/job/1" }
                            ]).to_string(),
                            _ => json!([
                                { "id": 9001, "name": "deploy / Deploy to dev", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196/job/1" },
                                { "id": 9002, "name": "post-deploy / Post-Deploy Smoke", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196/job/2" },
                                { "id": 9003, "name": "post-deploy / DNS chain", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196/job/3" },
                                { "id": 9004, "name": "post-deploy / Lodestar Storage Health", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196/job/4" }
                            ]).to_string(),
                        }));
                    }
                    if endpoint.contains(&format!("/commits/{pr_head}/check-runs")) || endpoint.contains(&format!("/commits/{merged_sha}/check-runs")) {
                        return Some(Ok(json!([
                            { "id": 8001, "name": "ci / Rust Tests", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41790000000/job/1" }
                        ]).to_string()));
                    }
                    if endpoint.contains("/actions/runs") {
                        return Some(Ok(match phase {
                            1 => json!([
                                { "id": 41791923312_i64, "name": "Deploy Health Record", "path": ".github/workflows/deploy-health.yml", "head_sha": dark_tip, "event": "schedule", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41791923312" },
                                { "id": 41780000001_i64, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": prev_green, "event": "push", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41780000001" }
                            ]).to_string(),
                            2 => json!([
                                { "id": 41798951196_i64, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": dark_tip, "event": "workflow_dispatch", "status": "in_progress", "conclusion": null, "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196" },
                                { "id": 41798949143_i64, "run_attempt": 1, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": dark_tip, "event": "push", "status": "queued", "conclusion": null, "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798949143" },
                                { "id": 41780000001_i64, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": prev_green, "event": "push", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41780000001" }
                            ]).to_string(),
                            _ => json!([
                                { "id": 41798951196_i64, "name": "Deploy Dev", "path": ".github/workflows/deploy-dev.yml", "head_sha": dark_tip, "event": "workflow_dispatch", "status": "completed", "conclusion": "success", "html_url": "https://github.com/state-vector/superpositional/actions/runs/41798951196" }
                            ]).to_string(),
                        }));
                    }
                    if endpoint.contains("/pulls/2880/commits") {
                        return Some(Ok(signature_fixture(args, json!([{ "sha": pr_head, "verified": true }]))));
                    }
                }
            }
            Some(Ok(String::new()))
        }));

        // Run Tick 1 (dark tip -> auto-dispatches deploy-dev.yml once)
        drive_lane(&mut ctx, &lane_val);
        // Run Tick 2 (deploy in flight + redundant queued run -> cancels 41798949143, does NOT dispatch again)
        *tick_phase.lock().unwrap() = 2;
        drive_lane(&mut ctx, &lane_val);
        // Run Tick 3 (deploy settled green -> merges PR #2880, zero human legs)
        *tick_phase.lock().unwrap() = 3;
        drive_lane(&mut ctx, &lane_val);

        let sh_calls = sh_log.lock().unwrap().clone();
        let dispatches: Vec<&String> = sh_calls
            .iter()
            .filter(|c| c.starts_with("gh workflow run deploy-dev.yml"))
            .collect();
        assert_eq!(
            dispatches.len(),
            1,
            "executor must dispatch deploy-dev.yml ONCE for the dark tip sha, got: {dispatches:?}"
        );
        assert_eq!(
            dispatches[0],
            "gh workflow run deploy-dev.yml --repo state-vector/superpositional --ref main"
        );

        let cancels: Vec<&String> = sh_calls
            .iter()
            .filter(|c| c.starts_with("gh run cancel"))
            .collect();
        assert_eq!(
            cancels,
            vec!["gh run cancel 41798949143 --repo state-vector/superpositional"],
            "executor must cancel the redundant queued deploy run on the same sha"
        );

        let merges: Vec<&String> = sh_calls
            .iter()
            .filter(|c| c.starts_with("gh pr merge 2880"))
            .collect();
        assert_eq!(merges.len(), 1, "PR #2880 must merge automatically on tick 3 once deploy settles green");

        let hub_calls = calls.lock().unwrap().clone();
        assert_eq!(hub_calls.iter().filter(|c| call_name(c) == "train_queue_facts").count(), 6,
            "each tick publishes base health independently, then the candidate queue");
        let qf_calls: Vec<&Value> = hub_calls
            .iter()
            .filter(|c| call_name(c) == "train_queue_facts" && call_args(c).get("entries").is_none())
            .collect();
        assert_eq!(qf_calls.len(), 3, "each tick publishes base health before candidate work");

        // Tick 1 base_state: uncovered_dispatched, covered_by prev_green
        // (BR#14088: a DISPATCHED deploy is not yet an OBSERVED in-flight run —
        // reconcile_base_verdict_with_deploy_coverage deliberately folds
        // UncoveredDispatched to UNSETTLED "Waiting for a covering deployment
        // to start"; SETTLING begins only once a run is actually in flight,
        // which tick 2 covers. Honest either way: never green.)
        let bs1 = call_args(qf_calls[0]).get("base_state").unwrap();
        assert_eq!(bs1.get("verdict").and_then(|v| v.as_str()), Some("unsettled"));
        assert_eq!(bs1.get("covered_by").and_then(|v| v.as_str()), Some(prev_green));
        assert_eq!(bs1.pointer("/deploy_coverage/phase").and_then(|v| v.as_str()), Some("uncovered_dispatched"));
        assert_eq!(bs1.pointer("/deploy_coverage/workflow").and_then(|v| v.as_str()), Some("deploy-dev.yml"));

        // Tick 2 base_state: settling + cancelled_redundant_runs = [41798949143]
        // (BR#14088: the in-flight dispatched run keeps the verdict SETTLING)
        let bs2 = call_args(qf_calls[1]).get("base_state").unwrap();
        assert_eq!(bs2.get("verdict").and_then(|v| v.as_str()), Some("settling"));
        assert_eq!(bs2.pointer("/deploy_coverage/phase").and_then(|v| v.as_str()), Some("settling"));
        assert_eq!(bs2.get("cancelled_redundant_runs"), Some(&json!([41798949143_i64])));

        // Tick 3 base_state: covered by dark_tip + train_event merged fired, ZERO ask_agent calls
        let bs3 = call_args(qf_calls[2]).get("base_state").unwrap();
        assert_eq!(bs3.get("verdict").and_then(|v| v.as_str()), Some("green"));
        assert_eq!(bs3.get("covered_by").and_then(|v| v.as_str()), Some(dark_tip));
        assert_eq!(bs3.pointer("/deploy_coverage/phase").and_then(|v| v.as_str()), Some("covered"));
        assert!(
            hub_calls.iter().any(|c| call_name(c) == "train_event" && call_args(c).get("kind") == Some(&json!("merged"))),
            "tick 3 must record train_event kind=merged"
        );
        assert!(
            !hub_calls.iter().any(|c| call_name(c) == "ask_agent"),
            "synthetic dark-tip drill must complete with zero human legs"
        );
    }

    #[test]
    fn expired_bounce_budget_escalation_closes_the_pr_br4688() {
        // BR#4688 expiry leg (BR#3312 disposition): an EXPIRED escalation's PR
        // is closed with the hub-composed reason and reported
        // (escalation_closed); a non-expired entry is untouched; an
        // already-closed PR is reported for reconciliation, never re-closed;
        // a failed state probe defers to the next tick. The empty-queue shape
        // is the escalation state's NORMAL shape (the card is de-queued), so
        // the sweep must run on it.
        let repo_name = "state-vector/bridge";
        let lane = |expired_pr: i64, task: &str| {
            json!({
                "lane": "state-vector/bridge@main",
                "queue": [],
                "escalations": [
                    { "expired": false, "pr": 90, "task_id": "BR#90",
                      "close_reason": "Bounce-budget expiry (BR#4688): not yet due — the clock is running" },
                    { "expired": true, "pr": expired_pr, "task_id": task,
                      "close_reason": "Bounce-budget expiry (BR#4688): drill reason — the card survives as the record" },
                ],
            })
        };

        // phase 1: OPEN → gh close + train_event escalation_closed
        let gh = FakeGh::new("OPEN");
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease renewed" })),        // sweep: renew before the close
            ok(json!({ "ok": true })),                     // sweep: train_event escalation_closed
            ok(json!({ "ok": true })),                     // empty-queue main-health publish (BR#5114/BR#5265)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null } ] })), // release_if_idle status
            ok(json!({ "note": "lease released — idle" })), // release
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane_inner(&mut ctx, &lane(99, "BR#99"), "state-vector/bridge@main", repo_name, "main", 30 * 60_000, 10).unwrap();
        let recorded = calls.lock().unwrap();
        let names: Vec<String> = recorded.iter().map(call_name).collect();
        assert_eq!(names, vec!["train_lease", "train_event", "train_queue_facts", "train_status", "train_lease"]);
        let ev = call_args(&recorded[1]);
        assert_eq!(ev.get("kind").and_then(|v| v.as_str()), Some("escalation_closed"));
        assert_eq!(ev.get("pr").and_then(|v| v.as_i64()), Some(99));
        assert_eq!(ev.get("task_id").and_then(|v| v.as_str()), Some("BR#99"));
        assert!(ev.get("reason").and_then(|v| v.as_str()).unwrap_or("").contains("drill reason"), "the hub-composed close reason rides the event");
        let gh_lines = gh.calls().join("\n");
        assert!(gh_lines.contains("pr view 99"), "the state probe precedes the close, got: {gh_lines}");
        assert!(gh_lines.contains("pr close 99"), "an OPEN expired PR is closed, got: {gh_lines}");
        assert!(!gh_lines.contains("pr view 90") && !gh_lines.contains("pr close 90"), "a non-expired entry is never probed, never touched");
        drop(recorded);
        drop(gh);

        // phase 2: already CLOSED → reconciliation report, never a re-close
        let gh = FakeGh::new("CLOSED");
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "note": "lease renewed" })),
            ok(json!({ "ok": true })),
            ok(json!({ "ok": true })), // empty-queue main-health publish (BR#5114/BR#5265)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null } ] })),
            ok(json!({ "note": "lease released — idle" })),
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane_inner(&mut ctx, &lane(98, "BR#98"), "state-vector/bridge@main", repo_name, "main", 30 * 60_000, 10).unwrap();
        let recorded = calls.lock().unwrap();
        let ev = call_args(&recorded[1]);
        assert_eq!(ev.get("kind").and_then(|v| v.as_str()), Some("escalation_closed"));
        assert!(ev.get("reason").and_then(|v| v.as_str()).unwrap_or("").contains("already CLOSED"), "a closed PR is reported, not re-closed");
        let gh_lines = gh.calls().join("\n");
        assert!(gh_lines.contains("pr view 98"));
        assert!(!gh_lines.contains("pr close 98"), "never re-close an already-closed PR");
        drop(recorded);
        drop(gh);

        // phase 3: state probe fails → defer to the next tick, ZERO writes
        let gh = FakeGh::new(""); // placeholder; the script is rewritten to fail below
        std::fs::write(gh.dir.join("gh"), format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 1\n", gh.log.display())).unwrap();
        let (hub, calls) = mock_hub(vec![
            ok(json!({ "ok": true })), // empty-queue main-health publish (BR#5114/BR#5265)
            ok(json!({ "lanes": [ { "lane": "state-vector/bridge@main", "queue": [], "currently": null } ] })),
            ok(json!({ "note": "lease released — idle" })),
        ]);
        let mut ctx = test_ctx(&hub);
        gh.attach(&mut ctx);
        drive_lane_inner(&mut ctx, &lane(97, "BR#97"), "state-vector/bridge@main", repo_name, "main", 30 * 60_000, 10).unwrap();
        let names: Vec<String> = calls.lock().unwrap().iter().map(call_name).collect();
        assert_eq!(names, vec!["train_queue_facts", "train_status", "train_lease"], "a failed probe defers: no renew, no close, no event — only the idle publish + release");
        assert!(gh.calls().iter().all(|c| c.contains("pr view 97")), "only the probe ran");
    }
}
