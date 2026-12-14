import { expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { renderToStaticMarkup } from "react-dom/server";
import { TaskDetail } from "../../ui-kit/src/views/TaskDetail";

/** Task cards use a native dialog. Lane, decision, and knowledge cards use the shared panel. */
const css = readFileSync(
  fileURLToPath(new URL("../../ui-kit/src/views/views.css", import.meta.url)),
  "utf8",
);

/** Naive `selector { ... }` block extraction — comment- and nesting-free
 *  selectors only, which is what views.css uses for these rules. */
function ruleFor(selector: string): string {
  const start = css.indexOf(`${selector} {`);
  if (start < 0) return "";
  const body = css.indexOf("{", start);
  let depth = 1, end = body;
  while (depth > 0 && end < css.length - 1) {
    end += 1;
    if (css[end] === "{") depth += 1;
    if (css[end] === "}") depth -= 1;
  }
  return css.slice(start, end + 1);
}

/** All `@media (max-width: 720px) { … }` blocks, inner text only. */
function narrowBlocks(): string[] {
  const out: string[] = [];
  const marker = "@media (max-width: 720px) {";
  let at = css.indexOf(marker);
  while (at >= 0) {
    let depth = 1, end = css.indexOf("{", at);
    while (depth > 0 && end < css.length - 1) {
      end += 1;
      if (css[end] === "{") depth += 1;
      if (css[end] === "}") depth -= 1;
    }
    out.push(css.slice(css.indexOf("{", at) + 1, end));
    at = css.indexOf(marker, end);
  }
  return out;
}

it("desktop: the shared card panel is a wide centered modal, not a right dock", () => {
  const rule = ruleFor(".detail-panel");
  expect(rule).toContain("top: 50%");
  expect(rule).toContain("left: 50%");
  expect(rule).toContain("transform: translate(-50%, -50%)");
  expect(rule).toContain("width: min(920px, 94vw)");
  expect(rule).toContain("max-height: 88vh");
  expect(rule).toContain("max-height: 88dvh");
  expect(rule).toContain("border-radius: 14px");
  expect(rule).toContain("animation: pop");
  expect(rule).not.toContain("right: 0");
  expect(rule).not.toContain("slide-in");
  // the superseded right-dock width override is gone — one geometry rule, one owner
  expect(css).not.toContain("width: min(640px, 94vw)");
  // prose keeps a reading measure inside the wide frame
  expect(ruleFor(".detail-panel .md-body")).toContain("max-width: 76ch");
});

it("narrow widths: the modal stays centered and trades width for height budget", () => {
  const blocks = narrowBlocks().filter((b) => b.includes(".detail-panel"));
  expect(blocks.length).toBe(1);
  const [block] = blocks;
  expect(block).toContain("width: 96vw");
  expect(block).toContain("max-height: 92vh");
  expect(block).toContain("max-height: 92dvh");
  expect(block).toContain("padding: 16px 18px");
  // the pre-existing topbar narrow rule survives alongside the modal block
  expect(narrowBlocks().some((b) => b.includes(".topbar") && b.includes("gap: 8px"))).toBe(true);
});

it("desktop OS task windows stay full-bleed under the modal geometry", () => {
  const rule = ruleFor(".task-window .detail-panel");
  expect(rule).toContain("position: static");
  expect(rule).toContain("transform: none");
  expect(rule).toContain("max-height: none");
  expect(rule).toContain("height: 100vh");
});

it("task cards render a named native dialog with a close control", () => {
  const html = renderToStaticMarkup(<TaskDetail taskId="BR#28407" onClose={() => {}} onOpen={() => {}} />);
  expect(html).toMatch(/<dialog class="card-detail" aria-labelledby="([^"]+)"[^>]*>[\s\S]*<h2[^>]+id="\1"/);
  expect(html).toContain('aria-label="Close card"');
  expect(html).toContain('aria-label="History"');
  const rule = ruleFor("dialog.card-detail");
  expect(rule).toContain("margin: auto");
  expect(rule).toContain("width: min(1100px, calc(100vw - 48px))");
});

it("standalone task windows render the card inline", () => {
  const html = renderToStaticMarkup(<TaskDetail standalone taskId="BR#28407" onClose={() => {}} />);
  expect(html).toContain('<article class="card-detail"');
  expect(html).toContain('aria-label="Close card"');
  expect(ruleFor(".task-window .card-detail")).toContain("height: 100dvh");
});
