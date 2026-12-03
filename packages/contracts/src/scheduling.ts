import { z } from "zod";

/** A reservation owns a slot, not permission to launch. Fenced begin is still required. */
export const DISPATCH_RESERVATION_MS = 300_000;
export const SchedulingReasonSchema = z.enum([
  "qualification", "operator_gate", "question", "independent_wait", "writer_not_quiescent",
  "unknown_operations", "retry_budget", "provider_route", "provider_account", "host_affinity", "recovery_route", "capability", "startup_prerequisite", "lifecycle_gate",
  // BR#22116 — zero-effect startup-interrupt backoff (time-based, self-clearing).
  "startup_interrupt",
  // BR#24916 — reconcile-before-redispatch: the escalated reconciliation hold
  // (same-signature blips past the threshold — the card routes to a duty,
  // never another doomed worker) and the past-decay reservation deferral for
  // cards whose captured terminal is still unconsumed.
  "startup_reconcile", "unreconciled_terminal",
]);
export type SchedulingReason = z.infer<typeof SchedulingReasonSchema>;
export type GatewayDispatch =
  | { kind: "eligible" }
  | { kind: "held"; reasons: SchedulingReason[]; last_attempt?: "provider_route" | "provider_auth" | "provider_quota" | "completed" | "interrupted" | "timed_out" | "unclassified" | "startup_interrupt" }
  | { kind: "gateway_unavailable"; reasons?: SchedulingReason[] };

export const RecoveryPreemptionSchema = z.object({
  phase: z.enum(["stopping_verification", "slot_available"]), recovery_id: z.string(), victim_id: z.string(),
  generation: z.number().int().positive(), attempt_id: z.string(), session: z.string(), requested_at: z.number(), checkpoint_commit: z.string().nullable(),
});
export type RecoveryPreemption = z.infer<typeof RecoveryPreemptionSchema>;
const counts = { host: z.string(), active: z.number(), reserved: z.number(), finalizing: z.number().default(0), capacity: z.number(), eligible: z.number(),
  /** BR#14528 — the admission cap this host enforced when the outcome was
   *  recorded: capacity minus one reserved control-plane slot. Default 0 so
   *  outcomes persisted before the reservation roll out still parse. */
  admission_cap: z.number().default(0),
  preemption: RecoveryPreemptionSchema.optional(),
  reasons: z.record(z.string(), z.number()), observed_at: z.number() };
export const ReservedTaskSchema = z.object({ id: z.string(), title: z.string(), body_md: z.string(),
  project: z.string(), meta: z.record(z.string(), z.unknown()), roles: z.array(z.string()), tags: z.array(z.string()) });
export const SchedulingOutcomeSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("reservation_pending"), ...counts, task_id: z.string(), session: z.string() }),
  z.object({ kind: z.literal("reservation_lapsed"), ...counts, task_id: z.string() }),
  z.object({ kind: z.literal("reserved"), ...counts, task_id: z.string(), session: z.string(), expires_at: z.number(), task: ReservedTaskSchema.optional() }),
  z.object({ kind: z.literal("ready"), ...counts, candidates: z.array(z.string()) }),
  z.object({ kind: z.literal("no_eligible_work"), ...counts }),
  z.object({ kind: z.literal("at_capacity"), ...counts }),
  z.object({ kind: z.literal("finalization_backpressure"), ...counts }),
  z.object({ kind: z.literal("gateway_not_ready"), ...counts, reason: z.string() }),
]);
export type SchedulingOutcome = z.infer<typeof SchedulingOutcomeSchema>;
export const SchedulingHealthSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("clear") }),
  z.object({ kind: z.literal("waiting"), since: z.number() }),
  /** BR#23913 — `resource_held`: the starve episode is a gateway parked on
   * its own resource fence (workspace disk admission), not an executor-side
   * admission defect. The board names the class instead of reading the
   * parked fleet as silently idle. */
  z.object({ kind: z.literal("starved"), since: z.number(), reason: z.enum(["eligible_work_not_reserved", "resource_held"]),
    /** BR#24029 — the gateway's VERBATIM parked reason (the ExecutorReadiness
     * `resource_held` reason, e.g. "dispatch parked on workspace disk: … (os
     * error 28)") rides beside the closed enum class instead of being
     * laundered away: the class stays machine-readable, the operator sees
     * the actual fence. */
    detail: z.string().optional() }),
]);
export type SchedulingHealth = z.infer<typeof SchedulingHealthSchema>;
