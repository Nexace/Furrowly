"""Python leg: firecrawl-py (v2 default client + .v1) and tavily-python.
Prints one JSON line per route: {leg, sdk, route, status: PASS|FAIL|UNSUPPORTED, detail}."""
import json
import os
import re
import time

BASE, TOKEN, SITE = os.environ["BASE"], os.environ["TOKEN"], os.environ["SITE"]


def out(sdk, route, status, detail=""):
    print(json.dumps({"leg": "py", "sdk": sdk, "route": route, "status": status, "detail": str(detail)[:300]}), flush=True)


def check(sdk, route, fn, unsupported=False):
    try:
        out(sdk, route, "PASS", fn())
    except Exception as e:  # a failed call is a result, not a crash
        msg = f"{type(e).__name__}: {e}"
        body = getattr(getattr(e, "response", None), "text", "")  # requests.HTTPError drops the body from str(e)
        msg = f"{msg} {body}".strip()
        out(sdk, route, "UNSUPPORTED" if unsupported and re.search(r"Not supported by Furrowly", msg, re.I) else "FAIL", msg)


def must(cond, msg):
    if not cond:
        raise AssertionError(msg)


def poll(get, done):
    for _ in range(60):
        s = get()
        if done(s):
            return s
        time.sleep(0.5)
    raise AssertionError("timed out polling")


from firecrawl import Firecrawl
from tavily import TavilyClient

fc = Firecrawl(api_key=TOKEN, api_url=BASE)
S = "firecrawl-py v2"


def scrape():
    d = fc.scrape(f"{SITE}/alpha", formats=["markdown"])
    must("ownership" in (d.markdown or ""), "markdown missing fixture text")
    return f"{len(d.markdown)} chars"


def search():
    r = fc.search("rust ownership", limit=3)
    web = getattr(r, "web", None) or []
    must(len(web) >= 1, f"0 results: {r}")
    return f"{len(web)} results"


def fmap():
    r = fc.map(SITE)
    must(len(r.links) >= 1 and all(l.url.startswith(SITE) for l in r.links), "no fixture links")
    return f"{len(r.links)} links"


def crawl_status():
    s = fc.start_crawl(SITE, limit=3)
    st = poll(lambda: fc.get_crawl_status(s.id), lambda x: x.status in ("completed", "failed", "cancelled"))
    must(st.status == "completed" and len(st.data) >= 1, f"status={st.status}")
    return f"{len(st.data)} pages"


def crawl_wait():
    j = fc.crawl(SITE, limit=3, poll_interval=1, timeout=60)
    must(j.status == "completed" and len(j.data) >= 1, f"status={j.status}")
    return f"{len(j.data)} pages"


def crawl_cancel():
    s = fc.start_crawl(SITE, limit=3)
    ok = fc.cancel_crawl(s.id)
    must(ok is True, f"cancel_crawl returned {ok}")
    st = fc.get_crawl_status(s.id)
    must(st.status == "cancelled", f"status after cancel = {st.status}")
    return f"cancel True, status={st.status}"


def batch():
    j = fc.batch_scrape([f"{SITE}/alpha", f"{SITE}/beta"], formats=["markdown"], poll_interval=1, timeout=60)
    must(j.status == "completed" and len(j.data) == 2, f"status={j.status} n={len(j.data)}")
    return "2 pages"


def extract():
    j = fc.extract(urls=[f"{SITE}/alpha"], prompt="product name",
                   schema={"type": "object", "properties": {"name": {"type": "string"}}}, poll_interval=1, timeout=60)
    must(j.status == "completed" and (j.data or {}).get("name") == "Acme Widget", f"status={j.status} {j}")
    return str(j.data)[:100]


check(S, "scrape", scrape)
check(S, "search", search, True)
check(S, "map", fmap)
check(S, "crawl start/status", crawl_status)
check(S, "crawl (waiter)", crawl_wait)
check(S, "crawl cancel", crawl_cancel)
check(S, "batch scrape", batch)
check(S, "extract", extract)

v1 = fc.v1
S = "firecrawl-py v1"


def v1_scrape():
    d = v1.scrape_url(f"{SITE}/alpha", formats=["markdown"])
    must("ownership" in (d.markdown or ""), "markdown missing fixture text")
    return f"{len(d.markdown)} chars"


def v1_map():
    r = v1.map_url(SITE)
    must(len(r.links) >= 1 and all((l.url if hasattr(l, "url") else l).startswith(SITE) for l in r.links), "no fixture links")
    return f"{len(r.links)} links"


def v1_crawl():
    s = v1.async_crawl_url(SITE, limit=3)
    st = poll(lambda: v1.check_crawl_status(s.id), lambda x: x.status in ("completed", "failed", "cancelled"))
    must(st.status == "completed" and len(st.data) >= 1, f"status={st.status}")
    s2 = v1.async_crawl_url(SITE, limit=3)
    c = v1.cancel_crawl(s2.id) if hasattr(v1, "cancel_crawl") else "n/a (v1 client has no cancel)"
    return f"{len(st.data)} pages; cancel={c}"


check(S, "scrape", v1_scrape)
check(S, "map", v1_map)
check(S, "crawl start/status (SDK v1 has no cancel)", v1_crawl)

tv = TavilyClient(api_key=TOKEN, api_base_url=BASE)
S = "tavily-python"


def t_search():
    r = tv.search("rust ownership", max_results=3)
    must(len(r["results"]) >= 1 and r["results"][0]["url"].startswith(SITE), f"results={r['results']}")
    return f"{len(r['results'])} results, first={r['results'][0]['url']}"


def t_extract():
    r = tv.extract(urls=[f"{SITE}/alpha"])
    must(len(r["results"]) == 1 and "ownership" in r["results"][0]["raw_content"], str(r)[:200])
    return f"{len(r['results'][0]['raw_content'])} chars"


check(S, "search", t_search)
check(S, "extract", t_extract)
check(S, "crawl", lambda: tv.crawl(SITE, max_depth=1) and "ok", True)
check(S, "map", lambda: tv.map(SITE) and "ok", True)
