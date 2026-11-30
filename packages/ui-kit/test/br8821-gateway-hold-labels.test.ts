import { describe, expect, it } from "vitest";
import { SchedulingReasonSchema } from "@bridge/contracts";
import { gatewayHoldLabels } from "../src/views/BacklogView";

/**
 * BR#8821 — the actual-UI surface of the typed provider-account incident.
 * `gatewayHoldLabels` is the map BacklogView renders for every
 * `gateway_unavailable`/`held` reason line: the dispatch-hold vocabulary's
 * human surface. The test pins it against the CLOSED vocabulary in
 * @bridge/contracts (the same enum the scheduler emits): a reason added to
 * the enum without a label renders `undefined` in the backlog — a UI defect
 * that ships silently without this exhaustiveness check. A label without a
 * reason is dead UI copy. The provider_account label is Ray's 2026-11-23
 * surface: it must say WHERE the deduplicated ask lives (For Me), WHO owns
 * verification (Bridge, on the exact route), and stay distinct from
 * provider_route (generic transport/outage — Bridge owns the backoff, never
 * presented as evidence that buying credit helps).
 */

describe("gatewayHoldLabels — the dispatch-hold vocabulary's human surface (BR#8821)", () => {
  it("labels EVERY reason of the closed scheduling vocabulary (a new enum member without a label is a UI defect)", () => {
    for (const reason of SchedulingReasonSchema.options) {
      const label = gatewayHoldLabels[reason as keyof typeof gatewayHoldLabels];
      expect(typeof label, `no UI label for scheduling reason '${reason}'`).toBe("string");
      expect(label.trim().length, `empty UI label for scheduling reason '${reason}'`).toBeGreaterThan(0);
    }
  });

  it("carries no dead labels (every label answers a live reason)", () => {
    const live = new Set<string>(SchedulingReasonSchema.options);
    for (const key of Object.keys(gatewayHoldLabels)) {
      expect(live.has(key), `label '${key}' matches no scheduling reason — dead UI copy`).toBe(true);
    }
  });

  it("the provider_account label points at the For Me ask and names Bridge's exact-route verification — the answer is never the resolution", () => {
    const label = gatewayHoldLabels.provider_account;
    expect(label).toMatch(/For Me/);
    expect(label).toMatch(/Bridge verifies the exact route/i);
  });

  it("keeps provider_account (human account action) distinct from provider_route (Bridge-owned backoff)", () => {
    expect(gatewayHoldLabels.provider_account).not.toBe(gatewayHoldLabels.provider_route);
    // provider_route is the generic transport/outage surface: recovery or a
    // reviewed change of approach — never a billing implication.
    expect(gatewayHoldLabels.provider_route).toMatch(/verified recovery or a reviewed change of approach/i);
  });
});
