//! A worker owns its transport and lease independently of the controller.
//! Controllers attach to the same immutable attempt, never spawn a replacement
//! from a conversation ID. Files are the reconnectable, fenced local protocol.
use super::*;
use super::attempt_journal::{self as journal, Record, Work, Outcome, OutcomeKind, Disposition, Step, WriterProof};
use super::lifecycle::{Ownership, Ticket};
use std::{fs, sync::mpsc};

pub const PROTOCOL: u32 = 1;

#[derive(Clone, Serialize, Deserialize)]
pub struct Agent {
    pub workdir: String, pub bin: String, pub backend: String,
    pub agent: Option<String>, pub model: String, pub prompt: String,
    pub resume: Option<String>, pub config: Option<String>, pub mode: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Spec {
    pub protocol: u32, pub owner: Ownership, pub cfg: DispatchConfig,
    pub title: String, pub worktree: Option<PathBuf>, pub scratch: Option<PathBuf>,
    pub started_at: u64, pub agent: Agent,
}
impl Spec {
    pub fn record(&self) -> Record {
        Record { owner: self.owner.clone(), host: self.cfg.label.clone().unwrap_or_default(), url: self.cfg.url.trim_end_matches('/').into(),
            observed_at: self.started_at, process: None, disposition: Disposition::Pending,
            work: Work::UnknownWriter { reason: "Independent worker owns launch/result reconciliation".into() } }
    }
    fn validate(&self) -> Result<(), String> {
        if self.protocol != PROTOCOL { return Err("gate: unsupported live-worker protocol".into()); }
        self.record().validate()?;
        if self.agent.workdir.is_empty() || self.agent.bin.is_empty() { return Err("gate: worker launch inputs missing".into()); }
        Ok(())
    }
    fn root(&self) -> Result<PathBuf, String> { Ok(gateway_pipeline::root(&self.cfg)?.join("workers").join(self.record().name().trim_end_matches(".json"))) }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum State {
    Running { protocol: u32, owner: Ownership, pid: u32, observed_at: u64, line: String },
    Finished { owner: Ownership },
}

const REATTACH_GRACE_MS: u64 = 45_000;

/// Test seam for the BR#24029 lock ENOSPC path: when armed with a path, the
/// next `Lock::acquire` targeting exactly that path fails its first open with
/// a real ENOSPC message (path-scoped so parallel tests never cross-fire).
#[cfg(test)]
pub(super) static FAIL_FIRST_OPEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
/// Arm a one-shot open fault for `target` (consumed by the first open of
/// exactly that path). BR#25342 — set-based, so parallel test arming can
/// never steal another test's fault the way the old single-slot seam did.
#[cfg(test)]
pub(super) fn arm_open_fault(target: PathBuf) { FAIL_FIRST_OPEN.lock().unwrap().insert(target); }
/// Disarm a fault armed for `target` (no-op when already consumed).
#[cfg(test)]
pub(super) fn disarm_open_fault(target: &Path) { FAIL_FIRST_OPEN.lock().unwrap().remove(target); }

fn reattach_expired(spec: &Spec, state: Option<&State>, now: u64) -> bool {
    let last_seen = match state {
        Some(State::Running { protocol, owner, observed_at, .. })
            if *protocol == PROTOCOL && owner == &spec.owner => spec.started_at.max(*observed_at),
        _ => spec.started_at,
    };
    now.saturating_sub(last_seen) >= REATTACH_GRACE_MS
}

pub(super) struct Lock(fs::File);
impl Lock {
    pub(super) fn acquire(path: &Path) -> Result<Option<Self>, String> {
        Self::acquire_with(path, true)
    }

    /// BR#25342 — proof-writer variant: the status.lock acquire must never
    /// draw the journal reserve. At zero free the draw is the only write
    /// budget on the volume and it belongs to the reclaim ladder; the proof
    /// writers degrade to their normal best-effort failure instead (a stale
    /// proof ages out; local admission still fails closed on statvfs).
    pub(super) fn acquire_without_reserve(path: &Path) -> Result<Option<Self>, String> {
        Self::acquire_with(path, false)
    }

    fn acquire_with(path: &Path, draw: bool) -> Result<Option<Self>, String> {
        let mut options = fs::OpenOptions::new(); options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
        #[cfg(test)]
        let opened = {
            // BR#25342 — set-based seam (see FAIL_FIRST_WRITE): parallel
            // tests arm unique paths; consume-once removes only the hit.
            let hit = FAIL_FIRST_OPEN.lock().unwrap().remove(path);
            if hit { Err("No space left on device (os error 28)".into()) } else { options.open(path).map_err(|e| e.to_string()) }
        };
        #[cfg(not(test))]
        let opened = options.open(path).map_err(|e| e.to_string());
        // BR#24029 — the lock file is part of the journal family: on a truly
        // 0-byte volume its creation is the FIRST block write of every
        // reconcile visit and every adoption, so even a per-record demoted
        // pass could never lock (and never delete) anything. Draw the
        // nearest journal reserve on a storage-full open and retry once —
        // exactly the recoverable shape `journal::write_file` already has.
        let file = match opened {
            Err(error) if journal::is_storage_full(&error) => {
                if !draw || !journal::draw_from_reserve(path) { return Err(error); }
                options.open(path).map_err(|e| e.to_string())?
            },
            other => other?,
        };
        #[cfg(unix)] {
            use std::os::fd::AsRawFd;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(std::io::Error::last_os_error().to_string()) };
            }
        }
        #[cfg(not(unix))] return Err("independent worker locking requires Unix".into());
        Ok(Some(Self(file)))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        #[cfg(unix)] { use std::os::fd::AsRawFd; unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN); } }
    }
}

pub fn supported() -> bool {
    // Separate systemd units survive controller service stop/restart, including
    // the default KillMode=control-group. Other hosts retain legacy safe drain.
    #[cfg(target_os = "linux")] { return PathBuf::from(format!("/run/user/{}/bus", unsafe { libc::getuid() })).exists(); }
    #[cfg(not(target_os = "linux"))] false
}

fn persist_spec(spec: &Spec) -> Result<PathBuf, String> {
    spec.validate()?;
    let root = spec.root()?; fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?; }
    let path = root.join("request.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let old: Spec = serde_json::from_slice(&bytes).map_err(|e| format!("gate: worker manifest corrupt: {e}"))?;
            if serde_json::to_vec(&old).map_err(|e| e.to_string())? != serde_json::to_vec(spec).map_err(|e| e.to_string())? { return Err("gate: immutable worker launch input changed".into()); }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => journal::write_file(&path, &serde_json::to_vec(spec).map_err(|e| e.to_string())?)?,
        Err(e) => return Err(e.to_string()),
    }
    Ok(path)
}

pub fn launch(spec: Spec, cancel: Option<Arc<AtomicBool>>) -> Result<InFlight, String> {
    let path = persist_spec(&spec)?;
    if cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        let _ = unlaunched(&spec, "Preparation cancelled before independent process creation".into());
        return attach_with_stop(spec, cancel);
    }
    let mut command = Command::new("systemd-run");
    command.args(["--user", "--quiet", "--collect", "--service-type=exec", "--property=Restart=no", "--property=KillMode=control-group"])
        .arg(format!("--property=EnvironmentFile=-{}/.bridge/env", std::env::var("HOME").map_err(|e| e.to_string())?))
        .arg(format!("--setenv=PATH={}", std::env::var("PATH").unwrap_or_default()))
        .arg(format!("--setenv=BRIDGE_TASK_ID={}", spec.owner.ticket().task_id))
        .arg(format!("--setenv=BRIDGE_EXECUTOR_SESSION={}", spec.owner.ticket().session))
        .arg(format!("--setenv=BRIDGE_EXECUTION_FENCE={}", serde_json::to_string(&spec.owner).map_err(|e| e.to_string())?))
        .arg(format!("--property=RuntimeMaxSec={}", spec.cfg.timeout_mins.saturating_mul(60).saturating_add(180)))
        // BR#24530 — the per-workspace memory fence. MemoryMax arms the
        // ceiling on THIS unit; OOMPolicy=continue keeps the unit alive when
        // the memcg OOM killer reaps the oversized process inside it, so the
        // failure happens INSIDE the session (agent sees it, worker writes
        // the terminal receipt) instead of the unit-wide kill that silently
        // erased whole sessions as preferred global OOM victims.
        .arg(format!("--property=MemoryMax={}", resource::session_ceiling_bytes(&spec.cfg)))
        .arg("--property=OOMPolicy=continue".to_string())
        .arg(format!("--unit=bridge-worker-{}", spec.record().name().trim_end_matches(".json")))
        .arg(std::env::current_exe().map_err(|e| e.to_string())?).arg("internal-worker").arg(&path);
    // An ambiguous systemd response must not launch a second writer. The unit
    // name and worker lock are stable; retain the attempt and observe its WAL.
    match run_with_timeout(command, 10) {
        Ok(out) if out.status.success() => {},
        result => dlog(&spec.owner.ticket().task_id, &format!("worker launch awaiting exact unit reconciliation: {}", match result { Ok(out) => String::from_utf8_lossy(&out.stderr).into_owned(), Err(e) => e })),
    }
    attach_with_stop(spec, cancel)
}

pub struct Handle {
    pub owner: Ownership,
    pub rx: mpsc::Receiver<Record>, pub stop: Arc<AtomicBool>,
    pub reattachable: Arc<AtomicBool>, detached: Arc<AtomicBool>,
    /// BR#24712 — the immutable launch manifest: the controller tick's
    /// dead-worker reap builds the write-ahead terminal record from the
    /// original worker root/owner/worktree without any hub RPC.
    pub spec: Spec,
    /// BR#24712 — the supervisor pid last validated from the worker's own
    /// state.json (matching owner+protocol). 0 until observed. The
    /// controller tick asks the KERNEL (never the hub) whether it lives.
    pid: Arc<std::sync::atomic::AtomicU32>,
}
impl Handle {
    pub fn worker_pid(&self) -> u32 { self.pid.load(Ordering::SeqCst) }
}
impl Drop for Handle { fn drop(&mut self) { self.detached.store(true, Ordering::SeqCst); } }

/// BR#24712 — kernel death proof for a supervisor pid: `kill(pid, 0)` == -1
/// with ESRCH is the only local fact that discharges admission. EPERM (a
/// recycled pid owned by another uid) or any other errno is unproven — the
/// entry stays and the monitor thread's reattach-grace path remains the
/// backstop. A direct syscall: never a hub RPC, never a heartbeat
/// inference, never a `ps` subprocess.
pub fn pid_dead(pid: u32) -> bool {
    pid > 1 && unsafe { libc::kill(pid as i32, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub fn attach(spec: Spec) -> Result<InFlight, String> {
    attach_with_stop(spec, None)
}
fn attach_with_stop(spec: Spec, cancelled: Option<Arc<AtomicBool>>) -> Result<InFlight, String> {
    spec.validate()?;
    let root = spec.root()?;
    let live = Arc::new(Mutex::new(String::new())); let observed = live.clone();
    let completed = Arc::new(AtomicBool::new(false)); let finished = completed.clone();
    let stop = cancelled.unwrap_or_else(|| Arc::new(AtomicBool::new(false))); let requested = stop.clone();
    let detached = Arc::new(AtomicBool::new(false)); let left = detached.clone();
    let reattachable = Arc::new(AtomicBool::new(false)); let ready = reattachable.clone();
    // BR#24712 — the validated supervisor pid, published for the controller
    // tick's kernel liveness probe (the fast dead-worker reap).
    let pid_seen = Arc::new(std::sync::atomic::AtomicU32::new(0)); let published_pid = pid_seen.clone();
    let (tx, rx) = mpsc::channel(); let request = spec.clone();
    std::thread::spawn(move || {
        while !left.load(Ordering::SeqCst) {
            if let Ok(Some(record)) = worker_result(&request) {
                if record.owner == request.owner { ready.store(false, Ordering::SeqCst); let _ = tx.send(record); finished.store(true, Ordering::SeqCst); return; }
            }
            if requested.load(Ordering::SeqCst) && root.join("request.json").is_file() {
                let _ = journal::write_file(&root.join("stop.json"), &serde_json::to_vec(&request.owner).unwrap());
            }
            let worker_lock = Lock::acquire(&root.join("worker.lock"));
            let state = fs::read(root.join("state.json")).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok());
            // BR#24712 — publish the supervisor pid whenever the worker's own
            // state names it under our exact owner/protocol; liveness is the
            // kernel's answer at probe time, never an inference here.
            if let Some(State::Running { protocol, owner, pid, .. }) = state.as_ref() {
                if *protocol == PROTOCOL && owner == &request.owner { published_pid.store(*pid, Ordering::SeqCst); }
            }
            let owns_lock = matches!(worker_lock, Ok(None));
            let alive = match state.as_ref() {
                Some(State::Running { protocol, owner, pid, observed_at, line }) if *protocol == PROTOCOL && owner == &request.owner && *pid > 1 && owns_lock && now_ms().saturating_sub(*observed_at) < 5_000 => {
                    if let Ok(mut last) = observed.lock() { *last = line.clone(); } true
                }, _ => false,
            };
            ready.store(alive, Ordering::SeqCst);
            if matches!(worker_lock, Ok(Some(_))) && reattach_expired(&request, state.as_ref(), now_ms()) {
                let Ok(existing) = worker_result(&request) else {
                    drop(worker_lock);
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                };
                if let Some(record) = existing {
                    let _ = tx.send(record);
                    finished.store(true, Ordering::SeqCst);
                    return;
                }
                let manifest = fs::read(root.join("request.json")).ok()
                    .and_then(|bytes| serde_json::from_slice::<Spec>(&bytes).ok());
                if !manifest.is_some_and(|saved| serde_json::to_value(saved).ok().zip(serde_json::to_value(&request).ok())
                    .is_some_and(|(saved, expected)| saved == expected)) {
                    drop(worker_lock);
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
                // A dead worker is not proof that its agent descendants
                // stopped. Both reap paths (this reattach-grace backstop and
                // the controller tick's kernel ESRCH fast path) build the
                // same write-ahead record; journal::insert is idempotent on
                // the deterministic record name, so they cannot double-write.
                let Ok(record) = dead_worker_record(&request, "Independent worker exited without a durable result; preserve/check kernel identity before continuation".into()) else {
                    drop(worker_lock);
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                };
                if let Ok(record) = gateway_pipeline::terminal_root(&request.cfg)
                    .and_then(|root| journal::insert(&root, record)) {
                    let _ = tx.send(record);
                    finished.store(true, Ordering::SeqCst);
                    return;
                }
            }
            drop(worker_lock);
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let Ownership::Attempt { generation, attempt_id, .. } = &spec.owner else { return Err("gate: worker adoption requires an exact attempt".into()); };
    let handle_spec = spec.clone();
    Ok(InFlight { task_id: spec.owner.ticket().task_id.clone(), task_title: spec.title, completed,
        role_work: false, started: Instant::now() - Duration::from_millis(now_ms().saturating_sub(spec.started_at)), last_note: String::new(),
        worktree: spec.worktree, scratch: spec.scratch, pr_url: None, rx: mpsc::channel().1, live,
        execution: ExecutionRuntime { generation: *generation, attempt_id: attempt_id.clone(), control: Arc::new(crate::transport::RunControl::default()), maintenance: None },
        worker: Some(Handle { owner: spec.owner.clone(), rx, stop, reattachable, detached, spec: handle_spec, pid: pid_seen }) })
}

fn read_record(path: &Path) -> Result<Option<Record>, String> {
    match fs::read(path) {
        Ok(bytes) => { let record: Record = serde_json::from_slice(&bytes).map_err(|e| format!("gate: worker result corrupt: {e}"))?; record.validate()?; Ok(Some(record)) },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None), Err(e) => Err(e.to_string()),
    }
}

fn worker_result(spec: &Spec) -> Result<Option<Record>, String> {
    let root = gateway_pipeline::terminal_root(&spec.cfg)?;
    let name = spec.record().name();
    let result = match read_record(&root.join(&name))? {
        Some(record) => Some(record),
        None => read_record(&root.join("archive").join(&name))?,
    };
    if result.as_ref().is_some_and(|record| record.owner != spec.owner) {
        return Err("gate: worker terminal owner changed".into());
    }
    Ok(result)
}

/// BR#24712 — the write-ahead terminal record for a worker whose supervisor
/// exited without a durable result. The launch WAL's process identity routes
/// finalization through the normal kernel writer-proof protocol
/// (Unproven → `stop_recovered` → stopped receipt → finalize), so the hub
/// slot is discharged by delivery, never by inference. Unclean death
/// journals as `interrupted` with no exit code — the run was cut off, it did
/// not fail — which keeps it OUT of the writer-receipt observation loop that
/// only ever resolves for hub phases this host cannot move. A postmortem
/// memory fence whose kernel counters moved stamps the typed ResourceCause
/// (BR#24530 continuity: the in-process comparison never ran, the unit's
/// counters are the surviving evidence).
fn dead_worker_record(spec: &Spec, reason: String) -> Result<Record, String> {
    let launch = gateway_pipeline::launch_record(&spec.cfg, &spec.record());
    let mut record = spec.record();
    record.process = launch.and_then(|r| r.process);
    if record.process.is_some() {
        let mut outcome = Outcome { kind: OutcomeKind::Interrupted, exit_code: None, stdout_tail: String::new(), stderr_tail: reason,
            acp_prompt_observed_at: None, acp_parent_prompt_observed_at: None, acp_parent_teardown_observed_at: None,
            cause: None, resource: None, background_yield: None };
        if let Some(cause) = postmortem_resource_cause(&record) { outcome.resource = Some(cause); }
        record.work = Work::Unproven { outcome, worktree: spec.worktree.clone() };
    } else if spec.root().map(|root| ["started.json", "state.json"].iter().all(|name| {
        matches!(fs::symlink_metadata(root.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    })).unwrap_or(false) {
        // Worker entry takes the worker lock, checks for a terminal record,
        // and writes started.json before it can spawn: no state and no
        // started marker is actual no-child proof.
        record.work = unlaunched_work(spec, "Independent worker launch window expired before execution".into());
    }
    Ok(record)
}

/// BR#24712 — the controller tick's LOCAL dead-worker reap. A kernel-proven
/// dead supervisor pid (ESRCH) with no durable result ends the running phase
/// NOW: the write-ahead terminal record is inserted locally (no hub RPC, no
/// census crawl, no 45s reattach grace), the admission charge discharges
/// with the death proof, and finalization retries the hub journal in the
/// background under its bounded budget. A durable result that raced the
/// exit is returned untouched — the worker's own truth always wins over the
/// unclean-death record.
pub fn reap_dead_worker(spec: &Spec, pid: u32) -> Result<Record, String> {
    if let Some(record) = worker_result(spec)? { return Ok(record); }
    let reason = format!("executor process died (unclean): supervisor pid {pid} no longer exists (kernel ESRCH) and no durable terminal record was written; kernel writer proof required before continuation");
    let record = dead_worker_record(spec, reason)?;
    let root = gateway_pipeline::terminal_root(&spec.cfg)?;
    journal::insert(&root, record)
}

/// BR#24712(D) — postmortem memory-fence continuity. The BR#24530
/// in-process comparison (baseline → after, stamped before the terminal
/// record) never runs when the supervisor dies uncleanly mid-turn: the
/// worker's baseline lived in its memory. The unit's own cgroup counters are
/// the surviving kernel evidence: each bridge-worker unit is created fresh
/// for exactly this attempt (Restart=no, --collect, unit name keyed to the
/// record name), so its counters start at zero and any oom/oom_kill movement
/// under an ARMED memory.max is this attempt's memory wall firing. Read the
/// fence while the unit is still observable; absent, unarmed, quiet or
/// unobservable (unit garbage-collected, hoster override, cgroup v1) yields
/// None — never a guessed cause.
fn postmortem_resource_cause(record: &Record) -> Option<crate::transport::ResourceCause> {
    #[cfg(test)]
    if let Some(groups) = POSTMORTEM_GROUPS.lock().unwrap().clone() { return postmortem_resource_cause_under(record, &groups); }
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::getuid() };
        let groups = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
        return postmortem_resource_cause_under(record, &groups);
    }
    #[cfg(not(target_os = "linux"))]
    { let _ = record; None }
}

/// Test seam for the postmortem fence: when armed with a cgroups root, the
/// next `postmortem_resource_cause` reads its fixture unit there (path-scoped
/// so parallel tests never cross-fire).
#[cfg(test)]
pub(super) static POSTMORTEM_GROUPS: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(any(target_os = "linux", test))]
fn postmortem_resource_cause_under(record: &Record, groups: &Path) -> Option<crate::transport::ResourceCause> {
    let unit = format!("bridge-worker-{}.service", record.name().trim_end_matches(".json"));
    let dir = find_unit_dir(groups, &unit).ok().flatten()?;
    // Parsed directly (not via the Linux-only unit_memory_fence) so the test
    // seam exercises the same non-gated parse logic on every platform —
    // BR#24530's "no logic hidden behind target cfg" law.
    let after = resource::MemoryFence {
        max_bytes: resource::parse_memory_max(&fs::read_to_string(dir.join("memory.max")).ok()?),
        events: resource::parse_memory_events(&fs::read_to_string(dir.join("memory.events")).ok()?),
    };
    // Unit-fresh counters: the unit was created for exactly this attempt
    // (Restart=no, --collect, unit name keyed to the record name), so the
    // honest pre-run baseline is zero — the BR#24530 in-process comparison's
    // baseline died with the worker; the unit's counters are the survivors.
    let baseline = resource::MemoryFence { max_bytes: None, events: resource::MemoryEvents::default() };
    resource_fence_cause(Some(&baseline), Some(&after))
}

pub fn discover(cfg: &DispatchConfig, skip: &[Ticket]) -> Result<Vec<InFlight>, String> {
    let root = gateway_pipeline::root(cfg)?.join("workers");
    let entries = match fs::read_dir(root) { Ok(entries) => entries, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]), Err(e) => return Err(e.to_string()) };
    let mut result = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if !path.is_dir() { continue; }
        let bytes = match fs::read(path.join("request.json")) {
            Ok(bytes) => bytes,
            // A crash before manifest publication is still owned by the
            // existing launch/reservation WAL. Do not freeze every other task.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        let spec: Spec = serde_json::from_slice(&bytes).map_err(|e| format!("gate: worker manifest corrupt: {e}"))?;
        spec.validate()?;
        if spec.root()? != path || spec.cfg.url.trim_end_matches('/') != cfg.url.trim_end_matches('/') || spec.cfg.label != cfg.label { return Err("gate: worker belongs to another host/hub".into()); }
        if skip.contains(spec.owner.ticket()) { continue; }
        // Retired manifests are evidence, not new jobs. Never re-adopt an old
        // attempt after its immutable terminal delivery has been archived.
        if gateway_pipeline::terminal_root(cfg)?.join("archive").join(spec.record().name()).exists() { continue; }
        result.push(attach(spec)?);
    }
    Ok(result)
}

pub fn command(cfg: &DispatchConfig, stop: bool, task: Option<&str>) -> Result<serde_json::Value, String> {
    let root = gateway_pipeline::root(cfg)?.join("workers");
    let entries = match fs::read_dir(&root) { Ok(entries) => entries, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({"workers":[]})), Err(e) => return Err(e.to_string()) };
    let mut workers = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let spec: Spec = serde_json::from_slice(&fs::read(path.join("request.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        spec.validate()?;
        if spec.root()? != path || spec.cfg.label != cfg.label || spec.cfg.url.trim_end_matches('/') != cfg.url.trim_end_matches('/') { return Err("gate: worker scope mismatch".into()); }
        if task.is_some_and(|id| id != spec.owner.ticket().task_id) { continue; }
        if stop { journal::write_file(&path.join("stop.json"), &serde_json::to_vec(&spec.owner).map_err(|e| e.to_string())?)?; }
        let state = fs::read(path.join("state.json")).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok());
        let locked = matches!(Lock::acquire(&path.join("worker.lock")), Ok(None));
        workers.push(json!({"owner":spec.owner,"state":state,"worker_lock_held":locked,"stop_requested":stop}));
    }
    Ok(json!({"workers":workers,"note":if stop { "Fenced stop requested; writer quiescence still requires the worker result/host proof" } else { "Local supervised-worker observations; hub slot/lease state remains authoritative" }}))
}

pub fn retire(cfg: &DispatchConfig, record: &Record) -> Result<(), String> {
    let root = gateway_pipeline::root(cfg)?.join("workers").join(record.name().trim_end_matches(".json"));
    if !root.exists() { return Ok(()); }
    let Some(_lock) = Lock::acquire(&root.join("worker.lock"))? else { return Err("Independent worker is completing its terminal WAL; retry retirement".into()); };
    let archive = gateway_pipeline::root(cfg)?.join("workers-archive");
    fs::create_dir_all(&archive).map_err(|e| e.to_string())?;
    fs::rename(&root, archive.join(record.name().trim_end_matches(".json"))).map_err(|e| e.to_string())?;
    Ok(())
}

/// This is a kernel fact, not a lease or a missing-heartbeat inference. Hold
/// the original worker lock until the caller durably captures the result. A
/// stopping hub fence prevents a delayed unit from acquiring a new writer lease.
pub(super) fn with_stopped_worker<T>(cfg: &DispatchConfig, record: &Record, apply: bool, capture: impl FnOnce(Option<PathBuf>) -> Result<T, String>) -> Result<T, String> {
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::getuid() };
        let groups = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
        stopped_worker_under(cfg,record,apply,&groups,capture)
    }
    #[cfg(not(target_os = "linux"))]
    { let _ = (cfg,record,apply,capture); Err("Original Linux systemd/kernel proof is required".into()) }
}

#[cfg(any(target_os="linux",test))]
fn stopped_worker_under<T>(cfg:&DispatchConfig,record:&Record,apply:bool,groups:&Path,capture:impl FnOnce(Option<PathBuf>)->Result<T,String>)->Result<T,String> {
    let root = gateway_pipeline::root(cfg)?.join("workers").join(record.name().trim_end_matches(".json"));
    let spec: Spec = serde_json::from_slice(&fs::read(root.join("request.json")).map_err(|e| format!("Original worker manifest required: {e}"))?).map_err(|e| e.to_string())?;
    spec.validate()?;
    if spec.owner != record.owner || spec.root()? != root || spec.cfg.label != cfg.label || spec.cfg.url.trim_end_matches('/') != cfg.url.trim_end_matches('/') {
        return Err("Original worker scope changed; preserve ownership".into());
    }
    let _lock = if apply { Some(Lock::acquire(&root.join("worker.lock"))?.ok_or("Original independent worker is still running")?) } else { None };
    unit_kernel_empty(groups, &format!("bridge-worker-{}.service", record.name().trim_end_matches(".json")))?;
    capture(spec.worktree)
}

#[cfg(any(target_os = "linux", test))]
fn unit_kernel_empty(root: &Path, unit: &str) -> Result<(), String> {
    // A unit dir systemd already collected (removed) is kernel proof of an
    // empty unit: no members can exist in a cgroup that is gone.
    match find_unit_dir(root, unit)? {
        Some(dir) => { if !kernel_group_members(&dir)?.is_empty() {return Err("Original unit still contains processes".into());} Ok(()) }
        None => Ok(()),
    }
}

/// Locate this worker's unit cgroup dir under `root` by exact unit name.
/// `Ok(None)` = the unit is not present (collected/never created); an
/// unreadable walk is a visibility gap, never an emptiness proof.
#[cfg(any(target_os = "linux", test))]
fn find_unit_dir(root: &Path, unit: &str) -> Result<Option<PathBuf>, String> {
    for entry in fs::read_dir(root).map_err(|e| format!("Kernel unit visibility incomplete: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            if entry.file_name() == unit { return Ok(Some(entry.path())); }
            if let Some(found) = find_unit_dir(&entry.path(), unit)? { return Ok(Some(found)); }
        }
    }
    Ok(None)
}

#[cfg(any(target_os="linux",test))]
pub(super) fn kernel_group_members(path:&Path)->Result<Vec<u32>,String> {
    let mut members=fs::read_to_string(path.join("cgroup.procs")).map_err(|e|e.to_string())?.split_whitespace().map(|value|value.parse::<u32>().map_err(|e|e.to_string())).collect::<Result<Vec<_>,_>>()?;
    for entry in fs::read_dir(path).map_err(|e|e.to_string())? {
        let entry=entry.map_err(|e|e.to_string())?;
        if entry.file_type().map_err(|e|e.to_string())?.is_dir() {members.extend(kernel_group_members(&entry.path())?);}
    }
    members.sort_unstable();members.dedup();Ok(members)
}

pub fn entry(path: &Path) -> Result<(), String> {
    let mut spec: Spec = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    spec.validate()?;
    if path.canonicalize().map_err(|e| e.to_string())? != spec.root()?.join("request.json").canonicalize().map_err(|e| e.to_string())? { return Err("gate: worker manifest location does not match its owner".into()); }
    let cfg = DispatchConfig::resolve().ok_or("worker credential unavailable")?;
    if cfg.url.trim_end_matches('/') != spec.cfg.url.trim_end_matches('/') || cfg.label != spec.cfg.label { return Err("gate: worker credential scope changed".into()); }
    spec.cfg.token = cfg.token;
    execute(spec)
}

fn execute(spec: Spec) -> Result<(), String> {
    execute_every(spec, Duration::from_secs(20))
}
/// The unit's own cgroup fence (resource.rs owns the parsing). Test builds
/// never observe one: the test binary does not run inside a bridge-worker
/// systemd unit, and a CI container's own memory.max is NOT our fence —
/// reading it there would fabricate resource causes.
fn worker_unit_fence() -> Option<resource::MemoryFence> {
    #[cfg(all(target_os = "linux", not(test)))]
    let observed = fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|groups| resource::unit_cgroup_dir(&groups, std::path::Path::new("/sys/fs/cgroup")))
        .and_then(|dir| resource::unit_memory_fence(&dir));
    #[cfg(any(not(target_os = "linux"), test))]
    let observed: Option<resource::MemoryFence> = None;
    observed
}

/// BR#24530 — compare the fence counters around the turn. `Some` only when
/// the kernel's own oom/oom_kill counters moved under an ARMED memory.max:
/// kernel evidence, never inferred from exit codes or prose. The after-side
/// is a parameter so tests can drive the mapping without a real cgroup.
fn resource_fence_cause(baseline: Option<&resource::MemoryFence>, after: Option<&resource::MemoryFence>) -> Option<crate::transport::ResourceCause> {
    let before = baseline?;
    let after = after?;
    if !resource::fence_fired(before, after) { return None; }
    let ceiling_bytes = before.max_bytes.or(after.max_bytes)?;
    let total = resource::host_memory().map(|m| m.total_bytes.saturating_add(m.swap_bytes));
    let evidence = resource::ResourceFenceEvidence {
        ceiling_bytes,
        oom_before: before.events.oom, oom_after: after.events.oom,
        oom_kill_before: before.events.oom_kill, oom_kill_after: after.events.oom_kill,
        total_memory_bytes: total,
    };
    Some(crate::transport::ResourceCause {
        class: crate::transport::ResourceCauseClass::MemoryCeiling,
        ceiling_bytes,
        total_memory_bytes: total,
        evidence_line: resource::fence_evidence_line(&evidence),
        at_ms: now_ms(),
    })
}

/// BR#25199 — one tick's output persist. `OpenOptions.create(true)` creates
/// the FILE, never its parent directories, so the ephemeral parent is
/// re-created first: an adopted workspace whose logs/ was disposed at the
/// prior exit (BR#24611 §5.2) must still write. The root fix is in
/// workspace `adopt()`; this is the defense in depth on the same defect.
pub(crate) fn persist_output_line(output_path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = output_path.parent() { fs::create_dir_all(parent)?; }
    // Workspace output is expendable and bounded; exact terminal
    // results/operation receipts remain in the durable journal.
    let truncate = fs::metadata(output_path).map(|m| m.len() >= 4 * 1024 * 1024).unwrap_or(false);
    let mut options = fs::OpenOptions::new(); options.create(true).write(true).append(!truncate).truncate(truncate);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    let mut file = options.open(output_path)?;
    writeln!(file, "{}", json!({"at":now_ms(),"line":line}))?;
    file.sync_data()
}

/// BR#25199 — bookkeeping IO must not kill a healthy writer: a failed
/// output persist DEGRADES (the line stays pending and the next 1s tick
/// retries it); only several CONSECUTIVE failures stop the writer. The
/// one-shot stop was the churn storm's amplifier — a healthy writer whose
/// bookkeeping hiccoughed once took the whole ACP transport down with it.
/// (state.json keeps its hard fail in the closure: the worker root is
/// gateway-owned, so its failure is a real fault and the stop is honest.)
const OUTPUT_IO_FAILURE_LIMIT: u32 = 3;
struct OutputIoTolerance { faults: u32 }
impl OutputIoTolerance {
    fn new() -> Self { Self { faults: 0 } }
    /// true exactly when the writer must stop.
    fn on_result(&mut self, result: &std::io::Result<()>) -> bool {
        match result {
            Ok(()) => { self.faults = 0; false },
            Err(_) => { self.faults = self.faults.saturating_add(1); self.faults >= OUTPUT_IO_FAILURE_LIMIT },
        }
    }
}

fn execute_every(spec: Spec, lease_interval: Duration) -> Result<(), String> {
    let root = spec.root()?;
    let Some(_lock) = Lock::acquire(&root.join("worker.lock"))? else { return Ok(()); };
    #[cfg(all(target_os = "linux", not(test)))] {
        let unit = format!("/bridge-worker-{}.service", spec.record().name().trim_end_matches(".json"));
        let groups = fs::read_to_string("/proc/self/cgroup").map_err(|e| e.to_string())?;
        if !groups.lines().any(|line| line.rsplit(':').next().is_some_and(|group| group.ends_with(&unit))) { return Err("gate: worker must run in its independent exact systemd unit".into()); }
    }
    if gateway_pipeline::terminal_root(&spec.cfg)?.join(spec.record().name()).exists() || gateway_pipeline::terminal_root(&spec.cfg)?.join("archive").join(spec.record().name()).exists() { return Ok(()); }
    if root.join("started.json").exists() { return Err("gate: this worker already executed; reconcile its result/descendants, never relaunch the same fence".into()); }
    let ticket = spec.owner.ticket();
    remember_claim_session(&spec.cfg, &ticket.task_id, &ticket.session);
    let Ownership::Attempt { generation, attempt_id, host, .. } = &spec.owner else { return Err("gate: worker needs an attempt fence".into()); };
    // Inspect cannot extend a lease. Renew through the original exact fence
    // before granting a fresh local monotonic deadline; retry the SAME command
    // if its response is lost. No begin/new generation is issued on adoption.
    let poll_requested_at = Instant::now();
    let state = match execution_request(&spec.cfg, &ticket.task_id, &ticket.session, &spec.record().command_id("worker-start-poll"), json!({"kind":"poll","generation":generation,"attempt_id":attempt_id})) {
        Ok(state) => state,
        Err(error) => return unlaunched(&spec, error),
    };
    if let Err(error) = RemoteExecution::parse(state.clone()) { return unlaunched(&spec, error); }
    let a = &state["attempt"];
    if a["generation"] != *generation || a["attempt_id"] != *attempt_id || a["host"] != *host || a["session"] != ticket.session || a["phase"] != "running" || a["lease_until"].as_u64().unwrap_or(0) < now_ms().saturating_add(90_000) { return unlaunched(&spec, "gate: worker no longer owns its live exact execution fence".into()); }
    journal::write_file(&root.join("started.json"), &serde_json::to_vec(&spec.owner).unwrap())?;
    EXECUTION_FENCES.get_or_init(Default::default).lock().unwrap().insert(ticket.task_id.clone(), (*generation, attempt_id.clone()));
    let control = match gateway_pipeline::arm_launch(&spec.cfg, &ticket.task_id, *generation, attempt_id, spec.worktree.clone(), None, gateway_pipeline::LaunchStage::MayHaveLaunched) { Ok(control) => control, Err(error) => return unlaunched(&spec, error) };
    let mut runtime = ExecutionRuntime { generation: *generation, attempt_id: attempt_id.clone(), control: Arc::new(control), maintenance: None };
    runtime.control.grant_lease_from(poll_requested_at);
    if !runtime.control.lease_valid() {
        return unlaunched(&spec, "Worker startup reply arrived after the safe local lease window".into());
    }
    let live = Arc::new(Mutex::new(String::new())); runtime.start_maintenance_every(&spec.cfg, &ticket.task_id, live.clone(), lease_interval);
    let published = live.clone(); let stop = runtime.control.clone(); let owner = spec.owner.clone(); let status_root = root.clone();
    let output_path = workspace::Owner::open(&spec.cfg)?.output_path(ticket)?.unwrap_or_else(|| root.join("output.jsonl"));
    let mut previous = String::new();
    let mut output_io = OutputIoTolerance::new();
    let status = move || {
        if let Ok(bytes) = fs::read(status_root.join("stop.json")) {
            // BR#24916 (fix #2) — name the trigger: the hub wrote stop.json,
            // i.e. this writer was fenced (claim release/supersede class).
            if serde_json::from_slice::<Ownership>(&bytes).ok().as_ref() == Some(&owner) { stop.note_stop("fenced_stop"); }
        }
        let line = published.lock().map(|s| s.clone()).unwrap_or_default();
        if !line.is_empty() && line != previous {
            // BR#25199 — a failed persist degrades (skip + retry the pending
            // line on the next tick); only OUTPUT_IO_FAILURE_LIMIT
            // CONSECUTIVE failures stop the writer, and the fault budget
            // resets on the first healthy tick.
            let persisted = persist_output_line(&output_path, &line);
            let stop_now = output_io.on_result(&persisted);
            if stop_now { stop.note_stop("status_io_failed"); }
            else if persisted.is_err() { dlog(&owner.ticket().task_id, &format!("status publisher degraded (BR#25199): output persist failed ({}/{}) {}; the line stays pending for the next tick", output_io.faults, OUTPUT_IO_FAILURE_LIMIT, persisted.unwrap_err())); }
            else { previous = line.clone(); }
        }
        let state = State::Running { protocol: PROTOCOL, owner: owner.clone(), pid: std::process::id(), observed_at: now_ms(), line };
        if journal::write_file(&status_root.join("state.json"), &serde_json::to_vec(&state).unwrap()).is_err() { stop.note_stop("status_io_failed"); }
        true
    };
    let publisher = LeaseMaintenance::start(Duration::from_secs(1), status); publisher.wake();
    // BR#24916 (fix #2) — name the trigger: stop.json was already present
    // BEFORE the launch — the writer is cancelled at startup (the fire-#5
    // class: fence landed between claim and launch). The interrupt emitter
    // stamps this trigger into the typed cause within the startup window.
    if fs::read(root.join("stop.json")).ok().and_then(|bytes| serde_json::from_slice::<Ownership>(&bytes).ok()).as_ref() == Some(&spec.owner) { runtime.control.note_stop("prelaunch_fenced_stop"); }
    // BR#24530 — arm the fence observation INSIDE this exact unit (the unit
    // check above already proved we are the bridge-worker systemd unit). The
    // baseline is the kernel's own oom/oom_kill counters under the enforced
    // memory.max; `None` means no ceiling is armed on this unit (hoster
    // override, cgroup v1) and then NO resource cause can ever be named.
    let fence_baseline = worker_unit_fence();
    let mut out = opencode::run_task(&spec.agent.workdir, &spec.agent.bin, opencode::Backend::parse(Some(&spec.agent.backend)), spec.agent.agent.as_deref(), Some(&spec.agent.model), &spec.agent.prompt,
        Duration::from_secs(spec.cfg.timeout_mins * 60), Some(&format!("bridge-{}", ticket.task_id)), spec.agent.resume.as_deref(), spec.agent.config.as_deref(), spec.agent.mode.as_deref(), Some(live), Some(runtime.control.clone()));
    // BR#24530 — the counters moved under MemoryMax while the turn ran: the
    // memory wall fired INSIDE this fenced session. Stamp the typed cause so
    // the hub routes the release to a typed resource wait with the kernel's
    // numbers — never a silent death, never prose classification.
    if let Some(cause) = resource_fence_cause(fence_baseline.as_ref(), worker_unit_fence().as_ref()) { out.resource = Some(cause); }
    runtime.stop_maintenance(); publisher.stop();
    loop {
        match gateway_pipeline::capture(&spec.cfg, &ticket.task_id, &runtime, &out, spec.worktree.clone()) {
            Ok(_) => break,
            Err(error) => { dlog(&ticket.task_id, &format!("terminal WAL unavailable; independent worker retains its result and ownership: {error}")); std::thread::sleep(Duration::from_secs(1)); },
        }
    }
    if opencode::Backend::parse(Some(&spec.agent.backend)) == opencode::Backend::Kiro { if let Some(id) = out.session_id { save_session_id(&ticket.task_id, &id); } }
    journal::write_file(&root.join("state.json"), &serde_json::to_vec(&State::Finished { owner: spec.owner.clone() }).unwrap())?;
    // Credentials/prompt are no longer needed once the terminal WAL is durable.
    // Retain the immutable manifest until finalization archives this attempt.
    Ok(())
}

fn unlaunched(spec: &Spec, reason: String) -> Result<(), String> {
    // This branch is reached only before the transport is called while holding
    // the never-before-executed worker lock. It is actual no-child proof.
    let mut record = spec.record();
    record.work = unlaunched_work(spec, reason.clone());
    journal::insert(&gateway_pipeline::terminal_root(&spec.cfg)?, record)?;
    Err(reason)
}

fn unlaunched_work(spec: &Spec, reason: String) -> Work {
    Work::Stopped { outcome: Outcome { kind: OutcomeKind::Interrupted, exit_code: None, stdout_tail: String::new(), stderr_tail: reason, acp_prompt_observed_at: None, acp_parent_prompt_observed_at: None, acp_parent_teardown_observed_at: None, cause: None, resource: None, background_yield: None },
        writers: WriterProof::ProcessGroupEmpty, worktree: spec.worktree.clone(), step: Step::Stop }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use super::super::gateway_pipeline::tests::{Hub, fixture};

    /// BR#25199 — the adopted-workspace defect surfaces: the persist helper
    /// re-creates the disposed ephemeral parent (OpenOptions creates the
    /// file, never its directories), so a first write into a logs/-less
    /// adopted workspace succeeds instead of ENOENT-killing the writer.
    #[test]
    fn output_persist_recreates_a_disposed_ephemeral_parent() {
        let root = std::env::temp_dir().join(format!("bridge-br25199-persist-{}-{}", std::process::id(), now_ms()));
        fs::create_dir_all(&root).unwrap();
        let output = root.join("logs/output.jsonl");
        assert!(!output.parent().unwrap().exists(),"precondition: the adopted workspace has no logs/");
        persist_output_line(&output, "first line").unwrap();
        persist_output_line(&output, "second line").unwrap();
        let content = fs::read_to_string(&output).unwrap();
        assert!(content.contains("first line") && content.contains("second line"),"both lines land: {content}");
        let _ = fs::remove_dir_all(root);
    }

    /// BR#25199 — bookkeeping IO must not kill a healthy writer: ONE failed
    /// persist degrades (the line stays pending, the writer survives), only
    /// several CONSECUTIVE failures stop it, and a healthy tick resets the
    /// budget.
    #[test]
    fn one_status_io_failure_degrades_and_only_consecutive_failures_stop_the_writer() {
        let ok: std::io::Result<()> = Ok(());
        let err: std::io::Result<()> = Err(std::io::Error::new(std::io::ErrorKind::NotFound,"no logs dir (the adopted-workspace ENOENT)"));
        let mut tol = OutputIoTolerance::new();
        for attempt in 1..OUTPUT_IO_FAILURE_LIMIT {
            assert!(!tol.on_result(&err), "consecutive failure {attempt} (< {OUTPUT_IO_FAILURE_LIMIT}) must degrade, never stop");
        }
        assert!(tol.on_result(&err),"several consecutive failures ({OUTPUT_IO_FAILURE_LIMIT}) stop the writer");
        assert!(!tol.on_result(&ok),"a healthy tick resets the fault budget");
        assert!(!tol.on_result(&err),"the budget restarts from zero after recovery: one failure never kills");
        assert!(!tol.on_result(&err),"a second consecutive failure still degrades");
        assert!(tol.on_result(&err),"a fresh full streak ({OUTPUT_IO_FAILURE_LIMIT}) still stops the writer");
    }

    /// BR#24530 — the typed cause is stamped only from kernel counter deltas
    /// under an ARMED fence: a quiet turn, an unarmed cgroup, and a missing
    /// baseline all yield None (never a guessed resource cause).
    #[test]
    fn resource_fence_cause_requires_armed_fence_and_kernel_counter_deltas() {
        let gib = 1024u64 * 1024 * 1024;
        let armed = |oom: u64, kill: u64| resource::MemoryFence {
            max_bytes: Some(8 * gib), events: resource::MemoryEvents { oom, oom_kill: kill },
        };
        // counters moved → the typed cause with the kernel's numbers
        let cause = resource_fence_cause(Some(&armed(0, 0)), Some(&armed(3, 1))).unwrap();
        assert!(matches!(cause.class, crate::transport::ResourceCauseClass::MemoryCeiling));
        assert_eq!(cause.ceiling_bytes, 8 * gib);
        assert!(cause.evidence_line.contains("oom_kill 0→1") && cause.evidence_line.contains("MemoryMax 8589934592"));
        assert!(cause.at_ms > 0);
        // quiet turn → never a cause
        assert!(resource_fence_cause(Some(&armed(2, 1)), Some(&armed(2, 1))).is_none());
        // no ceiling armed (hoster override / cgroup v1) → cannot name a fence
        let unarmed = resource::MemoryFence { max_bytes: None, events: resource::MemoryEvents { oom: 0, oom_kill: 0 } };
        assert!(resource_fence_cause(Some(&unarmed), Some(&unarmed)).is_none());
        // no baseline (fence never observed) → never a cause
        assert!(resource_fence_cause(None, Some(&armed(3, 1))).is_none());
    }

    /// BR#24712 — kernel death proof is ESRCH-only: reserved pids and a live
    /// supervisor are never death proof; a reaped corpse is.
    #[test]
    fn pid_dead_requires_kernel_esrch() {
        use std::os::unix::process::CommandExt;
        assert!(!pid_dead(0) && !pid_dead(1), "reserved pids are never death proof");
        let mut command = std::process::Command::new("sleep");
        command.arg("30").process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        assert!(!pid_dead(child.id()), "a live supervisor is not dead");
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL); }
        child.wait().unwrap(); // zombies answer kill(pid,0) until reaped
        assert!(pid_dead(child.id()), "ESRCH after reaping is the only local death proof");
    }

    /// BR#24712(e) — postmortem fence continuity: an unclean death under an
    /// ARMED memory fence still stamps the typed ResourceCause when the
    /// unit's own counters moved (the BR#24530 in-process comparison never
    /// ran; the unit-fresh counters are the surviving kernel evidence).
    /// Unarmed/quiet fences never guess, the write-ahead insert is
    /// idempotent, and a durable result that raced the exit always wins.
    #[test]
    fn dead_worker_reap_stamps_postmortem_fence_cause_and_is_idempotent() {
        let hub=Hub::new(|_|None);let (cfg,ready,_)=fixture(&hub);
        let spec=|task:&str|Spec {protocol:PROTOCOL,owner:Ownership::Attempt {ticket:Ticket {task_id:task.into(),session:"original".into()},host:cfg.label.clone().unwrap(),generation:1,attempt_id:"one".into()},
            cfg:cfg.clone(),title:task.into(),worktree:Some(PathBuf::from("retained-original-work")),scratch:None,started_at:now_ms(),
            agent:Agent {workdir:"fixture".into(),bin:"false".into(),backend:"opencode".into(),agent:None,model:"fixture".into(),prompt:"fixture".into(),resume:None,config:None,mode:None}};
        use std::os::unix::process::CommandExt;
        let mut command=std::process::Command::new("sleep");command.arg("30").process_group(0)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child=command.spawn().unwrap();let pid=child.id();
        unsafe { libc::kill(pid as i32,libc::SIGKILL); }
        child.wait().unwrap();
        assert!(pid_dead(pid));
        let launch_root=gateway_pipeline::root(&cfg).unwrap().join("launches");
        let terminal=gateway_pipeline::terminal_root(&cfg).unwrap();
        let groups=gateway_pipeline::root(&cfg).unwrap().join("postmortem-groups");
        let unit_for=|record:&Record|groups.join(format!("bridge-worker-{}.service",record.name().trim_end_matches(".json")));
        let launch_wal=|spec:&Spec,identity:&crate::transport::ProcessIdentity| {
            let mut record=spec.record();record.process=Some(identity.clone());
            journal::write_file(&launch_root.join(record.name()),
                &serde_json::to_vec(&json!({"record":record,"worktree":null,"stage":"may_have_launched"})).unwrap()).unwrap();
        };
        let identity=crate::transport::process_identity(pid);
        // (e) the MemoryMax kill receipt: counters moved under an armed ceiling
        let fence_spec=spec("fence-reap");
        persist_spec(&fence_spec).unwrap();
        launch_wal(&fence_spec,&identity);
        journal::write_file(&unit_for(&fence_spec.record()).join("memory.max"),b"1048576").unwrap();
        journal::write_file(&unit_for(&fence_spec.record()).join("memory.events"),b"oom 2\noom_kill 1\n").unwrap();
        *POSTMORTEM_GROUPS.lock().unwrap()=Some(groups.clone());
        let reaped=reap_dead_worker(&fence_spec,pid).unwrap();
        *POSTMORTEM_GROUPS.lock().unwrap()=None;
        let Work::Unproven {outcome,..}=reaped.work.clone() else {panic!("unclean death journals the kernel-proof class")};
        assert!(matches!(outcome.kind,OutcomeKind::Interrupted),"the run was cut off, it did not fail");
        assert_eq!(outcome.exit_code,None);
        assert!(outcome.stderr_tail.contains("executor process died (unclean)"),"the unclean marker is durable: {}",outcome.stderr_tail);
        assert_eq!(serde_json::to_value(&reaped.process).unwrap(),serde_json::to_value(&identity).unwrap(),"the launch WAL identity routes the writer-proof protocol");
        let cause=outcome.resource.expect("moved counters under an armed ceiling stamp the typed cause");
        assert!(matches!(cause.class,crate::transport::ResourceCauseClass::MemoryCeiling));
        assert_eq!(cause.ceiling_bytes,1_048_576);
        assert!(cause.evidence_line.contains("oom_kill 0→1")&&cause.evidence_line.contains("MemoryMax 1048576"),"kernel evidence line: {}",cause.evidence_line);
        // idempotent: a racing second reap returns the identical record, no double insert
        let on_disk=std::fs::read(terminal.join(fence_spec.record().name())).unwrap();
        let again=reap_dead_worker(&fence_spec,pid).unwrap();
        assert_eq!(serde_json::to_vec(&again).unwrap(),serde_json::to_vec(&reaped).unwrap());
        assert_eq!(std::fs::read(terminal.join(fence_spec.record().name())).unwrap(),on_disk);
        // unarmed ceiling or quiet counters → never a guessed cause
        for (max,events,task) in [("max",b"oom 2\noom_kill 1\n".as_slice(),"unarmed-reap"),("1048576",b"oom 0\noom_kill 0\n".as_slice(),"quiet-reap")] {
            let quiet_spec=spec(task);
            persist_spec(&quiet_spec).unwrap();
            launch_wal(&quiet_spec,&identity);
            journal::write_file(&unit_for(&quiet_spec.record()).join("memory.max"),max.as_bytes()).unwrap();
            journal::write_file(&unit_for(&quiet_spec.record()).join("memory.events"),events).unwrap();
            *POSTMORTEM_GROUPS.lock().unwrap()=Some(groups.clone());
            let reaped=reap_dead_worker(&quiet_spec,pid).unwrap();
            *POSTMORTEM_GROUPS.lock().unwrap()=None;
            let Work::Unproven {outcome,..}=reaped.work.clone() else {panic!("unclean death journals the kernel-proof class")};
            assert!(outcome.resource.is_none(),"{task}: a fence that never fired is never a guessed cause");
        }
        // a durable result that raced the exit is the worker's own truth
        let raced_spec=spec("raced-result");
        persist_spec(&raced_spec).unwrap();
        launch_wal(&raced_spec,&identity);
        let mut durable=raced_spec.record();
        durable.work=Work::Stopped {outcome:Outcome {kind:OutcomeKind::Completed,exit_code:Some(0),stdout_tail:"real result".into(),stderr_tail:String::new(),
            acp_prompt_observed_at:None,acp_parent_prompt_observed_at:None,acp_parent_teardown_observed_at:None,cause:None,resource:None,background_yield:None},
            writers:WriterProof::ProcessGroupEmpty,worktree:None,step:Step::Stop};
        journal::insert(&terminal,durable).unwrap();
        let raced=reap_dead_worker(&raced_spec,pid).unwrap();
        let Work::Stopped {outcome,..}=&raced.work else {panic!("the durable result wins over the unclean-death record")};
        assert!(matches!(outcome.kind,OutcomeKind::Completed));
        assert_eq!(outcome.stdout_tail,"real result");
        drop(ready);let _=std::fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
    }

    #[test]
    fn worker_recovery_requires_original_manifest_live_lock_and_complete_kernel_facts() {
        let hub=Hub::new(|_|None);let (cfg,ready,_)=fixture(&hub);
        let spec=Spec {protocol:PROTOCOL,owner:Ownership::Attempt {ticket:Ticket {task_id:"kernel-proof".into(),session:"original".into()},host:cfg.label.clone().unwrap(),generation:1,attempt_id:"one".into()},
            cfg:cfg.clone(),title:"Kernel proof".into(),worktree:Some(PathBuf::from("retained-original-work")),scratch:None,started_at:now_ms(),
            agent:Agent {workdir:"fixture".into(),bin:"false".into(),backend:"opencode".into(),agent:None,model:"fixture".into(),prompt:"fixture".into(),resume:None,config:None,mode:None}};
        persist_spec(&spec).unwrap();let record=spec.record();let root=spec.root().unwrap();
        let groups=root.join("kernel");let unit=groups.join(format!("bridge-worker-{}.service",record.name().trim_end_matches(".json")));
        journal::write_file(&unit.join("cgroup.procs"),b"").unwrap();
        assert!(!root.join("worker.lock").exists());
        assert_eq!(stopped_worker_under(&cfg,&record,false,&groups,Ok).unwrap(),spec.worktree);
        assert!(!root.join("worker.lock").exists(),"read-only proof cannot create a worker lock");
        let live=Lock::acquire(&root.join("worker.lock")).unwrap().unwrap();
        assert!(stopped_worker_under(&cfg,&record,true,&groups,Ok).unwrap_err().contains("still running"));drop(live);
        journal::write_file(&unit.join("child/cgroup.procs"),b"123\n").unwrap();
        assert!(stopped_worker_under(&cfg,&record,true,&groups,Ok).is_err());
        std::fs::remove_file(unit.join("child/cgroup.procs")).unwrap();
        assert!(stopped_worker_under(&cfg,&record,true,&groups,Ok).is_err(),"a visibility gap cannot prove stopped writers");
        std::fs::remove_dir(unit.join("child")).unwrap();
        stopped_worker_under(&cfg,&record,true,&groups,|path| {assert_eq!(path,spec.worktree);assert!(Lock::acquire(&root.join("worker.lock")).unwrap().is_none());Ok(())}).unwrap();
        let mut foreign=record.clone();foreign.owner=Ownership::Attempt {ticket:record.ticket().clone(),host:record.host.clone(),generation:2,attempt_id:"other".into()};
        assert!(stopped_worker_under(&cfg,&foreign,true,&groups,Ok).is_err());
        drop(ready);let _=std::fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
    }

    fn child(which: &str, path: &Path) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", which, "--ignored", "--nocapture"]).env("BRIDGE_WORKER_FIXTURE", path);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)] { use std::os::unix::process::CommandExt; cmd.process_group(0); }
        cmd
    }
    fn fixture_spec(path: &Path) -> Spec {
        let mut spec: Spec = serde_json::from_slice(&fs::read(path).unwrap()).unwrap(); spec.cfg.token = "fixture-only".into(); spec
    }
    #[test]
    #[ignore = "subprocess entry invoked by the real controller restart drill"]
    fn worker_process_entry() {
        let path = PathBuf::from(std::env::var_os("BRIDGE_WORKER_FIXTURE").unwrap());
        execute_every(fixture_spec(&path), Duration::from_millis(200)).unwrap();
    }
    #[test]
    #[ignore = "subprocess controller entry invoked by the real restart drill"]
    fn controller_process_entry() {
        let path = PathBuf::from(std::env::var_os("BRIDGE_WORKER_FIXTURE").unwrap());
        let spec = fixture_spec(&path);
        let _worker = child("dispatch::worker_session::tests::worker_process_entry", &path).spawn().unwrap();
        let ticks = spec.root().unwrap().join("ticks");
        let view = attach(spec).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !view.worker.as_ref().unwrap().reattachable.load(Ordering::SeqCst) || !ticks.exists() { assert!(Instant::now() < deadline); std::thread::sleep(Duration::from_millis(10)); }
        if std::env::var("BRIDGE_WORKER_FIXTURE_ABRUPT").as_deref() == Ok("1") {
            fs::write(ticks.with_file_name("controller-ready"), "ready").unwrap();
            while Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        }
        // Returning exits the actual controller process and all of its reader
        // threads. The separately grouped worker keeps the transport and lease.
    }
    struct Sandbox(PathBuf);
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("release"), "release");
            let until = Instant::now() + Duration::from_secs(3);
            while matches!(Lock::acquire(&self.0.join("worker.lock")), Ok(None)) && Instant::now() < until { std::thread::sleep(Duration::from_millis(20)); }
            if !matches!(Lock::acquire(&self.0.join("worker.lock")), Ok(None)) { let _ = fs::remove_dir_all(&self.0); }
        }
    }
    #[cfg(unix)]
    #[test]
    fn real_controller_exit_adopts_same_live_worker_continuous_lease_and_one_result() {
        restart_drill(false);
    }
    #[cfg(unix)]
    #[test]
    fn real_acp_session_survives_controller_exit_without_new_session_or_prompt() {
        restart_drill(true);
    }
    #[test]
    fn spent_worker_fence_and_expired_startup_lease_never_launch_an_agent() {
        for spent in [true, false] {
            let host = Arc::new(Mutex::new(String::new())); let bound = host.clone();
            let hub = Hub::new(move |request| {
                assert!(!spent, "a spent fence must fail before any renewal or agent launch");
                let args = &request["params"]["arguments"];
                assert_eq!(args["command"]["kind"], "poll");
                Some(json!({"policy_version":1,"attempt":{"phase":"running","host":*bound.lock().unwrap(),"session":"old-session","generation":1,"attempt_id":"spent-one","lease_until":now_ms()-1},"messages":[]}))
            });
            let (cfg, _, _) = fixture(&hub); *host.lock().unwrap() = cfg.label.clone().unwrap();
            let spec = Spec { protocol:PROTOCOL, owner:Ownership::Attempt { ticket:Ticket { task_id:"spent-worker".into(),session:"old-session".into() },host:cfg.label.clone().unwrap(),generation:1,attempt_id:"spent-one".into() }, cfg:cfg.clone(),title:"never launch".into(),worktree:None,scratch:None,started_at:now_ms(),
                agent:Agent { workdir:".".into(),bin:"must-not-execute".into(),backend:"opencode".into(),agent:None,model:"fixture".into(),prompt:"fixture".into(),resume:None,config:None,mode:Some("stdio".into()) } };
            persist_spec(&spec).unwrap(); let root=spec.root().unwrap(); let _sandbox=Sandbox(root.clone());
            if spent { journal::write_file(&root.join("started.json"), &serde_json::to_vec(&spec.owner).unwrap()).unwrap(); }
            let error = execute_every(spec.clone(), Duration::from_millis(200)).unwrap_err();
            assert!(error.contains(if spent { "already executed" } else { "live exact execution fence" }));
            let terminal = gateway_pipeline::terminal_root(&cfg).unwrap().join(spec.record().name());
            assert_eq!(terminal.exists(), !spent, "never fabricate no-writer proof for a previously executed fence");
            if !spent { assert!(!root.join("started.json").exists()); }
            let _ = fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
        }
    }
    #[test]
    fn incomplete_manifest_publication_does_not_freeze_unrelated_recovery() {
        let hub = Hub::new(|_| panic!("discovery cannot manufacture a lease or launch"));
        let (cfg, _, _) = fixture(&hub);
        let scope = gateway_pipeline::root(&cfg).unwrap();
        let partial = scope.join("workers/partial-publication"); fs::create_dir_all(&partial).unwrap();
        assert!(discover(&cfg, &[]).unwrap().is_empty(), "uncommitted manifests remain in launch-intent recovery");
        fs::write(partial.join("request.json"), "{}").unwrap();
        assert!(discover(&cfg, &[]).err().unwrap().contains("gate: worker manifest corrupt"), "committed corrupt identities must remain fail-closed");
        let _ = fs::remove_dir_all(scope);
    }
    #[cfg(unix)]
    fn restart_drill(acp: bool) {
        use std::os::unix::fs::PermissionsExt;
        let host = Arc::new(Mutex::new(String::new())); let bound = host.clone();
        let calls = Arc::new(Mutex::new(Vec::<String>::new())); let observed = calls.clone();
        let hub = Hub::new(move |request| {
            let args = &request["params"]["arguments"]; let kind = args["command"]["kind"].as_str().unwrap(); observed.lock().unwrap().push(kind.into());
            if kind == "receipt" { return Some(json!({"kind":"receipt_missing"})); }
            if kind == "schedule" { return Some(json!({"kind":"no_eligible_work"})); }
            assert!(matches!(kind, "inspect" | "poll" | "stopped" | "finalize"), "adoption must not begin a new generation or repeat agent work: {kind}");
            Some(json!({"policy_version":1,"attempt":{"phase":match kind { "stopped" => "finalizing", "finalize" => "quiesced", _ => "running" },
                "host":*bound.lock().unwrap(),"session":"adopt-session","generation":1,"attempt_id":"one-live-worker","lease_until":now_ms()+120_000,"writers":args["command"]["writers"]},"messages":[],"task_status":"todo"}))
        });
        let (cfg, readiness, snap) = fixture(&hub); *host.lock().unwrap() = cfg.label.clone().unwrap();
        let mut spec = Spec { protocol: PROTOCOL, owner: Ownership::Attempt { ticket: Ticket { task_id: "adopt-live".into(), session: "adopt-session".into() }, host: cfg.label.clone().unwrap(), generation: 1, attempt_id: "one-live-worker".into() },
            cfg: cfg.clone(), title: "same running session".into(), worktree: None, scratch: None, started_at: now_ms(),
            agent: Agent { workdir: String::new(), bin: String::new(), backend: "opencode".into(), agent: None, model: "fixture".into(), prompt: "fixture".into(), resume: None, config: None, mode: Some(if acp { "acp" } else { "stdio" }.into()) } };
        let root = spec.root().unwrap(); fs::create_dir_all(&root).unwrap(); let _sandbox = Sandbox(root.clone());
        let agent = root.join("agent.sh");
        let script = if acp { r#"#!/usr/bin/env python3
import json, pathlib, sys, time
root = pathlib.Path.cwd()
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    if method == 'session/new':
        with (root / 'starts').open('a') as output: output.write('start\n')
        send({'jsonrpc':'2.0','id':request['id'],'result':{'sessionId':'original-acp-session'}})
    elif method == 'session/prompt':
        for i in range(200):
            if (root / 'release').exists(): break
            with (root / 'ticks').open('a') as output: output.write('x')
            send({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'original-acp-session','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':f'worker tick {i}'}}}})
            time.sleep(0.05)
        send({'jsonrpc':'2.0','id':request['id'],'result':{'stopReason':'end_turn'}})
    elif method == 'initialize':
        send({'jsonrpc':'2.0','id':request['id'],'result':{'protocolVersion':1}})
"#.to_string() } else { format!("#!/bin/sh\nprintf 'start\\n' >> '{0}/starts'\ni=0\nwhile [ ! -f '{0}/release' ] && [ $i -lt 200 ]; do printf x >> '{0}/ticks'; printf 'worker tick\\n'; i=$((i+1)); sleep 0.05; done\n", root.display()) };
        fs::write(&agent, script).unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
        spec.agent.workdir = root.to_string_lossy().into(); spec.agent.bin = agent.to_string_lossy().into();
        let path = persist_spec(&spec).unwrap();
        let mut launch = child("dispatch::worker_session::tests::controller_process_entry", &path);
        if acp { launch.env("BRIDGE_WORKER_FIXTURE_ABRUPT", "1"); }
        let mut first_controller = launch.spawn().unwrap();
        if acp {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !root.join("controller-ready").exists() { assert!(Instant::now() < deadline); std::thread::sleep(Duration::from_millis(10)); }
            first_controller.kill().unwrap();
            assert!(!first_controller.wait().unwrap().success(), "ACP drill must actually kill the controller process");
        } else {
            assert!(first_controller.wait().unwrap().success(), "first real controller could not hand off its worker");
        }
        let before = fs::read(root.join("ticks")).unwrap().len();
        let first_state: State = serde_json::from_slice(&fs::read(root.join("state.json")).unwrap()).unwrap();
        let State::Running { pid: original_worker, .. } = first_state else { panic!("worker already stopped") };
        let polls_before = calls.lock().unwrap().iter().filter(|k| k.as_str() == "poll").count();
        std::thread::sleep(Duration::from_millis(500));
        assert!(fs::read(root.join("ticks")).unwrap().len() > before, "controller exit stopped actual agent work");
        assert!(calls.lock().unwrap().iter().filter(|k| k.as_str() == "poll").count() > polls_before, "controller exit stopped actual lease renewal");
        let mut second = gateway_pipeline::Controller::new(&cfg, &readiness, &snap);
        let deadline = Instant::now() + Duration::from_secs(12);
        while !second.controller_ready() { second.tick(&snap, false, true).unwrap(); assert!(Instant::now() < deadline); std::thread::sleep(Duration::from_millis(10)); }
        assert!(!second.idle(), "controller-ready is not a false empty-worker claim");
        let State::Running { pid, .. } = serde_json::from_slice::<State>(&fs::read(root.join("state.json")).unwrap()).unwrap() else { panic!("worker stopped during adoption") };
        assert_eq!(pid, original_worker, "adoption must preserve the exact running worker process");
        assert!(child("dispatch::worker_session::tests::worker_process_entry", &path).status().unwrap().success());
        assert_eq!(fs::read_to_string(root.join("starts")).unwrap().lines().count(), 1, "duplicate attachment launched a second writer");
        second.tick(&snap, true, true).unwrap();
        assert!(!second.controller_ready(), "an explicit stop cannot be abandoned during an update handoff before durable delivery");
        // An actual operator stop still propagates to the adopted worker,
        // whereas the controller-only update above did not interrupt it.
        while !second.idle() { second.tick(&snap, true, false).unwrap(); assert!(Instant::now() < deadline); std::thread::sleep(Duration::from_millis(10)); }
        let terminal = gateway_pipeline::terminal_root(&cfg).unwrap().join("archive").join(spec.record().name());
        let record: Record = serde_json::from_slice(&fs::read(terminal).unwrap()).unwrap();
        assert!(matches!(record.work, Work::Stopped { outcome: Outcome { kind: OutcomeKind::Interrupted, .. }, .. }));
        assert!(gateway_pipeline::root(&cfg).unwrap().join("workers-archive").join(spec.record().name().trim_end_matches(".json")).join("output.jsonl").exists(), "live updates must survive controller loss on disk");
        assert_eq!(calls.lock().unwrap().iter().filter(|k| k.as_str() == "finalize").count(), 1);
        drop(second); let _ = fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap());
    }
    #[test]
    fn rediscovery_of_expired_worker_preserves_the_start_fence() {
        let hub = Hub::new(|_| panic!("reattachment must not launch or renew a worker"));
        let (cfg, _, _) = fixture(&hub);
        for (started, archived) in [(false, false), (true, false), (true, true)] {
            let spec = Spec {
                protocol: PROTOCOL,
                owner: Ownership::Attempt {
                    ticket: Ticket { task_id: format!("expired-{started}-{archived}"), session: "old-session".into() },
                    host: cfg.label.clone().unwrap(), generation: 1, attempt_id: "expired-attempt".into(),
                },
                cfg: cfg.clone(), title: "expired worker".into(), worktree: None, scratch: None,
                started_at: now_ms() - REATTACH_GRACE_MS - 1,
                agent: Agent { workdir: ".".into(), bin: "must-not-execute".into(), backend: "opencode".into(),
                    agent: None, model: "fixture".into(), prompt: "fixture".into(), resume: None, config: None, mode: None },
            };
            persist_spec(&spec).unwrap();
            if started {
                journal::write_file(&spec.root().unwrap().join("started.json"), &serde_json::to_vec(&spec.owner).unwrap()).unwrap();
            }
            if archived {
                let mut original = spec.record();
                original.work = unlaunched_work(&spec, "archived result".into());
                let terminal = gateway_pipeline::terminal_root(&cfg).unwrap();
                journal::insert(&terminal.join("archive"), original).unwrap();
                retire(&cfg, &spec.record()).unwrap();
            }
            let worker = attach_with_stop(spec.clone(), Some(Arc::new(AtomicBool::new(archived)))).unwrap().worker.unwrap();
            let record = worker.rx.recv_timeout(Duration::from_secs(3)).unwrap();
            if archived {
                assert!(matches!(record.work, Work::Stopped { outcome, .. } if outcome.stderr_tail == "archived result"));
                assert!(!spec.root().unwrap().exists());
                assert!(!gateway_pipeline::terminal_root(&cfg).unwrap().join(spec.record().name()).exists());
            } else {
                assert_eq!(matches!(record.work, Work::Stopped { writers: WriterProof::ProcessGroupEmpty, .. }), !started);
            }
        }
        fs::remove_dir_all(gateway_pipeline::root(&cfg).unwrap()).unwrap();
    }
}
