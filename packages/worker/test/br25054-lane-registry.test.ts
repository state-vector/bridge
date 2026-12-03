import { Miniflare } from "miniflare";
import { existsSync, realpathSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  parseTrainRegistry,
  trainRegistryAllowsLane,
  trainRegistryRefusal,
  TRAIN_REGISTRY_DEFAULT_ORG,
} from "../src/kb/core.ts";

/**
 * BR#25054 — the managed lane registry: the merge train is fail-closed to
 * repos this hub deployment manages (the deployment org + explicit
 * `train_managed_repos` grants). Before the gate, the only lane-creation
 * guard validated lane CONFIG (BR#4691's required-workflows refusal) but
 * never repo AUTHORITY — any valid owner/name minted a lane the moment a
 * caller acknowledged the empty-config override. That is exactly how a
 * corpus/eval session's foreign merge stamp (drizzle-team/drizzle-orm,
 * 2026-12-03) grew two foreign lanes with full stop-the-line machinery, a
 * dispatched line-recovery duty and train_events rows behind them.
 *
 * Pins:
 *   (a) pure predicates — parse/admit/refusal, and the refusal spelling is
 *       DISTINCT from the "lane config refused" / "lane retired" markers
 *       trainEvent's catch and the verify-queue catch discriminate on;
 *   (b) train.lane on an unmanaged repo is refused — including the
 *       allow_empty_workflows override route the incident actually used;
 *   (c) train.event on an unmanaged repo propagates the registry refusal
 *       clean (never rewritten into the lease error by the BR#4691 catch);
 *   (d) the incident's invariant: an unmanaged repo grows NO lane and NO
 *       train_events row of any kind;
 *   (e) managed repos are unaffected (control);
 *   (f) an explicit `train_managed_repos` grant admits a foreign repo —
 *       the registry is fail-closed, not foreign-hostile: a deliberate
 *       exception is a one-line registration.
 */

const FOREIGN = "drizzle-team/drizzle-orm";

describe("BR#25054 pure registry predicates", () => {
  it("defaults to the deployment org and parses grants additively", () => {
    const r = parseTrainRegistry("");
    expect(r.orgs).toContain(TRAIN_REGISTRY_DEFAULT_ORG);
    expect(trainRegistryAllowsLane(r, "state-vector/bridge")).toBe(true);
    expect(trainRegistryAllowsLane(r, "state-vector/pique-rs")).toBe(true);
    expect(trainRegistryAllowsLane(r, FOREIGN)).toBe(false);
    expect(trainRegistryAllowsLane(r, "rayh/bridge")).toBe(false);
  });

  it("admits a bare owner as an org grant and owner/name as a repo grant (case-insensitive)", () => {
    const r = parseTrainRegistry("Octo-Pus, Example/Fork,  example/another ");
    expect(trainRegistryAllowsLane(r, "octo-pus/anything")).toBe(true);
    expect(trainRegistryAllowsLane(r, "OCTO-PUS/mixed-case")).toBe(true);
    expect(trainRegistryAllowsLane(r, "example/fork")).toBe(true);
    expect(trainRegistryAllowsLane(r, "example/ANOTHER")).toBe(true);
    expect(trainRegistryAllowsLane(r, "example/unlisted")).toBe(false);
    expect(trainRegistryAllowsLane(r, "someone/else")).toBe(false);
  });

  it("drops malformed entries — junk never widens the registry", () => {
    const r = parseTrainRegistry("not a repo!!, a/b/c, /, x/, ,,");
    expect(trainRegistryAllowsLane(r, "not/arepo")).toBe(false);
    expect(trainRegistryAllowsLane(r, "a/b/c")).toBe(false);
    expect(r.orgs).toEqual([TRAIN_REGISTRY_DEFAULT_ORG]);
    expect(r.repos).toEqual([]);
  });

  it("refuses non-repo shapes (no lane key grammar admits them)", () => {
    const r = parseTrainRegistry("");
    expect(trainRegistryAllowsLane(r, "BR#25054")).toBe(false);
    expect(trainRegistryAllowsLane(r, "state-vector")).toBe(false);
    expect(trainRegistryAllowsLane(r, "")).toBe(false);
    expect(trainRegistryAllowsLane(r, "state-vector/bridge/extra")).toBe(false);
  });

  it("refusal spelling is distinct from the BR#4691/BR#4977 markers consumers match on", () => {
    const msg = trainRegistryRefusal(FOREIGN);
    expect(msg).toContain("lane registry refused");
    expect(msg).toContain(FOREIGN);
    expect(msg).toContain("BR#25054");
    // trainEvent's catch and the verify-queue catch discriminate on these
    // substrings — a collision would silently rewrite or misroute the
    // registry refusal.
    expect(msg).not.toContain("lane config refused");
    expect(msg).not.toContain("lane retired");
  });
});

describe("BR#25054 train gate (bundled worker)", () => {
  let mf: Miniflare;
  let stub: any;

  async function call(op: string, body: object = {}) {
    const response = await stub.fetch(`https://kb/${op}`, { method: "POST", headers: { "content-type": "application/json", "x-kb-admin": "1" }, body: JSON.stringify(body) });
    return { status: response.status, body: await response.json() as any };
  }

  beforeAll(async () => {
    const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
    if (!existsSync(bundle)) throw new Error("bundle missing — run: npx wrangler deploy --dry-run --outdir ../../.kb-bundle (before vitest)");
    mf = new Miniflare({ workers: [{ name: "main", scriptPath: bundle, modulesRoot: bundle.slice(0, bundle.lastIndexOf("/")), modules: true, compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "KnowledgeHub", useSQLite: true } } }] });
    const ns = await mf.getDurableObjectNamespace("KB");
    stub = await ns.get(ns.idFromName("br25054-lane-registry"));
    await call("orient", { actor: "test" });
  });

  afterAll(async () => { await mf?.dispose(); });

  it("train.lane on an unmanaged repo is refused with the named registry error", async () => {
    const r = await call("train.lane", { repo: FOREIGN, base: "main", spec: { required_workflows: ["Test"], ci_typical_minutes: 10 } });
    expect(r.status).toBe(400);
    expect(String(r.body?.error ?? "")).toContain("lane registry refused");
    expect(String(r.body?.error ?? "")).toContain(FOREIGN);
  });

  it("the allow_empty_workflows override cannot buy authority — the incident's exact bypass route", async () => {
    // 2026-12-03: the foreign lane was minted with an EMPTY required-workflows
    // config via the typed risk-acknowledged override. The registry gate
    // fails closed regardless of overrides.
    const r = await call("train.lane", { repo: FOREIGN, base: "main", allow_empty_workflows: true });
    expect(r.status).toBe(400);
    expect(String(r.body?.error ?? "")).toContain("lane registry refused");
  });

  it("train.event on an unmanaged repo propagates the registry refusal — never the lease rewrite", async () => {
    const sha = "a".repeat(40);
    const r = await call("train.event", { repo: FOREIGN, base: "main", kind: "merged", pr: 6482, merge_sha: sha });
    expect(r.status).toBe(400);
    const err = String(r.body?.error ?? "");
    expect(err).toContain("lane registry refused");
    // the BR#4691 catch in trainEvent rewrites "lane config refused" into
    // the lease error — the distinct spelling must keep the registry
    // refusal's name intact.
    expect(err).not.toContain("train events require the lane lease");
  });

  it("the incident's invariant holds: no lane, no train_events row of any kind for the foreign repo", async () => {
    const status = await call("train.status", {});
    const lanes = (status.body?.lanes ?? []) as any[];
    expect(lanes.map((l) => String(l.lane ?? ""))).not.toContainEqual(expect.stringContaining("drizzle-team"));
    const history = await call("train.history", { repo: FOREIGN });
    const events = (history.body?.events ?? history.body?.history ?? []) as any[];
    expect(events.length).toBe(0);
  });

  it("managed repos are unaffected — a state-vector lane is created normally (control)", async () => {
    const r = await call("train.lane", { repo: "state-vector/bridge", base: "main", spec: { required_workflows: ["Test"], ci_typical_minutes: 10 } });
    expect(r.status).toBe(200);
    expect(String(r.body?.id ?? "")).toMatch(/^BR#/);
    const lane = (await call("get", { id: r.body.id })).body;
    expect(lane?.meta?.lane?.repo).toBe("state-vector/bridge");
  });

  it("an explicit train_managed_repos grant admits a foreign repo — fail-closed, not foreign-hostile", async () => {
    const set = await call("admin.settings_set", { settings: { train_managed_repos: FOREIGN } });
    expect(set.status, JSON.stringify(set.body)).toBe(200);
    const r = await call("train.lane", { repo: FOREIGN, base: "main", spec: { required_workflows: ["Test"], ci_typical_minutes: 10 } });
    expect(r.status, JSON.stringify(r.body)).toBe(200);
    expect(String(r.body?.id ?? "")).toMatch(/^BR#/);
  });
});
