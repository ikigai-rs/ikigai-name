// The console in a real browser: every page under axe-core in three themes, at 375 px, by an
// update another program makes, and with script off. It writes to the console it is pointed at, so
// give it a scratch folder whose registry holds `id/brian` on id.bosatsu.net:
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
async function audit(page, what) {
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
// a page made before another writer's change is refused in plain words
await p.goto(B + D + "/trial?name=id/book&target=https://example.org/books/3");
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
await p.goto(B + D + "/trial?name=id&target=ftp://x"); await shot("refused"); await audit(p, "refused");
await p.goto(B + D + "/resolution?name=id/brian"); await shot("try"); await audit(p, "try");
await p.goto(B + D + "/setup"); await shot("setup"); await audit(p, "setup");
const r404 = await p.goto(B + "/domain/name/nobody.example.org"); ok(r404.status() === 404, "an unknown domain is 404"); await shot("missing"); await audit(p, "missing");
// phone, and no sideways scroll, in every theme
for (const path of ["/", D, D + "/trial?name=id/a-rather-long-name-for-a-phone&target=https://www.example.org/a/very/long/address/that/does/not/wrap/easily", D + "/change", D + "/setup", D + "/namespace/prefix/id/name/book"]) {
  await p.setViewportSize({ width: 375, height: 760 }); await p.goto(B + path);
  await p.addStyleTag({ content: "*{font-family:Verdana !important}" });
  const over = await p.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  ok(over <= 0, `375 px ${path.slice(0, 60)}: ${over}`);
}
await p.goto(B + D); await shot("phone");
await p.setViewportSize({ width: 1180, height: 860 });
for (const t of ["dark", "high-contrast"]) { await p.goto(B + D + "?theme=" + t); await shot("names-" + t); await audit(p, t); }
// without script
const n = await (await b.newContext({ javaScriptEnabled: false, viewport: { width: 1180, height: 860 } })).newPage();
await n.goto(B + "/"); await n.fill("[name=domain]", "names.example.org"); await n.click("text=Add the domain");
ok(new URL(n.url()).pathname === "/domain" && (await n.content()).includes("names.example.org"), "without script, adding a domain comes back to the list: " + n.url());
await n.goto(B + D); await n.fill("[name=name]", "id/plain"); await n.fill("[name=target]", "https://example.org/plain"); await n.click("text=Check it"); await n.click("text=Make the change");
ok(n.url().endsWith("/change") && (await n.content()).includes("id/plain"), "without script, a change comes back to the history: " + n.url());
await n.goto(B + "/domain/name/names.example.org/setup"); await shot("setup-waiting", n);
await n.goto(B + "/domain/name/names.example.org"); await shot("names-empty", n);
console.log("console errors:", errs.filter((e) => !e.includes("404")));
await b.close(); console.log(bad ? `${bad} FAILED` : "all passed"); Deno.exit(bad ? 1 : 0);
