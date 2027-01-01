// Check reflow at 320 and 375 px, axe-core in three themes, live updates and use without script.
// This writes to the console. Give it a scratch folder whose registry holds `id/brian` on id.bosatsu.net:
//
//   deno run -A console/tests/browser/console.mjs http://127.0.0.1:1073 OUT
//
// It needs playwright (with its Chromium) and axe-core where Deno finds node_modules.
// OUT gets a screenshot of each page.
import { chromium } from "playwright";
import { readFileSync } from "node:fs";
const B = Deno.args[0], OUT = Deno.args[1];
const axe = readFileSync("node_modules/axe-core/axe.min.js", "utf8");
const b = await chromium.launch();
let bad = 0;
const ok = (c, m) => { console.log((c ? "ok   " : "FAIL ") + m); if (!c) bad++; };
const ctx = await b.newContext({ viewport: { width: 1180, height: 860 }, bypassCSP: true });
const p = await ctx.newPage();
const errs = [];
p.on("console", (m) => m.type() === "error" && errs.push(m.text()));
p.on("pageerror", (e) => errs.push(String(e)));
const D = "/domain/name/id.bosatsu.net";
async function reflow(page, what) {
  // A click returns before the next page has its stylesheet, and an unstyled page is wider.
  await page.waitForLoadState();
  const desktop = page.viewportSize();
  // A constructed stylesheet also works in the context with script disabled.
  const font = await page.evaluateHandle(() => {
    const sheet = new CSSStyleSheet();
    sheet.replaceSync("* { font-family: Verdana !important }");
    document.adoptedStyleSheets.push(sheet);
    return sheet;
  });
  for (const width of [320, 375]) {
    await page.setViewportSize({ width, height: 760 });
    const problems = await page.evaluate(() => {
      const issues = [];
      for (const el of document.querySelectorAll("html, form, .ui-field")) {
        const over = el.scrollWidth - el.clientWidth;
        if (over > 0) issues.push(`${el.localName} over by ${over}px`);
      }
      for (const el of document.querySelectorAll("input, select, textarea, button")) {
        if (el.offsetWidth > el.parentElement.clientWidth) issues.push(el.name || el.localName);
      }
      // A capped select can fit while cutting off the selected text.
      for (const select of document.querySelectorAll("select")) {
        const natural = select.cloneNode(true);
        natural.style.cssText = "position:absolute; width:max-content; max-width:none";
        select.after(natural);
        if (natural.offsetWidth > select.offsetWidth) {
          issues.push(`${select.name} needs ${natural.offsetWidth}px, has ${select.offsetWidth}px`);
        }
        natural.remove();
      }
      return issues;
    });
    ok(!problems.length, [`${width} px ${what}`, ...problems].join(", "));
    if (width === 375 && what === "names") await shot("phone", page);
  }
  await font.evaluate(sheet => {
    document.adoptedStyleSheets = document.adoptedStyleSheets.filter(s => s !== sheet);
  });
  await font.dispose();
  await page.setViewportSize(desktop);
}
async function audit(page, what) {
  await reflow(page, what);
  await page.evaluate(axe);
  const r = await page.evaluate(() => axe.run(document, { runOnly: ["wcag2a", "wcag2aa", "wcag21aa", "wcag22aa", "best-practice"] }));
  ok(r.violations.length === 0, `axe ${what}` + r.violations.map((v) => `\n       ${v.id}: ${v.nodes.map((n) => n.html.slice(0, 120) + " " + (n.any[0]?.message ?? "")).join(" | ")}`).join(""));
}
const shot = (n, page = p) => page.screenshot({ path: `${OUT}/${n}.png`, fullPage: true });
await p.goto(B + "/"); await shot("domains"); await audit(p, "domains");
await p.goto(B + D); await shot("names"); await audit(p, "names");
await p.fill("[name=name]", "id/book"); await p.fill("[name=target]", "https://example.org/books/1");
await p.click("text=Check it"); await p.waitForLoadState();
ok(p.url().includes("/trial?"), "checking a change opens a page of its own: " + p.url());
await shot("trial"); await audit(p, "trial");
await p.click("text=Make the change"); await p.waitForSelector("text=Saved.");
await shot("saved"); await audit(p, "saved in place");
await p.click("text=Open id/book"); await p.waitForLoadState(); await shot("name"); await audit(p, "name");
// live: another writer changes the name while the page is open
const seen = p.waitForSelector("text=https://example.org/books/2", { timeout: 8000 });
await p.waitForTimeout(800);
const put = await fetch(B + D + "/namespace/prefix/id/name/book", { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ target: "https://example.org/books/2" }) });
ok(put.status === 200, "PUT answers " + put.status);
ok(await seen.then(() => true, () => false), "an open page shows another writer's change");
await reflow(p, "updated name");
// a page made before another writer's change is refused in plain words
await p.goto(B + D + "/trial?name=id/book&target=https://example.org/books/3");
await reflow(p, "trial before a late save");
await fetch(B + D + "/namespace/prefix/id/name/book", { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ target: "https://example.org/books/4" }) });
await p.click("text=Make the change");
await p.waitForSelector("p.ui-note:has-text('has changed since')");
const said = [(await p.textContent("main p.ui-note")).trim(), (await p.textContent("#status")).trim()];
ok(said[0].startsWith("id/book has changed") && !said[1].includes("conflict"), "a late save says why: " + said.join(" / "));
await shot("late"); await audit(p, "a late save");
await p.goto(B + D + "/change"); await shot("history"); await audit(p, "history");
const archive = p.getByRole("link", { name: "Download the domain and its history (tar archive)" });
for (let i = 0; i < 60 && !(await archive.evaluate(a => a === document.activeElement)); i++) {
  await p.keyboard.press("Tab");
}
ok(await archive.evaluate(a => a === document.activeElement), "Tab reaches the domain download");
const [copy] = await Promise.all([p.waitForEvent("download"), p.keyboard.press("Enter")]);
ok(await copy.failure() === null && copy.url().endsWith(D + "/export"), "Enter downloads the archive");
await p.click("main tbody tr:nth-child(2) a"); await p.waitForLoadState(); await shot("change"); await audit(p, "change");
await p.click("text=Check the undo"); await p.waitForLoadState(); await audit(p, "undo");
await p.click("text=Make the change"); await p.waitForSelector("text=Saved.");
await reflow(p, "saved undo");
await p.goto(B + D + "/trial?name=id&target=ftp://x");
ok(await p.locator('.ui-field:has([aria-invalid="true"]) .ui-note').isVisible(), "the refused form shows a field error");
await shot("refused"); await audit(p, "refused");
await p.goto(B + D + "/resolution?name=id/brian"); await shot("try"); await audit(p, "try");
await p.goto(B + D + "/setup"); await shot("setup"); await audit(p, "setup");
const r404 = await p.goto(B + "/domain/name/nobody.example.org"); ok(r404.status() === 404, "an unknown domain is 404"); await shot("missing"); await audit(p, "missing");
await p.goto(B + D + "/trial?name=id/a-rather-long-name-for-a-phone&target=https://www.example.org/a/very/long/address/that/does/not/wrap/easily");
await reflow(p, "long trial");
for (const t of ["dark", "high-contrast"]) { await p.goto(B + D + "?theme=" + t); await shot("names-" + t); await audit(p, t); }
// without script
const n = await (await b.newContext({ javaScriptEnabled: false, viewport: { width: 1180, height: 860 } })).newPage();
await n.goto(B + "/");
await reflow(n, "domains without script");
await n.fill("[name=domain]", "names.example.org");
await n.click("text=Add the domain");
await reflow(n, "added domain without script");
ok(new URL(n.url()).pathname === "/domain" && (await n.content()).includes("names.example.org"), "without script, adding a domain comes back to the list: " + n.url());
await n.goto(B + D);
await reflow(n, "names without script");
await n.fill("[name=name]", "id/plain");
await n.fill("[name=target]", "https://example.org/plain");
await n.click("text=Check it");
await reflow(n, "trial without script");
await n.click("text=Make the change");
await reflow(n, "history without script");
ok(n.url().endsWith("/change") && (await n.content()).includes("id/plain"), "without script, a change comes back to the history: " + n.url());
await n.goto(B + "/domain/name/names.example.org/setup"); await shot("setup-waiting", n);
await reflow(n, "setup waiting");
await n.goto(B + "/domain/name/names.example.org"); await shot("names-empty", n);
await reflow(n, "empty names");
console.log("console errors:", errs.filter((e) => !e.includes("404")));
await b.close(); console.log(bad ? `${bad} FAILED` : "all passed"); Deno.exit(bad ? 1 : 0);
