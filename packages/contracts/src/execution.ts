/** Durable executor protocol, v1. Transport activity is not action progress. */
import { z } from "zod";
import { StartupWaitSchema } from "./startup.ts";
import { ExecutorNotReadySchema } from "./executor-readiness.ts";

export const EXECUTION_POLICY_VERSION = 1;
export const EXECUTOR_READINESS_PROTOCOL = "worker-ready-v2";
export const EXECUTION_LEASE_MS = 120_000;
/** BR#23275 — the retry-budget quiet window (Ray's nothing-languishes law:
 * "retry_budget should not permanently starve"). A budget hold fences
 * RECENT exhaustions, never a lifetime: after this much quiet — no fresh
 * charge, no fresh attempt — the hold releases exactly ONE fresh attempt.
 * A charged fresh failure re-stamps the clock and re-fences for a full
 * window, so decay can never become a retry storm: a permanently failing
 * task retries at most once per window. This supersedes BR#17396's "age is
 * never a permit" for the starvation tail only — permit and accepted-
 * diagnosis dispositions remain the primary, evidence-backed exits; the
 * quiet release is the bounded backstop a dead fleet cannot starve on. */
export const EXECUTION_BUDGET_DECAY_MS = 6 * 3_600_000;

/** BR#23808 — the no-languish decay windows (Ray's law: "capacity is either
 *  actively used or released, NEVER held for work not in flight"). The two
 *  admission-hold classes that had no exit of their own get the same
 *  quiet-window law as retry_budget: a provider_route or unknown_operations
 *  hold whose last durable activity is older than its class window is
 *  starvation, not pacing — the hold releases exactly one fresh dispatch,
 *  whose begin re-arms the clock; a fresh failure re-fences for a full
 *  window. Decay can never become a storm: a permanently failing route
 *  retries at most once per window. */
export const EXECUTION_PROVIDER_ROUTE_DECAY_MS = 24 * 3_600_000;
export const EXECUTION_UNKNOWN_OPERATIONS_DECAY_MS = 48 * 3_600_000;
/** BR#8821 — the typed account_action incident window. Much shorter than
 *  route decay: the incident's For Me ask fires immediately, and once this
 *  quiet window lapses ONE fresh dispatch of the exact configured request is
 *  the verification probe. Its observed success (never a human answer, a TTL
 *  or a stale receipt) is the only incident resolution. */
export const EXECUTION_PROVIDER_ACCOUNT_DECAY_MS = 30 * 60_000;
const text = z.string().min(1).max(4000);
const sha = z.string().regex(/^[a-f0-9]{40,64}$/);
export const ReasoningTierSchema = z.enum(["small", "medium", "large"]);
export type ReasoningTier = z.infer<typeof ReasoningTierSchema>;
export const ExecutionRequirementsSchema = z.object({
  tier: ReasoningTierSchema.default("small"),
  tools: z.array(text).default([]),
  environment: z.array(text).default([]),
  host: text.optional(),
});
export type ExecutionRequirements = z.infer<typeof ExecutionRequirementsSchema>;
export const WorkerReadinessSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("unprovisioned") }),
  z.object({ kind: z.literal("provisioned"), label: text }),
]);
export const ExecutorStartBarrierSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("cooldown"), fingerprint: text, failures: z.number().int().min(1).max(2), until_ts: z.number().int(), reason: text }),
  z.object({ kind: z.literal("repair_required"), fingerprint: text, failures: z.number().int().positive(), reason: text }),
]);
export type ExecutorStartBarrier = z.infer<typeof ExecutorStartBarrierSchema>;
/** Compatibility boundary for old runners that wrapped resource failures in
 * an identity gate. Identity-gated resource failures that change neither
 * credential nor configuration recover through a bounded cooldown: the
 * scratch-directory ENOSPC, profile-provisioning ENOSPC, and the orphaned
 * config.lock refusal. Missing keys, failed signatures and arbitrary gate
 * failures remain prerequisites. */
export function isSigningScratchResourceFailure(reason: string): boolean {
  return reason.includes("sign-check scratch dir: No space left on device (os error 28)");
}
/** BR#6992 — same ENOSPC-wrapped-in-a-gate class, raised by repo-local
 * identity provisioning (`git config user.name …`): the runner surfaces
 * git's stderr, so the OS error text in the reason is the evidence that a
 * full disk — not a broken identity — refused the gate. Without that
 * evidence a genuine identity failure remains a prerequisite. */
export function isIdentityProfileResourceFailure(reason: string): boolean {
  return reason.includes("gate: identity profile failed:") && reason.includes("No space left on device");
}
/** BR#6992 root-fix #2 — the stale-git-lockfile class: one killed writer
 * orphaning `<common-dir>/config.lock` on a shared clone refuses every
 * repo-scope `git config` of every worktree ("could not lock config file
 * …: File exists"), restart- and upgrade-proof. The resource heals (the
 * runner self-heals stale locks; a live writer holds its lock for
 * milliseconds), and the retry changes neither credential nor
 * configuration — so the OS error shape, surviving any wrapping, is the
 * evidence. Half the shape alone is not the shape. */
export function isStaleGitLockIdentityFailure(reason: string): boolean {
  return reason.includes("could not lock config file") && reason.includes("File exists");
}
/** BR#25163 — the resource-held begin refusal: while a gateway sits below
 * its workspace disk floor the begin gate refuses with the gateway's own
 * fence text ("gate: gateway readiness before begin: disk headroom: …
 * bytes free on … below the …-byte floor"). The fence is the designed
 * fail-closed admission hold — it clears on its own (the reclamation
 * servo) and a retry changes neither credential nor configuration — but
 * the refusal carries the "gate:" prefix, so the runner's classifier
 * stamps it failure_class "prerequisite" and nextExecutorStartBarrier
 * mints a repair_required barrier that persists long after the disk
 * crossed back over the floor (observed live 2026-12-04: ready=repair_
 * required, eligible=0, 73 todo parked, starve watch blind — the barrier
 * check returns before the resource check, masking a live hold too).
 * The begin-refusal wrapper plus the fence's byte shape is the evidence:
 * the bare fence text is already resource-classified by the runner, and
 * half the shape alone is not the shape. */
export function isResourceHeldBeginRefusal(reason: string): boolean {
  return reason.includes("gate: gateway readiness before begin: disk headroom: ")
    && reason.includes(" bytes free on ") && reason.includes("-byte floor");
}
/** The full evidence-bearing set a start barrier may recover from without a
 * changed credential or configuration: transport/scratch resource failures,
 * begin retries, identity-gated resource refusals, and resource-held begin
 * refusals. Consumers that must NOT treat a failure as a task prerequisite
 * use this predicate. */
export function isResourceRecoverableStartFailure(reason: string): boolean {
  return isSigningScratchResourceFailure(reason) || isBeginReadinessRetry(reason) || isIdentityProfileResourceFailure(reason) || isStaleGitLockIdentityFailure(reason) || isResourceHeldBeginRefusal(reason);
}
export function isBeginReadinessRetry(reason: string): boolean {
  // Older hubs used this same rejection for a temporary readiness hold and
  // a credential mismatch. A bounded retry still requires fresh hub proof.
  return reason.includes("gate: begin requires the provisioned worker from the runner's live readiness proof")
    || reason.includes("gate: gateway admission changed before begin; retry through the scheduler");
}
export function recoverResourceStartBarrier(barrier: ExecutorStartBarrier | null, now: number): ExecutorStartBarrier | null {
  return barrier?.kind === "repair_required" && isResourceRecoverableStartFailure(barrier.reason)
    ? nextExecutorStartBarrier(barrier, barrier.fingerprint, barrier.reason, now, "resource") : barrier;
}
export function nextExecutorStartBarrier(previous: ExecutorStartBarrier | null, fingerprint: string, reason: string, now: number, failureClass: "transport" | "prerequisite" | "resource" = "transport"): ExecutorStartBarrier {
  // Resource recovery changes neither credential nor configuration. Repeated
  // ENOSPC must back off, not permanently require a new identity fingerprint.
  if (failureClass === "resource" || isResourceRecoverableStartFailure(reason)) return ExecutorStartBarrierSchema.parse({
    kind: "cooldown", fingerprint, failures: 1, until_ts: now + 60_000, reason,
  });
  const failures = previous?.fingerprint === fingerprint ? previous.failures + 1 : 1;
  return ExecutorStartBarrierSchema.parse(failureClass === "prerequisite" || failures >= 3
    ? { kind: "repair_required", fingerprint, failures, reason }
    : { kind: "cooldown", fingerprint, failures, until_ts: now + 60_000 * failures, reason });
}
/** Typed provider-cause wire shape — mirrors the Rust transport classifier
 * (opencode v2.2.5 ACP adapter: `provider.auth` serializes as ACP -32000
 * AuthRequiredError; other session failures as -32603 with OBJECT data
 * `{service:"session", errorName:"provider.*"}`). The class comes only from
 * the adapter's typed discriminators — prose never classifies (BR#8821:
 * a generic failure string is not a quota proof). */
export const ProviderCauseClassSchema = z.enum(["account_action", "rate_limit", "route_unavailable", "provider_internal", "diagnostic"]);
export type ProviderCauseClass = z.infer<typeof ProviderCauseClassSchema>;
export const ProviderCauseSchema = z.object({
  class: ProviderCauseClassSchema,
  backend: z.string().default("opencode"),
  model: z.string().nullable().default(null),
  /** ACP JSON-RPC error code (-32000/-32603), never a guessed HTTP status. */
  code: z.number().int().nullable().default(null),
  /** Exact allowlisted adapter errorName (provider.quota, provider.auth, …). */
  error_name: z.string().nullable().default(null),
  /** Redacted provider message. */
  message: text,
  /** Redacted structured provider error data, object-valued where the
   * adapter provides it — never flattened into a lossy string. */
  data: z.unknown().optional(),
  evidence_line: text.nullable().default(null),
  at_ms: z.number().int().nonnegative(),
});
export type ProviderCause = z.infer<typeof ProviderCauseSchema>;
/** Only `account_action` (quota/auth) demands a human account action; the
 * other classes are contained on the route without an owner ask (BR#8822:
 * reuse/dedupe the account action, never widen it). */
export function isAccountActionCause(cause: ProviderCause | null | undefined): boolean {
  return cause?.class === "account_action";
}
/** Dedupe scope of one incident: class + provider route + config/credential
 * generation. Old success receipts cannot clear a new configuration's
 * incident; two classes on one route are two incidents. */
export function providerIncidentRouteKey(cause: Pick<ProviderCause, "class" | "backend" | "model">, configRevision: string): string {
  return `${cause.class}|${cause.backend}|${cause.model ?? ""}|${configRevision}`;
}
export function providerIncidentText(cause: Pick<ProviderCause, "class" | "backend" | "model">): string {
  const route = `${cause.backend}${cause.model ? `/${cause.model}` : ""}`;
  switch (cause.class) {
    case "account_action": return `${route}: provider account action required (quota or authentication)`;
    case "rate_limit": return `${route}: provider rate limit reached`;
    case "route_unavailable": return `${route}: provider route unavailable`;
    case "provider_internal": return `${route}: provider internal error`;
    case "diagnostic": return `${route}: unclassified provider error — evidence preserved`;
  }
}
/** BR#24530 — the closed resource-cause vocabulary. One class exists today:
 * `memory_ceiling`, the per-workspace systemd MemoryMax fence on the
 * bridge-worker unit. A terminal receipt carrying a resource cause says the
 * task could NOT complete for a named host resource (Ray directive
 * 2026-12-01: say so and escalate) — the release routes to a typed resource
 * wait, never plain todo churn, never the provider account-action owner
 * (resources are not provider incidents; ProviderCauseClass owns that set).
 */
export const ResourceCauseClassSchema = z.enum(["memory_ceiling"]);
export type ResourceCauseClass = z.infer<typeof ResourceCauseClassSchema>;
export const ResourceCauseSchema = z.object({
  class: ResourceCauseClassSchema,
  /** The enforced per-workspace ceiling (bytes) — kernel-read from the unit's
   *  own cgroup memory.max, never re-derived from config guesses. The number
   *  an escalation ask and any re-route matcher reads. */
  ceiling_bytes: z.number().int().positive(),
  /** Host RAM+swap observed at the fence (bytes), when probed. */
  total_memory_bytes: z.number().int().nonnegative().optional(),
  /** One-line kernel evidence: memcg oom/oom_kill counter deltas under the
   *  armed MemoryMax. Counters and a ceiling only — no secrets, no prose
   *  classification. */
  evidence_line: text,
  at_ms: z.number().int().nonnegative(),
});
export type ResourceCause = z.infer<typeof ResourceCauseSchema>;
/** A resource cause is always a host-resource failure demanding escalation
 *  (ask or re-route), independent of provider incidents: any class in the
 *  closed set means "this task cannot complete where it currently runs". */
export function isResourceCause(resource: ResourceCause | null | undefined): boolean {
  return resource != null;
}
export const ModelCapabilitySchema = z.object({
  tier: ReasoningTierSchema,
  tools: z.array(text),
  environment: z.array(text),
  backend: z.enum(["opencode", "kiro", "interactive"]).default("opencode"),
  model: z.string().nullable().default(null),
  config_revision: text.default("legacy"),
  capacity: z.number().int().min(1).max(64).default(1),
  projects: z.array(text).default(["*"]),
  availability: z.discriminatedUnion("kind", [
    z.object({ kind: z.literal("usable") }),
    z.object({ kind: z.literal("unavailable"), reason: text }),
    z.object({ kind: z.literal("disabled") }),
  ]).default({ kind: "usable" }),

});
export const ExecutorCapabilitiesSchema = ModelCapabilitySchema.extend({ alternatives: z.array(ModelCapabilitySchema).max(20).default([]), worker: WorkerReadinessSchema.default({ kind: "unprovisioned" }), inventory_revision: z.union([z.literal(1), z.literal(2)]).optional(),
  runtime: z.object({
    version: z.string().min(1).max(80),
    commit: z.string().max(64).nullable(),
    channel: z.enum(["main", "stable"]).nullable(),
  }).optional(),
  admission_hold: z.object({
    kind: z.literal("update_handoff"), reason: text,
    target: z.string().regex(/^[0-9a-f]{40}$/).nullish(),
    deadline: z.number().int().nonnegative().nullish(),
  }).optional(),
  /** BR#6992 — additive resource fence (old hubs strip the field and still
   * fail closed on the masked model availability): the gateway cannot claim
   * work because a local resource — disk headroom — is exhausted. The hub
   * surfaces this as ExecutorReadiness `resource_held` with this reason
   * instead of reading the host as silently starved. */
  resource_hold: z.object({ reason: text }).optional(),
  /** BR#24530 — additive memory-fence facts the host advertises with its
   * capacity: total/swap bytes observed and the per-session ceiling. The
   * hub's resource escalation ask cites these numbers; a multi-host
   * scheduler matches a resource wait against them (single-host today).
   * Absent on older gateways (mixed-version safe); zero total_bytes means
   * the host could not probe. */
  memory: z.object({
    total_bytes: z.number().int().nonnegative(),
    swap_bytes: z.number().int().nonnegative(),
    session_ceiling_bytes: z.number().int().positive(),
  }).optional(),
});
export type ExecutorCapabilities = z.infer<typeof ExecutorCapabilitiesSchema>;
export function capabilityBlockers(required: ExecutionRequirements, actual: Pick<ExecutorCapabilities, "tier" | "tools" | "environment">, host: string): string[] {
  const tiers: ReasoningTier[] = ["small", "medium", "large"];
  return [
    ...(tiers.indexOf(actual.tier) < tiers.indexOf(required.tier) ? [`reasoning:${required.tier}`] : []),
    ...required.tools.filter(x => !actual.tools.includes(x)).map(x => `tool:${x}`),
    ...required.environment.filter(x => !actual.environment.includes(x)).map(x => `environment:${x}`),
    ...(required.host && required.host !== host ? [`host:${required.host}`] : []),
  ];
}

/** BR#14525 (owner ruling 2026-11-13): NO git-pushed checkpoints — partial-state
 * refs on origin pollute git and trigger CI. The WORKTREE is the durability
 * boundary: a checkpoint records a LOCAL commit in the surviving worktree, and
 * the originating gateway verifies the stopped workspace (commit + tree exist
 * there), never a published ref. */
export const CheckpointSchema = z.object({
  repo: text,
  commit: sha,
  tree: sha,
  base: sha,
  environment: z.array(text),
  next: text,
  tests: z.array(z.object({ tree: sha, command: text, outcome: z.enum(["passed", "failed", "inconclusive"]), receipt: text })),
});
export type Checkpoint = z.infer<typeof CheckpointSchema>;
const HandoffDetails = {
  id: text, version: z.number().int().positive(), requested_at: z.number(),
  reason: text, action: text, findings: text, tried: text, next: text,
  evidence: z.array(text), approvals: z.array(text), recipient: text.nullable(),
};
const QuiescenceProofSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("runner"), host: text, generation: z.number() }),
  z.object({ kind: z.literal("human_attested"), by: text, evidence: text }),
]);
export const LocalHandoffSchema = z.discriminatedUnion("phase", [
  z.object({ phase: z.literal("none") }),
  z.object({ phase: z.literal("preparing"), ...HandoffDetails, quiescence: z.object({ kind: z.literal("pending") }) }),
  z.object({ phase: z.literal("waiting"), ...HandoffDetails, checkpoint: CheckpointSchema.nullable(), quiescence: QuiescenceProofSchema }),
  z.object({ phase: z.literal("accepted"), ...HandoffDetails, checkpoint: CheckpointSchema.nullable(),
    token_id: text, session: text, host: text, accepted_at: z.number(), grant_id: text, capabilities: ExecutorCapabilitiesSchema, quiescence: QuiescenceProofSchema }),
  z.object({ phase: z.literal("returned"), ...HandoffDetails, checkpoint: CheckpointSchema.nullable(), returned_at: z.number(), by: text, quiescence: QuiescenceProofSchema }),
]);
export type LocalHandoff = z.infer<typeof LocalHandoffSchema>;
export const LocalGrantSchema = z.object({
  id: text, task_id: text, handoff_id: text, version: z.number().int().positive(),
  token_id: text, session: text, host: text, by: text, expires_at: z.number(),
  source: z.literal("human_attested"), evidence: text, capabilities: ExecutorCapabilitiesSchema,
});
export type LocalGrant = z.infer<typeof LocalGrantSchema>;
/** Authenticated human-directed ownership; never a fabricated executor capability. */
export const InteractiveClaimSchema = z.object({
  kind: z.literal("interactive"), token_id: text, session: text, claimed_at: z.number(),
});
export type InteractiveClaim = z.infer<typeof InteractiveClaimSchema>;
export const ExecutionBlockerSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("startup_wait"), episode_id: text, text, wait: StartupWaitSchema }),
  z.object({ kind: z.literal("capability_unavailable"), episode_id: text, reason: z.enum(["not_configured", "offline", "unavailable"]), text, evidence: z.array(text) }),
  z.object({ kind: z.literal("executor_not_ready"), episode_id: text, text, evidence: z.array(text), causes: z.array(z.object({ host: text, readiness: ExecutorNotReadySchema })).min(1) }),
  z.object({ kind: z.literal("capacity_wait"), episode_id: text, text }),
  z.object({ kind: z.literal("human_answer_required"), episode_id: text, ask_id: text, text }),
  z.object({ kind: z.literal("local_pickup_required"), episode_id: text, handoff_id: text, version: z.number(), text }),
  z.object({ kind: z.literal("writer_quiescence_required"), episode_id: text, text }),
]);
export type ExecutionBlocker = z.infer<typeof ExecutionBlockerSchema>;
export const HandoffReadSchema = z.looseObject({ project: text.optional(), recipient: text.optional(), cursor: z.string().optional(), limit: z.number().int().min(1).max(100).optional() });
export const HandoffAcceptSchema = z.looseObject({ id: text, handoff_id: text, version: z.number().int().positive(), session: text });
export const HandoffControlSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("request_local"), id: text, reason: text, action: text }),
  z.object({ kind: z.literal("confirm_preparation"), id: text, handoff_id: text, version: z.number().int().positive(), checkpoint: CheckpointSchema.optional(), evidence: text, writers: z.literal("human_confirmed_quiescent") }),
  z.object({ kind: z.literal("authorize"), id: text, handoff_id: text, version: z.number().int().positive(), label: text, session: text, host: text, evidence: text, capabilities: ExecutorCapabilitiesSchema, ttl_ms: z.number().int().min(1).max(900_000).optional() }),
  z.object({ kind: z.literal("return_autonomous"), id: text, handoff_id: text, version: z.number().int().positive(), writers: z.literal("human_confirmed_quiescent") }),
]);
export type HandoffControl = z.infer<typeof HandoffControlSchema>;
export const HandoffCheckpointSchema = HandoffAcceptSchema.extend({ checkpoint: CheckpointSchema });
const FenceSchema = z.object({ generation: z.number().int().positive(), attempt_id: text });
export const MessageSchema = z.object({
  id: text, text, priority: z.enum(["normal", "interrupt"]),
  state: z.enum(["queued", "delivered", "acknowledged", "acted"]),
  /** BR#19479 — attempt-scoped control (recovery preemption, legacy claim
   * ends) is fenced to the exact generation/attempt it addresses. Unfenced
   * messages are task-level coordination and stay pending across attempts. */
  fence: FenceSchema.optional(),
});
export type ExecutionMessage = z.infer<typeof MessageSchema>;
/** The legacy claim-end stop text: its exact text is part of the evidence bar
 * for settling the older hub's attempt-scoped stop (BR#19479). */
const LEGACY_CLAIM_ENDED_STOP = "Task claim ended. Stop the writer and report process-group quiescence; do not continue execution.";
/** BR#19479 — the attempt fence a control message binds to: the typed
 * `fence` field, or the generation-bearing control-ID shapes minted in
 * production (`recovery-preempt:<duty>:<generation>:<attempt>`, and the
 * legacy `claim-ended:<generation>:<attempt>` stop with its exact text).
 * Anything else is task-level coordination, never attempt-scoped control. */
export function messageAttemptFence(message: Pick<ExecutionMessage, "id" | "text" | "fence">): { generation: number; attempt_id: string } | null {
  if (message.fence) return message.fence;
  const parts = message.id.split(":");
  const shaped = (generation: string, attempt_id: string) => {
    const parsed = Number(generation);
    return Number.isSafeInteger(parsed) && parsed >= 1 && attempt_id ? { generation: parsed, attempt_id } : null;
  };
  if (parts[0] === "recovery-preempt" && parts.length >= 4) return shaped(parts[parts.length - 2], parts[parts.length - 1]);
  if (parts[0] === "claim-ended" && message.text === LEGACY_CLAIM_ENDED_STOP && parts.length >= 3) return shaped(parts[1], parts.slice(2).join(":"));
  return null;
}
/** BR#19479 — the ONE canonical actionable mailbox projection for prompt
 * construction. Acted messages are handled history, and attempt-fenced
 * control bound to another attempt is stale for this writer — neither may
 * render as an instruction; the durable record preserves both. Genuinely
 * pending coordination (unfenced, or fenced to the exact current attempt)
 * stays actionable, so fresh current interrupts are never suppressed. */
export function actionableMailbox(messages: ExecutionMessage[], current: { generation: number; attempt_id: string }): ExecutionMessage[] {
  return messages.filter(message => {
    if (message.state === "acted") return false;
    const bound = messageAttemptFence(message);
    return !bound || (bound.generation === current.generation && bound.attempt_id === current.attempt_id);
  });
}
const OperationSchema = z.object({
  id: text, action: text, input_revision: text, deadline: z.number().int(),
  state: z.enum(["prepared", "outcome_unknown", "succeeded", "failed"]),
  receipts: z.array(text),
});
const AttemptFields = {
  ...FenceSchema.shape,
  host: text, session: text,
  lease_until: z.number().int(),
  action_deadline: z.number().int(),
  executor: ExecutorCapabilitiesSchema.nullable().default(null),
  /** BR#22116 — hub-side begin timestamp (epoch-ms). The startup-interrupt
   *  classifier compares the terminal capture time against this to bound the
   *  "died at startup" window. Additive and optional: attempts recorded
   *  before the field shipped parse unchanged and simply never classify. */
  began_at: z.number().int().nonnegative().optional(),
};
export const WriterProofSchema = z.enum(["process_group_empty", "no_live_group_members"]);
export const WriterReceiptSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("writer_receipt_missing") }),
  z.object({ kind: z.literal("writer_receipt_held"), reason: text }),
  z.object({ kind: z.literal("writer_receipt_found"), task_id: text, command_id: text,
    source: z.enum(["quiesce", "await_external", "stopped", "finalize"]),
    proof: FenceSchema.extend({ host: text, session: text, phase: z.literal("quiesced"), writers: WriterProofSchema }),
  }),
]);
export type WriterReceipt = z.infer<typeof WriterReceiptSchema>;
export const AttemptSchema = z.discriminatedUnion("phase", [
  z.object({ ...AttemptFields, phase: z.literal("restoring"), checkpoint: CheckpointSchema, restored_tree: z.null() }),
  z.object({ ...AttemptFields, phase: z.literal("running"), checkpoint: CheckpointSchema.nullable(), restored_tree: sha.nullable() }),
  z.object({ ...AttemptFields, phase: z.literal("stopping"), checkpoint: CheckpointSchema.nullable(), restored_tree: sha.nullable() }),
  z.object({ ...AttemptFields, phase: z.literal("finalizing"), checkpoint: CheckpointSchema.nullable(), restored_tree: sha.nullable(), writers: WriterProofSchema }),
  z.object({ ...AttemptFields, phase: z.literal("quiesced"), checkpoint: CheckpointSchema.nullable(), restored_tree: sha.nullable() }),
]);
export type ExecutionAttempt = z.infer<typeof AttemptSchema>;
/** Process outcome is evidence, never business acceptance. The agent/hub owns
 * task completion; exit 0 cannot manufacture a review or close a diagnostic. */
export const TerminalOutcomeSchema = z.object({
  kind: z.enum(["completed", "interrupted", "failed", "timed_out", "result_unavailable"]),
  exit_code: z.number().int().nullable(),
  stdout_tail: z.string().max(16_000),
  stderr_tail: z.string().max(8_000),
  /** Typed provider/account cause when the transport captured a structured
   * provider error. Absent on every older journal (mixed-version safe):
   * `default` keeps old records parseable, and the authenticated failure
   * provenance + raw sanitized evidence ride ONLY on this field (BR#8821). */
  cause: ProviderCauseSchema.optional(),
  /** BR#24530 — typed resource-fence cause when the kernel's own memcg
   * counters moved under the unit's armed MemoryMax during the turn. Absent
   * on every older journal and on every unfenced host (mixed-version safe).
   * Only the worker that armed the fence stamps it; prose never classifies. */
  resource: ResourceCauseSchema.optional(),
  // Retain old terminal evidence for replay. Only the versioned producer
  // field certifies a parent prompt for managed review recovery.
  acp_prompt_observed_at: z.number().int().positive().optional(),
  acp_parent_prompt_observed_at: z.number().int().positive().optional(),
  acp_parent_teardown_observed_at: z.number().int().positive().optional(),
});
export const TerminalReceiptSchema = FenceSchema.extend({ outcome: TerminalOutcomeSchema, writers: WriterProofSchema.default("process_group_empty") });

/** BR#18328 — the attempt-level durable external-CI wait signature. A
 * verdict duty whose hosted checks are still running binds its pre-CI
 * review readiness to the exact repository, PR number, FULL 40-hex head
 * SHA and required context set. The signature is immutable in the record:
 * an amended head invalidates the wait, and the wake verifier always
 * re-verifies signature, mergeability and substance at the CURRENT head
 * first-hand — the wake is evidence, never acceptance. */
export const ExternalChecksWaitSchema = z.object({
  type: z.literal("pr_required_checks"),
  repo: text,
  pr: z.number().int().positive(),
  head_sha: z.string().regex(/^[a-f0-9]{40}$/),
  contexts: z.array(z.string().min(1)).min(1),
});
export type ExternalChecksWait = z.infer<typeof ExternalChecksWaitSchema>;
/** The durable record: the signature plus the attempt that declared it.
 * A later attempt's begin always clears the field — a stale intent can
 * never park a generation that did not declare it. */
export const ExternalWaitRecordSchema = ExternalChecksWaitSchema.extend({
  generation: z.number().int().positive(),
  attempt_id: text,
  declared_at: z.number().int().positive(),
});

const CoordinationWaitIntentSchema = FenceSchema.extend({
  ask_id: z.string().regex(/^BR#\d+$/),
  checkpoint_commit: sha,
});
export type ExternalWaitRecord = z.infer<typeof ExternalWaitRecordSchema>;
/** Read-only GitHub check-observation operations whose prepared entry a
 * park may re-key to the durable wait (BR#18314: a prepared read-only
 * `gh run watch` stranded the card behind the unknown_operations begin
 * gate even after CI passed). Anything that can write is never re-keyed —
 * the park refuses and the executor reconciles first. */
export function isReadOnlyCheckObservation(action: string): boolean {
  const a = action.trim();
  if (!a) return false;
  // Shell compounds, pipes and substitutions can hide a write behind a read
  // prefix — only single, whole commands are ever classifiable as read-only.
  if (/&&|\|\||[;|`]|\$\(/.test(a)) return false;
  if (/^gh\s+run\s+(watch|view|list)\b/i.test(a) || /^gh\s+pr\s+(checks|view|status)\b/i.test(a)) return true;
  if (/^gh\s+api\b/i.test(a)) {
    if (/\s(-f|-F|--field|--raw-field|--input)\b/i.test(a)) return false; // field assignment implies a write
    const withoutGet = a.replace(/\s(-X|--method)\s+GET\b/i, " ");
    return !/\s(-X|--method)\b/i.test(withoutGet); // only GET (explicit or default) is read-only
  }
  return false;
}
/** True when the PR's CURRENT head no longer matches the waited signature —
 *  the amended-head invalidation (BR#18319 D7): the old wait is stale, the
 *  fresh checks belong to a different review surface. */
export function externalWaitHeadMoved(wait: ExternalChecksWait, currentHeadSha: string): boolean {
  return wait.head_sha !== currentHeadSha;
}
/** True when an observed check-set satisfies the waited signature at the
 *  SAME head: every declared required context is present in the observation.
 *  Extra observed contexts are fine; a missing declared context means the
 *  checks have not all registered yet — not coverage. */
export function externalWaitCoveredBy(wait: ExternalChecksWait, observed: { repo: string; pr: number; head_sha: string; contexts: string[] }): boolean {
  if (wait.repo.toLowerCase() !== observed.repo.toLowerCase() || wait.pr !== observed.pr) return false;
  if (externalWaitHeadMoved(wait, observed.head_sha)) return false;
  const have = new Set(observed.contexts);
  return wait.contexts.every(c => have.has(c));
}
/** A bounded, witnessed request on the configured route. A model catalog,
 * CLI version, answered billing question or timestamp alone is not evidence. */
const ProviderRecoveryRouteSchema = z.object({
  id: text, host: text, backend: text, model: text, config_revision: text,
  result: z.object({ kind: z.literal("succeeded"), response_receipt: text }),
  observed_at: z.number().int().positive(),
  receipts: z.array(text).min(1),
});
const ProviderRequestProofSchema = ProviderRecoveryRouteSchema.extend({
  request: z.object({ kind: z.literal("configured_model_request"), max_output_tokens: z.number().int().positive(), tools: z.literal("none") }),
  actual_model: text, configuration_receipt: text,
  witness: z.discriminatedUnion("kind", [
    z.object({ kind: z.literal("configured_route_observed"), configured_model: text,
      allowed_actual_models: z.array(text).min(1), configured_max_output_tokens: z.number().int().positive(),
      observed_max_output_tokens: z.number().int().positive(), configuration_receipt: text }),
    z.object({ kind: z.literal("configured_proxy_request"), configured_model: text,
      allowed_actual_models: z.array(text).min(1), observed_max_output_tokens: z.number().int().positive(),
      configuration_receipt: text }),
  ]),
});
export const ManagedReviewRouteProofSchema = ProviderRecoveryRouteSchema.extend({
  backend: z.literal("opencode"),
  witness: z.object({ kind: z.literal("managed_review_prompt"), project: text, tier: ReasoningTierSchema,
    // Read earlier receipts without letting their unverified assignments
    // release a hold or consume an already-issued permit.
    assignment: z.literal("reserved_review_v1").optional() }),
});
/** Authenticated hub receipts for an exact scheduler route. A trial is
 * permission for a single attempt, while a prompt receipt is provider evidence. */
const SchedulerRouteScopeSchema = z.object({
  id: text, host: text, backend: z.literal("opencode"), model: text, config_revision: text,
  inventory_revision: z.union([z.literal(1), z.literal(2)]), tier: ReasoningTierSchema,
  observed_at: z.number().int().positive(), receipts: z.array(text).min(1),
});
export const SchedulerRouteTrialProofSchema = SchedulerRouteScopeSchema.extend({
  trial: z.object({ task_id: text, generation: z.number().int().nonnegative(), attempt_id: text }),
  witness: z.object({ kind: z.literal("scheduler_capacity_trial") }),
});
export const ManagedTaskRouteProofSchema = SchedulerRouteScopeSchema.extend({
  result: z.object({ kind: z.literal("succeeded"), response_receipt: text }),
  witness: z.object({ kind: z.literal("managed_task_prompt") }),
});
export const ProviderRecoveryProofSchema = z.union([
  ProviderRequestProofSchema, ManagedReviewRouteProofSchema, SchedulerRouteTrialProofSchema, ManagedTaskRouteProofSchema,
]);
export function validRecoveryRequestProof(
  proof: z.infer<typeof ProviderRecoveryProofSchema>,
  diagnosis: "provider_authentication" | "provider_quota" | "provider_route_unavailable",
): boolean {
  if ("inventory_revision" in proof) return diagnosis === "provider_route_unavailable";
  if (!("request" in proof)) return diagnosis === "provider_route_unavailable"
    && proof.witness.kind === "managed_review_prompt" && proof.witness.assignment === "reserved_review_v1";
  const witness = proof.witness;
  return witness.configured_model === proof.model
    && witness.allowed_actual_models.includes(proof.actual_model)
    && witness.configuration_receipt === proof.configuration_receipt
    && witness.observed_max_output_tokens === proof.request.max_output_tokens
    && (witness.kind === "configured_proxy_request"
      ? diagnosis === "provider_route_unavailable"
      : witness.configured_max_output_tokens === proof.request.max_output_tokens);
}
const recoveryPermitFields = {
  id: text, generation: z.number().int().nonnegative(), attempt_id: text,
  task_revision: text, checkpoint_commit: sha.nullable(),
  terminal: TerminalReceiptSchema, proof: ProviderRecoveryProofSchema,
  diagnosis: z.enum(["provider_authentication", "provider_quota", "provider_route_unavailable"]),
  continuation: text, evidence: z.array(text).min(1), authorized_by: text,
};
export const ExecutionRecoveryPermitSchema = z.discriminatedUnion("phase", [
  z.object({ ...recoveryPermitFields, phase: z.literal("available") }),
  z.object({ ...recoveryPermitFields, phase: z.literal("consumed"), consumed_generation: z.number().int().positive(), consumed_attempt_id: text }),
]);
export type ExecutionRecoveryPermit = z.infer<typeof ExecutionRecoveryPermitSchema>;

export const ExecutionRetryStrategySchema = z.object({
  kind: z.literal("larger_model"), epoch: z.number().int().positive(),
  task_revision: text, minimum_tier: ReasoningTierSchema,
  first_generation: z.number().int().positive(), failures: z.number().int().nonnegative(),
  reason: text, source: z.enum(["executor", "independent_review"]),
});

/** BR#18198 — the durable reconciliation stamp an accepted task-recovery
 * duty leaves on the subject's execution record. The recovery sweep's
 * source of truth is THIS ledger field: an accepted duty chain that never
 * reached the record re-arms forever (BR#17785 x8 — the same stopped
 * attempt re-fenced seconds after every accepted diagnosis closed, while
 * board history alone read as reconciled). Additive and defaulted: old
 * journals parse unchanged, no policy-version bump. */
export const AttemptDiagnosisSchema = z.object({
  generation: z.number().int().positive(),
  attempt_id: text,
  // BR#24916 — the escalation/deferral holds are diagnosis subjects too: an
  // accepted reconciliation duty stamps them exactly like the two original
  // holds, and the scheduler's next reservation owns the retry.
  hold: z.enum(["retry_budget", "unknown_operations", "startup_reconcile", "unreconciled_terminal"]),
  duty: text,
  accepted_by: text,
  accepted_at: z.number().int().positive(),
});
export type AttemptDiagnosis = z.infer<typeof AttemptDiagnosisSchema>;
/** The holds an accepted recovery duty can stamp into the durable record
 *  (BR#18198's acceptance widening, BR#24916). One hand-written place — the
 *  hub's acceptance checks read this list instead of repeating the union. */
export const ATTEMPT_DIAGNOSIS_HOLDS: readonly AttemptDiagnosis["hold"][] = AttemptDiagnosisSchema.shape.hold.options;

/** BR#22116 — cadence accounting for zero-effect startup interrupts. A writer
 *  killed at startup with no tool output, no operations and no stdout is a
 *  dispatch-path fault, not a delivery failure: it never charges the retry
 *  budget. Consecutive same-signature interrupts pace the NEXT dispatch via a
 *  deterministic exponential backoff instead of the duty→dispatch→blip
 *  treadmill. Additive and defaulted: old journals parse unchanged. */
export const StartupInterruptStateSchema = z.object({
  consecutive: z.number().int().nonnegative(),
  backoff_until: z.number().int().nonnegative(),
  generation: z.number().int().positive(),
  attempt_id: text,
  at: z.number().int().nonnegative(),
});
export type StartupInterruptState = z.infer<typeof StartupInterruptStateSchema>;

/** The exact runner-emitted stderr of a writer the runner itself stopped
 *  while the ACP prompt was still starting (transport.rs RunControl stop). */
export const ACP_STARTUP_INTERRUPT_STDERR = "acp interrupted — stop for a fresh attempt";
export const ACP_STARTUP_INTERRUPT_ERROR_NAME = "acp_startup_interrupt";
/** A terminal captured within this window of the attempt's begin, carrying
 *  the exact startup-interrupt stderr and zero output, classifies as a
 *  startup interrupt. Later interrupts with output stay unclassified. */
export const ACP_STARTUP_INTERRUPT_WINDOW_MS = 30_000;
export const STARTUP_INTERRUPT_BACKOFF_BASE_MS = 30_000;
export const STARTUP_INTERRUPT_BACKOFF_CAP_MS = 600_000;
/** BR#24916 (fix #1 escalation, BR#22116 fix #3) — after this many
 *  consecutive same-signature startup blips the card stops re-dispatching
 *  altogether: the hold no longer lapses with the backoff and the card
 *  routes to a reconciliation duty instead (the fire #5 specimen burned 21
 *  generations on the ~10min backoff cap cadence before any of this). */
export const STARTUP_INTERRUPT_ESCALATION_THRESHOLD = 4;
export function startupInterruptBackoffMs(consecutive: number): number {
  return Math.min(STARTUP_INTERRUPT_BACKOFF_BASE_MS * 2 ** (consecutive - 1), STARTUP_INTERRUPT_BACKOFF_CAP_MS);
}
/** The structured stamp left on a classified terminal. `class` stays inside
 *  the closed ProviderCauseClass enum the Rust runner deserializes (BR#8821
 *  wire law); `error_name` is the machine-readable interrupt class. */
export function isAcpStartupInterrupt(outcome: { kind: string; cause?: unknown }): boolean {
  const name = typeof outcome.cause === "object" && outcome.cause !== null
    ? (outcome.cause as { error_name?: unknown }).error_name : null;
  return outcome.kind === "interrupted" && name === ACP_STARTUP_INTERRUPT_ERROR_NAME;
}
/** Classify at capture time: interrupted + exact runner stderr + zero stdout
 *  + no pre-existing cause + within the startup window of begin. */
function classifyAcpStartupInterrupt(outcome: { kind: string; stdout_tail: string; stderr_tail: string; cause?: unknown },
  attempt: { began_at?: number; executor?: { backend?: string; model?: string | null } | null } | null | undefined, now: number): boolean {
  return outcome.kind === "interrupted"
    && outcome.cause === undefined
    && outcome.stdout_tail.trim() === ""
    && outcome.stderr_tail.trim() === ACP_STARTUP_INTERRUPT_STDERR
    && typeof attempt?.began_at === "number" && attempt.began_at > 0
    && now - attempt.began_at <= ACP_STARTUP_INTERRUPT_WINDOW_MS;
}
function stampAcpStartupInterruptCause<T extends { stderr_tail: string }>(outcome: T,
  attempt: { began_at?: number; executor?: { backend?: string; model?: string | null } | null } | null | undefined): T & { cause: z.infer<typeof ProviderCauseSchema> } {
  return { ...outcome, cause: {
    class: "diagnostic",
    backend: attempt?.executor?.backend ?? "opencode",
    model: attempt?.executor?.model ?? null,
    code: null,
    error_name: ACP_STARTUP_INTERRUPT_ERROR_NAME,
    message: ACP_STARTUP_INTERRUPT_STDERR,
    evidence_line: outcome.stderr_tail,
    at_ms: attempt?.began_at ?? 0,
  } };
}
/** Deterministic capture alignment: a bare re-delivery (transport retry of
 *  `stopped`, or the follow-up `finalize`) of an outcome the hub already
 *  stamped at first capture must equal the stamped stored evidence, or the
 *  immutability gates would reject the retry forever. Stamp inputs are
 *  attempt-derived (began_at), so first capture and every replay derive the
 *  identical cause. */
function alignCapturedOutcome<T extends { kind: string; stdout_tail: string; stderr_tail: string; cause?: unknown }>(incoming: T,
  terminal: { generation: number; attempt_id: string; outcome: T } | null | undefined,
  generation: number, attemptId: string, attempt: { began_at?: number; executor?: { backend?: string; model?: string | null } | null } | null | undefined, now: number): T {
  if (!terminal || terminal.generation !== generation || terminal.attempt_id !== attemptId) {
    return classifyAcpStartupInterrupt(incoming, attempt, now) ? stampAcpStartupInterruptCause(incoming, attempt) : incoming;
  }
  if (incoming.cause || !isAcpStartupInterrupt(terminal.outcome)) return incoming;
  const { cause: _stored, ...storedRest } = terminal.outcome;
  const { cause: _incoming, ...incomingRest } = incoming as Record<string, unknown>;
  return JSON.stringify(incomingRest) === JSON.stringify(storedRest) ? terminal.outcome : incoming;
}

export const ExecutionStateSchema = z.object({
  policy_version: z.literal(EXECUTION_POLICY_VERSION),
  revision: z.number().int().nonnegative(),
  generation: z.number().int().nonnegative(),
  attempt: AttemptSchema.nullable(),
  requirements: ExecutionRequirementsSchema,
  messages: z.array(MessageSchema),
  operations: z.array(OperationSchema),
  budget_exhaustions: z.number().int().nonnegative().default(0),
  /** BR#14726 — epoch-ms of the LATEST exhaustion (0 = none recorded; legacy
   *  rows without a timestamp read as aged-out and released). */
  budget_exhausted_at: z.number().int().nonnegative().default(0),
  failure_charged_generation: z.number().int().nonnegative().nullable().default(null),
  retry_strategy: ExecutionRetryStrategySchema.nullable().default(null),
  attempt_diagnosis: AttemptDiagnosisSchema.nullable().default(null),
  /** BR#22116 — consecutive zero-effect startup interrupts + backoff deadline. */
  startup_interrupt: StartupInterruptStateSchema.nullable().default(null),
  recovery_permit: ExecutionRecoveryPermitSchema.nullable().default(null),
  delivery: ModelCapabilitySchema.nullable().default(null),
  handoff: LocalHandoffSchema.default({ phase: "none" }),
  terminal: TerminalReceiptSchema.nullable().default(null),
  /** BR#18328 — the declared external-CI wait. Set by the live writer's
   *  signed intent command; the attempt's quiesced proof turns it into the
   *  durable park. Additive and defaulted: old journals parse unchanged. */
  external_wait: ExternalWaitRecordSchema.nullable().default(null),
  coordination_wait_intent: CoordinationWaitIntentSchema.nullable().default(null),
});
export type ExecutionState = z.infer<typeof ExecutionStateSchema>;
export function initialExecution(requirements: ExecutionRequirements = ExecutionRequirementsSchema.parse({})): ExecutionState {
  return { policy_version: EXECUTION_POLICY_VERSION, revision: 0, generation: 0, attempt: null, requirements, messages: [], operations: [], budget_exhaustions: 0, budget_exhausted_at: 0, failure_charged_generation: 0, retry_strategy: null, attempt_diagnosis: null, startup_interrupt: null, recovery_permit: null, delivery: null, handoff: { phase: "none" }, terminal: null, external_wait: null, coordination_wait_intent: null };
}

export const ExecutionCommandSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("schedule"), mode: z.enum(["inspect", "reserve", "request_capacity"]) }),
  z.object({ kind: z.literal("schedule_status"), host: text.optional(),
    // BR#14765 — bypass the per-host scheduling memo for first-hand reads
    // (tests + any caller needing un-cached state; the reserve loop's polls
    // ride the memo).
    refresh: z.boolean().optional() }),
  z.object({ kind: z.literal("provider_route_verified"), proof: ProviderRecoveryProofSchema, limit: z.number().int().min(1).max(4).default(4) }),
  z.object({ kind: z.literal("recover_provider_failure"), terminal: TerminalReceiptSchema,
    proof: ProviderRecoveryProofSchema, diagnosis: recoveryPermitFields.diagnosis,
    continuation: text, evidence: z.array(text).min(1) }),
  z.object({ kind: z.literal("diagnosis_accepted"), generation: z.number().int().positive(), attempt_id: text,
    hold: AttemptDiagnosisSchema.shape.hold, duty: text, accepted_by: text }),
  z.object({ kind: z.literal("gateway_control"), host: text, mode: z.enum(["enabled", "draining"]), reason: text }),
  z.object({ kind: z.literal("gateway_failure"), reason: text, cooldown_ms: z.number().int().min(10_000).max(300_000) }),
  z.object({ kind: z.literal("pause_claims"), reason: text, budget_ms: z.number().int().min(10_000).max(300_000) }),
  z.object({ kind: z.literal("resume_claims") }),
  z.object({ kind: z.literal("inspect") }),
  z.object({ kind: z.literal("receipt"), target_command_id: text }),
  z.object({ kind: z.literal("writer_receipt"), ...FenceSchema.shape }),
  z.object({ kind: z.literal("availability") }),
  z.object({ kind: z.literal("advertise"), capabilities: ExecutorCapabilitiesSchema }),
  z.object({ kind: z.literal("begin"), attempt_id: text, worker: text, action_budget_ms: z.number().int().min(10_000).max(3_600_000),
    selection: z.object({ backend: z.enum(["opencode", "kiro"]), model: text, tier: ReasoningTierSchema }).optional() }),
  z.object({ kind: z.literal("start_failed"), stage: z.enum(["inspect", "begin"]), reason: text, retained_work: z.boolean(), failure_class: z.enum(["transport", "prerequisite", "resource"]).default("prerequisite") }),
  z.object({ kind: z.literal("recover_unstarted"), writers: z.literal("not_launched"), retained_work: z.literal(true) }),
  z.object({ kind: z.literal("cancel_start"), writers: z.literal("not_launched"), retained_work: z.literal(true) }),
  z.object({ kind: z.literal("poll"), ...FenceSchema.shape }),
  z.object({ kind: z.literal("restore"), ...FenceSchema.shape, tree: sha, commit: sha }),
  z.object({ kind: z.literal("checkpoint"), ...FenceSchema.shape, checkpoint: CheckpointSchema }),
  z.object({ kind: z.literal("quiesce"), ...FenceSchema.shape, writers: z.literal("process_group_empty") }),
  /** BR#18328 — the durable external-CI park. The LIVE writer fences the
   *  exact repo/PR/head/contexts signature of the required checks its
   *  verdict depends on, plus a process-group-empty writer proof, and the
   *  attempt parks to quiesced WITHOUT a terminal outcome: the duty is not
   *  over, it is waiting on hosted CI. The park is its own command — it
   *  never reaches the finalize charge site, so waiting consumes no retry
   *  budget. */
  z.object({ kind: z.literal("await_external"), ...FenceSchema.shape, writers: z.literal("process_group_empty"), wait: ExternalChecksWaitSchema }),
  CoordinationWaitIntentSchema.extend({ kind: z.literal("request_coordination_wait"), checkpoint: CheckpointSchema.optional() }),
  z.object({ kind: z.literal("stopped"), ...FenceSchema.shape, writers: WriterProofSchema, outcome: TerminalOutcomeSchema }),
  z.object({ kind: z.literal("finalize"), ...FenceSchema.shape, writers: WriterProofSchema, outcome: TerminalOutcomeSchema, coordination_checkpoint_verified: sha.optional() }),
  z.object({ kind: z.literal("yield"), ...FenceSchema.shape }),
  z.object({ kind: z.literal("message"), message_id: text, text, priority: z.enum(["normal", "interrupt"]),
    /** BR#19479 — minters of attempt-scoped control fence the exact target attempt. */
    fence: FenceSchema.optional() }),
  z.object({ kind: z.literal("ack"), ...FenceSchema.shape, message_id: text, state: z.enum(["acknowledged", "acted"]) }),
  z.object({ kind: z.literal("escalate"), ...FenceSchema.shape, tier: ReasoningTierSchema, reason: text }),
  z.object({ kind: z.literal("local_handoff"), ...FenceSchema.shape, reason: text, action: text, findings: text, tried: text, next: text,
    evidence: z.array(text), approvals: z.array(text), recipient: text.nullable().default(null) }),
  z.object({ kind: z.literal("prepare"), ...FenceSchema.shape, operation_id: text, action: text, input_revision: text, budget_ms: z.number().int().min(1000).max(3_600_000) }),
  z.object({ kind: z.literal("reconcile_operation"), ...FenceSchema.shape, operation_id: text, input_revision: text,
    outcome: z.enum(["succeeded", "failed"]), receipts: z.array(text).min(1) }),
  z.object({ kind: z.literal("result"), ...FenceSchema.shape, operation_id: text, outcome: z.enum(["succeeded", "failed", "outcome_unknown"]), receipts: z.array(text) }),
]);
export type ExecutionCommand = z.infer<typeof ExecutionCommandSchema>;
export const ExecutionRequestSchema = z.looseObject({
  id: text,
  command_id: text,
  command: ExecutionCommandSchema,
  session: text.optional(),
});

/** Pure reducer: caller authenticates host/session; one SQLite transaction commits
 * this state AND the command receipt. An expired writer is NEVER automatically
 * declared quiescent, even after host death. */
export function reduceExecution(previous: ExecutionState, command: ExecutionCommand, host: string, session: string, now: number, taskRevision = "legacy"): ExecutionState {
  const s = structuredClone(previous);
  const a = s.attempt;
  const requireAttempt = (allowExpired = false): ExecutionAttempt => {
    if (!("generation" in command) || !a || command.generation !== a.generation || command.attempt_id !== a.attempt_id || a.host !== host || a.session !== session) {
      throw new Error("gate: execution attempt fenced — stop, preserve local work, do not push");
    }
    if (!allowExpired && (a.lease_until <= now || a.phase === "quiesced" || a.phase === "finalizing")) throw new Error("gate: execution lease expired or writer stopped");
    return a;
  };
  switch (command.kind) {
    case "schedule": case "schedule_status": case "recover_provider_failure": case "provider_route_verified": case "gateway_control": case "gateway_failure": case "inspect": case "receipt": case "writer_receipt": case "availability": case "advertise": case "pause_claims": case "resume_claims": return s;
    case "diagnosis_accepted": {
      // BR#18198 — the hub-only reconciliation stamp. The execution wire
      // refuses this kind outright, and the reducer accepts it only from
      // the hub's internal write (session "") — a session command, gateway
      // or writer, can never fabricate an acceptance into the durable
      // record. The hub applies it inside an accepted task-recovery duty's
      // own done write and from the diagnosis sweep's self-heal.
      if (session)
        throw new Error("gate: diagnosis acceptance is hub-authoritative — a session command can never self-stamp; the hub's own done write applies it");
      // Gate 2 — the exact quiesced stopped attempt with matching terminal
      // evidence: the same preconditions the accepted review verified.
      if (!a || a.phase !== "quiesced" || a.generation !== command.generation || a.attempt_id !== command.attempt_id)
        throw new Error("gate: diagnosis acceptance requires the exact quiesced stopped attempt");
      if (!s.terminal || s.terminal.generation !== command.generation || s.terminal.attempt_id !== command.attempt_id)
        throw new Error("gate: diagnosis acceptance requires matching terminal evidence for the stopped attempt");
      // Gate 3 — resolved external operations.
      if (s.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown"))
        throw new Error("gate: diagnosis acceptance requires reconciled external operations");
      // Gate 4 — idempotence: an identical stamp is an acknowledged replay,
      // not a second acceptance (BR#17785's eight duties share one attempt).
      const prior = s.attempt_diagnosis;
      if (prior && prior.generation === command.generation && prior.attempt_id === command.attempt_id) return s;
      s.attempt_diagnosis = { generation: command.generation, attempt_id: command.attempt_id,
        hold: command.hold, duty: command.duty, accepted_by: command.accepted_by, accepted_at: now };
      // BR#24969 — an accepted startup_reconcile diagnosis CONSUMES the
      // escalation (BR#24916's own wording): the counter counts unconsumed
      // same-signature blips. Without this reset the very next probe blip
      // re-trips the non-lapsing hold instantly (consecutive 5 >= 4 — the
      // backoff arm never runs past the threshold), so "the scheduler's
      // fresh reservation is the probe" collapses into per-blip duty churn
      // during a sustained backend outage. The hub-internal acceptance
      // restarts the ladder: the next probe blip is consecutive 1 and
      // paces 30s → 60s → 120s → 240s before re-escalating. Real outcomes
      // already reset the counter at capture; this covers only the
      // probe-blip path past a consumed escalation.
      if (command.hold === "startup_reconcile") s.startup_interrupt = null;
      break;
    }
    case "start_failed": {
      if (a && a.phase !== "quiesced") throw new Error("gate: failed start cannot release an unquiesced writer");
      return s; // the authenticated coordinator owns the atomic task release
    }
    case "cancel_start": {
      if (a && a.phase !== "quiesced") throw new Error("gate: startup cancellation cannot discard an unquiesced writer");
      return s;
    }
    case "recover_unstarted": {
      if (a) throw new Error("gate: legacy unstarted recovery cannot erase an execution attempt");
      return s;
    }
    case "begin": {
      const needsRecoveryPermit = executionNeedsRecoveryPermit(s, taskRevision, now);
      if (!["none", "returned"].includes(s.handoff.phase)) throw new Error("gate: local handoff owns execution; autonomous dispatch is forbidden");
      if (needsRecoveryPermit && !(s.recovery_permit?.task_revision === taskRevision && recoveryPermitCoversAttempt(s, now))) throw new Error("gate: retry budget or provider route requires a current recovery permit");
      if (a && a.phase !== "quiesced") throw new Error("gate: previous writer requires quiescence acknowledgement; retain host affinity");
      if (s.operations.some(x => x.state === "prepared" || x.state === "outcome_unknown")) throw new Error("gate: reconcile unknown external operations before another attempt");
      if (a) {
        // BR#19479 — begin is the one place with real quiescence evidence:
        // the gate above just proved the previous writer stopped. Attempt-
        // scoped control (recovery preemption, legacy claim ends) bound to
        // that stopped attempt or older has taken effect — settle it here so
        // historical control is never replayed into a fresh prompt as a new
        // instruction. Unfenced coordination and current interrupts are never
        // touched, and the raw history is preserved for audit.
        for (const message of s.messages) {
          if (message.priority !== "interrupt" || message.state === "acted") continue;
          const bound = messageAttemptFence(message);
          if (!bound) continue;
          if (bound.generation < a.generation || (bound.generation === a.generation && bound.attempt_id === a.attempt_id)) {
            message.state = "acted";
          }
        }
      }
      s.generation += 1;
      // BR#18328 — a new attempt always clears a prior wait: a stale intent
      // can never park a generation that did not declare it.
      s.external_wait = null;
      s.coordination_wait_intent = null;
      if (needsRecoveryPermit && s.recovery_permit?.phase === "available") s.recovery_permit = { ...s.recovery_permit, phase: "consumed", consumed_generation: s.generation, consumed_attempt_id: command.attempt_id };
      const common = {
        generation: s.generation, attempt_id: command.attempt_id, host, session,
        lease_until: now + EXECUTION_LEASE_MS,
        action_deadline: now + command.action_budget_ms,
        executor: null,
      };
      s.attempt = { ...common, phase: "running", checkpoint: null, restored_tree: null, began_at: now };
      break;
    }
    case "poll": {
      const current = requireAttempt(true);
      if (current.phase === "finalizing") return s; // stopped writers cannot renew or become running again
      if (current.phase === "quiesced" || current.lease_until <= now) throw new Error("gate: execution lease expired or quiesced");
      if (current.action_deadline <= now && current.phase !== "stopping") {
        chargeExecutionFailure(s, current.generation);
        // One generation is charged once, even if finalize arrives later.
      }
      if (current.action_deadline <= now || s.messages.some(x => x.priority === "interrupt" && (x.state === "queued" || x.state === "delivered"))) current.phase = "stopping";
      current.lease_until = now + EXECUTION_LEASE_MS;
      for (const op of s.operations) if (op.state === "prepared" && op.deadline <= now) { op.state = "outcome_unknown"; current.phase = "stopping"; }
      for (const m of s.messages) if (m.state === "queued") m.state = "delivered";
      break;
    }
    case "restore": {
      const current = requireAttempt();
      if (current.phase !== "restoring" || !current.checkpoint || current.checkpoint.tree !== command.tree || current.checkpoint.commit !== command.commit) throw new Error("gate: checkpoint restoration must verify exact commit and tree");
      s.attempt = { ...current, phase: "running", restored_tree: command.tree };
      break;
    }
    case "checkpoint": {
      const current = requireAttempt(true);
      if (current.phase === "quiesced") throw new Error("gate: quiesced writer cannot record new checkpoints");
      if (command.checkpoint.tests.some(t => t.tree !== command.checkpoint.tree)) throw new Error("gate: test evidence does not cover checkpoint content");
      if (s.coordination_wait_intent?.generation === current.generation && current.checkpoint?.commit !== command.checkpoint.commit) {
        throw new Error("gate: the coordination wait is bound to the recorded checkpoint");
      }
      current.checkpoint = command.checkpoint;
      break;
    }
    case "request_coordination_wait": {
      const current = requireAttempt();
      if (current.phase !== "running" || current.action_deadline <= now || s.terminal
        || !["none", "returned"].includes(s.handoff.phase)) {
        throw new Error("gate: coordination wait requires the current running attempt with no typed exit");
      }
      const checkpoint = command.checkpoint ?? current.checkpoint;
      if (checkpoint?.commit !== command.checkpoint_commit
        || checkpoint.tests.some(test => test.tree !== checkpoint.tree)) {
        throw new Error("gate: coordination wait requires the exact recorded checkpoint");
      }
      if (s.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown")) {
        throw new Error("gate: reconcile external operations before requesting a coordination wait");
      }
      const { kind: _kind, checkpoint: _candidate, ...intent } = command;
      s.coordination_wait_intent = intent;
      // This requests a stop; it does not attest it or release the slot.
      s.attempt = { ...current, phase: "stopping", checkpoint };
      break;
    }
    case "quiesce": requireAttempt(true).phase = "quiesced"; break;
    case "await_external": {
      // BR#18328 — the durable external-CI park (design BR#18319 C/D). The
      // LIVE writer fences the exact repo/PR/full-head/required-contexts
      // signature plus a process-group-empty writer proof; the attempt
      // parks to quiesced WITHOUT terminal evidence and WITHOUT a failure
      // charge — waiting for CI is not a failed attempt, and the budget
      // accounting site (finalize/stopped) is never reached. The wake
      // verifier re-verifies signature, mergeability and substance at the
      // CURRENT head first-hand: the wake is evidence, never acceptance.
      const current = requireAttempt(true);
      const waitSig = (w: ExternalChecksWait) => JSON.stringify([w.repo.toLowerCase(), w.pr, w.head_sha, [...w.contexts].sort()]);
      if (s.external_wait && s.external_wait.generation === current.generation
        && s.external_wait.attempt_id === current.attempt_id
        && waitSig(s.external_wait) === waitSig(command.wait)) return s; // durable retry/replay of the same park
      if (!["running", "stopping"].includes(current.phase)) throw new Error("gate: only the live writer declares an external wait — a parked or finalizing attempt cannot");
      if (s.terminal) throw new Error("gate: terminal evidence is already captured — an external wait cannot override a stopped attempt");
      // Read-only check observations the writer had prepared (gh run watch
      // et al — the BR#18314 specimen) are re-keyed to the durable wait so
      // the wake verifier's begin is not blocked by them. Anything that can
      // write still gates: reconcile first.
      const unresolved = s.operations.filter(op => op.state === "prepared" || op.state === "outcome_unknown");
      for (const op of unresolved) {
        if (!isReadOnlyCheckObservation(op.action))
          throw new Error(`gate: unresolved external operation ${op.id} is not a read-only check observation — reconcile it before parking`);
      }
      for (const op of unresolved) {
        op.state = "succeeded";
        op.receipts = [`await_external: read-only check observation re-keyed to the durable wait ${command.wait.repo}#${command.wait.pr}@${command.wait.head_sha.slice(0, 12)} (BR#18328)`];
      }
      s.external_wait = { ...command.wait, generation: current.generation, attempt_id: current.attempt_id, declared_at: now };
      current.phase = "quiesced";
      break;
    }
    case "stopped": {
      const current = requireAttempt(true);
      // BR#22116 — classify a zero-effect startup interrupt at the capture
      // site and align bare replays with an already-stamped terminal so the
      // immutability gates stay idempotent under transport retries.
      const captured = alignCapturedOutcome(command.outcome, s.terminal, command.generation, command.attempt_id, current, now);
      if (s.terminal?.generation === command.generation && s.terminal.attempt_id === command.attempt_id
        && (JSON.stringify(s.terminal.outcome) !== JSON.stringify(captured) || s.terminal.writers !== command.writers)) throw new Error("gate: captured terminal evidence is immutable");
      if (current.phase !== "quiesced") s.attempt = { ...current, phase: "finalizing", writers: command.writers };
      s.terminal = { generation: command.generation, attempt_id: command.attempt_id, outcome: captured, writers: command.writers };
      if (isAcpStartupInterrupt(captured)) {
        const consecutive = (s.startup_interrupt?.consecutive ?? 0) + 1;
        s.startup_interrupt = { consecutive, backoff_until: now + startupInterruptBackoffMs(consecutive), generation: command.generation, attempt_id: command.attempt_id, at: now };
      } else {
        // Any real outcome — completed, failed, or a genuine mid-run
        // interrupt — proves the dispatch path delivered; the cadence resets.
        s.startup_interrupt = null;
      }
      break;
    }
    case "finalize": {
      const current = requireAttempt(true);
      if (!["finalizing", "quiesced"].includes(current.phase)) throw new Error("gate: finalization requires an acknowledged stopped-writer receipt");
      const captured = alignCapturedOutcome(command.outcome, s.terminal, command.generation, command.attempt_id, current, now);
      if (!s.terminal || s.terminal.generation !== command.generation || s.terminal.attempt_id !== command.attempt_id
        || JSON.stringify(s.terminal.outcome) !== JSON.stringify(captured) || s.terminal.writers !== command.writers) throw new Error("gate: finalization must preserve the captured terminal evidence");
      current.phase = "quiesced";
      s.terminal = { generation: command.generation, attempt_id: command.attempt_id, outcome: captured, writers: command.writers };
      // Receipt of stop/interrupt does not mean its requested business action
      // was completed. Keep it acknowledged for the next executor to reconcile.
      for (const message of s.messages) if (message.state === "delivered") message.state = "acknowledged";
      if (s.handoff.phase === "preparing" && !s.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown")) {
        s.handoff = { ...s.handoff, phase: "waiting", checkpoint: null, quiescence: { kind: "runner", host, generation: current.generation } };
      }
      break;
    }
    case "yield": {
      const current = requireAttempt(true);
      if (current.phase !== "quiesced") throw new Error("gate: yield requires a quiescent writer");
      if (s.operations.some(x => x.state === "prepared" || x.state === "outcome_unknown")) throw new Error("gate: reconcile pending external operations before yielding");
      if (s.handoff.phase === "preparing") s.handoff = { ...s.handoff, phase: "waiting", checkpoint: null, quiescence: { kind: "runner", host, generation: current.generation } };
      break;
    }
    case "message": {
      if (!s.messages.some(x => x.id === command.message_id)) {
        if (s.messages.filter(x => x.state !== "acted").length >= 100) throw new Error("gate: execution mailbox full");
        if (s.messages.length >= 1000) throw new Error("gate: mailbox history budget exhausted; reconcile before adding messages");
        s.messages.push({ id: command.message_id, text: command.text, priority: command.priority, state: "queued", fence: command.fence });
      }
      if (a && a.phase !== "quiesced" && a.phase !== "finalizing" && command.priority === "interrupt") a.phase = "stopping";
      break;
    }
    case "ack": {
      requireAttempt(true);
      const m = s.messages.find(x => x.id === command.message_id);
      if (!m || m.state === "queued" || (command.state === "acted" && m.state === "delivered")) throw new Error("gate: mailbox delivery and acknowledgement precede action");
      if (m.state !== "acted") m.state = command.state;
      break;
    }
    case "escalate": {
      const current = requireAttempt();
      const tiers: ReasoningTier[] = ["small", "medium", "large"];
      const actualTier = current.executor?.tier ?? s.requirements.tier;
      if (tiers.indexOf(command.tier) <= Math.max(tiers.indexOf(s.requirements.tier), tiers.indexOf(actualTier))) throw new Error("gate: escalation must increase the persistent minimum reasoning tier and actual execution tier");
      openLargerModelStrategy(s, command.tier, command.reason, "executor", taskRevision);
      s.requirements.tier = command.tier;
      current.phase = "stopping";
      break;
    }
    case "local_handoff": {
      const current = requireAttempt();
      if (!["none", "returned"].includes(s.handoff.phase)) throw new Error("gate: a local handoff already owns this episode");
      s.handoff = { phase: "preparing", id: `local:${s.generation}:${s.revision + 1}`, version: 1, requested_at: now,
        reason: command.reason, action: command.action, findings: command.findings, tried: command.tried, next: command.next,
        evidence: command.evidence, approvals: command.approvals, recipient: command.recipient, quiescence: { kind: "pending" } };
      current.phase = "stopping";
      break;
    }
    case "prepare": {
      const current = requireAttempt();
      // Name the real cause: a non-running phase (e.g. restoring) is not a pending interruption.
      if (current.phase !== "running" || s.messages.some(x => x.priority === "interrupt" && x.state !== "acted")) {
        const why = current.phase !== "running" ? `current phase is ${current.phase}` : "a pending interruption is unacknowledged";
        throw new Error(`gate: external mutations require a running attempt with acknowledged coordination — ${why}`);
      }
      if (s.operations.some(x => x.id === command.operation_id)) throw new Error("gate: operation already exists — inspect/reconcile it, do not repeat the effect");
      s.operations.push({ id: command.operation_id, action: command.action, input_revision: command.input_revision, deadline: now + command.budget_ms, state: "prepared", receipts: [] });
      break;
    }
    case "reconcile_operation":
    case "result": {
      const current = requireAttempt(true);
      const op = s.operations.find(x => x.id === command.operation_id);
      if (command.kind === "reconcile_operation") {
        if (current.phase !== "quiesced") throw new Error("gate: operation reconciliation requires a stopped writer");
        if (!op || op.input_revision !== command.input_revision) throw new Error("gate: operation evidence is stale");
      }
      if (!op || (op.state !== "prepared" && op.state !== "outcome_unknown")) throw new Error("gate: operation missing or already resolved");
      if (command.outcome !== "outcome_unknown" && command.receipts.length === 0) throw new Error("gate: reconciled external result requires receipts");
      op.state = command.outcome;
      op.receipts = command.receipts;
      break;
    }
  }
  s.revision += 1;
  return ExecutionStateSchema.parse(s);
}

/** Accept structured adapter evidence, including an ACP retry notification
 * still pending when the prompt ended. A notification has no JSON-RPC code. */
export function typedProviderFailure(outcome: z.infer<typeof TerminalOutcomeSchema>): boolean {
  const cause = outcome.cause;
  if (!cause) return false;
  if ((outcome.kind === "failed" || outcome.kind === "timed_out") && cause.backend === "opencode"
    && cause.code === null && cause.evidence_line === "ACP opencode/retry was pending when the prompt stopped") {
    const data = cause.data as { error?: { type?: unknown } } | undefined;
    if (data?.error?.type !== cause.error_name) return false;
    switch (cause.error_name) {
      case "provider.auth": case "provider.quota": return cause.class === "account_action";
      case "provider.rate-limit": return cause.class === "rate_limit";
      case "provider.no-route": case "provider.transport": return cause.class === "route_unavailable";
      case "provider.internal": return cause.class === "provider_internal";
      default: return false;
    }
  }
  if (outcome.kind !== "failed") return false;
  if (cause.code === -32000 && cause.error_name === "provider.auth" && cause.class === "account_action") return true;
  const data = cause.data as { service?: unknown; errorName?: unknown } | undefined;
  return cause.code === -32603 && data?.service === "session" && data.errorName === cause.error_name
    && ["provider.quota", "provider.rate-limit", "provider.no-route", "provider.transport", "provider.internal"].includes(cause.error_name ?? "")
    && cause.class !== "diagnostic";
}

/** BR#24530 — the terminal receipt names a host-resource failure: the
 * kernel's memcg counters moved under the unit's ARMED MemoryMax while the
 * turn ran, so the task could not complete for memory (Ray directive
 * 2026-12-01: say so and escalate). The shape is zod-guaranteed at the
 * execution door; this predicate is the routing authority shared by every
 * hub consumer (release hold, audit, launch-circuit evidence, census). */
export function typedResourceFailure(outcome: z.infer<typeof TerminalOutcomeSchema>): boolean {
  return outcome.resource != null;
}

/** Recognize exact archived ACP failure envelopes, not empty stdout or prose
 * anywhere in a task result. Ambiguous legacy failures remain held for diagnosis. */
export function providerRecoveryDiagnosis(outcome: z.infer<typeof TerminalOutcomeSchema>): z.infer<typeof recoveryPermitFields.diagnosis> | null {
  if (typedProviderFailure(outcome)) {
    const name = outcome.cause?.error_name;
    return name === "provider.auth" ? "provider_authentication" : name === "provider.quota" ? "provider_quota" : "provider_route_unavailable";
  }
  if (outcome.kind === "failed" && /^acp session\/(?:prompt|new|set_model) failed: Authentication required[:.] provider authentication required\s*$/i.test(outcome.stderr_tail.trim())) return "provider_authentication";
  // Archived LiteLLM routing failures identify an unavailable route, not a
  // quota or authentication cause. The recovery command still needs a fresh
  // request receipt and the original attempt's lifecycle fences.
  if (outcome.kind === "failed" && /^acp session\/prompt failed: Internal error: No deployments available for selected model, Try again in \d+ seconds\. Passed model=[\w./:-]+\. pre-call-checks=(?:True|False), cooldown_list=\[(?:'[a-f0-9]{64}'(?:, '[a-f0-9]{64}')*)?\]$/.test(outcome.stderr_tail.trim())) {
    return "provider_route_unavailable";
  }
  return null;
}

export function recoveryPermitCoversAttempt(state: ExecutionState, now: number): boolean {
  const p = state.recovery_permit, a = state.attempt;
  return !!p && validRecoveryRequestProof(p.proof, p.diagnosis) && p.phase === "available" && !!a && a.phase === "quiesced"
    && p.generation === a.generation && p.attempt_id === a.attempt_id
    && p.checkpoint_commit === (a.checkpoint?.commit ?? null)
    && JSON.stringify(p.terminal) === JSON.stringify(state.terminal)
    && p.proof.observed_at <= now && now - p.proof.observed_at <= 300_000
    && !state.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown");
}

/** BR#18198 — does an accepted durable diagnosis cover THIS stopped attempt?
 * Coverage demands the same preconditions the acceptance itself verified:
 * the exact quiesced attempt, its matching terminal receipt, and no
 * unresolved external operations. A newer attempt invalidates the stamp. */
export function attemptDiagnosisCoversAttempt(state: ExecutionState): boolean {
  const d = state.attempt_diagnosis, a = state.attempt, t = state.terminal;
  return !!d && !!a && a.phase === "quiesced"
    && d.generation === a.generation && d.attempt_id === a.attempt_id
    && !!t && t.generation === a.generation && t.attempt_id === a.attempt_id
    && !state.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown");
}

export function recoveryPermitMatches(state: ExecutionState, capability: Pick<ExecutorCapabilities,"backend"|"model"|"config_revision"> & Partial<Pick<ExecutorCapabilities,"tier">>, host: string, revision: string, now: number): boolean {
  const p = state.recovery_permit;
  return recoveryPermitCoversAttempt(state, now) && !!p && p.task_revision === revision
    && p.proof.host === host && p.proof.backend === capability.backend
    && p.proof.model === capability.model && p.proof.config_revision === capability.config_revision
    && (p.proof.witness.kind !== "managed_review_prompt" || p.proof.witness.tier === capability.tier)
    && (!("inventory_revision" in p.proof) || p.proof.tier === capability.tier);
}

/** Cumulative history is immutable; admission is bounded within an explicit
 * changed strategy. Time, aliases, sessions and arbitrary edits grant nothing. */
export function executionAttemptBudgetExhausted(state: ExecutionState, taskRevision = "legacy", now = Date.now()): boolean {
  // BR#23275 — the quiet-window backstop first: a hold whose last durable
  // activity (charge or attempt begin) is older than the decay window is
  // starvation, not pacing. Releasing here admits exactly one fresh attempt
  // — its begin re-arms the clock, and a charged failure re-fences.
  if (now - lastExecutionActivity(state) >= EXECUTION_BUDGET_DECAY_MS) return false;
  const strategy = state.retry_strategy;
  // Retain the legacy exception for imported counters with no recorded charge.
  // An actual exhaustion needs a recovery disposition; age is never a permit.
  if (!strategy) return state.budget_exhaustions >= 3 && state.budget_exhausted_at > 0;
  return strategy.task_revision !== taskRevision || strategy.failures >= 3;
}

/** BR#23275 — the hub-derived quiet clock: the newest durable proof of
 *  attempt activity. A fresh charge (budget_exhausted_at) and a fresh
 *  attempt (began_at) both count as activity; the absence of both IS the
 *  quiet the decay window measures. Derived from ledger fields the hub
 *  already stamps on every scheduler pass — no new writer, no new thread. */
export function lastExecutionActivity(state: ExecutionState): number {
  return Math.max(state.budget_exhausted_at ?? 0, state.attempt?.began_at ?? 0);
}
export function openLargerModelStrategy(state: ExecutionState, tier: ReasoningTier, reason: string,
  source: "executor" | "independent_review", taskRevision: string): void {
  const tiers: ReasoningTier[] = ["small","medium","large"];
  const floor = Math.max(tiers.indexOf(state.delivery?.tier ?? "small"), tiers.indexOf(state.attempt?.executor?.tier ?? "small"),
    tiers.indexOf(state.retry_strategy?.minimum_tier ?? "small"));
  if (tiers.indexOf(tier) < tiers.indexOf(state.requirements.tier) || tiers.indexOf(tier) <= floor) throw new Error("gate: new retry strategy must strictly increase the diagnosed reasoning tier");
  state.retry_strategy = {kind:"larger_model",epoch:(state.retry_strategy?.epoch ?? 0)+1,task_revision:taskRevision,
    minimum_tier:tier,first_generation:state.generation+1,failures:0,reason,source};
}
export function executionNeedsRecoveryPermit(state: ExecutionState, revision: string, now = Date.now()): boolean {
  const hold = executionAdmissionHold(state, revision, now);
  return hold === "provider_route" || hold === "retry_budget";
}

/** BR#24916 (fix #1) — reconcile-before-redispatch, narrowed to the gap the
 *  admission hold cannot see. The fire #5 class re-dispatched cards whose
 *  prior generation left a captured-but-unreconciled terminal; each fresh
 *  worker was cancelled at startup (zero effect) and the launch circuit
 *  counted the corpses. Within the fresh window the unresolved-operations
 *  admission hold already refuses those reservations; composition
 *  (`executionAdmissionHold(state, rev) ?? unreconciledInterruptHold(state)`)
 *  makes this hold own ONLY the past-decay gap, where the 48h operations
 *  quiet-window releases the card while its captured terminal is still
 *  unconsumed — resuming there would blind-launch into the same cancel.
 *  Deliberately narrow: a captured terminal with SETTLED operations is the
 *  ordinary retry path (every failed attempt has one) and must stay
 *  schedulable; a stamped accepted diagnosis consumes the unreconciled
 *  terminal and releases the card to the scheduler's probe dispatch. */
export function unreconciledInterruptHold(state: ExecutionState | undefined): "unreconciled_terminal" | null {
  if (!state) return null;
  // Settled-ops exemption: without pending external operations there is
  // nothing unreconciled to protect — the ordinary retry machinery owns it.
  if (!state.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown")) return null;
  const { attempt, terminal } = state;
  if (!attempt || !terminal || terminal.generation !== attempt.generation || terminal.attempt_id !== attempt.attempt_id) return null;
  // Diagnosis consumption: an accepted duty's stamp means the captured
  // terminal was reconciled through the hub scheduler; the next reservation
  // is the owned retry, never a blind resume.
  if (attemptDiagnosisCoversAttempt(state)) return null;
  return "unreconciled_terminal";
}

/** Intrinsic attempt fences precede gateway availability. A compatible
 * gateway alone cannot clear any of these conditions. */
export function executionAdmissionHold(state: ExecutionState | undefined, revision: string, now = Date.now()):
  "writer_not_quiescent" | "unknown_operations" | "provider_route" | "provider_account" | "retry_budget" | "startup_interrupt" | "startup_reconcile" | null {
  if (!state) return null;
  if (state.attempt && state.attempt.phase !== "quiesced") return "writer_not_quiescent";
  // BR#23808 — unresolved operations fence RECENT activity only: past the
  // 48h quiet window the hold is starvation (nothing has touched this
  // attempt in two days — the ops are stale, not in flight).
  if (state.operations.some(op => op.state === "prepared" || op.state === "outcome_unknown")
    && now - lastExecutionActivity(state) < EXECUTION_UNKNOWN_OPERATIONS_DECAY_MS) return "unknown_operations";
  const { attempt, terminal } = state;
  const terminalMatches = !!attempt && !!terminal && terminal.generation === attempt.generation && terminal.attempt_id === attempt.attempt_id;
  // BR#22116 — a zero-effect startup interrupt is a dispatch-path cadence
  // fault, not a delivery failure. It must neither advance the retry budget
  // nor leave the legacy exhaustion counter pinning the hold: the consecutive
  // counter's own backoff owns the next dispatch instead. While the backoff
  // runs the card is held with a distinct, stats-visible reason; once it
  // lapses the scheduler may dispatch with no recovery permit at all.
  // BR#24916 (fix #1 escalation) — past STARTUP_INTERRUPT_ESCALATION_THRESHOLD
  // same-signature blips the backoff cadence IS the defect (the fire #5
  // specimen blipped 21 generations on the cap): the hold stops lapsing and
  // routes the card to a reconciliation duty instead of another doomed
  // worker. An accepted diagnosis of the stopped attempt consumes the
  // escalation — the scheduler's fresh reservation is the probe.
  if (terminalMatches && isAcpStartupInterrupt(terminal.outcome)) {
    if (attemptDiagnosisCoversAttempt(state)) return null;
    if ((state.startup_interrupt?.consecutive ?? 0) >= STARTUP_INTERRUPT_ESCALATION_THRESHOLD) return "startup_reconcile";
    if (state.startup_interrupt && now < state.startup_interrupt.backoff_until) return "startup_interrupt";
    return null;
  }
  // BR#8821 — a TYPED account_action cause (the adapter's provider.auth /
  // provider.quota discriminators, never a prose string) blocks dispatch on
  // the account incident window while the deduplicated For Me ask carries
  // the owner surface. The charge is exempt (chargeExecutionFailure call
  // site): burning the task's retry budget on a provider account outage
  // would escalate tiers pointlessly — a larger model on the same account
  // changes nothing. Past the window one fresh dispatch of the exact
  // configured request is the probe; its success resolves the incident.
  if (attempt && terminal && terminalMatches
    && isAccountActionCause(terminal.outcome.cause)
    && now - lastExecutionActivity(state) < EXECUTION_PROVIDER_ACCOUNT_DECAY_MS) return "provider_account";
  if (attempt && terminal && terminalMatches
    && !(state.retry_strategy?.task_revision === revision && attempt.generation < state.retry_strategy.first_generation)
    && providerRecoveryDiagnosis(terminal.outcome) === "provider_route_unavailable"
    && now - lastExecutionActivity(state) < EXECUTION_PROVIDER_ROUTE_DECAY_MS) return "provider_route";
  if (executionAttemptBudgetExhausted(state, revision, now)) {
    // BR#18198 — a durable accepted diagnosis of THIS stopped attempt clears
    // the budget hold: the scheduler's own reservation is the admissible
    // retry, and re-fencing the same attempt loops recovery duties forever
    // (BR#17785 x8, BR#17190 twin).
    if (attemptDiagnosisCoversAttempt(state)) return null;
    return "retry_budget";
  }
  return null;
}

export function chargeExecutionFailure(state: ExecutionState, generation: number): void {
  if (state.failure_charged_generation !== null && state.failure_charged_generation >= generation) return;
  state.failure_charged_generation = generation;
  state.budget_exhaustions += 1;
  state.budget_exhausted_at = Date.now();
  if (state.retry_strategy && generation >= state.retry_strategy.first_generation) state.retry_strategy.failures += 1;
}

/** Stored command results prove a prior timeout charge; merely being stopping
 * never does (it may be an interrupt or an unresolved external operation). */
export function legacyTimeoutChargeGeneration(state: ExecutionState, begun: ExecutionState | null, polls: ExecutionState[]): number | null {
  const a=state.attempt;
  if (state.failure_charged_generation !== null || !a || !begun?.attempt || begun.attempt.generation !== a.generation || begun.attempt.attempt_id !== a.attempt_id) return null;
  return polls.some(p => p.attempt?.generation === a.generation && p.attempt.attempt_id === a.attempt_id
    && p.attempt.phase === "stopping" && p.budget_exhaustions > begun.budget_exhaustions) ? a.generation : null;
}
