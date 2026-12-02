import { z } from "zod";

export const HubRequestStageSchema = z.enum(["schema", "alarm", "body", "dispatch", "readiness", "inventory", "board", "capability.maintenance", "startup.maintenance", "task.maintenance", "review.maintenance", "review.closures", "review.backfill", "review.admissions", "review.verdicts", "coordination.maintenance", "train.maintenance"]);
const Timing = z.object({ id: z.string(), operation: z.string(), started_at: z.number(), elapsed_ms: z.number().nonnegative(), ingress_ms: z.number().nonnegative(),
  stage: HubRequestStageSchema, stages: z.array(z.object({ stage: HubRequestStageSchema, elapsed_ms: z.number().nonnegative() })) });
export const HubRequestTimingSchema = z.discriminatedUnion("phase", [
  Timing.extend({ phase: z.literal("active") }),
  Timing.extend({ phase: z.literal("completed"), status: z.number().int() }),
]);
const SqlCountsSchema = z.object({
  calls: z.number().int().nonnegative(), rows_read: z.number().int().nonnegative(), rows_written: z.number().int().nonnegative(),
});
const SqlQueryCountsSchema = SqlCountsSchema.extend({ site: z.string(), max_rows_read: z.number().int().nonnegative() });
export const HubDiagnosticsSchema = z.object({
  observed_at: z.number(), instance_id: z.string(), started_at: z.number(),
  active: z.array(HubRequestTimingSchema), recent: z.array(HubRequestTimingSchema),
  sql_meter: SqlCountsSchema.extend({
    installed: z.boolean(), dropped_cursors: z.number().int().nonnegative(),
    by_reads: z.array(SqlQueryCountsSchema), by_writes: z.array(SqlQueryCountsSchema),
  }).optional(),
  sql_reads: z.array(z.object({
    operation: z.string(), calls: z.number().int().nonnegative(),
    rows_read: z.number().int().nonnegative(), max_rows_read: z.number().int().nonnegative(),
  })).optional(),
  operations: z.array(z.object({ operation: z.string(), count: z.number(), errors: z.number(), max_ms: z.number(), total_ms: z.number(), max_ingress_ms: z.number().default(0) })),
});
export type HubRequestStage = z.infer<typeof HubRequestStageSchema>;
export type HubRequestTiming = z.infer<typeof HubRequestTimingSchema>;
export type HubDiagnostics = z.infer<typeof HubDiagnosticsSchema>;
