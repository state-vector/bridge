import { Miniflare } from "miniflare";
import { readFileSync, realpathSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

/**
 * BR#25026 (secondary, the same incident's stale-snapshot class) — an
 * ANSWERED ask must invalidate the parked card's stale evaluation snapshot:
 * askAnswer deleted the `awaiting_ask` marker but left the `proxy_check`
 * stamp behind, so the sweep's per-card pacing (which judges a card's
 * silence by proxy_check AGE) kept suppressing re-evaluation for a full
 * period after the wait had already resolved — the BR#23914 specimen still
 * read "awaiting ask BR#24235" 94 minutes after the ask had answered. The
 * answer now deletes the stamp together with the marker (and with the
 * BR#4067 satisfied typed await), so the very next pass re-evaluates fresh.
 */

let mf: Miniflare;
let stub: { fetch(url: string, init: RequestInit): Promise<Response> };
let serial = 0;

async function post(op: string, body: object = {}) {
  const response = await stub.fetch(`https://kb/${op}`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-kb-admin": "1" },
    body: JSON.stringify(body),
  });
  return { status: response.status, body: await response.json() as Record<string, any> };
}
const get = async (id: string) => (await post("get", { id })).body;

beforeEach(async () => {
  const bundle = realpathSync(new URL("../../../.kb-bundle/index.js", import.meta.url).pathname);
  const root = bundle.slice(0, bundle.lastIndexOf("/"));
  const rig = `import { KnowledgeHub } from "./index.js";
    export class ProxyCheckRig extends KnowledgeHub {
      async fetch(request) {
        const path = new URL(request.url).pathname;
        // The sweep's waiting snapshot on a parked card (the stale stamp
        // class BR#25026 fixes): ONLY the proxy_check stamp — the marker,
        // park and typed await are ask.create's own work.
        if (path === "/fixture/br25026-proxy-stamp") {
          const { id, ask_id } = await request.json();
          const row = this.state.storage.sql.exec("SELECT meta FROM artefacts WHERE id=?", id).toArray()[0];
          const meta = JSON.parse(String(row?.meta ?? "{}"));
          meta.proxy_check = { at: Date.now() - 5 * 60_000, verdict: "waiting", detail: "awaiting ask " + ask_id };
          this.state.storage.sql.exec("UPDATE artefacts SET meta=? WHERE id=?", JSON.stringify(meta), id);
          return Response.json({ ok: true });
        }
        return super.fetch(request);
      }
    }
    export default {fetch(){return new Response("fixture");}};`;
  mf = new Miniflare({ modulesRoot: root, modules: [
    { type: "ESModule", path: root + "/proxy-check-rig.js", contents: rig },
    { type: "ESModule", path: bundle, contents: readFileSync(bundle, "utf8") },
  ], compatibilityDate: "2025-09-06", durableObjects: { KB: { className: "ProxyCheckRig", useSQLite: true } } });
  const ns = await mf.getDurableObjectNamespace("KB");
  stub = await ns.get(ns.idFromName("proxy-check")) as unknown as typeof stub;
});
afterEach(async () => { await mf?.dispose(); });

describe("BR#25026 answered asks invalidate the stale proxy_check snapshot", () => {
  it("answering the ask deletes proxy_check with the awaiting_ask marker and the typed await", async () => {
    const created = await post("create", { actor: "author", type: "task", title: `BR#25026 proxy_check drill ${++serial}`, body_md: "Coordination fixture" });
    expect(created.body.error).toBeUndefined();
    const id = String(created.body.id);
    // ask.create stamps the marker only on a claimed card — claim first
    // (br18868's coordinationAsk recipe), then the REAL park: marker +
    // blocked.await_event typed ask leg land via ask.create's fold
    const claim = await post("transition", { id, to: "in_progress", actor: "author", session: "setup", note: "claim" });
    expect(claim.status, JSON.stringify(claim.body)).toBeLessThan(400);
    const ask = await post("ask.create", {
      to: "peer-agent", actor: "author", question: "Coordination fixture — resume the parked card?",
      details: "Drill for the stale-snapshot fix: an answered ask must delete the parked card's proxy_check stamp with its awaiting_ask marker.",
      options: ["Resume", "Hold"],
      route: { kind: "executor_coordination", task_id: id }, artefact_id: id,
    });
    expect(ask.status, JSON.stringify(ask.body)).toBeLessThan(400);
    const askId = String(ask.body.id);
    const parked = await get(id);
    expect(parked.meta?.awaiting_ask?.ask_id).toBe(askId);
    expect(parked.status).toBe("blocked");
    expect(parked.meta?.blocked?.await_event?.ask_id).toBe(askId); // the BR#4067 typed await
    // the sweep's waiting snapshot on the parked card (the stale stamp class)
    const stamped = await post("fixture/br25026-proxy-stamp", { id, ask_id: askId });
    expect(stamped.body.ok, JSON.stringify(stamped.body)).toBe(true);
    const before = await get(id);
    expect(before.meta?.proxy_check?.verdict).toBe("waiting");
    const answered = await post("ask.answer", { id: askId, answer: "Resume", actor: "peer-agent" });
    expect(answered.status, JSON.stringify(answered.body)).toBeLessThan(400);
    const after = await get(id);
    expect(after.meta?.awaiting_ask ?? null).toBeNull();
    expect(after.meta?.proxy_check ?? null).toBeNull(); // the stale snapshot died with the wait
    expect(after.meta?.blocked?.await_event ?? null).toBeNull(); // the satisfied typed await consumed
  });
});
