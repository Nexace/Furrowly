import json, os, subprocess, sys, re
RES = "/private/tmp/claude-501/s/554587701329/scratchpad/accept2"
OUT = RES + "/judge.jsonl"
BATCH = 8
SNIP = 2500

RUBRIC = """You are judging a web-page text extractor. For each item you get a URL, what a plain HTTP GET of the page returned (the REFERENCE: the page's visible text pulled out naively, so it may include navigation and boilerplate and it is empty for PDFs and script-rendered pages), and what the extractor under test returned (EXTRACTED, or an error).
Give one verdict per item:
- "usable": EXTRACTED holds the page's real main content (the article, documentation page, post, PDF text) readably and not just a fragment, so a reader or an AI agent could use it instead of the page. Boilerplate around it is fine. Text in any language counts. Long pages cut at the snippet limit are fine: judge from the part shown and the word count.
- "not_usable": the extractor failed, returned an error, a consent/login/bot-check/error page, navigation only, almost nothing, garbled text, or only a small part of the page's content.
- "page_inaccessible": the page itself is not available to a plain client (HTTP error, blocked, bot wall) so there was nothing to extract; use this only when the reference/status shows the page itself is unavailable, not when the extractor merely failed on an available page.
Judge only from what is shown. Be strict and consistent. Answer with ONLY a JSON array, one object per item, in the same order: [{"id": "...", "verdict": "usable|not_usable|page_inaccessible", "why": "<=12 words"}]"""


def snippet(path, n):
    try:
        t = open(path, errors="replace").read().replace("\x00", "")
    except OSError:
        return "", 0
    return t[:n], len(t.split())


rows = [json.loads(l) for l in open(RES + "/results.jsonl")]
done = set()
if os.path.exists(OUT):
    done = {json.loads(l)["id"] for l in open(OUT)}
todo = [r for r in rows if r["id"] not in done]
for i in range(0, len(todo), BATCH):
    chunk = todo[i:i + BATCH]
    items = []
    for r in chunk:
        ref, rw = snippet(f"{RES}/text/{r['id']}.reference.txt", SNIP)
        ext, ew = snippet(f"{RES}/text/{r['id']}.fetched.txt", SNIP)
        status = f"HTTP {r['http']}" if r["http"] else f"no response ({r['reason']})"
        extracted = (f"EXTRACTED ({ew} words, first {SNIP} chars):\n{ext}" if r["rc"] == 0
                     else f"EXTRACTOR FAILED: exit {r['rc']} {r['err']}")
        items.append(f"### ITEM {r['id']}  category={r['category']}  lang={r['lang']}\nURL: {r['url']}\n"
                     f"PLAIN GET: {status}, {r['ref_bytes']} bytes\n"
                     f"REFERENCE ({rw} words, first {SNIP} chars):\n{ref}\n{extracted}\n")
    prompt = RUBRIC + "\n\n" + "\n".join(items)
    for attempt in range(2):
        p = subprocess.run(["agy", "--model", "gemini-4-neon", "--mode", "plan", "-p", prompt,
                            "--output-format", "json", "--print-timeout", "600s"],
                           cwd=RES + "/../judge-cwd", capture_output=True, text=True, timeout=700)
        try:
            resp = json.loads(p.stdout)["response"]
            arr = json.loads(resp[resp.index("["): resp.rindex("]") + 1])
            ids = [a["id"] for a in arr]
            assert ids == [r["id"] for r in chunk], ids
            break
        except Exception as e:
            print("batch", i, "attempt", attempt, "failed:", repr(e)[:160], p.stdout[:200], file=sys.stderr)
            arr = None
    if arr is None:
        continue
    with open(OUT, "a") as f:
        for a in arr:
            f.write(json.dumps(a, ensure_ascii=False) + "\n")
    print("judged", i + len(chunk), "/", len(todo), file=sys.stderr, flush=True)
