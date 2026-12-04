//! The gateway's sole disk owner. Allocation is write-ahead; retirement is a
//! durable job, not a task-status/age heuristic. All mutations take the same
//! per-resource lock, including preparation and restart reconciliation.
use super::*;
use super::attempt_journal as journal;
use super::lifecycle::{Ownership, Ticket};
use std::{fs, io};

#[path = "workspace_legacy.rs"]
mod legacy;

const GIB: u64 = 1024 * 1024 * 1024;
pub(super) const INTERVAL: Duration = Duration::from_secs(30);
/// BR#19525 — cadence of the bounded admission sampler (see
/// `refresh_admission`): cheap enough to run while the slow reclaim pass
/// crawls, frequent enough that the 120s proof window never lapses on the
/// sampler alone.
pub(super) const ADMISSION_SAMPLE: Duration = Duration::from_secs(15);
const BATCH: usize = 4;
/// BR#14716 — the pressure drain width (see `reconcile`): a held admission
/// means the ladder owes the budget bytes; the fair 4-per-30s pass cannot
/// repay a 684-deep pending pile before the next generation of work arrives.
const PRESSURE_BATCH: usize = 64;
/// BR#6992 — full reconcile passes with byte-identical inventory counters
/// while the budget leg holds admission (zero reclaim progress) that prove
/// an ABSORBING deadlock. Observed live 2026-11-27: admissible 216 GiB ≥
/// 200 GiB budget, the admissible bytes are open-task worktrees whose
/// task-liveness grace (BR#22672) refreshes the affinity clock forever,
/// and dispatch — the only thing that closes tasks and releases those
/// trees — is fenced by the very same hold. Eight stalled full passes
/// (≈30+ minutes at production cadence) is the persistence bar.
const STALL_PASSES: u32 = 8;
/// BR#6992 — headroom an escalation grants above the stalled admissible
/// total: enough for a burst of dispatch (the 2026-11-27 burst grew
/// managed ~10 GiB in 8 minutes), not a licence to fill the volume.
const ESCALATION_SLACK: u64 = 8 * GIB;
/// BR#6992 / BR#23913 — free bytes that must remain BESIDE the floor before
/// any escalation is granted or servo-bumped. The floor itself stays the
/// unbypassable hard safety; the margin is the budget leg's own safety: an
/// escalation admits up to `ESCALATION_SLACK` of NEW growth, so the margin
/// keeps one further slack of headroom (journal reserves, cache churn) on
/// top of the floor — a granted escalation can never drive the volume to
/// the floor by its own growth. The 2026-11-30 razor edge forced the
/// re-derivation: 32 GiB + the 5 GiB floor demanded 37 GiB free while the
/// host had 37.63 — one log-write from the relief becoming permanently
/// illegal while the deadlock persisted. Default `floor + 2×slack` ≈ 21 GiB
/// total required headroom; operators can pin it with
/// `BRIDGE_WORKSPACE_ESCALATION_MARGIN_GIB`.
const ESCALATION_MARGIN: u64 = 2 * ESCALATION_SLACK;
/// BR#23913 — an admissible fall below which the stall proof does NOT
/// reset. The Nov-30 recurrence: any fall — du-refresh noise, a partial
/// trash unlink mid-drain — reset the 8-pass climb during exactly the
/// states the relief exists for, so the proof had to restart inside the
/// drain it was proving. A fall resets the proof only when MATERIAL: the
/// admissible total dropped below the EFFECTIVE (escalated) budget — the
/// hold actually cleared — or fell by at least this much (a substantive
/// reclaim is ladder progress and honestly resets the proof).
const MATERIAL_FALL: u64 = ESCALATION_SLACK / 2;
/// BR#14525 (owner ruling 2026-11-13) — NO git-pushed checkpoints: the
/// WORKTREE is the durability boundary for WIP. An interrupted generation's
/// worktree therefore stays adoptable (affinity) and reclaim-protected
/// (explicit retention policy) for this long after its last generation
/// activity. Age alone is never deletion authority: expiry ends the
/// preference/hold, the evidence fences still govern every removal.
const WORKTREE_TTL: Duration = Duration::from_secs(24 * 3600);
fn worktree_ttl() -> Duration {
    std::env::var("BRIDGE_WORKTREE_TTL_HOURS").ok().and_then(|v| v.parse::<u64>().ok())
        .map(|hours| Duration::from_secs(hours.saturating_mul(3600))).unwrap_or(WORKTREE_TTL)
}

/// BR#24611 §5.2 — the SUPERSEDE grace. When the exit-time task-liveness
/// decision finds the task closed, or already claimed by a newer session
/// (the supersede case), the released source_wip record's per-record
/// disposal deadline stamps to now+grace instead of now+TTL: a short,
/// bounded window for a just-bounced rework to still route back, after
/// which the ladder's orphan pass exits the stale tree through the
/// recorded discard (BR#22672). A full adoption TTL for a value the hub
/// already proved stale is the 24h-per-tree pile growth this ADR exists
/// to end.
const DISPOSAL_GRACE: Duration = Duration::from_secs(3600);
fn disposal_grace() -> Duration {
    std::env::var("BRIDGE_DISPOSAL_GRACE_MINUTES").ok().and_then(|v| v.parse::<u64>().ok())
        .map(|minutes| Duration::from_secs(minutes.saturating_mul(60))).unwrap_or(DISPOSAL_GRACE)
}

/// BR#25360 — the evidence leak (the BR#6992 root cause): `ensure_exit_evidence`
/// copies unique ignored inputs into `ledger/evidence/<id>/payload/` at every
/// workspace exit and NOTHING retired them — measured on the gateway host at
/// ~190GB/day (226GiB / 6,157 dirs in ~28h, 99% identical `layers/` binaries).
/// The cure is three bounded retention authorities, all LOCAL (the ladder must
/// not add hub exchanges; the hub audit stream + manifest already hold the
/// durable verdict record — the payload is working material, not the record):
/// - VERDICT: the release event already ran the exit-time task-liveness
///   decision (the ONE hub exchange). A GONE verdict (task closed, or
///   superseded by a newer claim — the bounce case) compacts the task's
///   older captures immediately; the fresh capture stays.
/// - LATEST-N: the per-pass sweep keeps the newest `BRIDGE_EVIDENCE_KEEP`
///   captures per task (manifest `task` attribution) and compacts older ones.
/// - TTL: a capture older than `BRIDGE_EVIDENCE_TTL_HOURS` (default 6h — the
///   emergency cron's proven retention on this host) compacts regardless of
///   count, so a task that never exits cleanly still cannot accumulate.
/// Compaction removes `payload/` and stamps `compacted_at` into the manifest
/// atomically AFTER the payload is gone; the KB manifest remains the record.
const EVIDENCE_KEEP_PER_TASK: usize = 2;
fn evidence_keep_per_task() -> usize {
    std::env::var("BRIDGE_EVIDENCE_KEEP").ok().and_then(|v| v.parse::<usize>().ok())
        .filter(|keep| *keep > 0).unwrap_or(EVIDENCE_KEEP_PER_TASK)
}
const EVIDENCE_PAYLOAD_TTL: Duration = Duration::from_secs(6 * 3600);
fn evidence_payload_ttl() -> Duration {
    std::env::var("BRIDGE_EVIDENCE_TTL_HOURS").ok().and_then(|v| v.parse::<u64>().ok())
        .map(|hours| Duration::from_secs(hours.saturating_mul(3600))).unwrap_or(EVIDENCE_PAYLOAD_TTL)
}
/// A capture is atomic-by-manifest (the manifest lands last), so a
/// manifest-less evidence dir older than this grace is a capture that died
/// mid-copy (crash/restart) — an orphan above every retention bound, removed
/// whole by the sweep. A live capture cannot survive this long.
const EVIDENCE_CAPTURE_GRACE: Duration = Duration::from_secs(3600);
/// The content-addressed store GC grace: a blob freshly written but not yet
/// hardlinked by a concurrent capture reads nlink==1 for that window; never
/// GC a blob younger than the grace (the hardlink fallback keeps correctness
/// even in the race window, this just avoids the churn).
const EVIDENCE_STORE_GC_GRACE: Duration = Duration::from_secs(3600);
/// The sweep rides the reconcile pass but runs at most this often — parsing
/// every manifest on the 30s pass cadence would be wasted work on a converged
/// store; after a burst the sweep needs minutes, not seconds, to converge.
const EVIDENCE_SWEEP_INTERVAL: Duration = Duration::from_secs(600);

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all="snake_case")]
enum CacheAuthority { ExclusiveAllocation, #[default] LegacyDiscovery }

/// BR#24611 §5.1 — the closed storage class of an allocation (ADR BR#24611,
/// card BR#24613). Every record carries exactly one; the phase→obligation
/// map below (`obligation`) is TOTAL over the phase machine, so a phase
/// without an explicit obligation is unrepresentable (AGENTS.md law 8:
/// closed sets, never bags of optional booleans).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Class { Base, Ephemeral, Cache, Evidence, SourceWip }

impl Class {
    /// BR#24611 §5.4 — the per-class byte quota stamped on every record at
    /// write-ahead creation. `base` is pool-owned (refcounted, LRU by
    /// last use — card C's shared substrate) and `source_wip` is the
    /// BR#14525 durability boundary: neither is session-quota-fenced, a
    /// quota must never gate source retention. The regenerable classes
    /// take the ESCALATION_SLACK burst precedent (BR#6992); evidence is
    /// bounded at the ADR's extraction cap so a pathological tree can
    /// never wedge the journal with its own preserved inventory.
    fn quota_bytes(self) -> u64 {
        match self {
            Class::Base | Class::SourceWip => u64::MAX,
            Class::Ephemeral | Class::Cache => 8 * GIB,
            Class::Evidence => 256 * 1024 * 1024,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Class::Base => "base", Class::Ephemeral => "ephemeral", Class::Cache => "cache",
            Class::Evidence => "evidence", Class::SourceWip => "source_wip",
        }
    }
    /// The class's slot in the status class totals (BR#24611 §5.1 —
    /// Σ observed bytes per class on status.json v2, additive fields).
    fn slot(self, totals: &mut ClassTotals) -> &mut u64 {
        match self {
            Class::Base => &mut totals.base, Class::Ephemeral => &mut totals.ephemeral,
            Class::Cache => &mut totals.cache, Class::Evidence => &mut totals.evidence,
            Class::SourceWip => &mut totals.source_wip,
        }
    }
}

/// BR#24611 §5.4 — a session's ephemeral+cache upper is capped at one
/// ESCALATION_SLACK burst (the ADR's 8 GiB proposal): a session already at
/// or over its own class quota fences ITS OWN new growth at allocation —
/// never the pool, never another session (card E wires the full
/// projected-headroom admission on top of this ledger data).
const SESSION_CLASS_QUOTA_BYTES: u64 = 8 * GIB;

/// BR#24611 §5.1 — the outcome of the TOTAL phase→obligation map: a phase
/// either carries an explicit retention `{reason, deadline}` or owes
/// disposal by a deadline. There is no third state and no unbounded
/// retention: even the cold archive carries an explicit reason.
enum Obligation {
    /// Explicit retention: what the phase holds, why, and until when
    /// (epoch ms — `u64::MAX` only for the cold receipt archive).
    Retain { reason: String, deadline: u64 },
    /// The phase owes disposal by the deadline (epoch ms).
    Dispose { deadline: u64 },
}

/// BR#14525 — the outcome of the explicit retention decision for a released
/// worktree (see `retention`).
enum Retention {
    /// Nothing unpublished: a done tree — the ladder may reclaim it.
    Reclaim,
    /// Unpublished value inside the TTL, no pressure: stay Released as the
    /// adoptable value signal (no error, no ladder advance).
    Hold { signal: String },
    /// Unpublished value whose retention window ended (TTL or pressure):
    /// the task-liveness rule (BR#22672) decides the exit — an adoptable
    /// task converts this back to Hold (grace), a gone task receives the
    /// recorded discard receipt and the tree re-enters the ladder.
    Yield { signal: String },
}
/// BR#22672 — task-liveness verdict for an expired unpublished worktree.
enum TaskLiveness {
    /// The task is open and routable back to this host (no other claimant,
    /// or this record's own session): the tree stays adoptable value.
    Adoptable { status: String },
    /// The task closed, or another session's claim replaced this line: the
    /// value is stale by policy — recorded discard.
    Gone { reason: String },
    /// The liveness query failed (hub unreachable, view drift): never a
    /// licence to destroy — retain and retry next pass.
    Unknown { error: String },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Location {
    Managed { root: PathBuf },
    Legacy { root: PathBuf, task: Option<String> },
    AdoptedExecution { root: PathBuf, task: String },
    RepositoryCache { root: PathBuf, #[serde(default)] authority:CacheAuthority },
    GeneratedCache { root: PathBuf, #[serde(default, skip_serializing_if = "Option::is_none")] legacy_scope: Option<PathBuf> },
    OwnedDisposable { root: PathBuf, parent_id: String },
}
impl Location {
    fn root(&self) -> &Path { match self { Self::Managed { root } | Self::Legacy { root, .. } | Self::AdoptedExecution {root,..} | Self::RepositoryCache { root, .. } | Self::GeneratedCache { root, .. } | Self::OwnedDisposable {root,..} => root } }
    fn work(&self) -> PathBuf { match self { Self::Managed { root } => root.join("work"), _=>self.root().to_path_buf() } }
}

#[derive(Clone, Serialize, Deserialize)]
struct Snapshot { path: PathBuf }

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum Phase {
    Cached { last_used_at: u64 },
    InUse { owner: Ownership },
    LegacyUnproved,
    Released { owner: Ownership },
    Preserving { owner: Ownership, snapshots: Vec<Snapshot> },
    Reclaimable { snapshots: Vec<Snapshot> },
    Removing { operation_id: String, bytes_before: u64, repositories: Vec<PathBuf>, snapshots: Vec<Snapshot>, trash: PathBuf },
    Deleting { operation_id: String, bytes_before: u64, repositories: Vec<PathBuf>, trash: PathBuf },
    Removed { reclaimed_bytes: u64, at: u64 },
}

#[derive(Clone, Serialize, Deserialize)]
struct Resource {
    version: u32, id: String, location: Location, phase: Phase,
    observed_bytes: u64, checked_at: u64, retry_at: u64, error: Option<String>,
    /// BR#14525 — last GENERATION activity on this allocation (ms epoch):
    /// written when a generation releases or adopts the workspace. The
    /// affinity and retention TTLs read this, never the owner's own pass
    /// cadence (`checked_at`). `0` (records predating the field) means
    /// unknown freshness: never adoptable, retention falls through to the
    /// evidence fences.
    #[serde(default)]
    last_activity_at: u64,
    /// BR#14525 — present while a released worktree is held by the explicit
    /// retention policy (unpublished WIP inside the TTL). The board-visible
    /// value signal: what the retained tree holds and why reclaim is
    /// deferred. Cleared when the tree is adopted or reclaims.
    #[serde(default)]
    retained_value: Option<String>,
    /// BR#14525 — set when a generation ADOPTED this allocation from a prior
    /// generation's record (re-keyed id, preserved directory). Relaxes the
    /// exact root-name validation to a parent-directory containment check:
    /// the worktree must never move (that would break its git worktree link).
    #[serde(default)]
    adopted_from: Option<String>,
    /// BR#22634/BR#22672 — recorded-reset receipt: when the tree's expired
    /// unpublished value had its retention end (task closed or re-claimed
    /// elsewhere), the owner recorded a durable DISCARD RECEIPT
    /// (`discards/<id>.json`: task, session, HEADs, local refs, stash tip,
    /// dirty inventory, ignored evidence, byte counts) and the tree
    /// re-entered the reclaim ladder. Nothing is published anywhere (git
    /// vetoed as the sink, BR#22656): the receipt is the reset BR#14525
    /// demands before any removal — knowledge preserved, bytes reclaimed.
    /// `reset_at`/`reset_reason` are the ledger's audit markers; the fences
    /// re-verify the receipt FILE by content at every removal step.
    #[serde(default)]
    reset_at: Option<u64>,
    #[serde(default)]
    reset_reason: Option<String>,
    /// BR#22672 — the task/session this resource was released for. The
    /// ladder phases past `Released` drop the owner, but the value-fence
    /// gate may still need to ask the hub what became of the task (and the
    /// discard receipt must attribute what was lost). Records released
    /// before this field existed carry None: their gate cannot consult
    /// liveness and their refusal stands (the conservative exit).
    #[serde(default)]
    task_lineage: Option<Ticket>,
    /// BR#24611 §5.1 — ledger v2: the record's closed storage class, its
    /// per-class byte quota, and the per-record disposal deadline (epoch
    /// ms — the BR#14525 WORKTREE_TTL made per-record). All three are
    /// stamped at write-ahead creation (`allocate`); `None` marks a
    /// pre-ledger record awaiting migration (`migrate_ledger_v2` — the
    /// evidence-preserving adapter; AGENTS.md law 9). The reconcile pass
    /// stamps such records in place, and every census falls back to
    /// `infer_class` read-only, so totals are complete even before a
    /// record's in-place stamp lands.
    #[serde(default)]
    class: Option<Class>,
    #[serde(default)]
    quota_bytes: Option<u64>,
    #[serde(default)]
    disposal_deadline: Option<u64>,
}
#[derive(Serialize, Deserialize)]
struct Removal { resource_id: String, bytes: u64, at: u64 }
/// BR#22672 — the durable discard receipt (see `Owner::discard_receipt`).
/// Written to `discards/<id>.json` BEFORE the ladder touches the tree; the
/// fences verify it by content (`reset_proof`). Bounded lists keep a
/// pathological tree from wedging the journal with its own inventory.
#[derive(Serialize)]
struct DiscardReceipt {
    resource_id: String,
    adopted_from: Option<String>,
    task: Option<String>,
    session: Option<String>,
    reason: String,
    at: u64,
    observed_bytes: u64,
    /// BR#24611 §5.3 — whether the bounded evidence payload was already
    /// extracted to the journal store for this record (the store, not the
    /// tree, is where the unique inputs survive the disposal).
    evidence_extracted: bool,
    repositories: Vec<RepositoryInventory>,
}
#[derive(Serialize)]
struct RepositoryInventory {
    path: String,
    head: Option<String>,
    head_subject: Option<String>,
    dirty: usize,
    dirty_paths: Vec<String>,
    unpushed: Option<usize>,
    local_refs: Vec<LocalRef>,
    stash: Option<String>,
    ignored_evidence: Vec<String>,
}
#[derive(Serialize)]
struct LocalRef { reference: String, tip: String }

/// BR#24611 §5.3 — the bounded evidence-extraction report the manifest
/// records: what was copied, and every refusal (the cap law is recorded,
/// never silent). The dedup fields (BR#25360) record the content-addressed
/// store's hits: content bytes satisfied by an existing blob instead of a
/// fresh store write — the manifest stays honest about both the captured
/// content (the cap law counts it either way) and what the store actually
/// absorbed.
#[derive(Default)]
struct Extraction { copied_bytes: u64, entries: usize, truncated: bool, truncated_entries: Vec<String>, dedup_bytes: u64, dedup_hits: usize }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Admission {
    Ready,
    Held { reason: String },
}
/// BR#24197 — one stamp per reconcile pass, folded into the status and
/// updated DURING the pass: while a pass crawls (minutes on a crowded
/// workspace), `status.json` names the in-flight crawl — batch, records
/// visited so far, per-record faults skipped — so a slow pass reads as
/// ALIVE work, never as a silent gap. `running=false` remains on the
/// status after measure as the last pass's summary.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PassProgress {
    /// pass start (epoch ms)
    pub started_at: u64,
    /// batch size chosen for this pass (fair vs pressure)
    pub batch: usize,
    /// records visited so far this pass
    pub visited: usize,
    /// records skipped with a noted fault this pass
    pub skipped_faults: usize,
    /// last stamp update (epoch ms)
    pub updated_at: u64,
    /// true between pass start and the measure that closes it
    pub running: bool,
    /// BR#24197 — removals that COMPLETED this pass (set at pass close;
    /// `0` on the per-visit stamps while the crawl is still running).
    #[serde(default)]
    pub deleted: usize,
    /// BR#24197 — bytes banked by THIS pass's completed removals (set at
    /// pass close; distinguishes a pass that deletes from one that only
    /// crawls — the marathon census signature).
    #[serde(default)]
    pub reclaimed_bytes: u64,
    /// BR#24197 — pass wall duration in ms (set at pass close).
    #[serde(default)]
    pub duration_ms: u64,
}
/// BR#24611 §5.1 — ledger v2 class totals (status.json v2, additive).
/// Closed per class; a v1 status file without these fields parses with
/// zeroed totals (`#[serde(default)]`), keeping the old schema readable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassTotals {
    pub base: u64, pub ephemeral: u64, pub cache: u64, pub evidence: u64, pub source_wip: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub observed_at: u64, pub last_reconciled_at: u64,
    pub managed_bytes: u64, pub cache_bytes: u64, pub evidence_bytes: u64, pub reclaimed_bytes: u64,
    pub resources: usize, pub pending: usize, pub retained: usize,
    pub budget_bytes: u64, pub available_bytes: u64, pub admission: Admission,
    /// BR#14716 — true iff the reclaim ladder is WEDGED: admission held and
    /// every record errored (zero can advance). The board/alarm must never
    /// read this state as "idle". BR#25342 — `Option<bool>`, not
    /// `Option<()>`: serde_json serializes BOTH `Some(())` and `None` as
    /// JSON `null`, so the verdict never survived a status.json roundtrip —
    /// every persisted reader (the wedge alarm, the fence tail) saw it as
    /// absent while the ladder sat wedged, which is exactly how the fire-9
    /// starve_reason kept saying "reclamation continues" for 49 minutes.
    #[serde(default)]
    pub wedge: Option<bool>,
    /// BR#14716 — the first errored records' actual errors, so the wedge is
    /// first-hand diagnosable from `workspaces status` without trawling the
    /// per-record ledger.
    #[serde(default)]
    pub error_head: Vec<(String, String)>,
    /// BR#19525 — the admissible total from the LAST full inventory, cached
    /// so the bounded admission sampler never needs to re-measure with `du`.
    /// `None` means no full measurement has completed; the sampler fails
    /// closed on it.
    #[serde(default)]
    pub admissible_bytes: Option<u64>,
    /// BR#19525 — the preserved (errored/retained) bytes behind that total,
    /// cached for the sampler's Held reason.
    #[serde(default)]
    pub preserved_bytes: u64,
    /// BR#6992 — consecutive FULL reconcile passes in which the budget leg
    /// held and the admissible total did not fall: nothing that can repay
    /// the budget-leg hold is happening (preserved/retained churn does not
    /// count — reclaiming preserved bytes can never open the budget gate).
    /// Reaching `STALL_PASSES` is the absorbing-deadlock proof behind
    /// `escalation`.
    #[serde(default)]
    pub stall_passes: u32,
    /// BR#6992 — the active budget escalation (see `BudgetEscalation`).
    /// `None` = the configured budget is in force.
    #[serde(default)]
    pub escalation: Option<BudgetEscalation>,
    /// BR#24197 — consecutive full passes in which the FLOOR leg held
    /// (`available < floor`) and free space did not rise materially: the
    /// budget leg already had the BR#6992 `stall_passes` proof, but a
    /// floor-held wedge (ladder erroring while the volume stays under its
    /// floor) had NO counter and never wedged or alarmed. Reaching
    /// `STALL_PASSES` feeds the same wedge verdict.
    #[serde(default)]
    pub floor_stall_passes: u32,
    /// BR#24197 — the live/last reconcile pass crawl stamp (see
    /// `PassProgress`): the pass is visible while it runs, not only in its
    /// end-of-pass log line.
    #[serde(default)]
    pub pass_progress: Option<PassProgress>,
    /// BR#24611 §5.1 — ledger v2: Σ observed bytes per storage class from
    /// the last full census (additive; zeroed when absent on a v1 file).
    #[serde(default)]
    pub class_bytes: ClassTotals,
    /// BR#24611 §5.4 — the obligations summary: Σ observed bytes of records
    /// PAST their disposal deadline that no fence retains (error-free),
    /// and their count. This is the projected-headroom input card E's
    /// admission wiring consumes: reclaimable bytes known to the ledger
    /// without a census pass proving them.
    #[serde(default)]
    pub overdue_disposal_bytes: u64,
    #[serde(default)]
    pub overdue_disposal_records: usize,
}

/// BR#6992 — the self-reverting budget escalation. A proven absorbing
/// deadlock (budget overage + zero reclaim progress for `STALL_PASSES`
/// full passes) has exactly one exit short of ops raising the budget:
/// admit bounded growth so dispatch can resume, tasks can close, and the
/// ladder can reclaim their trees. Durable in status.json so it survives
/// restarts exactly like the hold it relieves; reverts automatically once
/// the overage clears (`admissible < configured budget`). Every grant or
/// bump is loud: the status carries it, the gateway alarm names it, and
/// the advertised inventory fences the hub with `resource_hold` while the
/// budget leg still holds.
///
/// BR#23913 — the SERVO: a point-in-time grant is ABSORBED in hours during
/// an active drain (Nov-30: task-liveness reclassification moved preserved
/// → admissible one-for-one, +13.3 GiB in ~4h, while managed and available
/// stayed flat — bookkeeping, not physical frees), so while the budget leg
/// still holds at the ESCALATED budget every full pass MAINTAINS the grant
/// (bumps to `admissible + ESCALATION_SLACK`). The 8-pass proof stays the
/// ENTRY condition for the first grant; the servo only prevents
/// re-absorption of an already-granted relief. `bumps` counts the servo
/// maintenance bumps so the live status names the servo's activity
/// first-hand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetEscalation {
    /// configured budget at grant — a later config change invalidates the escalation
    pub from_bytes: u64,
    /// effective budget while active
    pub to_bytes: u64,
    /// granted at (epoch ms); re-stamped on every servo bump
    pub at: u64,
    /// stall passes proven at grant
    pub passes: u32,
    /// BR#23913 — servo maintenance bumps since the entry grant
    #[serde(default)]
    pub bumps: u32,
}
impl BudgetEscalation {
    /// The Held-reason note fragment shared by the full pass and the
    /// bounded sampler, so the two writers can never disagree about what
    /// an active escalation means.
    fn note(&self) -> String {
        format!(", budget escalated to {} (BR#6992 absorbing-deadlock relief, BR#23913 servo-maintained while the budget leg holds, reverts below {}{})",
            self.to_bytes, self.from_bytes,
            if self.bumps > 0 { format!(", {} servo bump(s)", self.bumps) } else { String::new() })
    }
}

#[derive(Clone)]
pub(super) struct Owner { cfg: DispatchConfig, ledger: PathBuf, allocations: PathBuf,
    /// BR#24197 — per-record faults met DURING the current reconcile pass
    /// (listing, lock, re-read, measure refresh): reconcile clears the cell
    /// at pass start and pushes as it goes; measure drains and merges the
    /// head into the status census so a record that cannot be parsed counts
    /// as errored (it can never advance the ladder) instead of aborting the
    /// pass that reconciles every OTHER record.
    pending_faults: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// BR#24197 — the crawl stamp for the CURRENT/last pass; reconcile owns
    /// it, measure folds it into the final status. Arc: Owner clones (every
    /// Allocation holds one) share these cells, so a pass started through any
    /// handle is visible to every other handle — per-clone copies would
    /// silence the crawl exactly as before.
    pending_progress: std::sync::Arc<std::sync::Mutex<Option<PassProgress>>>,
    /// BR#25360 — the evidence compaction sweep's last run (ms epoch, shared
    /// through clones like the other cells): the sweep rides the reconcile
    /// pass at most once per EVIDENCE_SWEEP_INTERVAL.
    evidence_swept_at: std::sync::Arc<std::sync::atomic::AtomicU64> }

/// A preparation holds its exact resource lock until launch intent is durable.
/// The persistent InUse state then protects it across controller/worker swaps.
pub(super) struct Allocation {
    pub root: PathBuf, pub work: PathBuf, pub checkout: Option<PathBuf>,
    /// BR#14525 — present when this allocation ADOPTED a prior generation's
    /// surviving worktree (after verified quiescence, inside the affinity
    /// TTL). The value is the inherited-state summary the dispatch prompt
    /// feeds the resume protocol, so the new generation is never blind.
    pub adopted: Option<String>,
    id: String, owner: Owner, _lock: worker_session::Lock,
}
impl Allocation {
    pub fn bind(&self, owner: &Ownership) -> Result<(), String> {
        let mut record = self.owner.read(&self.id)?;
        match &record.phase {
            Phase::InUse { owner: old @ Ownership::Reservation { .. } } if old.ticket() == owner.ticket() => {},
            Phase::InUse { owner: old } if old == owner => return Ok(()),
            _ => return Err("workspace no longer belongs to this preparation".into()),
        }
        record.phase = Phase::InUse { owner: owner.clone() };
        self.owner.save(&record)
    }
    pub fn environment(&self) -> Vec<(String, String)> {
        environment(&self.root)
    }
}

pub(super) fn environment(root: &Path) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = [("TMPDIR", "tmp"), ("TMP", "tmp"), ("TEMP", "tmp"),
        ("CARGO_TARGET_DIR", "cache/cargo"), ("npm_config_cache", "cache/npm"),
        ("XDG_CACHE_HOME", "cache/xdg"), ("BRIDGE_WORKSPACE_ROOT", "")]
        .iter().map(|(key, path)| ((*key).into(), root.join(path).to_string_lossy().into_owned())).collect();
    // BR#24611 §5.1 — the class layout is part of the session's own
    // environment: work/tmp/logs are the ephemeral class (dispose on exit),
    // the cache/ tree is the cache class (per-session upper over the shared
    // pools, card C). These name CLASSES, not paths — a session can thus
    // name what it fills, and card B's disposal binds to the same layout.
    for (key, class) in [("BRIDGE_WORKSPACE_CLASS_TMP", Class::Ephemeral),
        ("BRIDGE_WORKSPACE_CLASS_TEMP", Class::Ephemeral),
        ("BRIDGE_WORKSPACE_CLASS_WORK", Class::Ephemeral),
        ("BRIDGE_WORKSPACE_CLASS_LOGS", Class::Ephemeral),
        ("BRIDGE_WORKSPACE_CLASS_CACHE", Class::Cache)] {
        vars.push((key.into(), class.name().into()));
    }
    vars
}

impl Owner {
    pub(super) fn inspection_paths(cfg: &DispatchConfig, task: &str) -> Result<Vec<PathBuf>, String> {
        let Ok(allocations) = PathBuf::from(&cfg.workdir).join("workspaces").canonicalize() else { return Ok(vec![]); };
        let ledger = gateway_pipeline::root(cfg)?.join("workspaces");
        if !ledger.exists() { return Ok(vec![]); }
        Self { cfg: cfg.clone(), ledger, allocations,
            pending_faults: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_progress: std::sync::Arc::new(std::sync::Mutex::new(None)), evidence_swept_at: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)) }.active_paths_for_task(task)
    }

    fn active_paths_for_task(&self, task: &str) -> Result<Vec<PathBuf>, String> {
        Ok(self.records()?.into_iter().filter_map(|record| {
            match (&record.location, &record.phase) {
                (Location::Managed { .. }, Phase::InUse { owner: Ownership::Attempt { ticket, .. } })
                    if ticket.task_id == task => Some(record.location.work()),
                (Location::AdoptedExecution { task: id, .. }, Phase::InUse { .. })
                    if id == task => Some(record.location.work()),
                _ => None,
            }
        }).collect())
    }

    pub fn open(cfg: &DispatchConfig) -> Result<Self, String> {
        let allocations = PathBuf::from(&cfg.workdir).join("workspaces");
        fs::create_dir_all(&allocations).map_err(|e| e.to_string())?;
        let allocations = allocations.canonicalize().map_err(|e| e.to_string())?;
        let ledger = gateway_pipeline::root(cfg)?.join("workspaces");
        fs::create_dir_all(&ledger).map_err(|e| e.to_string())?;
        let mut cfg = cfg.clone();
        cfg.workdir = allocations.parent().ok_or("workspace parent missing")?.to_string_lossy().into_owned();
        // BR#22634 — the journal recovery reserves: one at the lifecycle
        // root (records, status, removal receipts, reservations, terminal
        // stages) and one at the workdir root (sessions, allocation
        // scaffolding). Best effort by contract: an unfilled reserve only
        // degrades to the pre-reserve behaviour.
        journal::ensure_reserve(&gateway_pipeline::root(&cfg)?);
        journal::ensure_reserve(Path::new(&cfg.workdir));
        Ok(Self { cfg, ledger, allocations, pending_faults: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())), pending_progress: std::sync::Arc::new(std::sync::Mutex::new(None)), evidence_swept_at: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)) })
    }
    fn file(&self, id: &str) -> PathBuf { self.ledger.join(format!("{id}.json")) }
    fn archive_file(&self,id:&str)->PathBuf {self.ledger.join("archive").join(format!("{id}.json"))}
    fn contains(&self,id:&str)->bool {self.file(id).exists()||self.archive_file(id).exists()}
    fn lock(&self, id: &str) -> Result<Option<worker_session::Lock>, String> {
        worker_session::Lock::acquire(&self.ledger.join(format!("{id}.lock")))
    }
    fn read(&self, id: &str) -> Result<Resource, String> {
        let record = self.parse(id)?;
        Self::validate(&record, id, &self.allocations)?;
        Ok(record)
    }
    /// BR#24197 — raw journal parse WITHOUT the identity/allocation
    /// validation, so `read` stays one door while the fault classes stay
    /// tellable apart. Every error NAMES the record id: a per-record
    /// demotion (see `records_with_faults`) must be first-hand
    /// diagnosable from the error alone, not from pairing context.
    fn parse(&self, id: &str) -> Result<Resource, String> {
        let bytes=match fs::read(self.file(id)) {Ok(bytes)=>bytes,Err(error) if error.kind()==io::ErrorKind::NotFound=>fs::read(self.archive_file(id)).map_err(|e| format!("workspace journal unreadable for {id}: {e}"))?,Err(error)=>return Err(format!("workspace journal unreadable for {id}: {error}"))};
        serde_json::from_slice(&bytes).map_err(|e| format!("workspace journal corrupt for {id}: {e}"))
    }
    /// BR#24197 — identity/version/allocation validation, split out of
    /// `read` so the fault text can carry the evidence. The Dec-1 wedge
    /// had exactly one path-escaped record, and "workspace path escaped
    /// its allocation" without the expected-vs-actual roots was a
    /// diagnosis dead end: the errors now NAME the record id and both
    /// root paths.
    fn validate(record: &Resource, id: &str, allocations: &Path) -> Result<(), String> {
        if record.version != 1 || record.id != id {
            return Err(format!("workspace journal identity/version mismatch for {id}: record carries version {} id {}", record.version, record.id));
        }
        if let Location::Managed { root } = &record.location {
            // BR#14525 — an adopted allocation preserves the ORIGINAL directory
            // (moving a git worktree breaks its link), so the exact id-derived
            // name check applies only to records that were never re-keyed.
            if record.adopted_from.is_none() {
                let expected = allocations.join(id);
                if *root != expected {
                    return Err(format!("workspace path escaped its allocation for {id}: expected root {}, found root {}", expected.display(), root.display()));
                }
            } else if root.parent() != Some(allocations) {
                return Err(format!("workspace path escaped its allocation for {id}: root {} is not a direct child of the allocations directory {}", root.display(), allocations.display()));
            }
        }
        Ok(())
    }
    fn save(&self, record: &Resource) -> Result<(), String> {
        if matches!(record.phase,Phase::Removed { .. }) {
            journal::write_file(&self.archive_file(&record.id),&serde_json::to_vec(record).map_err(|e|e.to_string())?)?;
            match fs::remove_file(self.file(&record.id)) {Ok(())=>{},Err(e) if e.kind()==io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.to_string())}
            #[cfg(unix)] fs::File::open(&self.ledger).and_then(|f|f.sync_all()).map_err(|e|e.to_string())?;
            Ok(())
        } else {journal::write_file(&self.file(&record.id), &serde_json::to_vec(record).map_err(|e| e.to_string())?)}
    }
    fn records(&self) -> Result<Vec<Resource>, String> {
        // BR#24197 — strict listing kept for callers that genuinely need
        // every record parseable (report, tests); the reconcile/measure
        // passes use `records_with_faults` instead: one unreadable record
        // must never abort the pass that reconciles every OTHER record.
        let (records, faults) = self.records_with_faults()?;
        if let Some((id, error)) = faults.first() { return Err(format!("record {id}: {error}")); }
        Ok(records)
    }
    /// BR#24197 — the Dec-1 "dead again" root fix, listing half. `records()`
    /// demoted ONE truncated/foreign record file into a whole-listing abort,
    /// and the abort killed BOTH status writers on the same tick — the pass
    /// (`reconcile`) and the sampler (`refresh_admission`) — so status.json
    /// aged out, admission flipped Held ("owner is measuring"), dispatch
    /// fenced and the workspace read dead while every other record was
    /// perfectly visitable. Listing now demotes per-record read faults to
    /// (records, faults); the pass paths skip the record and surface the
    /// fault on the status.
    fn records_with_faults(&self) -> Result<(Vec<Resource>, Vec<(String, String)>), String> {
        let mut records = Vec::new();
        let mut faults: Vec<(String, String)> = Vec::new();
        for entry in fs::read_dir(&self.ledger).map_err(|e| e.to_string())? {
            let path = match entry { Ok(entry) => entry.path(), Err(error) => { faults.push(("<readdir>".into(), error.to_string())); continue; } };
            if path.extension().and_then(|e| e.to_str()) != Some("json") || path.file_stem().and_then(|e| e.to_str()) == Some("status") { continue; }
            let Some(id) = path.file_stem().and_then(|p| p.to_str()).map(str::to_owned) else { faults.push(("<unnamed>".into(), "workspace filename invalid".into())); continue; };
            match self.read(&id) {
                Ok(record) => records.push(record),
                Err(error) => faults.push((id, error)),
            }
        }
        Ok((records, faults))
    }
    /// BR#24197 — note a per-record pass fault into the pass cell; the pass
    /// continues, the fault surfaces on the status census at measure.
    fn note_pass_fault(&self, id: &str, error: String) {
        if let Ok(mut cell) = self.pending_faults.lock() { cell.push((id.to_string(), error)); }
    }
    /// BR#24197 — drain the pass cell (faults + crawl stamp). measure calls
    /// this once; the cell starts each pass empty (reconcile clears it).
    fn drain_pass_cell(&self) -> (Vec<(String, String)>, Option<PassProgress>) {
        let faults = self.pending_faults.lock().map(|mut c| std::mem::take(&mut *c)).unwrap_or_default();
        let progress = self.pending_progress.lock().ok().and_then(|mut c| c.clone());
        (faults, progress)
    }
    pub fn status(&self) -> Result<Status, String> {
        serde_json::from_slice(&fs::read(self.ledger.join("status.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }
    pub fn admission(&self) -> Admission {
        match self.status() {
            Ok(status) if now_ms().saturating_sub(status.observed_at) < 120_000 => status.admission,
            // BR#24197 — the fallback hold carries its own liveness proof:
            // the Dec-1 floor park read "measuring/reconciling" for hours
            // while NO pass had completed since 08:28Z. A stale proof now
            // names exactly how long ago its last completed pass was, so
            // "the owner is reconciling" is a claim with a timestamp, not
            // a motto — and the gateway's floor-stall alarm (see
            // gateway_pipeline) reads the same clock.
            Ok(status) => Admission::Held { reason: format!("workspace owner is measuring disk/reconciling its durable inventory; liveness: last completed reconcile pass {}s ago, inventory observed {}s ago",
                now_ms().saturating_sub(status.last_reconciled_at) / 1000, now_ms().saturating_sub(status.observed_at) / 1000) },
            Err(_) => Admission::Held { reason: "workspace owner is measuring disk/reconciling its durable inventory; liveness: no status proof readable".into() },
        }
    }
    pub fn environment_for(&self, ticket: &Ticket) -> Result<Vec<(String, String)>, String> {
        let id = journal::stable_key(&[&ticket.task_id, &ticket.session]);
        if !self.contains(&id) { return Ok(vec![]); }
        let record = self.read(&id)?;
        match record.phase {
            Phase::InUse { owner } if owner.ticket() == ticket => Ok(environment(record.location.root())),
            _ => Err("workspace is not available for execution".into()),
        }
    }
    pub fn allocate(&self, ticket: &Ticket, repo: Option<&str>) -> Result<Allocation, String> {
        if let Admission::Held { reason } = self.admission() { return Err(reason); }
        // BR#24611 §5.4 — quota enforcement at allocation (the ledger half;
        // card E wires the full projected-headroom admission on these same
        // fields): a session whose existing ephemeral+cache-class bytes are
        // already at/over the session quota fences ITS OWN new growth here.
        // The pool, the floor and every other session are untouched — the
        // refusal names the session's own class bytes.
        let session_class_bytes: u64 = self.records_with_faults()?.0.iter()
            .filter(|record| matches!(&record.phase,
                Phase::InUse { owner } | Phase::Released { owner } if owner.ticket() == ticket))
            .filter(|record| matches!(record.class, Some(Class::Ephemeral) | Some(Class::Cache)))
            .map(|record| record.observed_bytes)
            .fold(0u64, u64::saturating_add);
        if session_class_bytes >= SESSION_CLASS_QUOTA_BYTES {
            return Err(format!("session class quota: this session's tracked ephemeral+cache bytes total {} at/over the {}-byte session quota (BR#24611 §5.4); its own new allocation is fenced until its released class bytes are disposed", session_class_bytes, SESSION_CLASS_QUOTA_BYTES));
        }
        // BR#14525 — worktree affinity: a retry generation prefers to resume
        // in the SAME EXISTING worktree on this host instead of starting from
        // a clean checkout. Affinity is a PREFERENCE, never a pin: adoption
        // requires an adoptable prior record (see `adoptable`) and silently
        // falls back to a fresh allocation otherwise. Adoption flips the prior
        // record's ownership to this ticket AFTER verified quiescence (the
        // Released phase is only ever reached through the quiescence gate in
        // `recover_release`/`release`, so never two live generations share a
        // worktree) and preserves the directory — moving a git worktree would
        // break its worktree link, so the record is re-keyed, not the tree.
        if repo.is_some() {
            if let Some(allocation) = self.adopt(ticket)? {
                return Ok(allocation);
            }
        }
        let id = journal::stable_key(&[&ticket.task_id, &ticket.session]);
        let lock = self.lock(&id)?.ok_or("workspace is being reconciled; retry preparation")?;
        if self.contains(&id) { return Err("workspace allocation already exists; reconcile its original execution instead of reusing it".into()); }
        let root = self.allocations.join(&id);
        // BR#24611 §5.1 — the ledger stamp at write-ahead creation: class,
        // per-class quota and the per-record disposal deadline (the
        // BR#14525 TTL made per-record) precede every directory/Git write,
        // exactly like the record itself.
        let class = Class::SourceWip;
        let now = now_ms();
        let record = Resource { version: 1, id: id.clone(), location: Location::Managed { root: root.clone() },
            phase: Phase::InUse { owner: Ownership::Reservation { ticket: ticket.clone() } }, observed_bytes: 0, checked_at: 0, retry_at: 0, error: None,
            last_activity_at: 0, retained_value: None, adopted_from: None, reset_at: None, reset_reason: None, task_lineage: None,
            class: Some(class), quota_bytes: Some(class.quota_bytes()), disposal_deadline: Some(now.saturating_add(worktree_ttl().as_millis() as u64)) };
        self.save(&record)?; // intent precedes every directory and Git write
        for path in ["work", "tmp", "logs", "cache/cargo", "cache/npm", "cache/xdg"] { fs::create_dir_all(root.join(path)).map_err(|e| e.to_string())?; }
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&root,fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?; }
        let work = root.join("work");
        let checkout = if let Some(repo) = repo {
            let cache_path = repo_cache_path(&self.cfg.workdir, repo);
            let cache_id = format!("cache-{}", journal::stable_key(&[&cache_path.to_string_lossy()]));
            let _cache_lock = self.lock(&cache_id)?.ok_or("repository cache is being reclaimed; retry preparation")?;
            let authority=if self.contains(&cache_id) {
                let previous=self.read(&cache_id)?;
                match (previous.phase,previous.location) {
                    (Phase::Cached { .. },Location::RepositoryCache {authority,..})=>authority,
                    (Phase::Removed { .. },_) if !cache_path.exists()=>CacheAuthority::ExclusiveAllocation,
                    (Phase::Removed { .. },_)=>CacheAuthority::LegacyDiscovery,
                    _=>return Err("repository cache retirement is still pending".into()),
                }
            } else if cache_path.exists() {CacheAuthority::LegacyDiscovery} else {CacheAuthority::ExclusiveAllocation};
            let cache_class = Class::Base;
            let cache_record = Resource { version: 1, id: cache_id, location: Location::RepositoryCache { root: cache_path, authority },
                phase: Phase::Cached { last_used_at: now_ms() }, observed_bytes: 0, checked_at: 0, retry_at: 0, error: None,
                last_activity_at: 0, retained_value: None, adopted_from: None, reset_at: None, reset_reason: None, task_lineage: None,
                class: Some(cache_class), quota_bytes: Some(cache_class.quota_bytes()), disposal_deadline: None };
            // A partially retired cache must finish its old deletion before it
            // can be re-created. Never overwrite a removal intent.
            if self.contains(&cache_record.id) && !matches!(self.read(&cache_record.id)?.phase, Phase::Cached { .. } | Phase::Removed { .. }) {
                return Err("repository cache retirement is still pending".into());
            }
            self.save(&cache_record)?;
            let cache = ensure_repo_clone(&self.cfg.workdir, repo).map_err(|e| e.detail().to_string())?;
            // Unique per claim: an old finalizer can never remove a newer run's
            // directory or branch. Each claim starts at the repository default.
            git(&cache, &["worktree", "add", "--detach", work.to_str().ok_or("workspace path is not UTF-8")?, "origin/HEAD"])?;
            Some(work.clone())
        } else { None };
        Ok(Allocation { root, work, checkout, adopted: None, id, owner: self.clone(), _lock: lock })
    }
    /// BR#14525 — adopt a prior generation's surviving worktree for this task:
    /// same task, different (stopped) session, worktree-backed, released
    /// through the quiescence gate, and active within the affinity TTL. The
    /// most recently active candidate wins. Under the record locks the phase
    /// is re-verified (the atomic adopt-after-quiesce fence: a concurrent
    /// adopter or reconcile re-read loses), the ownership flips to this
    /// ticket's reservation, and the record re-keys onto this ticket's
    /// identity while the directory stays put. Returns the adopted allocation
    /// with an inherited-state summary for the dispatch prompt, or None when
    /// no candidate qualifies (fresh start — affinity is a preference).
    fn adopt(&self, ticket: &Ticket) -> Result<Option<Allocation>, String> {
        let now = now_ms();
        let ttl = worktree_ttl().as_millis() as u64;
        let candidate = self.records()?.into_iter().filter(|record| {
            let Location::Managed { root } = &record.location else { return false };
            let Phase::Released { owner } = &record.phase else { return false };
            let prior = owner.ticket();
            if prior.task_id != ticket.task_id || prior.session == ticket.session { return false; }
            if record.last_activity_at == 0 || now.saturating_sub(record.last_activity_at) > ttl { return false; }
            root.join("work/.git").exists()
        }).max_by_key(|record| record.last_activity_at);
        let Some(prior) = candidate else { return Ok(None) };
        let old_id = prior.id.clone();
        let new_id = journal::stable_key(&[&ticket.task_id, &ticket.session]);
        // Old-then-new acquisition order (the only multi-record lock this path
        // takes; reconcile and retire paths hold one record lock at a time, and
        // a same-ticket race re-reads the phase under the old lock).
        let Some(_old_lock) = self.lock(&old_id)? else { return Ok(None) };
        let Some(new_lock) = self.lock(&new_id)? else { return Ok(None) };
        let mut record = self.read(&old_id)?;
        // Re-verified under the locks: only a still-Released record adopts.
        if !matches!(record.phase, Phase::Released { .. }) { return Ok(None); }
        let work = record.location.work();
        let inherited = self.assess_inherited(&work)?;
        // The pre-adoption record is archived as the adoption receipt; the
        // live ledger keeps exactly one record for this allocation.
        let receipt = serde_json::to_vec(&Resource { phase: Phase::Removed { reclaimed_bytes: 0, at: now }, adopted_from: None, ..record.clone() }).map_err(|e| e.to_string())?;
        record.id = new_id.clone();
        record.adopted_from = Some(old_id.clone());
        record.phase = Phase::InUse { owner: Ownership::Reservation { ticket: ticket.clone() } };
        record.last_activity_at = now;
        // BR#24611 §5.1 — the adopted generation re-stamps its own disposal
        // deadline: the per-record TTL starts at the re-key, not at the
        // prior generation's release.
        record.disposal_deadline = Some(now.saturating_add(worktree_ttl().as_millis() as u64));
        record.retained_value = None;
        record.error = None;
        record.retry_at = 0;
        self.save(&record)?;
        journal::write_file(&self.archive_file(&old_id), &receipt)?;
        match fs::remove_file(self.file(&old_id)) { Ok(()) => {}, Err(e) if e.kind() == io::ErrorKind::NotFound => {}, Err(e) => return Err(e.to_string()) }
        #[cfg(unix)] fs::File::open(&self.ledger).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
        // BR#25199 — the adopted workspace leaves this function with the
        // ephemeral class in place, exactly like allocation: exit-time
        // disposal (BR#24611 §5.2) removes tmp/ and logs/ from a Released
        // record while the prior re-key checked only work/.git, so every
        // repeat-card generation adopted a workspace whose logs/ was gone
        // and the 1s status publisher's first output.jsonl write died
        // ENOENT (status_io_failed → acp_startup_interrupt — the churn
        // storm). work/ already exists (the candidate check proves the
        // worktree link); the tool caches re-create themselves on first use.
        for path in ["tmp", "logs"] { fs::create_dir_all(record.location.root().join(path)).map_err(|e| e.to_string())?; }
        Ok(Some(Allocation { root: record.location.root().to_path_buf(), work: work.clone(), checkout: Some(work), adopted: Some(inherited), id: new_id, owner: self.clone(), _lock: new_lock }))
    }
    /// BR#14525 resume protocol (point 5) — first-hand assessment of an
    /// inherited worktree: dirty state and whether HEAD carries local commits
    /// the published branches do not contain. Local remote-tracking refs only
    /// (no network): a stale tracking ref can only over-report publication,
    /// which errs toward reclaiming a genuinely-published done tree, never
    /// toward destroying WIP.
    fn assess_inherited(&self, work: &Path) -> Result<String, String> {
        let status = git(work, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?;
        let lines: Vec<&str> = status.lines().collect();
        let dirty = lines.len();
        let published = if dirty > 0 { true } else {
            git(work, &["for-each-ref", "--format=%(objectname)", "--contains", "HEAD", "refs/remotes/origin"])?.lines().count() > 0
        };
        let head = git(work, &["rev-parse", "--short", "HEAD"])?;
        Ok(format!("HEAD {head}, {dirty} uncommitted entr{}, local commits {}published; assess with git status + compile smoke and record the finding on the card before building",
            if dirty == 1 { "y" } else { "ies" }, if published { "" } else { "UN" }))
    }
    pub fn release(&self, receipt: &lifecycle::Released) -> Result<(), String> {
        let owner = receipt.owner();
        let id = journal::stable_key(&[&owner.ticket().task_id, &owner.ticket().session]);
        if !self.file(&id).exists() { return Ok(()); } // pre-owner legacy record
        let _lock = self.lock(&id)?.ok_or("workspace preparation still owns its lock")?;
        let mut record = self.read(&id)?;
        match &record.phase {
            Phase::InUse { owner: expected } if expected == owner => {
                record.phase = Phase::Released { owner: owner.clone() }; record.retry_at = 0;
                // BR#14525 — the affinity/retention TTL starts at release.
                record.last_activity_at = now_ms();
                // BR#22672 — remember whose work this was past the Released
                // phase: the ladder's value-fence gate and the discard
                // receipt both need the task lineage after the owner is gone.
                record.task_lineage = Some(owner.ticket().clone());
                // BR#24611 §5.2 — the release receipt IS the disposal event.
                // The per-record deadline stamps from the ONE exit-time
                // task-liveness decision (task status is fresh at exit),
                // then the phase flip + stamp land durably before anything
                // else runs.
                let verdict = self.stamp_exit_retention(&mut record);
                self.save(&record)?;
                // The release effect is durable above; the disposal
                // obligations run best-effort — a fault is recorded on the
                // record for the ladder (the orphan sweeper) to heal, and
                // never unwinds the release itself.
                if let Err(error) = self.event_disposal(&mut record, Some(&verdict)) {
                    crate::logging::emit("dispatch", "workspace", &format!("event disposal fault for {id}; ladder heals: {error}"));
                    record.error = Some(format!("event disposal (BR#24611 §5.2): {error}"));
                    record.retry_at = now_ms().saturating_add(30_000);
                    self.save(&record)?;
                }
                Ok(())
            },
            Phase::InUse { .. } => Err("workspace release does not match its exact owner".into()),
            _ => Ok(()), // durable retirement is idempotent
        }
    }
    /// BR#24611 §5.2 — the ONE exit-time task-liveness decision, run while
    /// the task status is provably fresh (the same exchange that delivered
    /// the release receipt just spoke to the hub). The verdict stamps the
    /// source_wip record's per-record disposal deadline:
    /// - gone (task closed, or a newer session's claim — the supersede
    ///   case): now+grace, so the ladder exits the stale tree without
    ///   holding a full adoption TTL for provably stale value;
    /// - adoptable (open, routable back to this host): now+TTL, the full
    ///   adoptable window the ladder's Hold arm parks on — no hub query
    ///   per pass while the window lives;
    /// - unknown (hub unreachable): the allocation stamp stands unchanged —
    ///   the conservative full window; never a licence to destroy.
    /// BR#25360 — the verdict is also RETURNED: it is the verdict landing
    /// the evidence retention is bound to (a gone task retires its older
    /// evidence captures at the same exit, `event_disposal`).
    fn stamp_exit_retention(&self, record: &mut Resource) -> TaskLiveness {
        match self.task_liveness(record) {
            TaskLiveness::Gone { reason } => {
                record.disposal_deadline = Some(now_ms().saturating_add(disposal_grace().as_millis() as u64));
                record.retained_value = Some(format!("exit retention (BR#24611 §5.2): task liveness gone at exit ({reason}); supersede grace stamped"));
                TaskLiveness::Gone { reason }
            },
            TaskLiveness::Adoptable { status } => {
                record.disposal_deadline = Some(now_ms().saturating_add(worktree_ttl().as_millis() as u64));
                record.retained_value = Some(format!("exit retention (BR#24611 §5.2): task open ({status}); adoptable window stamped"));
                TaskLiveness::Adoptable { status }
            },
            TaskLiveness::Unknown { error } => {
                record.retained_value = Some(format!("exit retention (BR#24611 §5.2): task liveness unavailable ({error}); conservative window holds"));
                TaskLiveness::Unknown { error }
            },
        }
    }
    /// BR#24611 §5.2 — the event-driven disposal obligations, bound to the
    /// release receipt instead of the ladder's pass visit: (1) extract the
    /// bounded evidence, then (2) dispose the ephemeral+cache classes. The
    /// source_wip boundary (the worktree itself) is NOT touched here — its
    /// retention is the stamped deadline's contract, exited by the ladder
    /// through the recorded discard. Fences: the release receipt already
    /// proves the writer stopped (the live-writer fence), so the class
    /// retirement runs exactly like the Hold arm's — journalled child
    /// records through the same state machine, no additional fences.
    /// BR#25360 — `verdict` carries the exit-time task-liveness decision
    /// when the caller has one (the release event): a GONE verdict is the
    /// verdict LANDING, and it retires the task's older evidence captures
    /// right here (the fresh capture of the terminal attempt stays). The
    /// ladder's orphan path passes `None` — it must not add hub exchanges,
    /// and the sweep's latest-N + TTL backstops still bound its evidence.
    fn event_disposal(&self, record: &mut Resource, verdict: Option<&TaskLiveness>) -> Result<(), String> {
        self.ensure_exit_evidence(record)?;
        // BR#25360 — verdict-lifecycle retention. Compaction faults are
        // soft here (logged; the sweep re-converges every interval): the
        // release is already durable and the payload is working material,
        // never a reason to mark the record errored.
        if let Some(TaskLiveness::Gone { reason }) = verdict {
            if let Err(error) = self.compact_task_evidence(&record.id, record.task_lineage.as_ref().map(|ticket| ticket.task_id.as_str())) {
                crate::logging::emit("dispatch", "workspace", &format!("evidence compaction (BR#25360) deferred to the sweep for {}: {error} (verdict: {reason})", record.id));
            }
        }
        // The reader fence is the SAME one the ladder's arms run: an open
        // descriptor under the root (a tail on the log, a straggler shell)
        // vetoes the class disposal — the fault is recorded and the ladder
        // heals it on a later pass, never a torn file under a live reader.
        // Extraction above is read-only and runs before the fence: readers
        // of a file never cost us its evidence.
        legacy::no_readers(record.location.root(), self.reader_authority(record)?)?;
        let mut paths = Vec::new();
        repositories(&record.location.work(), &mut paths)?;
        self.retire_disposable_children(record, &paths)?;
        Ok(())
    }
    fn evidence_dir(&self, id: &str) -> PathBuf { self.ledger.join("evidence").join(id) }
    fn evidence_manifest(&self, id: &str) -> PathBuf { self.evidence_dir(id).join("manifest.json") }
    /// BR#25360 — the shared content-addressed evidence store: blobs keyed
    /// by SHA-256, sharded by their first byte, hardlinked into each
    /// capture's payload tree. The near-identical `layers/` binaries the
    /// host measured (the same 62MiB libduckdb.so per capture) cost their
    /// bytes ONCE here; every further capture pays a hash read plus a
    /// hardlink — KB-scale metadata, not 37MiB of bytes. Deletion needs no
    /// separate refcount: payload trees hold links, and a sweep removes
    /// blobs whose link count fell back to 1 past the grace window.
    fn evidence_store(&self) -> PathBuf { self.ledger.join("evidence-store") }
    /// BR#24611 §5.3 — the extraction proof, BY CONTENT (the same law as
    /// `reset_proof`): a manifest whose `resource_id` matches the record.
    /// The manifest is written atomically LAST, so its presence proves the
    /// payload extraction completed — a crash mid-extraction leaves no
    /// manifest and the next event or ladder pass re-extracts.
    fn evidence_proof(&self, record: &Resource) -> bool {
        fs::read(self.evidence_manifest(&record.id)).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|manifest| manifest["resource_id"] == record.id.as_str())
    }
    /// BR#24611 §5.3 — EXTRACT at exit: a bounded, byte-capped copy of the
    /// unique ignored inputs and the run's logs/output.jsonl into the
    /// journal evidence store (the journal is the sink; git stays vetoed,
    /// BR#22656), carrying the BR#22672 discard-receipt inventory as its
    /// attribution. Idempotent by the manifest proof. The cap is the
    /// evidence class quota (256 MiB); the WHOLE-FILE law holds — a file
    /// that does not fit the remaining budget is never partially copied,
    /// and every refusal is recorded in the manifest (never silent).
    fn ensure_exit_evidence(&self, record: &Resource) -> Result<(), String> {
        if self.evidence_proof(record) { return Ok(()); }
        let cap = Class::Evidence.quota_bytes();
        let mut budget = cap;
        let mut report = Extraction::default();
        let work = record.location.work();
        let payload = self.evidence_dir(&record.id).join("payload");
        let store = self.evidence_store();
        // Sources: unique ignored inputs per repository …
        let mut repositories_list = Vec::new();
        repositories(&work, &mut repositories_list)?;
        for (index, repository) in repositories_list.iter().enumerate() {
            let ignored = git(repository, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"])?;
            for entry in ignored.split('\0') {
                if entry.is_empty() || entry == "." || entry == ".." { continue; }
                let entry = entry.trim_end_matches('/');
                if disposable(entry.rsplit('/').next().unwrap_or("")) { continue; } // cache by class, never evidence
                if entry.split('/').any(|part| part.is_empty() || part == "..") { continue; } // never escape the repo layout
                Self::copy_evidence_entry(&repository.join(entry), &payload.join(format!("repo-{index}")).join(entry), &mut budget, &mut report, &store)?;
            }
        }
        // … and the run's output log (the ephemeral class below dies with it).
        let output = record.location.root().join("logs/output.jsonl");
        if output.is_file() {
            Self::copy_evidence_entry(&output, &payload.join("logs").join("output.jsonl"), &mut budget, &mut report, &store)?;
        }
        // The manifest rides the BR#22672 discard-receipt inventory (one
        // inventory authority): HEADs, subjects, dirty lists, refs, stash,
        // ignored-evidence attribution. Written atomically last.
        let receipt = self.discard_receipt(record)?;
        let manifest = json!({
            "resource_id": record.id,
            "task": receipt.task,
            "session": receipt.session,
            "at": now_ms(),
            "cap_bytes": cap,
            "copied_bytes": report.copied_bytes,
            "entries_count": report.entries,
            "truncated": report.truncated,
            "truncated_entries": report.truncated_entries,
            "dedup_bytes": report.dedup_bytes,
            "dedup_hits": report.dedup_hits,
            "inventory": serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
        });
        journal::write_file(&self.evidence_manifest(&record.id), &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?)?;
        Ok(())
    }
    /// One bounded whole-file copy. Refusals (over the remaining budget)
    /// are recorded, never partial: the cap law is about the copy decision,
    /// and a truncated store must never hold a torn file.
    ///
    /// BR#25360 — the copy is CONTENT-ADDRESSED through the shared store:
    /// hash the source, link the store blob into the payload tree. The first
    /// capture of a given content pays one store write; every later capture
    /// of identical content pays a hash read plus a hardlink (the measured
    /// leak was the same 62MiB layer binary re-copied per capture). A store
    /// write or hardlink that cannot land (storage full, GC race, a
    /// filesystem without hardlinks) falls back to a plain copy — evidence
    /// correctness never depends on the store, and the refusal/hit is
    /// recorded in the report either way.
    fn copy_evidence_entry(source: &Path, target: &Path, budget: &mut u64, report: &mut Extraction, store: &Path) -> Result<(), String> {
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), // vanished mid-listing
            Err(e) => return Err(e.to_string()),
        };
        if metadata.file_type().is_symlink() { return Ok(()); } // never follow out of the tree
        if metadata.is_dir() {
            // `--directory` lists wholly-ignored dirs as `name/`: copy the
            // tree file-by-file under the same budget and whole-file law.
            for entry in fs::read_dir(source).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?.path();
                let name = entry.file_name().ok_or("evidence entry without a name")?.to_string_lossy().into_owned();
                Self::copy_evidence_entry(&entry, &target.join(name), budget, report, store)?;
            }
            return Ok(());
        }
        let length = metadata.len();
        if length > *budget {
            report.truncated = true;
            if report.truncated_entries.len() < 50 { report.truncated_entries.push(source.to_string_lossy().into_owned()); }
            return Ok(());
        }
        if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        let dedup_hit = match Self::store_blob(source, length, store) {
            Ok((blob, freshly_written)) => {
                // A dedup HIT is content served by an existing blob; a fresh
                // store write paid the bytes once and is not a hit.
                let hit = freshly_written.is_none();
                if fs::hard_link(&blob, target).is_err() {
                    // Link refused (cross-device is impossible inside one
                    // ledger; GC raced the blob away; exotic filesystem):
                    // fall back to the blob if it is there, else the source.
                    let linked_from = if blob.is_file() { blob.clone() } else { source.to_path_buf() };
                    fs::copy(&linked_from, target).map_err(|e| e.to_string())?;
                }
                hit
            },
            Err(refusal) => {
                // The store cannot serve this entry (hash/write fault — the
                // storage-full class): record the refusal and copy plainly,
                // never partial, never silent.
                if report.truncated_entries.len() < 50 { report.truncated_entries.push(format!("{} ({refusal})", source.display())); }
                fs::copy(source, target).map_err(|e| e.to_string())?;
                false
            },
        };
        *budget = budget.saturating_sub(length);
        report.copied_bytes = report.copied_bytes.saturating_add(length);
        report.entries += 1;
        if dedup_hit { report.dedup_bytes = report.dedup_bytes.saturating_add(length); report.dedup_hits += 1; }
        Ok(())
    }
    /// BR#25360 — resolve (or publish) the store blob for a source file's
    /// content. `Ok((blob, None))` = dedup hit (the blob already existed, no
    /// new bytes); `Ok((blob, Some(())))` = a fresh store write paid the
    /// bytes this once; `Err(refusal)` = the store cannot serve this entry.
    /// The publish is atomic (temp inside the shard dir + rename), so a
    /// concurrent capture either sees the complete blob or publishes its own
    /// identical one — rename over an existing blob is a no-op win, and a
    /// lost publish race still leaves SOME complete blob at the key.
    fn store_blob(source: &Path, length: u64, store: &Path) -> Result<(PathBuf, Option<()>), String> {
        let hash = Self::sha256_hex(source)?;
        let shard = store.join(&hash[..2]);
        let blob = shard.join(&hash);
        if blob.is_file() { return Ok((blob, None)); }
        fs::create_dir_all(&shard).map_err(|e| e.to_string())?;
        let tmp = shard.join(format!(".tmp-{}-{}", std::process::id(), journal::stable_key(&[&hash, &length.to_string()])));
        let copied = fs::copy(source, &tmp).map_err(|e| e.to_string())?;
        if copied != length {
            let _ = fs::remove_file(&tmp);
            return Err(format!("store copy shortened: {copied} of {length}"));
        }
        let published = fs::rename(&tmp, &blob);
        if published.is_err() {
            // Either the blob appeared concurrently (use it) or the rename
            // failed for real — either way discard the temp and re-check.
            let _ = fs::remove_file(&tmp);
            if blob.is_file() { return Ok((blob, None)); }
            return Err(format!("store publish failed: {}", published.unwrap_err()));
        }
        Ok((blob, Some(())))
    }
    /// BR#25360 — streaming SHA-256 of a file, hex-encoded. Content identity
    /// for the evidence store (not a security boundary): the same
    /// hand-rolled-primitive convention as the journal's stable_key, with
    /// the standard known-answer vectors proved in the tests.
    fn sha256_hex(path: &Path) -> Result<String, String> {
        use std::io::Read;
        let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut state = Sha256::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut chunk).map_err(|e| e.to_string())?;
            if read == 0 { break; }
            state.update(&chunk[..read]);
        }
        Ok(state.finish_hex())
    }
    /// BR#25360 — verdict-linked compaction: retire every OTHER capture of
    /// this task. Bound to the exit-time GONE verdict (task closed, or
    /// superseded by a newer claim — the bounce case): the hub audit stream
    /// + the manifests are the durable record, so the superseded attempts'
    /// payloads have no future reader. `keep_id` (the fresh capture that
    /// just landed) always survives this call.
    fn compact_task_evidence(&self, keep_id: &str, task: Option<&str>) -> Result<(), String> {
        let Some(task) = task else { return Ok(()) };
        let dir = self.ledger.join("evidence");
        let entries = match fs::read_dir(&dir) { Ok(entries) => entries, Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), Err(e) => return Err(e.to_string()) };
        let mut faults = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let Some(id) = path.file_name().and_then(|name| name.to_str()) else { continue };
            if id == keep_id { continue; }
            let manifest = match fs::read(self.evidence_manifest(id)) { Ok(bytes) => bytes, Err(_) => continue };
            let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&manifest) else { continue }; // corrupt manifest: never fenced by this path alone
            if manifest["task"].as_str() != Some(task) { continue; }
            if manifest.get("compacted_at").is_some_and(|at| at.is_u64()) { continue; } // already compacted
            if let Err(error) = self.compact_evidence_payload(id) { faults.push(format!("{id}: {error}")); }
        }
        if faults.is_empty() { Ok(()) } else { Err(faults.join("; ")) }
    }
    /// BR#25360 — the per-pass evidence sweep (cadence-gated): the local
    /// retention authorities over `ledger/evidence/`. Per-capture faults
    /// demote to sweep faults (BR#24197 law): one unreadable capture never
    /// aborts the sweep that converges every other one.
    fn maybe_compact_evidence(&self) {
        let now = now_ms();
        let last = self.evidence_swept_at.load(std::sync::atomic::Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < EVIDENCE_SWEEP_INTERVAL.as_millis() as u64 { return; }
        self.evidence_swept_at.store(now, std::sync::atomic::Ordering::Relaxed);
        if let Err(error) = self.compact_evidence() {
            crate::logging::emit("dispatch", "workspace", &format!("evidence compaction sweep fault (BR#25360); retried next interval: {error}"));
        }
    }
    fn compact_evidence(&self) -> Result<(), String> {
        let dir = self.ledger.join("evidence");
        let entries = match fs::read_dir(&dir) { Ok(entries) => entries, Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), Err(e) => return Err(e.to_string()) };
        // One pass over the manifests: per-task, newest first.
        let mut captures: Vec<(String, String, u64)> = Vec::new(); // (id, task, at)
        let mut orphans = Vec::new();
        let mut faults = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let Some(id) = path.file_name().and_then(|name| name.to_str().map(str::to_owned)) else { continue };
            match fs::read(self.evidence_manifest(&id)) {
                Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(manifest) => captures.push((id, manifest["task"].as_str().unwrap_or("").to_owned(), manifest["at"].as_u64().unwrap_or(0))),
                    Err(_) => faults.push(format!("{id}: manifest unreadable; capture left untouched")),
                },
                Err(_) => {
                    // No manifest = a capture that died mid-copy (the
                    // manifest lands atomically last), or a legacy dir
                    // predating manifests. Above the capture grace it is an
                    // orphan above every retention bound: removed whole.
                    match fs::symlink_metadata(&path) {
                        Ok(metadata) => {
                            let age = std::time::SystemTime::now().duration_since(metadata.modified().unwrap_or(std::time::UNIX_EPOCH)).unwrap_or_default();
                            if age > EVIDENCE_CAPTURE_GRACE { orphans.push(path); }
                        },
                        Err(_) => {},
                    }
                },
            }
        }
        // The retention decision per task: newest EVIDENCE_KEEP_PER_TASK
        // survive; everything older compacts. The TTL is the independent
        // backstop (a capture past it compacts regardless of its rank), so
        // even a pathological single-task burst converges to the bound.
        let keep = evidence_keep_per_task();
        let ttl_deadline = now_ms().saturating_sub(evidence_payload_ttl().as_millis() as u64);
        captures.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
        let mut compact = std::collections::HashSet::new();
        let mut per_task_rank: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (id, task, at) in &captures {
            let rank = per_task_rank.entry(task.clone()).or_insert(0);
            *rank += 1;
            if *rank > keep || *at < ttl_deadline { compact.insert(id.clone()); }
        }
        for id in &compact {
            if let Err(error) = self.compact_evidence_payload(id) { faults.push(format!("{id}: {error}")); }
        }
        for path in orphans {
            if let Err(error) = fs::remove_dir_all(&path) {
                if error.kind() != io::ErrorKind::NotFound { faults.push(format!("{}: orphan capture: {}", path.display(), error)); }
            } else {
                crate::logging::emit("dispatch", "workspace", &format!("removed orphaned evidence capture (BR#25360): {}", path.display()));
            }
        }
        self.gc_evidence_store();
        if faults.is_empty() { Ok(()) } else { Err(faults.join("; ")) }
    }
    /// Compact ONE capture: the payload goes first (the expensive bytes),
    /// the `compacted_at` stamp lands atomically afterwards — a crash
    /// between the two leaves the payload gone and the manifest unstamped,
    /// and the next sweep finishes it (payload removal is idempotent). The
    /// manifest itself (KB) always survives: it is the durable record.
    fn compact_evidence_payload(&self, id: &str) -> Result<(), String> {
        let manifest_path = self.evidence_manifest(id);
        let bytes = fs::read(&manifest_path).map_err(|e| e.to_string())?;
        let mut manifest: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let payload = self.evidence_dir(id).join("payload");
        match fs::remove_dir_all(&payload) {
            Ok(()) => {},
            Err(e) if e.kind() == io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.to_string()),
        }
        manifest["compacted_at"] = json!(now_ms());
        journal::write_file(&manifest_path, &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?)
    }
    /// The store's refcount is the filesystem link count: payload trees
    /// hold hardlinks, and a blob back down to nlink==1 is referenced by no
    /// capture. Past the grace window (a concurrent capture may be between
    /// hash and hardlink) it is unlinkable. Stale `.tmp-*` publishes die
    /// here too — a crash mid-publish must not accumulate temp copies.
    fn gc_evidence_store(&self) {
        let store = self.evidence_store();
        let Ok(shards) = fs::read_dir(&store) else { return };
        let grace_ago = std::time::SystemTime::now() - EVIDENCE_STORE_GC_GRACE;
        for shard in shards.flatten() {
            let Ok(blobs) = fs::read_dir(shard.path()) else { continue };
            for blob in blobs.flatten() {
                let path = blob.path();
                let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
                if !metadata.is_file() { continue; }
                let stale = metadata.modified().map(|modified| modified < grace_ago).unwrap_or(false);
                if !stale { continue; }
                let unlinkable = path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(".tmp-"))
                    || std::os::unix::fs::MetadataExt::nlink(&metadata) <= 1;
                if unlinkable { let _ = fs::remove_file(&path); }
            }
        }
    }
    pub fn output_path(&self, ticket: &Ticket) -> Result<Option<PathBuf>, String> {
        let id = journal::stable_key(&[&ticket.task_id, &ticket.session]);
        if !self.contains(&id) { return Ok(None); }
        let record = self.read(&id)?;
        if !matches!(&record.phase, Phase::InUse { owner } if owner.ticket() == ticket) { return Err("workspace no longer owns worker output".into()); }
        Ok(Some(record.location.root().join("logs/output.jsonl")))
    }
    fn recover_release(&self, owner: &Ownership) -> Result<(), String> {
        // An immutable original-fence ACK covers this unique old allocation
        // even when the task has already started a newer execution elsewhere.
        if matches!(owner, Ownership::Attempt { .. }) && gateway_pipeline::workspace_release_receipt(&self.cfg, owner)?.is_some() { return Ok(()); }
        let ticket = owner.ticket();
        let state = execution_request(&self.cfg, &ticket.task_id, &ticket.session, &format!("workspace-inspect-{}", now_ms()), json!({"kind":"inspect"}))?;
        if state["operations"].as_array().is_none_or(|ops| ops.iter().any(|op| matches!(op["state"].as_str(), Some("prepared" | "outcome_unknown")))) { return Err("workspace has unresolved external-operation evidence".into()); }
        match owner {
            Ownership::Reservation { .. } => {
                let card = mcp_call(&self.cfg, &mut 0, "get_artefact", json!({"id":ticket.task_id}))?;
                lifecycle::Released::reservation_reconciled(owner, &card)?;
                // Reservation alone never proves no process. Any launch intent
                // for this ticket retains the allocation until exact delivery.
                let launches = gateway_pipeline::workspace_launch_exists(&self.cfg, ticket)?;
                if launches { return Err("workspace launch intent still needs exact writer reconciliation".into()); }
            },
            Ownership::Attempt { host, generation, attempt_id, .. } => {
                let a = &state["attempt"];
                if a["host"] != *host || a["session"] != ticket.session || a["generation"] != *generation || a["attempt_id"] != *attempt_id || a["phase"] != "quiesced" {
                    return Err("workspace retains unconfirmed execution; expiry is not writer proof".into());
                }
            },
        }
        Ok(())
    }
    /// One bounded fair pass; busy/held tickets only exclude their own paths.
    /// This is called by the gateway during both normal work and update drain.
    pub fn reconcile(&self, protected: &[Ticket]) -> Result<Status, String> {
        // BR#24029 — a full volume must never kill the pass BEFORE the
        // ladder: legacy adoption's lock/save writes ENOSPC exactly when
        // reclamation is most urgent, and the `?` here is what left the
        // Nov-30 wedge with a dead loop (status.json frozen at 09:51Z, the
        // 16MiB reserve undrawn for 3.4h). Adoption is idempotent and
        // re-runs on the next pass; the ladder below is the thing that
        // frees the bytes adoption is starving for.
        if let Err(error) = legacy::adopt(self) {
            if !journal::is_storage_full(&error) { return Err(error); }
        }
        // BR#25360 — the evidence compaction sweep rides the pass (gated to
        // its own interval, never the 30s cadence): verdict-lifecycle
        // retention already ran at the release event; this backstops the
        // ladder-orphan captures with latest-N-per-task + TTL, clears
        // crash-orphaned partial captures, and GCs the content store. The
        // sweep frees the bytes the ladder's budget leg starves for, and a
        // sweep fault never aborts the pass.
        self.maybe_compact_evidence();
        // BR#24197 — the listing is fault-tolerant per record: one unreadable
        // record (truncated/foreign file, permission fault) is demoted to a
        // pass fault and skipped; the pass reconciles every OTHER record. The
        // strict `records()` abort here was the Dec-1 "dead again" class: the
        // abort killed the pass AND (same corrupt file) the sampler, so both
        // status writers died, the proof aged out and dispatch fenced while
        // every visitable record sat untouched.
        let (mut records, listing_faults) = self.records_with_faults()?;
        {
            let mut cell = self.pending_faults.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            cell.clear();
            cell.extend(listing_faults.iter().cloned());
            let mut progress_cell = self.pending_progress.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *progress_cell = None;
        }
        // BR#22634 — the fair LRU keys on CHECKED age, and a never-visited
        // record has no age: checked_at=0 sorted FIRST, so live dispatch's
        // fresh turnover (measured on the gateway: ~22 new records/hour vs
        // a ~4-record visit budget per pass) permanently occupied the queue
        // head and the 1,600-record aged backlog was unreachable at fair
        // pace — the pile could only ever drain at the ENOSPC brink. A
        // record with no visit history is NEWEST, not oldest: its first
        // visit assesses retention (a within-TTL hold is the default
        // anyway — no visit is the safe state), while the aged, actionable
        // backlog gets the visit budget. The pressure LRU and slot below
        // are unchanged.
        records.sort_by_key(|r| (if r.checked_at == 0 { u64::MAX } else { r.checked_at }, std::cmp::Reverse(r.observed_bytes), r.id.clone()));
        if self.status().is_ok_and(|status| matches!(status.admission, Admission::Held { .. })) {
            // Keep the normal fair pass, with one pressure slot for the
            // largest released allocation that can be checked now.
            let now = now_ms();
            if let Some((index, _)) = records.iter().enumerate()
                .filter(|(_, record)| record.observed_bytes > 0 && record.retry_at <= now
                    && matches!(&record.phase, Phase::Released { owner } if !protected.contains(owner.ticket())))
                .max_by_key(|(index, record)| (record.observed_bytes, std::cmp::Reverse(*index))) {
                records[..=index].rotate_right(1);
            }
        }
        let mut visited = 0;
        // BR#24197 — pass accounting for the end line and the closed crawl
        // stamp: removals that COMPLETED inside this pass (not Removed at
        // the re-read, Removed after `advance`) and the bytes they banked.
        // A pass that visits but never deletes is the marathon census
        // signature — the end line makes it legible first-hand.
        let pass_started = std::time::Instant::now();
        let mut deleted = 0usize;
        let mut reclaimed_this_pass = 0u64;
        // BR#24197 — the pass's own error verdict: advance failures re-arm
        // a 30s retry per record (by design — retain, never strand), but
        // the end line must say WHICH record erred and WHY. The CI flake
        // this closed printed only "deleted 0, 0 faults" while the record
        // carried a live error string nobody could see — a pass that
        // visits and errors is only first-hand diagnosable if the error
        // rides the bracket line.
        let mut pass_errors: Vec<(String, String)> = Vec::new();
        // BR#22634 — one record's failed journal save must not abort the
        // pass before `measure`: the status write is what re-proofs
        // admission and what surfaces the wedge to the hub. Observed live:
        // a full volume failed the FIRST record's save, `measure` never
        // ran, the status aged out and the sampler fenced dispatch on a
        // stale proof while every other visitable record went untouched.
        let mut save_failures = 0usize;
        let mut first_save_error: Option<String> = None;
        // BR#14716 — adaptive drain: under a held admission (pressure) the
        // fair BATCH=4 pass is a starvation generator — 684 pending records
        // at 4 per 30s pass is 8.5 hours to VISIT once, and any erroring
        // record re-arms a 30s retry, so a wedged hold never drains while
        // new ticks keep re-entering the same queue head. Under pressure the
        // pass widens (local FS ops are cheap; the 30s cadence stays) so the
        // ladder can actually clear in minutes.
        let batch = if self.status().is_ok_and(|status| matches!(status.admission, Admission::Held { .. })) { PRESSURE_BATCH } else { BATCH };
        // BR#14525 — pressure LRU visits DONE worktrees first: records already
        // carrying the retention value signal re-enter last, so pressure frees
        // published/finished trees before it even re-checks retained WIP (and
        // protected tickets — the currently dispatched task — are excluded
        // above regardless of order).
        if batch == PRESSURE_BATCH { records.sort_by_key(|record| record.retained_value.is_some()); }
        // BR#24197 — the pass is now VISIBLE: the crawl stamp goes into the
        // cell (measure folds the closed stamp into the final status) and
        // live into status.json (running=true) so `workspaces status` names
        // the in-flight pass instead of reading as a silent gap, plus one
        // first-hand begin line in the dispatch log.
        let mut progress = PassProgress { started_at: now_ms(), batch, visited: 0, skipped_faults: listing_faults.len(), updated_at: now_ms(), running: true, deleted: 0, reclaimed_bytes: 0, duration_ms: 0 };
        *self.pending_progress.lock().unwrap_or_else(|p| p.into_inner()) = Some(progress.clone());
        self.stamp_progress(&progress);
        crate::logging::emit("dispatch", "workspace", &format!("reconcile pass begin: {} record(s), batch {batch}, {} listing fault(s) skipped", records.len(), listing_faults.len()));
        for old in &records {
            if matches!(old.phase, Phase::Removed { .. }) || old.retry_at > now_ms() { continue; }
            let ticket = match &old.phase { Phase::InUse { owner } | Phase::Released { owner } | Phase::Preserving { owner, .. } => Some(owner.ticket()), _ => None };
            if ticket.is_some_and(|t| protected.contains(t)) { continue; }
            if visited >= batch { break; }
            // BR#24029 — a storage-full lock creation skips THIS record,
            // never the pass: acquire already drew the reserve; a record
            // that cannot be locked stays untouched for the next pass
            // while the rest of the batch proceeds toward the ladder.
            let locked = match self.lock(&old.id) {
                Ok(lock) => lock,
                Err(error) if journal::is_storage_full(&error) => continue,
                // BR#24197 — any other lock fault is a THIS-record fault, not
                // a pass abort: note it into the census, skip the record, the
                // rest of the batch proceeds.
                Err(error) => { progress.skipped_faults += 1; self.note_pass_fault(&old.id, format!("lock: {error}")); continue; }
            };
            let Some(_lock) = locked else { continue; };
            // BR#24197 — the record can change between listing and this
            // re-read under the lock (recycled pathname, manual edit, new
            // corruption); a single re-read fault used to abort the whole
            // pass mid-crawl — the second half of the Dec-1 abort class.
            let mut record = match self.read(&old.id) {
                Ok(record) => record,
                Err(error) => { progress.skipped_faults += 1; self.note_pass_fault(&old.id, format!("read under lock: {error}")); continue; }
            };
            visited += 1;
            // BR#24197 — pass accounting baseline: taken AFTER the re-read
            // under the lock (another writer may have removed the record
            // between listing and lock), BEFORE `advance` runs the ladder.
            let was_removed = matches!(record.phase, Phase::Removed { .. });
            // BR#24197 — live crawl stamp per visit: cheap (one small status
            // write) against the per-record du, and it is what makes a
            // minutes-long pass legible while it runs.
            progress.visited = visited;
            progress.updated_at = now_ms();
            *self.pending_progress.lock().unwrap_or_else(|p| p.into_inner()) = Some(progress.clone());
            self.stamp_progress(&progress);
            record.checked_at = now_ms();
            // BR#24611 §5.1 — defense-in-depth migration stamp: a record that
            // reached the visit still `None` (sweep demoted, crashed between
            // sweeps) stamps here; the pass's save below persists it.
            Self::migrate_ledger_v2(&mut record);
            let result = self.advance(&mut record);
            match result {
                Ok(()) => { record.error = None; record.retry_at = 0; },
                Err(error) => { record.error = Some(error.clone()); record.retry_at = now_ms() + 30_000; pass_errors.push((record.id.clone(), error)); },
            }
            // BR#24197 — a removal that COMPLETED inside this pass (not
            // Removed at the re-read, Removed now) is this pass's own
            // deleted/reclaimed evidence for the end line and the closed
            // crawl stamp.
            if !was_removed {
                if let Phase::Removed { reclaimed_bytes, .. } = &record.phase {
                    deleted += 1;
                    reclaimed_this_pass = reclaimed_this_pass.saturating_add(*reclaimed_bytes);
                }
            }
            if let Err(error) = self.save(&record) {
                save_failures += 1;
                if first_save_error.is_none() { first_save_error = Some(error) }
            }
            // BR#24029 — refill opportunistically mid-pass: the reserve is
            // one draw per full-volume write, so a batch that frees bytes
            // on record 1 must hand the reserve back before record 2's
            // lock/save, or one deletion per pass is all a wedged volume
            // ever gets (the draw path never tears a write — a failed draw
            // just errors exactly as before).
            self.refill_reserve();
        }
        // BR#24611 §5.1 — ledger v2 migration sweep: pre-ledger records
        // (class/quota/deadline `None`) stamp in place, so the existing
        // pile converges on its FIRST pass instead of at the ladder's
        // batched pace; the ladder's own visit stamp covers records it
        // crawls this pass. The sweep runs AFTER the ladder, never before:
        // a pre-ladder lock burns one-shot fault injections (FAIL_FIRST_OPEN
        // in the br24029 test class) and would steal the very skip the
        // ladder is supposed to record — lock faults belong to the ladder.
        // A migrated ledger makes the sweep a no-op filtered listing.
        self.migrate_sweep();
        // BR#24197 — close the crawl stamp; measure folds the closed stamp
        // into the final status it writes. The closed stamp carries the
        // pass's own verdict: duration, visited, deleted,
        // reclaimed-this-pass — a pass that crawls for minutes and deletes
        // nothing is the marathon-census signature, visible on the status
        // and in the end line below.
        progress.running = false;
        progress.updated_at = now_ms();
        progress.deleted = deleted;
        progress.reclaimed_bytes = reclaimed_this_pass;
        progress.duration_ms = u64::try_from(pass_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        *self.pending_progress.lock().unwrap_or_else(|p| p.into_inner()) = Some(progress.clone());
        let status = match self.measure() {
            Ok(status) => status,
            // BR#24197 — a begin line with no end line is the marathon/
            // aborted-pass gap signal; name it first-hand instead of
            // leaving the gap to be inferred (the gateway's floor-stall
            // alarm reads the same silence).
            Err(error) => {
                crate::logging::emit("dispatch", "workspace", &format!("reconcile pass ended without a census after {}s: {error}", pass_started.elapsed().as_secs()));
                return Err(error);
            }
        };
        // BR#24197 — the pass END line: duration, visited, deleted,
        // reclaimed-this-pass — the bracket pair for the begin line, so a
        // slow/healthy/wedged pass is legible from the dispatch log alone.
        // Advance errors ride the same bracket: the record keeps its error
        // and 30s retry, and the census already counts it errored through
        // the record itself (noting it into the pass-fault cell would
        // double-count the row — see the du-fault class above), so the END
        // line is the only first-hand "which record erred and why" the
        // pass itself emits. The CI flake this closed printed "deleted 0,
        // 0 fault(s) skipped" while a record carried a live error —
        // exactly this silence.
        let error_tail = if pass_errors.is_empty() { String::new() } else {
            let shown: Vec<String> = pass_errors.iter().take(3).map(|(id, error)| format!("{id}: {error}")).collect();
            let hidden = pass_errors.len() - shown.len();
            format!(", {} advance error(s): {}{}", pass_errors.len(), shown.join("; "), if hidden > 0 { format!(" (+{hidden} more)") } else { String::new() })
        };
        crate::logging::emit("dispatch", "workspace", &format!("reconcile pass end: {}s, visited {} of {} record(s), deleted {}, reclaimed-this-pass {} B, {} fault(s) skipped{error_tail}",
            pass_started.elapsed().as_secs(), progress.visited, records.len() + listing_faults.len(), deleted, reclaimed_this_pass, progress.skipped_faults));
        if let Some(error) = first_save_error {
            // The pass advanced and the status is fresh; the failure is
            // surfaced for retry exactly as before, but AFTER measure.
            return Err(format!("workspace pass advanced with {save_failures} journal save failure(s); first: {error}"));
        }
        Ok(status)
    }
    /// BR#24611 §5.1 — the TOTAL phase→obligation map. Every phase either
    /// carries an explicit retention `{reason, deadline}` or owes disposal —
    /// the match is compile-time exhaustive over `Phase` (no wildcard arm),
    /// so a phase added without declaring its obligation cannot build
    /// (closed-set law, AGENTS.md #8). Time-aware where the record carries
    /// the clock: a Released tree RETAINS inside its disposal deadline (the
    /// BR#14525 adoptable-value hold) and OWES disposal past it (the
    /// ladder's Yield/recorded-reset path then decides the exit — BR#22672
    /// task-liveness still governs every fence, the summary only counts).
    fn obligation(record: &Resource) -> Obligation {
        let ttl = worktree_ttl().as_millis() as u64;
        let next_visit = |record: &Resource| record.checked_at.saturating_add(INTERVAL.as_millis() as u64);
        match &record.phase {
            Phase::Cached { last_used_at } => Obligation::Retain {
                reason: "shared repository cache pool; LRU by last use (eviction checks external worktrees/branches)".into(),
                deadline: last_used_at.saturating_add(3_600_000) },
            Phase::InUse { owner } => Obligation::Retain {
                reason: format!("live execution owner ({}) inside a fenced allocation", match owner { Ownership::Attempt { attempt_id, .. } => attempt_id.clone(), Ownership::Reservation { .. } => "reservation".to_string() }),
                deadline: record.last_activity_at.saturating_add(ttl) },
            Phase::Released { .. } => {
                let deadline = record.disposal_deadline
                    .unwrap_or_else(|| record.last_activity_at.saturating_add(ttl));
                if now_ms() > deadline {
                    Obligation::Dispose { deadline }
                } else {
                    Obligation::Retain {
                        reason: "unpublished worktree value (BR#14525) inside the disposal deadline; adoptable by the next generation".into(),
                        deadline }
                }
            },
            Phase::LegacyUnproved => Obligation::Dispose { deadline: next_visit(record) },
            Phase::Preserving { .. } => Obligation::Dispose { deadline: next_visit(record) },
            Phase::Reclaimable { .. } => Obligation::Dispose { deadline: next_visit(record) },
            Phase::Removing { .. } => Obligation::Dispose { deadline: next_visit(record) },
            Phase::Deleting { .. } => Obligation::Dispose { deadline: next_visit(record) },
            Phase::Removed { .. } => Obligation::Retain {
                reason: "removal receipt archived; cold history never resurrects a claim".into(),
                deadline: u64::MAX },
        }
    }
    /// BR#24611 §5.1 — infer the class of a pre-ledger record from its
    /// Location and paths (the card's migration map for the existing live
    /// records): RepositoryCache → base; generated/disposable build output
    /// and cache-shaped paths (cache/*, target, node_modules, .kb-bundle,
    /// packages/cli/target) → cache; logs/output.jsonl → evidence;
    /// Managed/Legacy/AdoptedExecution work + checkout payload → source_wip.
    fn infer_class(record: &Resource) -> Class {
        let root = record.location.root();
        let markers: Vec<String> = root.components().filter_map(|component| component.as_os_str().to_str().map(str::to_owned)).collect();
        let cache_shaped = markers.iter().any(|marker| matches!(marker.as_str(), "target" | "node_modules" | ".kb-bundle" | "cache"));
        let evidence_shaped = root.file_name().is_some_and(|name| name == "output.jsonl")
            && root.parent().is_some_and(|parent| parent.file_name().is_some_and(|name| name == "logs"));
        match &record.location {
            Location::RepositoryCache { .. } => Class::Base,
            _ if evidence_shaped => Class::Evidence,
            _ if cache_shaped => Class::Cache,
            Location::GeneratedCache { .. } | Location::OwnedDisposable { .. } => Class::Cache,
            _ => Class::SourceWip,
        }
    }
    /// BR#24611 §5.1 — ledger v2 migration: stamp class/quota/deadline onto
    /// pre-ledger records (serde defaults leave them `None`). The deadline
    /// stamps from last_activity_at + worktree_ttl() per the card (a record
    /// with no activity history stamps from its first visit — epoch-anchored,
    /// i.e. immediately owed disposal, which is the truth for an unproved
    /// import). Idempotent; returns true when the record changed so the
    /// caller saves under its lock. The evidence-preserving adapter
    /// (AGENTS.md law 9) — after one converged sweep `None` never persists.
    fn migrate_ledger_v2(record: &mut Resource) -> bool {
        let mut changed = false;
        if record.class.is_none() {
            record.class = Some(Self::infer_class(record));
            record.quota_bytes = Some(record.class.unwrap().quota_bytes());
            changed = true;
        }
        if record.disposal_deadline.is_none() {
            let anchor = if record.last_activity_at == 0 { record.checked_at } else { record.last_activity_at };
            record.disposal_deadline = Some(anchor.saturating_add(worktree_ttl().as_millis() as u64));
            changed = true;
        }
        changed
    }
    /// BR#24611 §5.1 — the reconcile pass's migration sweep: stamp EVERY
    /// still-`None` record in place (bounded by the converged filter — a
    /// migrated ledger makes this a no-op listing), so the 5,707 live
    /// pre-ledger records converge on the first pass rather than waiting
    /// for their ladder visit. Per-record faults demote to pass faults
    /// (BR#24197 law): one unreadable record never aborts the sweep.
    fn migrate_sweep(&self) {
        let Ok((records, _)) = self.records_with_faults() else { return };
        for record in records {
            if record.class.is_some() && record.disposal_deadline.is_some() && record.quota_bytes.is_some() { continue; }
            let locked = match self.lock(&record.id) {
                Ok(lock) => lock,
                Err(error) => { self.note_pass_fault(&record.id, format!("ledger v2 migration lock: {error}")); continue; }
            };
            let Some(_lock) = locked else { continue };
            let mut current = match self.read(&record.id) {
                Ok(current) => current,
                Err(error) => { self.note_pass_fault(&record.id, format!("ledger v2 migration read: {error}")); continue; }
            };
            if Self::migrate_ledger_v2(&mut current) {
                if let Err(error) = self.save(&current) {
                    self.note_pass_fault(&record.id, format!("ledger v2 migration save: {error}"));
                }
            }
        }
    }
    fn advance(&self, record: &mut Resource) -> Result<(), String> {
        if matches!(record.phase,Phase::Removed { .. }) {return Ok(());}
        let original_is_owned = match &record.phase {
            Phase::Deleting { .. } => false,
            Phase::Removing { trash, .. } => !trash.exists(),
            _ => true,
        };
        if original_is_owned {
            let prefix = match &record.location { Location::Legacy { .. } | Location::AdoptedExecution { .. }=>Some("legacy"),Location::GeneratedCache { .. } | Location::OwnedDisposable { .. }=>Some("generated"),_=>None };
            if let Some(prefix)=prefix {
                if !record.location.root().exists() || legacy::allocation_id(prefix,record.location.root())?!=record.id {
                    // A recycled legacy pathname is a new allocation, imported
                    // under its new inode identity. Never use the old receipt.
                    record.phase=Phase::Removed {reclaimed_bytes:0,at:now_ms()};
                    return self.save(record);
                }
            }
            // BR#23913 — a vanished allocation is a COMPLETED removal, never
            // an error loop. Live receipts (2026-11-30): records 667b7d… and
            // 75073f7… churned "spawn failed: No such file or directory (os
            // error 2)" every 30s for hours — git() sets current_dir(path),
            // so the spawn ENOENTs the moment the tree is gone, and only the
            // legacy/generated recycle check above had a vanished-root exit.
            // Managed/RepositoryCache records re-entered the ladder forever,
            // inflating the pending census while zero physical bytes freed
            // (the bytes were already gone; the journal never caught up).
            // Nothing is left to fence, so the removal completes with the
            // bytes unaccounted — we did not perform this removal, and the
            // du-measure stays the authority. A record still InUse runs its
            // release bookkeeping first and completes on the next pass.
            if !record.location.root().exists() && !matches!(record.phase, Phase::InUse { .. }) {
                // BR#25342 — sweep this record's OWN removal trash before
                // completing: a crash between the trash rename and the
                // journalled transition (and the emergency delete-first
                // catch-up window below) leaves the tree's bytes in
                // `.bridge-reclaim-{id}` while the record still reads
                // pre-removal. The trash name embeds this record's id, so
                // the directory is ours alone to delete; without the sweep
                // the crash window strands the bytes forever — Removed{0}
                // with a full trash dir beside it — exactly the
                // stranded-ledger outcome the wedge fix must never produce.
                let trash = record.location.root().parent().map(|parent| parent.join(format!(".bridge-reclaim-{}", record.id)));
                let reclaimed = trash.filter(|path| path.exists())
                    .map(|path| { let bytes = disk_bytes(&path).unwrap_or(0); let _ = remove_tree(&path); bytes })
                    .unwrap_or(0);
                record.observed_bytes = 0;
                record.phase = Phase::Removed { reclaimed_bytes: reclaimed, at: now_ms() };
                return self.save(record);
            }
        }
        match record.phase.clone() {
            Phase::Cached { last_used_at } => {
                let pressure = self.status().is_ok_and(|s| matches!(s.admission, Admission::Held { .. }));
                if !pressure && now_ms().saturating_sub(last_used_at) < 3_600_000 { return Ok(()); }
                legacy::no_external_worktrees(record.location.root(), record.location.root())?;
                // A cache cannot discard an unrelated local branch, even if
                // its checked-out HEAD is remotely published.
                for head in git(record.location.root(), &["for-each-ref", "--format=%(objectname)", "refs/heads/"])?.lines() {
                    git(record.location.root(), &["merge-base", "--is-ancestor", head, "HEAD"])?;
                }
                record.phase = Phase::LegacyUnproved; self.save(record)?;
                legacy::prove(self, record)?;
            },
            Phase::InUse { owner } => { self.recover_release(&owner)?; let ticket = owner.ticket().clone(); record.phase = Phase::Released { owner }; record.last_activity_at = now_ms(); record.retained_value = None; record.task_lineage = Some(ticket);
                // BR#24611 §5.2 — this is the ORPHAN path (a record whose
                // finalize event was lost). The receipt recovered above is
                // the writer proof; the task's open/closed state is NOT
                // re-queried here — a ladder pass must not add hub exchanges
                // per visit. The conservative full window stamps from the
                // recovery moment; the fresh-verdict contract stays with the
                // event path's ONE query at the real exit. The class
                // disposal still runs, so an orphan converges like an
                // event-released record instead of waiting for a Hold arm.
                record.disposal_deadline = Some(now_ms().saturating_add(worktree_ttl().as_millis() as u64));
                self.save(record)?;
                self.event_disposal(record, None)?; },
            Phase::LegacyUnproved => { legacy::prove(self, record)?; },
            _ => {},
        }
        // BR#14525 — the explicit reclaim policy (was silent GC destroying
        // WIP — BR#14126 lost four generations this way). A released worktree
        // holding unpublished value is retained BY POLICY, not by error churn:
        // within the TTL (and absent disk pressure) it stays Released as the
        // adoptable value signal for the next generation; past the TTL, or
        // under pressure, retention ends and the tree re-enters the ladder —
        // where the evidence fences still decide. Age alone is never deletion
        // authority; "reclaim on expiry" means the HOLD ends, never a silent
        // wipe of unique source.
        if let Phase::Released { .. } = &record.phase {
            // BR#24611 §5.3 — the ladder is the backstop for records that
            // missed their event: the bounded evidence extraction runs here
            // (idempotent by the manifest proof) BEFORE any retention exit,
            // so an orphan record converges to the same end state — the
            // store holds the payload and a Yield's discard receipt records
            // what the store already holds.
            self.ensure_exit_evidence(record)?;
            // BR#22672 (human ruling on BR#22634): the end-state disposition
            // of an expired unpublished worktree is TASK-LIVENESS. While the
            // task is open and can still be routed back to this host — no
            // other claimant holds it, or the claim is this record's own
            // session — the tree stays the adoptable value signal (grace:
            // the affinity clock is refreshed so `adopt` can still re-key
            // it to a future claim here). Once the task closes, or another
            // session holds it, the value is stale by policy: it receives
            // the recorded reset (a durable discard receipt — BR#14525's
            // exit) and the tree re-enters the ladder. The hub being
            // unreachable is never a licence to destroy: retained, retried.
            let decision = match self.retention(record)? {
                Retention::Yield { signal } => match self.task_liveness(record) {
                    TaskLiveness::Adoptable { status } => {
                        record.last_activity_at = now_ms();
                        // BR#24611 §5.2 — the grace re-stamps the per-record
                        // deadline to the FULL window: an expired supersede
                        // window that lands on an adoptable task becomes a
                        // plain adoptable hold — no hub re-query and no yield
                        // churn until the window lapses.
                        record.disposal_deadline = Some(now_ms().saturating_add(worktree_ttl().as_millis() as u64));
                        Retention::Hold { signal: format!("{signal}; task-liveness grace (BR#22672): task open ({status}), still routable to this host") }
                    },
                    TaskLiveness::Gone { reason } => Retention::Yield { signal: format!("{signal}; task-liveness gone: {reason}") },
                    TaskLiveness::Unknown { error } => return Err(format!("task liveness unavailable; worktree retained: {error}")),
                },
                decision => decision,
            };
            match decision {
                Retention::Reclaim => { record.retained_value = None; },
                Retention::Hold { signal } => {
                    // Holding the worktree's unpublished value never freezes
                    // its regenerable build cache: the disposable sweep
                    // (BR#14740 class) still runs this pass, journalled and
                    // byte-counted, while the retirement ladder below stays
                    // fenced. Unique ignored evidence still reports through
                    // the standard fence error — the exit event's extraction
                    // (BR#24611 §5.3) already carries the payload into the
                    // journal store, and the hold-window signal stays the
                    // tree-state truth the budget pressure acts on.
                    record.retained_value = Some(signal);
                    legacy::no_readers(record.location.root(), self.reader_authority(record)?)?;
                    let mut paths = Vec::new();
                    repositories(&record.location.work(), &mut paths)?;
                    self.retire_disposable_children(record, &paths)?;
                    for path in &paths { unpreserved_ignored_inputs(path, false)?; }
                    return Ok(());
                },
                Retention::Yield { signal } => {
                    record.retained_value = Some(signal);
                    // BR#22634/BR#22672 — the recorded reset BR#14525 always
                    // demanded and never had (observed live as 1,670 retained
                    // records / 384 GiB filling the volume and
                    // ENOSPC-bricking the journal). With the task gone, the
                    // reset is a DURABLE DISCARD RECEIPT, not a publication —
                    // git is vetoed as the sink (BR#22656, human ruling). The
                    // owner records WHAT the tree held (task, session, HEADs,
                    // local refs, stash tip, dirty inventory, ignored
                    // evidence, bytes) to `discards/<id>.json`; the ladder
                    // then reclaims the bytes. The receipt file is the
                    // deletion authority, re-verified by content; a failed
                    // receipt write keeps the old contract: retained,
                    // retried next pass.
                    self.recorded_reset(record)?;
                    // Receipt recorded: fall through to the reclaim ladder.
                },
            }
        }
        // BR#22672 — a recorded reset (durable discard receipt on disk,
        // verified BY CONTENT, not by the ledger flag alone) is the explicit
        // authority BR#14525 requires. The value fences below guard exactly
        // what the receipt already captured — unpublished changes, refs
        // outside HEAD, ignored evidence, scratch inputs — so they stand
        // down for this tree. Live-writer and structural fences never
        // stand down.
        let mut discarded = self.reset_proof(record);
        if matches!(record.phase, Phase::Released { .. } | Phase::Preserving { .. }) {
            legacy::no_readers(record.location.root(),self.reader_authority(record)?)?;
            // BR#22672 — each value fence refusal routes through the gate:
            // expired + closed/foreign task → the receipt re-runs the fence
            // waived; expired + routable task → grace; anything else → the
            // refusal stands. Live-writer and structural fences never gate.
            if let Err(error) = verify_layout(record, discarded) {
                match self.gate(record,&mut discarded,&error)? { true => verify_layout(record,discarded)?, false => return Ok(()) }
            }
            let mut paths = Vec::new();
            repositories(&record.location.work(), &mut paths)?;
            self.retire_disposable_children(record,&paths)?;
            for path in &paths {
                if let Err(error) = unpreserved_ignored_inputs(path, discarded) {
                    match self.gate(record,&mut discarded,&error)? { true => unpreserved_ignored_inputs(path,discarded)?, false => return Ok(()) }
                }
            }
            // Non-Git scratch inputs are never silently thrown away. Empty
            // scratch and explicitly owned cache/tmp are disposable.
            if !discarded && uncovered_inputs(&record.location.work(), &paths)? {
                match self.gate(record,&mut discarded,"scratch contains unpublished non-Git inputs; preserve them before retirement")? {
                    true => {},
                    false => return Ok(()),
                }
            }
            let snapshots = paths.into_iter().map(|path| Snapshot { path }).collect();
            record.phase = Phase::Reclaimable { snapshots }; self.save(record)?;
        }
        if let Phase::Reclaimable { snapshots } = record.phase.clone() {
            legacy::no_readers(record.location.root(),self.reader_authority(record)?)?;
            if let Err(error) = verify_inputs(record,&snapshots,discarded) {
                match self.gate(record,&mut discarded,&error)? { true => verify_inputs(record,&snapshots,discarded)?, false => return Ok(()) }
            }
            for snapshot in &snapshots {
                legacy::no_external_worktrees(&snapshot.path, record.location.root())?;
            }
            let repositories = snapshots.iter().filter(|s| s.path.join(".git").is_file()).map(|s| PathBuf::from(worktree_owner(&s.path, &s.path.to_string_lossy()))).collect();
            let root = record.location.root();
            let trash = root.parent().ok_or("workspace root parent missing")?.join(format!(".bridge-reclaim-{}", record.id));
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos().to_string();
            let bytes_before = disk_bytes(root)?;
            record.phase = Phase::Removing { operation_id:journal::stable_key(&[&record.id,&nonce]), bytes_before, repositories, snapshots: snapshots.clone(), trash: trash.clone() };
            // BR#25342 — emergency delete-first for a fences-passed tree at
            // zero free. Every value fence above passed THIS pass (they are
            // reads and keep working on a full volume); the only blocker is
            // the authorization save, which cannot land when the volume has
            // 0 bytes free and the reserve is drawn dry (refill happens only
            // once bytes are free). rename+unlink need no blocks, so the
            // removal proceeds and the journal lands retroactively: the
            // caller's completion save rides the freed blocks, and if the
            // volume fills again before it lands, a later pass converges
            // through the vanished-root arm (root missing) plus its
            // own-trash sweep. The fences remain the deletion authority —
            // only the journaling is deferred, and "restart resumes
            // deletion, never re-publishes" holds because the root is gone.
            if let Err(error) = self.save(record) {
                if !journal::is_storage_full(&error) { return Err(error); }
                crate::logging::emit("dispatch", "workspace", &format!("emergency delete-first for {} past a full-volume authorization save (BR#25342)", record.id));
                if record.location.root().exists() {
                    fs::rename(record.location.root(), &trash).map_err(|e| e.to_string())?;
                    #[cfg(unix)] fs::File::open(trash.parent().unwrap()).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
                }
                let freed = disk_bytes(&trash).unwrap_or(bytes_before);
                remove_tree(&trash)?;
                record.observed_bytes = 0;
                record.phase = Phase::Removed { reclaimed_bytes: freed, at: now_ms() };
                return Ok(());
            }
            // The authorization save landed: restart resumes deletion, never re-publishes.
        }
        if let Phase::Removing { operation_id, bytes_before, repositories, snapshots, trash } = record.phase.clone() {
            if !trash.exists() {
                legacy::no_readers(record.location.root(),self.reader_authority(record)?)?;
                if let Location::GeneratedCache { legacy_scope: Some(scope), .. } = &record.location {
                    legacy::prove_cache_scope(self, scope)?;
                }
                if let Err(error) = verify_inputs(record,&snapshots,discarded) {
                    match self.gate(record,&mut discarded,&error)? { true => verify_inputs(record,&snapshots,discarded)?, false => return Ok(()) }
                }
                for snapshot in &snapshots {
                    legacy::no_external_worktrees(&snapshot.path, record.location.root())?;
                    if let Err(error) = verify_published_source(&snapshot.path, discarded) {
                        match self.gate(record,&mut discarded,&error)? { true => verify_published_source(&snapshot.path,discarded)?, false => return Ok(()) }
                    }
                }
                if record.location.root().exists() {
                    fs::rename(record.location.root(), &trash).map_err(|e| e.to_string())?;
                    #[cfg(unix)] fs::File::open(trash.parent().unwrap()).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
                }
            }
            record.phase = Phase::Deleting { operation_id, bytes_before, repositories, trash };
            // BR#25342 — the Deleting save must never gate the byte-freeing
            // deletion. A record journalled Removing has already passed every
            // value fence, its authorization save LANDED on disk, and the
            // trash path is id-derived — the removal is fully authorized and
            // restart-resumable. At zero free this save fails forever (the
            // reserve funds one draw and refills only once bytes are free),
            // stranding the tree's bytes in trash through 30s-cycle after
            // 30s-cycle — the fire-9 wedge shape. On storage-full, proceed
            // delete-first on the in-memory phase: the completion save (and
            // every journal catch-up) rides the freed blocks, and a crash
            // before it converges through the vanished-root arm's own-trash
            // sweep. The trash only ever exists because this record's own
            // authorized removal created it.
            if let Err(error) = self.save(record) {
                if !journal::is_storage_full(&error) { return Err(error); }
                crate::logging::emit("dispatch", "workspace", &format!("removal {} proceeds delete-first past a full-volume journal save (BR#25342)", record.id));
            }
        }
        if let Phase::Deleting { operation_id, bytes_before, repositories, trash } = record.phase.clone() {
            // A newly created directory at the original path is never touched.
            // Only the journalled atomic-rename destination is ours to delete.
            // The fences guard the trash; a trash that no longer exists has
            // no target to fence (no_readers already treats a missing root
            // as clear — BR#24029 just skips the whole dead arm).
            if trash.exists() {
                legacy::no_readers(&trash,self.reader_authority(record)?)?;
                if matches!(record.location, Location::GeneratedCache { legacy_scope: Some(_), .. }) {
                    legacy::no_nested_mounts(&trash)?;
                }
                remove_tree(&trash)?;
                if trash.exists() { return Err("workspace removal incomplete; retry retained".into()); }
            }
            for repository in repositories { let _ = git(&repository, &["worktree", "prune"]); }
            let receipt = self.ledger.join("removals").join(format!("{operation_id}.json"));
            if receipt.exists() {
                let old:Removal=serde_json::from_slice(&fs::read(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                if old.resource_id!=record.id || old.bytes!=bytes_before {return Err("workspace removal receipt changed; retained for reconciliation".into());}
            } else if let Err(error) = journal::write_file(&receipt,&serde_json::to_vec(&Removal {resource_id:record.id.clone(),bytes:bytes_before,at:now_ms()}).map_err(|e| e.to_string())?) {
                // BR#24029 — delete-first completion (the generalized
                // 28d8b0505 vanished-root mechanism): the trash is gone, so
                // the removal is PHYSICALLY complete and the bytes are
                // already freed. The receipt is pure accounting — on a full
                // volume, error-looping a completed removal in 30s cycles
                // while its freed blocks sit unbanked is the wedge itself
                // (delete-requires-journal-first had no exit). Complete
                // receipt-less: journal writes never tear, so a MISSING
                // receipt is not a torn one, and the reclaimed-ledger total
                // merely under-counts (display/accounting only — the du
                // measure stays the authority). The completion save below
                // rides the freed blocks.
                if !journal::is_storage_full(&error) { return Err(error); }
            }
            record.observed_bytes = 0;
            record.phase = Phase::Removed { reclaimed_bytes: bytes_before, at: now_ms() };
        }
        Ok(())
    }
    /// BR#22672 — the affinity clock test shared by retention and the ladder
    /// gate: past the worktree TTL (or never used), the record is expired.
    /// BR#24611 §5.2 — the per-record `disposal_deadline` is the exit clock
    /// the event path stamps from the ONE fresh task-liveness decision; a
    /// past deadline ends retention exactly like TTL expiry (the Adoptable
    /// grace refresh re-stamps it, so a live hold never re-queries per
    /// pass). The legacy last-activity leg stands for pre-ledger records.
    fn affinity_expired(record: &Resource) -> bool {
        let legacy = record.last_activity_at == 0 || now_ms().saturating_sub(record.last_activity_at) > worktree_ttl().as_millis() as u64;
        legacy || record.disposal_deadline.is_some_and(|deadline| now_ms() > deadline)
    }
    /// BR#22672 — the ladder's value-fence gate. A value fence refused this
    /// tree. If the record is EXPIRED and carries no receipt, the task-liveness
    /// disposition is the exit — the same ruling the Yield arm applies:
    /// Gone → the recorded reset (the receipt is the reset authority; the
    /// caller re-runs the fence, now waived); Adoptable → grace (the affinity
    /// clock is refreshed so a future claim here still adopts the tree; this
    /// pass holds); otherwise the refusal stands exactly as before. Live-writer
    /// and structural fences never route through here — only the value fences
    /// do (the ones a receipt can answer for).
    /// Ok(true) = proceed (receipt written, `discarded` now true),
    /// Ok(false) = grace hold (return Ok from advance),
    /// Err = the refusal (or the liveness failure) stands.
    fn gate(&self, record: &mut Resource, discarded: &mut bool, refusal: &str) -> Result<bool, String> {
        if !Self::affinity_expired(record) {
            // A grace already granted holds silently, exactly like
            // retention's Hold arm: the signal marks the policy hold and
            // the refusal does not churn an error while the task can
            // still route back. A fresh refusal on a live record errors
            // exactly as before.
            if record.retained_value.as_deref().is_some_and(|s| s.contains("task-liveness grace")) { return Ok(false); }
            return Err(refusal.into());
        }
        match self.task_liveness(record) {
            TaskLiveness::Gone { reason } => {
                record.retained_value = Some(format!("value-fence refusal ({refusal}); task-liveness gone: {reason}"));
                self.recorded_reset(record)?;
                *discarded = true;
                Ok(true)
            },
            TaskLiveness::Adoptable { status } => {
                record.last_activity_at = now_ms();
                // BR#24611 §5.2 — same full-window re-stamp as retention's arm.
                record.disposal_deadline = Some(now_ms().saturating_add(worktree_ttl().as_millis() as u64));
                record.retained_value = Some(format!("task-liveness grace (BR#22672): task open ({status}), still routable to this host; fence refusal ({refusal})"));
                Ok(false)
            },
            TaskLiveness::Unknown { error } => Err(format!("task liveness unavailable; worktree retained: {refusal}; {error}")),
        }
    }
    /// BR#14525 — one retention decision per released worktree: what does the
    /// tree hold, and does the explicit policy still protect it?
    fn retention(&self, record: &Resource) -> Result<Retention, String> {
        let work = record.location.work();
        if !work.join(".git").exists() { return Ok(Retention::Reclaim); }
        let status = git(&work, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?;
        let dirty = status.lines().count();
        // Local remote-tracking refs only (no network): a stale tracking ref
        // can only over-report publication, erring toward reclaiming a
        // genuinely-published done tree, never toward destroying WIP. The
        // live `verify_published_source` fence still governs any removal.
        let published = if dirty > 0 { true } else {
            git(&work, &["for-each-ref", "--format=%(objectname)", "--contains", "HEAD", "refs/remotes/origin"])?.lines().count() > 0
        };
        // BR#22672 — retention must SEE every value class the ladder's
        // fences guard, or "clean" trees route into the ladder and wedge
        // there (the 570-record Removing pile: this shallow check passed
        // them, the deep fence refused them, and no exit existed). A
        // standalone clone's local refs outside HEAD — including any stash —
        // are unpublished value: the same conditions verify_published_source
        // enforces, detected locally, no network. Ignored evidence and
        // non-Git scratch stay ladder-detected: the value-fence gate routes
        // them at their refusal point while the phase still carries the
        // owner, so liveness and the receipt keep full task attribution.
        let mut unpublished: Vec<String> = Vec::new();
        if dirty > 0 { unpublished.push(format!("{dirty} uncommitted entries")); }
        if !published { unpublished.push("local commits unpublished".into()); }
        if work.join(".git").is_dir() {
            for tip in git(&work, &["for-each-ref", "--format=%(objectname)", "refs/heads/", "refs/tags/", "refs/stash"])?.lines() {
                let tip = tip.trim();
                if tip.is_empty() { continue }
                if git(&work, &["merge-base", "--is-ancestor", tip, "HEAD"]).is_err() {
                    unpublished.push("local refs outside HEAD".into());
                    break;
                }
            }
        }
        if unpublished.is_empty() { return Ok(Retention::Reclaim); }
        let signal = format!("unpublished worktree value (BR#14525 value signal): {}", unpublished.join(", "));
        let pressure = self.status().is_ok_and(|s| matches!(s.admission, Admission::Held { .. }));
        if pressure { return Ok(Retention::Yield { signal: format!("{signal}; yielding to disk pressure") }); }
        if Self::affinity_expired(record) { return Ok(Retention::Yield { signal: format!("{signal}; affinity/retention TTL expired") }); }
        Ok(Retention::Hold { signal })
    }
    /// BR#22634/BR#22672 — the recorded reset for BR#14525's Yield contract
    /// (see the call site for the incident). The receipt is written BEFORE
    /// any ladder step touches the tree, on the deterministic path
    /// `discards/<id>.json`: idempotent, so a crash between the receipt
    /// write and the ledger save simply re-writes the same receipt next
    /// pass. A record already carrying `reset_at` passes straight through.
    /// `reset_proof` re-verifies the file by content for every fence that
    /// stands down — a ledger flag alone is never deletion authority.
    fn recorded_reset(&self, record: &mut Resource) -> Result<(), String> {
        if record.reset_at.is_some() { return Ok(()); }
        let receipt = self.discard_receipt(record)?;
        let bytes = serde_json::to_vec(&receipt).map_err(|e| e.to_string())?;
        journal::write_file(&self.discard_file(&record.id), &bytes)?;
        record.reset_at = Some(now_ms());
        record.reset_reason = Some(receipt.reason);
        // The hold ended: the knowledge now lives in the receipt, not the tree.
        record.retained_value = None;
        Ok(())
    }
    fn discard_file(&self, id: &str) -> PathBuf { self.ledger.join("discards").join(format!("{id}.json")) }
    /// BR#22672 — the fences' receipt check, BY CONTENT: `reset_at` on the
    /// record plus a receipt file on disk whose `resource_id` matches.
    fn reset_proof(&self, record: &Resource) -> bool {
        if record.reset_at.is_none() { return false; }
        fs::read(self.discard_file(&record.id)).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|receipt| receipt["resource_id"] == record.id.as_str())
    }
    /// BR#22672 — task-liveness for a released worktree's value signal: can
    /// the hub still route this task back to the tree? Open and unclaimed
    /// (todo/blocked — this host can reserve it) or claimed by this record's
    /// own session (resume, or in_review rework on a bounce) means the tree
    /// is still the adoptable line. Closed (done/superseded) or claimed by
    /// a different session means the tree is stale by policy — recorded
    /// discard. The hub being unreachable (or the view drifting) is never
    /// a licence to destroy: Unknown, retained, retried next pass.
    fn task_liveness(&self, record: &Resource) -> TaskLiveness {
        // BR#22672 — the ticket comes from the Released owner while it is
        // still present; records already inside the ladder (Reclaimable/
        // Removing fence refusals) fall back to the task lineage captured
        // at release. Pre-lineage records have neither: liveness cannot be
        // consulted, so the refusal stands (the conservative exit).
        let ticket = match &record.phase {
            Phase::Released { owner } => owner.ticket().clone(),
            _ => match &record.task_lineage {
                Some(ticket) => ticket.clone(),
                None => return TaskLiveness::Unknown { error: "record carries no task lineage; liveness cannot be consulted".into() },
            },
        };
        let card = match mcp_call_session_with_timeout(&self.cfg, &mut 0, "get_artefact",
            json!({"id":ticket.task_id,"view":"execution"}), None, Duration::from_secs(8)) {
            Ok(card) => card,
            Err(error) => return TaskLiveness::Unknown { error },
        };
        if card["id"] != ticket.task_id.as_str() || card["type"].as_str() != Some("task") {
            return TaskLiveness::Unknown { error: format!("task view drift for {}: not a task card", ticket.task_id) };
        }
        let status = card["status"].as_str().unwrap_or_default().to_string();
        match status.as_str() {
            "done" | "superseded" => TaskLiveness::Gone { reason: format!("task {} closed ({status})", ticket.task_id) },
            "todo" | "blocked" | "in_progress" | "in_review" => {
                let session = card["meta"]["session"].as_str().unwrap_or_default();
                if session.is_empty() || session == ticket.session {
                    TaskLiveness::Adoptable { status }
                } else {
                    TaskLiveness::Gone { reason: format!("task {} is {status} under session {session}; this worktree is not the live line", ticket.task_id) }
                }
            },
            _ => TaskLiveness::Unknown { error: format!("task {} has unrecognised status '{status}'", ticket.task_id) },
        }
    }
    /// BR#22672 — the discard receipt: the durable record of what an expired
    /// unpublished worktree held when its task could no longer route back.
    /// "Preserve the learnings, reclaim the bytes": enough inventory to know
    /// what was there (task, session, HEADs and subjects, local refs, stash
    /// tip, dirty file list, ignored evidence, sizes) without keeping the
    /// bytes or pushing anything into git. Lists are bounded so a pathological
    /// tree cannot wedge the journal with its own inventory.
    fn discard_receipt(&self, record: &Resource) -> Result<DiscardReceipt, String> {
        let (task, session) = match &record.phase {
            Phase::Released { owner } => { let ticket = owner.ticket(); (Some(ticket.task_id.clone()), Some(ticket.session.clone())) },
            // Mid-ladder receipts (value-fence gate): the lineage captured at
            // release attributes what was lost.
            _ => match &record.task_lineage { Some(ticket) => (Some(ticket.task_id.clone()), Some(ticket.session.clone())), None => (None, None) },
        };
        let mut repos = Vec::new();
        repositories(&record.location.work(), &mut repos)?;
        let mut inventories = Vec::new();
        for repository in &repos {
            let head = git(repository, &["rev-parse", "HEAD"]).ok().filter(|tip| !tip.is_empty());
            let head_subject = head.is_some().then(|| git(repository, &["log", "-1", "--format=%s"]).ok()).flatten();
            let status = git(repository, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"]).unwrap_or_default();
            let dirty = status.lines().count();
            let dirty_paths = status.lines().take(200)
                // Porcelain v1 is two status columns + one space + path, but
                // the git() helper trims the whole output — the first line
                // can lose its leading status space. Slice from column 2 and
                // trim: correct for both shapes, best-effort for renames.
                .map(|line| line.get(2..).unwrap_or(line).trim().to_string()).collect();
            let unpushed = head.is_some().then(|| git(repository, &["rev-list", "--count", "HEAD", "--not", "--remotes"]).ok())
                .flatten().and_then(|count| count.trim().parse::<usize>().ok());
            let mut local_refs = Vec::new();
            if repository.join(".git").is_dir() {
                for reference in git(repository, &["for-each-ref", "--format=%(refname)", "refs/heads/", "refs/tags/"])?.lines() {
                    let reference = reference.trim();
                    if reference.is_empty() || git(repository, &["merge-base", "--is-ancestor", reference, "HEAD"]).is_ok() { continue }
                    if let Ok(tip) = git(repository, &["rev-parse", reference]) {
                        local_refs.push(LocalRef { reference: reference.to_string(), tip });
                    }
                }
            }
            let stash = git(repository, &["rev-parse", "-q", "--verify", "refs/stash"]).ok().filter(|tip| !tip.is_empty());
            let ignored = git(repository, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"]).unwrap_or_default();
            let ignored_evidence = ignored.split('\0')
                .filter(|path| !path.is_empty() && !disposable(path.trim_end_matches('/').rsplit('/').next().unwrap_or("")))
                .take(50).map(|path| path.to_string()).collect();
            inventories.push(RepositoryInventory {
                path: repository.to_string_lossy().into_owned(), head, head_subject, dirty, dirty_paths, unpushed, local_refs, stash, ignored_evidence,
            });
        }
        Ok(DiscardReceipt {
            resource_id: record.id.clone(),
            adopted_from: record.adopted_from.clone(),
            task, session,
            reason: record.retained_value.clone().unwrap_or_else(|| "retention ended".into()),
            at: now_ms(),
            observed_bytes: record.observed_bytes,
            evidence_extracted: self.evidence_proof(record),
            repositories: inventories,
        })
    }
    fn measure(&self) -> Result<Status, String> {
        let (budget, floor) = Self::budget_floor();
        self.measure_with_limits(budget, floor)
    }
    fn measure_with_limits(&self, budget_bytes: u64, floor: u64) -> Result<Status, String> {
        self.measure_with_limits_bounded(budget_bytes, floor, Self::escalation_margin(), MATERIAL_FALL)
    }
    /// BR#23913 — the escalation margin half of the safety legs. See
    /// `ESCALATION_MARGIN` for the derivation; operators can pin it with
    /// `BRIDGE_WORKSPACE_ESCALATION_MARGIN_GIB` (GiB).
    fn escalation_margin() -> u64 {
        std::env::var("BRIDGE_WORKSPACE_ESCALATION_MARGIN_GIB").ok().and_then(|v| v.parse::<u64>().ok())
            .map(|gib| gib.saturating_mul(GIB)).unwrap_or(ESCALATION_MARGIN)
    }
    fn reader_authority(&self,record:&Resource)->Result<legacy::ReaderAuthority,String> {
        match &record.location {
            // These paths were granted only to fenced executions, or to the
            // repository cache's locked provisioning/dependency protocol. An
            // unrelated non-dumpable daemon is not another workspace owner.
            Location::Managed { .. } | Location::RepositoryCache {authority:CacheAuthority::ExclusiveAllocation,..} | Location::AdoptedExecution { .. }=>Ok(legacy::ReaderAuthority::FencedAllocation),
            Location::OwnedDisposable {parent_id,..}=>{
                let parent=self.read(parent_id)?;
                if matches!(parent.location,Location::OwnedDisposable { .. }) {return Err("disposable parent is not an execution allocation".into());}
                if matches!(parent.phase,Phase::InUse { .. }|Phase::Cached { .. }|Phase::LegacyUnproved) {return Err("disposable allocation's original owner is not released".into());}
                self.reader_authority(&parent)
            },
            _=>Ok(legacy::ReaderAuthority::UnattributedLegacy),
        }
    }
    fn retire_disposable_children(&self, parent: &Resource, repositories: &[PathBuf]) -> Result<(), String> {
        // Disposable allocations can retire even when valuable source must be
        // retained (for example an ignored .env or unique measurement output).
        // They use this same journal/state machine, including crash receipts.
        for old in self.records()? {
            if old.id==parent.id || !matches!(old.location,Location::OwnedDisposable { .. }) || !old.location.root().starts_with(parent.location.root()) || matches!(old.phase,Phase::Removed { .. }) {continue;}
            let _lock=self.lock(&old.id)?.ok_or("disposable child still has a workspace owner")?;
            let mut child=self.read(&old.id)?;self.advance(&mut child)?;self.save(&child)?;
        }
        let mut paths=Vec::new();
        if let Location::Managed {root}=&parent.location {paths.extend([root.join("cache"),root.join("tmp"),root.join("logs")]);}
        for repository in repositories {
            // BR#23913 — the root-level sweep list carries the full
            // disposable class (target/node_modules plus the receipt-backed
            // layers/dist build-output names). Nested class-shaped output
            // stays behind declared-and-verified specials below: a nested
            // path is repo-specific shape, so the repository's own
            // committed build declaration is the authority — the same
            // contract .kb-bundle and packages/cli/target already follow.
            for name in ["target","node_modules","layers","dist"] {
                let path=repository.join(name);
                if path.is_dir() && git(repository,&["check-ignore","--",name]).is_ok() {paths.push(path);}
            }
            let bundle = repository.join(".kb-bundle");
            if is_bridge_worker_bundle(repository, &bundle)? {
                paths.push(bundle);
            }
            let cli_target = repository.join("packages/cli/target");
            if is_bridge_cli_target(repository, &cli_target)? {
                paths.push(cli_target);
            }
            // BR#23913 — the webapp's deploy-time build output: every
            // test-suite workspace builds it (npm test runs the wrangler
            // dry-run bundle leg), every deploy rebuilds it, and the
            // 2026-11-30 park churned "source retained:
            // packages/webapp/dist/" on it for hours. Declared by the
            // committed [build] hook in packages/worker/wrangler.toml.
            let webapp_dist = repository.join("packages/webapp/dist");
            if is_bridge_webapp_dist(repository, &webapp_dist)? {
                paths.push(webapp_dist);
            }
        }
        for path in paths {
            if !path.exists() || fs::symlink_metadata(&path).map_err(|e|e.to_string())?.file_type().is_symlink() {continue;}
            let path=path.canonicalize().map_err(|e|e.to_string())?;
            let id=legacy::allocation_id("generated",&path)?;
            let _lock=self.lock(&id)?.ok_or("disposable child is being reconciled")?;
            let mut child=if self.file(&id).exists() {self.read(&id)?} else {
                Resource {version:1,id,location:Location::OwnedDisposable {root:path,parent_id:parent.id.clone()},phase:Phase::Reclaimable {snapshots:vec![]},observed_bytes:0,checked_at:now_ms(),retry_at:0,error:None,last_activity_at:0,retained_value:None,adopted_from:None,reset_at:None,reset_reason:None,task_lineage:None,class:Some(Class::Cache),quota_bytes:Some(Class::Cache.quota_bytes()),disposal_deadline:None}
            };
            self.save(&child)?;self.advance(&mut child)?;self.save(&child)?;
        }
        Ok(())
    }
    /// BR#19525 — the single budget/floor resolution, shared by the full
    /// reconcile pass and the bounded admission sampler so the two can never
    /// disagree about what "held" means.
    fn budget_floor() -> (u64, u64) {
        let budget = std::env::var("BRIDGE_WORKSPACE_BUDGET_GIB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(100).saturating_mul(GIB);
        (budget, Self::disk_floor_bytes())
    }
    /// BR#6992 — the workspace-volume floor half of budget_floor(), shared
    /// with the advertised gateway inventory: local admission and the
    /// hub-visible resource fence resolve the same knob, so a full volume can
    /// never read as a silently starved scheduler while admission holds.
    pub(super) fn disk_floor_bytes() -> u64 {
        std::env::var("BRIDGE_WORKSPACE_MIN_FREE_GIB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(5).saturating_mul(GIB)
    }
    /// BR#6992 — the BUDGET half of the loud resource fence: the last
    /// admission proof's hold, advertised when the budget leg (not the floor
    /// leg, which `disk_headroom_hold` measures first-hand) is what fences
    /// dispatch. This is what turns a budget-parked gateway from a silent
    /// `eligible_work_not_reserved` starve into a named `resource_held`
    /// host on the board. Read-only, no allocation, no ladder step: the
    /// proof file is authoritative and fails open (None) when absent, stale
    /// or unreadable — local admission stays the gate either way.
    pub fn budget_hold_reason(cfg: &DispatchConfig) -> Option<String> {
        let ledger = gateway_pipeline::root(cfg).ok()?.join("workspaces");
        let status: Status = serde_json::from_slice(&fs::read(ledger.join("status.json")).ok()?).ok()?;
        let (budget, floor) = Self::budget_floor();
        let admissible = status.admissible_bytes?;
        let fresh = now_ms().saturating_sub(status.observed_at) < 120_000;
        (matches!(status.admission, Admission::Held { .. }) && fresh && admissible >= budget && status.available_bytes >= floor)
            // BR#24197 — the "reclamation continues" park text carries its
            // liveness proof: the sampler keeps `observed_at` fresh while
            // NO completed pass ages `last_reconciled_at` (the Dec-1
            // signature — the park claimed reclamation for hours after the
            // last completed pass). The age is computed at READ time and
            // the last pass's own summary rides with it, so a park reason
            // is a claim with a timestamp, not a motto.
            .then(|| format!("workspace disk budget: {} admissible bytes at/above the {}-byte budget ({} preserved outside it); {} bytes free; reclamation continues — last completed reconcile pass {}s ago{}",
                admissible, budget, status.preserved_bytes, status.available_bytes,
                now_ms().saturating_sub(status.last_reconciled_at) / 1000,
                status.pass_progress.as_ref().map(|p| format!(", {}s pass, {} visited, {} deleted, {} B reclaimed-this-pass", p.duration_ms / 1000, p.visited, p.deleted, p.reclaimed_bytes)).unwrap_or_default()))
    }
    /// BR#25342 — the honest reclaim-progress tail for the disk-floor fence.
    /// The static "workspace reclamation continues" motto was provably wrong
    /// during the fire-9 wedge (2026-12-04: 49 minutes pinned at exactly
    /// 0 bytes free, zero repayment, while the hub relayed the motto as
    /// starve_reason). The status proof knows the truth: the BR#14716 wedge
    /// verdict, and the age of the last COMPLETED reconcile pass (the
    /// sampler keeps `observed_at` fresh while passes fail — the Dec-1
    /// signature). Fail-open by contract: an unreadable proof keeps the old
    /// motto, and local admission gates either way.
    pub fn reclamation_note(cfg: &DispatchConfig) -> String {
        const STALLED_AFTER_SECS: u64 = 300; // 10× the 30s pass cadence
        let ledger = match gateway_pipeline::root(cfg).ok().map(|root| root.join("workspaces")) { Some(ledger) => ledger, None => return "workspace reclamation continues".into() };
        let status: Status = match fs::read(ledger.join("status.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()) { Some(status) => status, None => return "workspace reclamation continues".into() };
        let last_pass_secs = now_ms().saturating_sub(status.last_reconciled_at) / 1000;
        if status.wedge.is_some() {
            return format!("reclamation WEDGED: the ladder holds admission with no reclaim progress; last completed pass {last_pass_secs}s ago (BR#25342)");
        }
        if last_pass_secs > STALLED_AFTER_SECS {
            return format!("reclamation STALLED: no completed reconcile pass in {last_pass_secs}s (BR#25342)");
        }
        format!("workspace reclamation continues — last completed pass {last_pass_secs}s ago")
    }
    /// The real measurement body. Tests drive the escalation margin and the
    /// material-fall threshold explicitly (margin 0 grants, u64::MAX blocks;
    /// material_fall 0 is the pre-BR#23913 any-fall law, u64::MAX never
    /// resets on magnitude alone) so the proof is deterministic on any
    /// host's real free space; production always resolves the
    /// `ESCALATION_MARGIN`/`MATERIAL_FALL` consts via the
    /// `measure_with_limits` wrapper.
    fn measure_with_limits_bounded(&self, budget_bytes: u64, floor: u64, margin: u64, material_fall: u64) -> Result<Status, String> {
        // BR#24197 — the listing is per-record fault-tolerant (same law as
        // reconcile) and the pass cell is drained here: faults met during the
        // reconcile pass (listing, lock, re-read) merge into THIS census so
        // `retained`, `error_head` and the wedge math count unreadable
        // records — a record that cannot be parsed can never advance the
        // ladder, so counting it as errored is the truthful census.
        let (records, listing_faults) = self.records_with_faults()?;
        let (mut census_faults, pass_progress) = self.drain_pass_cell();
        census_faults.extend(listing_faults);
        // One census row per distinct fault: the pass cell was seeded at
        // reconcile start with the listing's faults AND the listing above
        // re-derives those same stable parse faults, so the raw union would
        // count one unreadable record twice — inflating resources/retained,
        // skewing the wedge math, and double-naming it on error_head
        // (observed first-hand: 3 ledger rows, census resources=4 with the
        // corrupt id twice). Identical (id, error) pairs collapse; genuinely
        // distinct faults (lock/re-read faults met mid-walk, a file that
        // changed between the two listings) all survive.
        census_faults.sort();
        census_faults.dedup();
        // BR#24197 — du faults are a THIRD class, kept apart from
        // census_faults on purpose: a du-demoted record IS listed (it
        // parsed and validated), so it is already inside `records.len()`;
        // folding its fault into census_faults would count the record
        // twice in `resources`. It counts as errored (retained, wedge
        // math, error_head) but never as an extra resource.
        let mut du_faults: Vec<(String, String)> = Vec::new();
        let mut measured = HashMap::new();
        let mut positions = Vec::new();
        // BR#14739 — bytes in ERRORED resources are PRESERVED (retention rules
        // hold them: unpublished source, protected inputs, invisible readers).
        // They are outside the workspace owner's control and therefore outside
        // the admission budget: the budget gates owner-controllable GROWTH, the
        // floor gates real free disk. Counting preserved bytes against the
        // budget is the 2026-11-15 deadlock: ~100GB of a 100GiB budget was
        // legitimately-retained-by-policy (node_modules/.worktrees/layers
        // "source retained" classes), every pending record errored on a
        // preservation rule, so `owned >= budget` held admission forever while
        // reclamation could never free a byte — dispatch fully fenced with no
        // exit except ops raising the budget. Admission compares only
        // admissible (non-preserved) bytes; the disk floor remains the hard
        // safety either way.
        let mut preserved_bytes: u64 = 0;
        // BR#24611 §5.1 — ledger v2 census: per-class byte totals and the
        // past-deadline UNFENCED obligations summary (error-free records
        // whose disposal deadline has passed — the projected-headroom input,
        // card E's admission wiring). A record's class reads from its stamp,
        // falling back to the read-only inference so a not-yet-visited
        // pre-ledger record still counts in the right class.
        let mut class_bytes = ClassTotals::default();
        let mut overdue_disposal_bytes = 0u64;
        let mut overdue_disposal_records = 0usize;
        for record in &records {
            if matches!(record.phase, Phase::Removed { .. }) { continue; }
            let path = accounting_path(allocation_path(record));
            let bytes = match measured.get(&path) {
                Some(bytes) => *bytes,
                // BR#24197 — a du fault is a THIS-record census fault, never
                // a measure abort: the `?` here was the marathon-du abort
                // path — one unbounded/timed-out/unreadable record froze
                // status.json (and with it last_reconciled_at) while every
                // other record's bytes were perfectly measurable. The
                // record's bytes leave the totals this pass (conservative
                // for the floor, honest about what was measurable), it is
                // named in error_head, and the next census retries it — the
                // bounded du's timeout error is the per-record retry signal.
                None => match disk_bytes(&path) {
                    Ok(bytes) => { measured.insert(path.clone(), bytes); bytes }
                    Err(error) => { du_faults.push((record.id.clone(), format!("du demoted: {error}"))); continue; }
                },
            };
            if record.error.is_some() { preserved_bytes = preserved_bytes.saturating_add(bytes); }
            *record.class.unwrap_or_else(|| Self::infer_class(record)).slot(&mut class_bytes) += bytes;
            // BR#24611 §5.4 — unfenced = no error fence holds these bytes
            // (the same fence marker `preserved_bytes` reads); a fenced tree
            // is already outside the owner's control, so it is never counted
            // as reclaimable obligation.
            if record.error.is_none() {
                if let Obligation::Dispose { deadline } = Self::obligation(record) {
                    if now_ms() > deadline {
                        overdue_disposal_bytes = overdue_disposal_bytes.saturating_add(bytes);
                        overdue_disposal_records += 1;
                    }
                }
            }
            if !matches!(record.location, Location::RepositoryCache { .. }) {
                positions.push(path);
            }
            if record.observed_bytes != bytes {
                // BR#24197 — the byte-refresh is per-record best effort: one
                // record that cannot be locked/re-read here skips ONLY its
                // journal refresh (its du bytes still count in the totals);
                // the `?`s used to abort the whole measure — and with it the
                // admission re-proof and the pass — on a single record.
                match self.lock(&record.id) {
                    Ok(Some(_lock)) => match self.read(&record.id) {
                        Ok(mut current) => {
                            if !matches!(current.phase, Phase::Removed { .. }) && current.observed_bytes != bytes {
                                current.observed_bytes = bytes;
                                self.save(&current)?;
                            }
                        },
                        Err(error) => census_faults.push((record.id.clone(), format!("measure refresh: {error}"))),
                    },
                    Ok(None) => {},
                    Err(error) => census_faults.push((record.id.clone(), format!("measure refresh lock: {error}"))),
                }
            }
        }
        let positions = minimal_roots(positions);
        let managed_bytes = positions.iter().map(|path| measured[path]).fold(0u64, u64::saturating_add);
        let repos=PathBuf::from(&self.cfg.workdir).join("repos");
        let repos=repos.canonicalize().unwrap_or(repos);
        let cache_bytes = disk_bytes(&repos)?;
        // Legacy worktrees nested in a cache are already in managed_bytes.
        let nested = positions.iter().filter(|path| path.starts_with(&repos))
            .map(|path| measured[path]).fold(0u64, u64::saturating_add);
        let cache_bytes = cache_bytes.saturating_sub(nested);
        let journal=gateway_pipeline::root(&self.cfg)?;
        let evidence_bytes = disk_bytes(&journal)?;
        let overlap=if Path::new(&self.cfg.workdir).starts_with(&journal) {disk_bytes(Path::new(&self.cfg.workdir))?} else {0};
        let evidence_bytes=evidence_bytes.saturating_sub(overlap);
        let mut reclaimed_bytes:u64=0;
        if let Ok(entries)=fs::read_dir(self.ledger.join("removals")) {
            for entry in entries {
                let path=entry.map_err(|e| e.to_string())?.path();
                let removal:Removal=serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                reclaimed_bytes=reclaimed_bytes.saturating_add(removal.bytes);
            }
        }
        let available_bytes = available_bytes(&self.allocations)?;
        // BR#14739 — admission gates ADMISSIBLE growth only (see preserved_bytes
        // above): preserved resources cannot shrink under any amount of held
        // admission, so holding on their account is a pure deadlock, never a
        // control. The disk floor stays the hard safety.
        let admissible_bytes = managed_bytes.saturating_sub(preserved_bytes).saturating_add(cache_bytes).saturating_add(evidence_bytes);
        // BR#6992 — the absorbing-deadlock detector. The 2026-11-27 starve:
        // admissible 216 GiB over a 200 GiB budget whose admissible bytes are
        // open-task worktrees; BR#22672's task-liveness grace refreshes their
        // affinity clock forever, preserved bytes are already excluded from
        // admissible, and dispatch — the only writer that closes tasks and
        // releases those trees — is fenced by this very hold. Over-budget is
        // therefore ABSORBING unless something grows the exit. The proof is
        // on the BUDGET-LEG ledger: the gate repays only when the admissible
        // total FALLS (a pending worktree reclaimed). Preserved/retained
        // churn — liveness resolution reclassifying preserved bytes into
        // admissible, errored-record removal taking preserved bytes out —
        // moves managed/preserved/retained/pending but cannot open the
        // budget gate by construction. The live 2026-11-28 host showed
        // exactly that shape: retained 532→518 over 40 minutes of churn
        // with admissible byte-identical and dispatch parked throughout,
        // which would have reset a whole-inventory freeze forever. One full
        // pass in which the budget leg held and the admissible total did
        // not fall is therefore one pass of proof that the gate is not
        // being repaid.
        let previous = self.status().ok();
        let pending = records.iter().filter(|r| !matches!(r.phase, Phase::InUse { .. } | Phase::Removed { .. } | Phase::Cached { .. })).count();
        // BR#23913 — MATERIAL-FALL: a fall resets the proof only when it
        // repays the budget leg for real — the admissible total dropped
        // below the EFFECTIVE (escalated) budget (the hold actually
        // cleared) or fell by ≥ the material threshold (a substantive
        // reclaim is ladder progress). du-refresh noise and partial trash
        // unlinks mid-drain (the Nov-30 reset storm: any fall restarted
        // the 8-pass climb inside exactly the states the relief exists
        // for) must NOT reset the proof: the hold is not being repaid.
        let carried = previous.as_ref().and_then(|p| p.escalation.clone())
            .filter(|e| e.from_bytes == budget_bytes && e.to_bytes > budget_bytes);
        let effective_before = carried.as_ref().map(|e| e.to_bytes).unwrap_or(budget_bytes);
        let material_fell = previous.as_ref().and_then(|p| p.admissible_bytes).is_some_and(|prev|
            prev > admissible_bytes
            && (admissible_bytes < effective_before || prev - admissible_bytes >= material_fall));
        let stalled = previous.as_ref().is_some_and(|p|
            p.admissible_bytes.is_some_and(|a| a >= budget_bytes)
            && admissible_bytes >= budget_bytes
            && !material_fell);
        let stall_passes = match (&previous, stalled) { (Some(p), true) => p.stall_passes.saturating_add(1), _ => 0 };
        // BR#24197 — the FLOOR-leg half of the same proof. The budget leg had
        // the BR#6992 stall counter, but a floor-held hold (`available <
        // floor`) had NO zero-progress detector: a ladder that errors every
        // visit while the volume stays under its floor holds admission
        // forever with nothing counting, nothing wedging and nothing
        // alarming — the pass looks "reclamation continues" while zero bytes
        // can ever free. Same law as the budget leg: a pass counts only when
        // the floor leg held AND free space did not rise at all (statvfs is
        // exact — any rise is real reclaim/external progress and resets the
        // proof), and reaching `STALL_PASSES` feeds the wedge verdict.
        let prev_available = previous.as_ref().map(|p| p.available_bytes);
        let floor_stalled = available_bytes < floor
            && prev_available.is_some_and(|prev| prev < floor && available_bytes <= prev);
        let floor_stall_passes = match (&previous, floor_stalled) { (Some(p), true) => p.floor_stall_passes.saturating_add(1), _ => 0 };
        // BR#6992 — the self-reverting budget escalation (see BudgetEscalation):
        // carry a still-valid one, drop it when the config changed or the
        // overage it relieved has cleared, grant/bump one only on proven stall
        // with real headroom — the floor is never relaxed, the margin stays
        // free, and every grant is loud (status + gateway alarm + hub-visible
        // resource fence while the budget leg holds).
        let mut escalation = carried;
        if escalation.is_some() && admissible_bytes < budget_bytes { escalation = None; }
        let safety_headroom = available_bytes >= floor.saturating_add(margin);
        if admissible_bytes >= budget_bytes && safety_headroom {
            if stall_passes >= STALL_PASSES {
                // the ENTRY grant/bump: proven stall (the relief is never
                // granted without the 8-pass absorbing-deadlock proof).
                let to_bytes = admissible_bytes.saturating_add(ESCALATION_SLACK);
                if escalation.as_ref().is_none_or(|e| e.to_bytes < to_bytes) {
                    let bumps = escalation.as_ref().map(|e| e.bumps).unwrap_or(0);
                    escalation = Some(BudgetEscalation { from_bytes: budget_bytes, to_bytes, at: now_ms(), passes: stall_passes, bumps });
                }
            } else if let Some(active) = &escalation {
                // BR#23913 — the escalation SERVO. The Nov-30 recurrence: a
                // point-in-time grant was absorbed within hours by
                // preserved→admissible reclassification (which raises
                // admissible one-for-one while managed/available stay flat —
                // bookkeeping, not physical frees), re-parking dispatch
                // behind a relief that had already been granted. While the
                // budget leg still holds at the ESCALATED budget (admissible
                // ≥ effective), MAINTAIN the relief: bump to
                // admissible + ESCALATION_SLACK. The 8-pass proof is the
                // ENTRY condition only — the servo prevents re-absorption of
                // an already-granted relief, it never grants a fresh one.
                // Reversion semantics are unchanged (below-base-budget or
                // config change drops it), and the floor/margin safety legs
                // gate the bump exactly as they gate the entry grant.
                if admissible_bytes >= active.to_bytes {
                    let to_bytes = admissible_bytes.saturating_add(ESCALATION_SLACK);
                    if active.to_bytes < to_bytes {
                        escalation = Some(BudgetEscalation { from_bytes: budget_bytes, to_bytes, at: now_ms(), passes: active.passes, bumps: active.bumps.saturating_add(1) });
                    }
                }
            }
        }
        let effective_budget = escalation.as_ref().map(|e| e.to_bytes).unwrap_or(budget_bytes);
        let admission = if admissible_bytes >= effective_budget || available_bytes < floor {
            let note = escalation.as_ref().map(|e| e.note()).unwrap_or_default();
            // BR#24197 — the floor value (and which leg is holding) is IN the
            // reason: a floor-held hold must be diagnosable from the reason
            // string alone, first-hand.
            Admission::Held { reason: format!("workspace disk budget: {} bytes owned ({} preserved in errored/retained resources, {} admissible), {} cache, {} retained evidence, {} budget{}, {} available, {} floor{}; reclamation continues", managed_bytes, preserved_bytes, managed_bytes.saturating_sub(preserved_bytes), cache_bytes, evidence_bytes, effective_budget, note, available_bytes, floor, if available_bytes < floor { " — FLOOR LEG: free space below floor" } else { "" }) }
        } else { Admission::Ready };
        // BR#14716 — the silent wedge: `retained == resources` (EVERY record
        // errored) with a held admission means the reclaim ladder cannot
        // advance at all — zero bytes can ever free while every pass errors
        // every record it visits. Observed live on the gateway: 695/695
        // records errored, pending 684, byte-identical status across hours,
        // and the ONLY trace was this same INFO reason string in the gateway
        // log — no per-record error ever surfaced, no alarm fired, the board
        // read "idle". Surface the head of the actual per-record errors on
        // the status (so `workspaces status` names WHY, first-hand) and
        // persist the wedge verdict alongside them. BR#6992 generalizes the
        // verdict from "all records errored" to "zero reclaim progress":
        // the 2026-11-27 starve wedged at 559/2478 errored — the all-errored
        // shape never fired while admissible, pending and retained stayed
        // byte-identical for hours.
        let errors: Vec<(String, String)> = records.iter().filter(|r| r.error.is_some())
            .map(|r| (r.id.clone(), r.error.clone().unwrap_or_default())).collect();
        // BR#24197 — the census totals include per-record faults: a record
        // that cannot be listed/parsed is an errored record for every
        // purpose (retained count, wedge math, error head); it simply cannot
        // appear as a classified row. Du-demoted records (see `du_faults`)
        // are ALREADY inside `records`, so they count as errored without
        // adding to `resources` — a census that cannot measure ANY record
        // (every du faulted) is itself the marathon wedge signature.
        let faulted = census_faults.len();
        let du_failed = du_faults.len();
        let total_records = records.len() + faulted;
        let errored = errors.len() + faulted + du_failed;
        let wedge = matches!(admission, Admission::Held { .. })
            && ((errored > 0 && errored == total_records)
                || stall_passes >= STALL_PASSES
                || floor_stall_passes >= STALL_PASSES);
        let status = Status { observed_at: now_ms(), last_reconciled_at: now_ms(), managed_bytes, cache_bytes, evidence_bytes,
            reclaimed_bytes,
            resources: total_records, pending, retained: errored, budget_bytes, available_bytes, admission,
            wedge: wedge.then_some(true),
            error_head: errors.into_iter().chain(census_faults).chain(du_faults).take(10).collect(),
            admissible_bytes: Some(admissible_bytes),
            preserved_bytes, stall_passes, escalation,
            floor_stall_passes,
            pass_progress: pass_progress.map(|mut p| { p.running = false; p.updated_at = now_ms(); p }),
            class_bytes, overdue_disposal_bytes, overdue_disposal_records };
        self.write_status(&status)?;
        // BR#22634 — refill the journal recovery reserves while the volume
        // is healthy (comfortably above the floor): a drained reserve is
        // what carried the journal writes through the last full-volume
        // wedge. Best effort by contract.
        // BR#24029 — refill whenever the fill can actually succeed
        // (available >= reserve), not only while the volume is comfortably
        // healthy: on a re-filling volume the drawn reserve must come back
        // the moment any leg frees reserve-room, or the next full-volume
        // spiral re-kills the journal. A fill below the reserve size fails
        // harmlessly (best-effort temp write), so the relaxed gate cannot
        // wedge anything. The floor still gates admission above.
        if available_bytes >= journal::reserve_bytes() {
            journal::ensure_reserve(&gateway_pipeline::root(&self.cfg)?);
            journal::ensure_reserve(Path::new(&self.cfg.workdir));
        }
        Ok(status)
    }
    /// BR#19525 — serialised status.json writer. The full inventory pass and
    /// the bounded admission sampler are both writers of this proof file, so
    /// both route through this best-effort lock (short retry, then an atomic
    /// write anyway — journal::write_file never tears).
    fn write_status(&self, status: &Status) -> Result<(), String> {
        let bytes = serde_json::to_vec(status).map_err(|e| e.to_string())?;
        for _ in 0..10 {
            if let Ok(Some(_guard)) = self.status_lock() {
                return journal::write_file_without_reserve(&self.ledger.join("status.json"), &bytes);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        journal::write_file_without_reserve(&self.ledger.join("status.json"), &bytes)
    }
    /// BR#25342 — the proof writers' lock: acquire WITHOUT the reserve draw,
    /// unlike the per-record ladder locks (whose draws are the mechanism that
    /// keeps the ladder journaling on a full volume). The proof writers must
    /// never spend the ladder's survival budget; their failure mode stays
    /// the normal best-effort one (drop the stamp, age the proof).
    fn status_lock(&self) -> Result<Option<worker_session::Lock>, String> {
        worker_session::Lock::acquire_without_reserve(&self.ledger.join("status.lock"))
    }
    /// BR#24197 — best-effort LIVE crawl stamp: merges ONLY the
    /// pass_progress field into the CURRENT status proof, inside the same
    /// status lock the sampler writes through, so the sampler's freshness
    /// and admission fields are never clobbered and the two writers stay
    /// exclusive. Best effort by contract: a lock/stat/read miss just skips
    /// the stamp — the pass never blocks on visibility.
    fn stamp_progress(&self, progress: &PassProgress) {
        let Ok(_guard) = self.status_lock() else { return };
        let Ok(bytes) = fs::read(self.ledger.join("status.json")) else { return };
        let Ok(mut status) = serde_json::from_slice::<Status>(&bytes) else { return };
        status.pass_progress = Some(progress.clone());
        let Ok(stamped) = serde_json::to_vec(&status) else { return };
        let _ = journal::write_file_without_reserve(&self.ledger.join("status.json"), &stamped);
    }
    /// BR#24029 — opportunistic reserve refill whenever the fill can
    /// actually succeed (`available >= reserve`). measure() refills at the
    /// END of a pass; this runs after every visited record so a mid-pass
    /// deletion makes its freed blocks usable by the rest of the SAME pass.
    /// Best effort by contract: ensure_reserve never fails its caller, and
    /// a statvfs miss just skips the attempt.
    fn refill_reserve(&self) {
        if journal::reserve_bytes() == 0 { return; }
        let Ok(available) = available_bytes(&self.ledger) else { return };
        if available >= journal::reserve_bytes() {
            if let Ok(root) = gateway_pipeline::root(&self.cfg) { journal::ensure_reserve(&root); }
            journal::ensure_reserve(Path::new(&self.cfg.workdir));
        }
    }
    /// BR#19525 — bounded admission sampling, decoupled from the slow reclaim
    /// ladder. A full `reconcile` pass can run for minutes on a crowded
    /// workspace (`du` per record, up to 30s each) while dispatch only needs
    /// to know whether admission is still open. This re-proofs admission from
    /// the LAST full inventory plus a first-hand filesystem capacity check:
    /// it never re-measures with `du`, never advances the ladder and never
    /// takes a resource lock — the slow pass stays the sole reclamation
    /// owner. A stale, corrupt or missing proof, or a sampling failure, is an
    /// error — nothing is written and the old proof ages out, so admission
    /// fails closed exactly as before.
    pub fn refresh_admission(&self) -> Result<Status, String> {
        let (budget, floor) = Self::budget_floor();
        self.refresh_admission_with(budget, floor)
    }
    pub fn refresh_admission_with(&self, budget_bytes: u64, floor: u64) -> Result<Status, String> {
        let mut status: Status = serde_json::from_slice(&fs::read(self.ledger.join("status.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let Some(admissible_bytes) = status.admissible_bytes else {
            return Err("workspace inventory has not yet been measured; admission sampling unavailable".into());
        };
        status.available_bytes = available_bytes(&self.allocations)?;
        // BR#6992 — the sampler never GRANTS an escalation: it has no fresh
        // inventory and does no stall counting — the full pass is the sole
        // grant authority. It only HONOURS a still-valid one (same configured
        // budget) so the sampler and the full pass can never disagree about
        // what "held" means while an escalation is active. The floor leg is
        // re-evaluated first-hand from statvfs either way.
        let escalation = status.escalation.clone()
            .filter(|e| e.from_bytes == budget_bytes && e.to_bytes > budget_bytes);
        let effective_budget = escalation.as_ref().map(|e| e.to_bytes).unwrap_or(budget_bytes);
        status.escalation = escalation;
        status.admission = if admissible_bytes >= effective_budget || status.available_bytes < floor {
            let note = status.escalation.as_ref().map(|e| e.note()).unwrap_or_default();
            Admission::Held { reason: format!("workspace disk budget: {} bytes owned ({} preserved in errored/retained resources, {} admissible), {} cache, {} retained evidence, {} budget{}, {} available; reclamation continues", status.managed_bytes, status.preserved_bytes, admissible_bytes.saturating_sub(status.cache_bytes).saturating_sub(status.evidence_bytes), status.cache_bytes, status.evidence_bytes, effective_budget, note, status.available_bytes) }
        } else { Admission::Ready };
        // The record counters are re-derived cheaply from the journalled
        // records; byte totals stay as last fully measured.
        // BR#24197 — the listing is per-record fault-tolerant here TOO: the
        // sampler is the second status writer, and one corrupt record used
        // to kill it on the same tick it killed the pass — both writers
        // dying together is exactly why the proof aged out and dispatch
        // fenced (the Dec-1 "dead again" class). A faulted record counts as
        // errored in the census; admission still re-proofs.
        let (records, listing_faults) = self.records_with_faults()?;
        let faulted = listing_faults.len();
        let errors: Vec<(String, String)> = records.iter().filter(|r| r.error.is_some())
            .map(|r| (r.id.clone(), r.error.clone().unwrap_or_default())).collect();
        status.resources = records.len() + faulted;
        status.pending = records.iter().filter(|r| !matches!(r.phase, Phase::InUse { .. } | Phase::Removed { .. } | Phase::Cached { .. })).count();
        status.retained = errors.len() + faulted;
        // BR#24611 §5.4 — the obligations summary re-derives cheaply from the
        // journalled records (deadlines + phases, no du): unfenced
        // (error-free) records past their disposal deadline. The class byte
        // totals stay as the last full census measured them — the same law
        // as every other byte total in the sampler.
        let now = now_ms();
        let overdue: Vec<&Resource> = records.iter().filter(|record| record.error.is_none()
            && matches!(Self::obligation(record), Obligation::Dispose { deadline } if now > deadline)).collect();
        status.overdue_disposal_records = overdue.len();
        status.overdue_disposal_bytes = overdue.iter().map(|record| record.observed_bytes).fold(0u64, u64::saturating_add);
        // BR#6992 — the zero-progress wedge verdict generalizes here too
        // (stall passes are carried from the full pass; the sampler never
        // advances the ladder, so it never counts stalls). BR#24197 — the
        // floor-leg proof and per-record faults feed the same verdict.
        status.wedge = (matches!(status.admission, Admission::Held { .. })
            && ((errors.len() + faulted > 0 && errors.len() + faulted == records.len() + faulted)
                || status.stall_passes >= STALL_PASSES
                || status.floor_stall_passes >= STALL_PASSES)).then_some(true);
        status.error_head = errors.into_iter().chain(listing_faults).take(10).collect();
        status.observed_at = now_ms();
        self.write_status(&status)?;
        Ok(status)
    }
    pub fn report(&self) -> Result<serde_json::Value, String> {
        let mut checkpoints = serde_json::Map::new();
        if let Ok(entries) = fs::read_dir(self.ledger.join("checkpoints")) {
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                checkpoints.insert(path.file_stem().ok_or("checkpoint receipt filename missing")?.to_string_lossy().into_owned(), value);
            }
        }
        Ok(json!({"status":self.status().ok(),"resources":self.records()?,"checkpoints":checkpoints}))
    }
}

fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git"); cmd.current_dir(path).args(args).env("GIT_TERMINAL_PROMPT", "0");
    let out = run_with_timeout(cmd, 40)?;
    if !out.status.success() { return Err(format!("workspace Git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr))); }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}
fn allocation_path(record:&Resource)->&Path {
    match &record.phase {
        Phase::Deleting {trash,..}=>trash,
        Phase::Removing {trash,..} if trash.exists()=>trash,
        _=>record.location.root(),
    }
}
fn accounting_path(path: &Path) -> PathBuf {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        path.to_path_buf()
    } else {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }
}
fn minimal_roots(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by_key(|path|(path.components().count(),path.clone()));
    let mut result:Vec<PathBuf>=Vec::new();
    for path in paths {if !result.iter().any(|root|path.starts_with(root)) {result.push(path);}}
    result
}
// BR#23913 — the disposable CLASS, one list for the fence and the sweep:
// `layers` and `dist` join `target`/`node_modules` (BR#14740's class ruling)
// with live receipts from the 2026-11-30 zero-free park — superpositional's
// own .gitignore declares `layers/` "Native layers (large binaries —
// downloaded/built in CI)" and bridge's declares `packages/webapp/dist/`
// "built at deploy time ([build] hook in worker/wrangler.toml)". Both are
// gitignored build output the repositories themselves document as
// CI-recreatable; fencing a whole tree on them was the circular deadlock
// (disk held by grace trees whose only "value" was regenerable cache,
// dispatch parked by the very disk it held). Files (`.env`) and unknown
// directory names stay fenced exactly as before.
fn disposable(name: &str) -> bool { matches!(name, "target" | "node_modules" | ".git" | "layers" | "dist") }
fn repositories(path: &Path, result: &mut Vec<PathBuf>) -> Result<(), String> {
    if !path.exists() { return Ok(()); }
    if path.join(".git").exists() { result.push(path.to_path_buf()); }
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !disposable(&entry.file_name().to_string_lossy()) && entry.file_type().map_err(|e| e.to_string())?.is_dir() { repositories(&entry.path(), result)?; }
    }
    Ok(())
}
fn uncovered_inputs(path: &Path, repositories: &[PathBuf]) -> Result<bool, String> {
    if !path.exists() { return Ok(false); }
    if repositories.iter().any(|repo| path.starts_with(repo)) { return Ok(false); }
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            if uncovered_inputs(&entry.path(), repositories)? { return Ok(true); }
        } else { return Ok(true); }
    }
    Ok(false)
}
// The Bridge worker test command emits this ignored Wrangler dry-run output.
// Check the committed build declaration and the generated directory shape so
// arbitrary ignored inputs in the same workspace retain their existing fence.
fn is_bridge_worker_bundle(repository: &Path, bundle: &Path) -> Result<bool, String> {
    if !is_ignored_output(repository, bundle, ".kb-bundle")? {
        return Ok(false);
    }
    let Some(manifest) = git(repository, &["show", "HEAD:packages/worker/package.json"]).ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok()) else { return Ok(false); };
    if manifest["name"] != "bridge-worker"
        || !manifest["scripts"]["test"].as_str().is_some_and(|script| script.contains("wrangler deploy --dry-run --outdir ../../.kb-bundle")) {
        return Ok(false);
    }
    for entry in fs::read_dir(bundle).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map_err(|e| e.to_string())?.is_file()
            || !matches!(entry.file_name().to_str(), Some("README.md" | "index.js" | "index.js.map")) {
            return Ok(false);
        }
    }
    Ok(bundle.join("index.js").is_file()
        && fs::read_to_string(bundle.join("README.md")).is_ok_and(|readme| {
            readme.starts_with("This folder contains the built output assets for the worker \"bridge\" generated at ")
        }))
}

fn is_ignored_output(repository: &Path, path: &Path, relative: &str) -> Result<bool, String> {
    if !path.is_dir() || path.canonicalize().map_err(|e| e.to_string())? != path
        || git(repository, &["check-ignore", "--", relative]).is_err() {
        return Ok(false);
    }
    Ok(git(repository, &["ls-files", "--", relative])?.is_empty())
}

// Cargo explicitly marks target directories as reproducible caches. Scope
// the nested allowance to the Bridge CLI's declared package path.
fn is_bridge_cli_target(repository: &Path, target: &Path) -> Result<bool, String> {
    if !is_ignored_output(repository, target, "packages/cli/target")?
        || !git(repository, &["show", "HEAD:packages/cli/Cargo.toml"]).is_ok_and(|manifest| {
            manifest.lines().any(|line| line.trim() == "name = \"bridge-cli\"")
        }) {
        return Ok(false);
    }
    Ok(legacy::cache_tag(target))
}

// BR#23913 — the webapp's build output, declared by the committed worker
// wrangler.toml [build] hook that builds @bridge/webapp into
// packages/webapp/dist at deploy time. The same declared-build-output
// contract .kb-bundle follows: the repository's own committed config is
// the authority that this path is regenerable build exhaust, never unique
// evidence (the 2026-11-30 park's live refusal class).
fn is_bridge_webapp_dist(repository: &Path, dist: &Path) -> Result<bool, String> {
    if !is_ignored_output(repository, dist, "packages/webapp/dist")? {
        return Ok(false);
    }
    Ok(git(repository, &["show", "HEAD:packages/worker/wrangler.toml"]).is_ok_and(|config| {
        config.contains("cd ../webapp") && config.contains("vite build")
    }))
}

pub(super) fn unpreserved_ignored_inputs(path: &Path, discarded: bool) -> Result<(), String> {
    // BR#22672 — a recorded discard receipt already captured the ignored
    // inventory (paths and evidence class) before the ladder ran; this
    // value fence stands down for that tree.
    if discarded { return Ok(()); }
    // BR#23913 — a vanished path carries no evidence to fence: the guard
    // passes (there is nothing left to preserve) so a partial external
    // delete completes its removal instead of churning spawn-ENOENT on
    // every pass (the stale-snapshot wedge: git()'s current_dir(path)
    // ENOENTs once the tree behind a Reclaimable/Removing record dies).
    if !path.is_dir() { return Ok(()); }
    let ignored=git(path,&["ls-files","--others","--ignored","--exclude-standard","--directory","-z"])?;
    // BR#14740 — recreatable caches are disposable BY CLASS, not by per-allocation
    // declaration: node_modules/target (the exact names `disposable()` sanctions
    // and `retire_disposable_children` journally removes) rebuild from committed
    // lockfiles — they are cache, never unique evidence. Fencing the whole
    // allocation on them is the 2026-11-15 gateway deadlock: ~100GB of a
    // 100GiB budget was node_modules/.worktrees/layers-class cache retained by
    // THIS check while the disk held 308GB free and dispatch starved. The
    // retention fence exists for unique evidence (.env, measurement outputs,
    // uncommitted source); a cache basename must never wedge the ladder.
    // BR#23913 — `layers` and `dist` join the class with live receipts (the
    // 2026-11-30 zero-free park): the repositories' own committed .gitignore
    // rules declare them downloaded/built-in-CI and built-at-deploy-time
    // build output — recreatable cache, not evidence. `.worktrees/` and any
    // other unknown basename stay fenced below — unknowns are evidence until
    // proven otherwise.
    if let Some(input)=ignored.split('\0').find(|input| {
        !input.is_empty() && !disposable(input.trim_end_matches('/').rsplit('/').next().unwrap_or(""))
    }) {
        return Err(format!("ignored input is not a declared disposable allocation; source retained: {input}"));
    }
    Ok(())
}
fn verify_layout(record:&Resource,discarded:bool)->Result<(),String> {
    if let Location::Managed {root}=&record.location {
        // BR#22672 — layout drift fences WHAT the tree holds for the future;
        // a discard-bound tree has no future — the receipt is the authority.
        if discarded { return Ok(()); }
        for entry in fs::read_dir(root).map_err(|e|e.to_string())? {
            let entry=entry.map_err(|e|e.to_string())?;
            if !matches!(entry.file_name().to_str(),Some("work"|"tmp"|"cache"|"logs")) {return Err("workspace contains unregistered inputs outside its source directory; retained".into());}
        }
    }
    Ok(())
}
fn verify_published_source(path: &Path, discarded: bool) -> Result<(), String> {
    // BR#22672 — a recorded discard receipt already captured exactly what
    // this fence guards (local changes, refs outside HEAD, an unpublished
    // HEAD); the receipt is the explicit reset authority BR#14525 names.
    if discarded { return Ok(()); }
    // BR#23913 — a vanished repo has no unpublished HEAD to fence: the
    // guard passes so a partially deleted tree completes its removal
    // instead of churning spawn-ENOENT on stale snapshot paths.
    if !path.is_dir() { return Ok(()); }
    if !git(path, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])?.is_empty() {
        return Err("workspace has local changes; source retained".into());
    }
    if path.join(".git").is_dir() {
        // A standalone clone's refs disappear with the directory.
        for tip in git(path, &["for-each-ref", "--format=%(objectname)", "refs/heads/", "refs/tags/", "refs/stash"])?.lines() {
            git(path, &["merge-base", "--is-ancestor", tip, "HEAD"])
                .map_err(|_| "workspace has local refs outside HEAD; source retained".to_string())?;
        }
    }
    let head = git(path, &["rev-parse", "HEAD"])?;
    let published_candidates = git(path, &["for-each-ref", "--contains", &head, "--format=%(objectname)", "refs/remotes/origin"])?;
    let candidates: std::collections::HashSet<_> = published_candidates.lines().collect();
    let remote = git(path, &["ls-remote", "--heads", "origin"])?;
    for line in remote.lines() {
        let Some((tip, reference)) = line.split_once('\t') else { continue; };
        if reference.starts_with("refs/heads/bridge-checkpoints/") { continue; }
        if tip == head || candidates.contains(tip) {
            return Ok(());
        }
    }
    Err("workspace HEAD is not reachable from a published branch; source retained".into())
}
fn verify_inputs(record:&Resource,snapshots:&[Snapshot],discarded:bool)->Result<(),String> {
    if let Location::OwnedDisposable { root, .. } = &record.location {
        if root.file_name().and_then(|name| name.to_str()) == Some(".kb-bundle")
            && !is_bridge_worker_bundle(root.parent().ok_or("worker bundle repository missing")?, root)? {
            return Err("worker bundle no longer matches the declared build output; retained".into());
        }
        if root.ends_with("packages/cli/target")
            && !is_bridge_cli_target(root.ancestors().nth(3).ok_or("CLI target repository missing")?, root)? {
            return Err("CLI target no longer matches the declared Cargo cache; retained".into());
        }
        return Ok(());
    }
    if let Location::GeneratedCache { root, legacy_scope } = &record.location {
        if legacy_scope.is_some() {
            if !legacy::is_nested_cache(root)? {
                return Err("legacy cache no longer matches its disposal proof".into());
            }
            legacy::no_nested_mounts(root)?;
        }
        return Ok(());
    }
    verify_layout(record,discarded)?;
    // BR#22672 — the discard receipt covers the unpublished value the
    // scratch/ignored fences guard; they stand down for this tree.
    if discarded { return Ok(()); }
    let paths:Vec<_>=snapshots.iter().map(|s|s.path.clone()).collect();
    if uncovered_inputs(&record.location.work(),&paths)? {return Err("new unpublished scratch inputs arrived before retirement; retained".into());}
    for snapshot in snapshots {unpreserved_ignored_inputs(&snapshot.path,false)?;}
    Ok(())
}
fn remove_tree(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => Err("workspace root became a symlink; retained".into()),
        Ok(_) => fs::remove_dir_all(path).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}
fn disk_bytes(path: &Path) -> Result<u64, String> {
    if !path.exists() { return Ok(0); }
    let mut command = Command::new("du"); command.args(["-sk"]).arg(path);
    let output = run_with_timeout(command, 30)?;
    if !output.status.success() {
        // Active builds unlink temporary files during inventory. Their vanished
        // bytes are expendable and the captured total is conservative. Any
        // permission/I/O/other error still makes admission fail closed.
        let error=String::from_utf8_lossy(&output.stderr);
        if error.trim().is_empty() || !error.lines().all(|line| line.to_ascii_lowercase().contains("no such file or directory")) {
            return Err(format!("workspace disk inventory failed: {error}"));
        }
    }
    String::from_utf8_lossy(&output.stdout).split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).map(|n| n.saturating_mul(1024)).ok_or("workspace disk inventory malformed".into())
}
/// Free bytes visible to unprivileged writers on the filesystem containing
/// `path` (BR#6992: shared by workspace admission and the advertised
/// inventory — one measurement, one floor, one truth).
pub(super) fn available_bytes(path: &Path) -> Result<u64, String> {
    // BR#24197 — hermetic floor-leg proofs: the zero-progress stall law is
    // keyed on real statvfs (any rise is real progress), so an ambient
    // page-level wobble on a busy volume resets the proof mid-test. Test
    // builds may pin the reading; production always measures.
    #[cfg(test)]
    if let Some(pinned) = TEST_PINNED_AVAILABLE_BYTES.with(|cell| cell.get()) { return Ok(pinned); }
    #[cfg(unix)] {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 { return Err(io::Error::last_os_error().to_string()); }
        let stat = unsafe { stat.assume_init() };
        Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(not(unix))] Err("workspace filesystem capacity is unavailable".into())
}

#[cfg(test)]
thread_local! {
    /// Test pin for `available_bytes` — `Some` short-circuits the statvfs
    /// read on the calling test's thread only.
    static TEST_PINNED_AVAILABLE_BYTES: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
/// Pin (or release) the statvfs reading for the floor-leg proofs.
#[cfg(test)]
pub(super) fn pin_available_bytes(value: Option<u64>) {
    TEST_PINNED_AVAILABLE_BYTES.with(|cell| cell.set(value));
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;

/// BR#25360 — minimal SHA-256 (FIPS 180-4) for evidence content identity:
/// the shared store dedups payload by content hash. Not a security
/// boundary; the same in-repo-primitive convention as the journal's
/// `stable_key` (a persistence contract not delegated to a dependency),
/// with the standard known-answer vectors proved in the tests.
struct Sha256 { state: [u32; 8], buffer: [u8; 64], buffered: usize, length: u64 }
impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    fn new() -> Self {
        Sha256 { state: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19], buffer: [0; 64], buffered: 0, length: 0 }
    }
    fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        self.absorb(data);
    }
    /// The compression core: fills the 64-byte block buffer, compresses
    /// whole blocks, keeps the tail. (Padding reuses it without counting
    /// length — `length` is already folded into the padded bits below.)
    fn absorb(&mut self, mut data: &[u8]) {
        if self.buffered > 0 {
            let take = (64 - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }
    fn finish_hex(mut self) -> String {
        let bits = self.length.wrapping_mul(8);
        self.absorb(&[0x80]);
        while self.buffered != 56 { self.absorb(&[0]); }
        self.absorb(&bits.to_be_bytes());
        self.state.iter().map(|word| format!("{word:08x}")).collect()
    }
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (word, chunk) in w.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for t in 16..64 {
            let s0 = w[t - 15].rotate_right(7) ^ w[t - 15].rotate_right(18) ^ (w[t - 15] >> 3);
            let s1 = w[t - 2].rotate_right(17) ^ w[t - 2].rotate_right(19) ^ (w[t - 2] >> 10);
            w[t] = w[t - 16].wrapping_add(s0).wrapping_add(w[t - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for t in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(Self::K[t]).wrapping_add(w[t]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g; g = f; f = e; e = d.wrapping_add(temp1);
            d = c; c = b; b = a; a = temp1.wrapping_add(temp2);
        }
        let deltas = [a, b, c, d, e, f, g, h];
        for (state, delta) in self.state.iter_mut().zip(deltas) { *state = state.wrapping_add(delta); }
    }
}
