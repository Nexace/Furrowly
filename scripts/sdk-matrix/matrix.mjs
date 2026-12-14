// JS leg: @mendable/firecrawl-js (v2 default client + .v1 client) and @tavily/core.
// Prints one JSON line per route: {leg, sdk, route, status: PASS|FAIL|UNSUPPORTED, detail}.
import Firecrawl from "@mendable/firecrawl-js";
import { tavily } from "@tavily/core";

const { BASE, TOKEN, SITE } = process.env;
const out = (sdk, route, status, detail = "") =>
  console.log(JSON.stringify({ leg: "js", sdk, route, status, detail: String(detail).slice(0, 300) }));
async function check(sdk, route, fn, unsupported = false) {
  try {
    const detail = await fn();
    out(sdk, route, "PASS", detail);
  } catch (e) {
    const msg = `${e?.name}: ${e?.message}`;
    out(sdk, route, unsupported && /Not supported by Furrowly/i.test(msg) ? "UNSUPPORTED" : "FAIL", msg);
  }
}
const must = (cond, msg) => { if (!cond) throw new Error(msg); };
const poll = async (get, done) => {
  for (let i = 0; i < 60; i++) { const s = await get(); if (done(s)) return s; await new Promise(r => setTimeout(r, 500)); }
  throw new Error("timed out polling");
};

const fc = new Firecrawl({ apiKey: TOKEN, apiUrl: BASE });
await check("firecrawl-js v2", "scrape", async () => {
  const d = await fc.scrape(`${SITE}/alpha`, { formats: ["markdown"] });
  must(d.markdown?.includes("ownership"), "markdown missing fixture text");
  return `${d.markdown.length} chars, title=${d.metadata?.title}`;
});
await check("firecrawl-js v2", "search", async () => {
  const r = await fc.search("rust ownership", { limit: 3 });
  const web = r.web ?? [];
  must(web.length >= 1, `0 results: ${JSON.stringify(r).slice(0, 200)}`);
  return `${web.length} results, first=${web[0].url}`;
}, true);
await check("firecrawl-js v2", "map", async () => {
  const r = await fc.map(SITE);
  must(r.links?.length >= 1 && r.links.every(l => l.url.startsWith(SITE)), "no fixture links");
  return `${r.links.length} links`;
});
await check("firecrawl-js v2", "crawl start/status", async () => {
  const s = await fc.startCrawl(SITE, { limit: 3 });
  must(s.id, "no id");
  const st = await poll(() => fc.getCrawlStatus(s.id), x => ["completed", "failed", "cancelled"].includes(x.status));
  must(st.status === "completed" && st.data.length >= 1, `status=${st.status} data=${st.data?.length}`);
  return `${st.data.length} pages`;
});
await check("firecrawl-js v2", "crawl (waiter)", async () => {
  const j = await fc.crawl(SITE, { limit: 3, pollInterval: 1, timeout: 60 });
  must(j.status === "completed" && j.data.length >= 1, `status=${j.status}`);
  return `${j.data.length} pages`;
});
await check("firecrawl-js v2", "crawl cancel", async () => {
  const s = await fc.startCrawl(SITE, { limit: 3 });
  const ok = await fc.cancelCrawl(s.id);
  must(ok === true, `cancelCrawl returned ${ok}`);
  const st = await fc.getCrawlStatus(s.id);
  must(st.status === "cancelled", `status after cancel = ${st.status}`);
  return `cancel true, status=${st.status}`;
});
await check("firecrawl-js v2", "batch scrape", async () => {
  const j = await fc.batchScrape([`${SITE}/alpha`, `${SITE}/beta`], { options: { formats: ["markdown"] }, pollInterval: 1, timeout: 60 });
  must(j.status === "completed" && j.data.length === 2, `status=${j.status} n=${j.data?.length}`);
  return "2 pages";
});
await check("firecrawl-js v2", "extract", async () => {
  const j = await fc.extract({ urls: [`${SITE}/alpha`], prompt: "product name", schema: { type: "object", properties: { name: { type: "string" } } }, pollInterval: 1, timeout: 60 });
  must(j.status === "completed" && j.data?.name === "Acme Widget", `status=${j.status} ${JSON.stringify(j).slice(0, 200)}`);
  return JSON.stringify(j.data).slice(0, 100);
});

const v1 = fc.v1;
await check("firecrawl-js v1", "scrape", async () => {
  const d = await v1.scrapeUrl(`${SITE}/alpha`, { formats: ["markdown"] });
  must(d.success !== false && d.markdown?.includes("ownership"), JSON.stringify(d).slice(0, 200));
  return `${d.markdown.length} chars`;
});
await check("firecrawl-js v1", "map", async () => {
  const r = await v1.mapUrl(SITE);
  must(r.success !== false && r.links?.length >= 1 && r.links.every(l => (l.url ?? l).startsWith(SITE)), JSON.stringify(r).slice(0, 200));
  return `${r.links.length} links`;
});
await check("firecrawl-js v1", "crawl start/status/cancel", async () => {
  const s = await v1.asyncCrawlUrl(SITE, { limit: 3 });
  must(s.success !== false && s.id, JSON.stringify(s).slice(0, 200));
  const st = await poll(() => v1.checkCrawlStatus(s.id), x => ["completed", "failed", "cancelled"].includes(x.status));
  must(st.status === "completed" && st.data.length >= 1, `status=${st.status}`);
  const s2 = await v1.asyncCrawlUrl(SITE, { limit: 3 });
  const c = await v1.cancelCrawl(s2.id);
  const st2 = await v1.checkCrawlStatus(s2.id);
  must(st2.status === "cancelled", `cancel=${JSON.stringify(c)} status after cancel = ${st2.status}`);
  return `${st.data.length} pages; cancelled, status=${st2.status}`;
});
await check("firecrawl-js v1", "search", async () => {
  const r = await v1.search("rust ownership", { limit: 3 });
  must(r.success !== false && r.data?.length >= 1, JSON.stringify(r).slice(0, 200));
  return `${r.data.length} results`;
}, true);

const tv = tavily({ apiKey: TOKEN, apiBaseURL: BASE });
await check("tavily-js", "search", async () => {
  const r = await tv.search("rust ownership", { maxResults: 3 });
  must(r.results.length >= 1 && r.results[0].url.startsWith(SITE), `results=${JSON.stringify(r.results).slice(0, 200)}`);
  return `${r.results.length} results, first=${r.results[0].url}`;
});
await check("tavily-js", "extract", async () => {
  const r = await tv.extract([`${SITE}/alpha`]);
  must(r.results.length === 1 && r.results[0].rawContent?.includes("ownership"), JSON.stringify(r).slice(0, 200));
  return `${r.results[0].rawContent.length} chars`;
});
await check("tavily-js", "crawl", async () => { await tv.crawl(SITE, { maxDepth: 1 }); return "ok"; }, true);
await check("tavily-js", "map", async () => { await tv.map(SITE); return "ok"; }, true);
