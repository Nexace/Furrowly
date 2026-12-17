#!/usr/bin/env python3
"""H1 live acceptance: fetch the frozen URL list with `furrowly fetch` and score the outcomes.

  scripts/live_accept.py --bin target/release/furrowly --urls eval/acceptance/urls-300.tsv --out OUT

Python 3 standard library only. For every URL, in list order, one at a time, with a pause of
--pause seconds between URLs on the same host:

1. An independent check (plain HTTP GET by urllib, no furrowly code) classifies the page:
   accessible (HTTP 2xx and a real body), blocked (401/403/429/451, or a bot-check page), or
   unavailable (404/410/5xx, DNS, TLS, timeout). It also gives a reference text for HTML pages.
2. `furrowly fetch --no-index --format json URL`, in a throwaway data dir and config, wrapped in
   `/usr/bin/time -l` for CPU and peak RSS.
3. Usable verdict (automated, a proxy for manual annotation): the fetch exited 0, the extracted
   text has at least 100 words and does not start like a bot check or a script-required shell;
   when the independent GET returned a text reference (100+ words), at least 60% of the
   reference's distinct longer words must appear in the extracted text. Pages with no usable
   reference (PDF, script-rendered shells) are verified by the word count alone and counted
   separately as `unverified`.

Numbers: accessible/blocked/unavailable counts, usable among accessible (numerator and
denominator), unconditional usable over all URLs, per category, p50/p95 wall time, bytes, CPU
and peak RSS. Nothing is excluded after the fact. No evasion: no proxies, no header tricks, one
fetch at a time. Never prints secrets (none are used).
"""

import argparse
import csv
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from html.parser import HTMLParser

UA = "furrowly-acceptance-check/1.0 (+https://github.com/Nexace/furrowly)"
BOT = re.compile(
    r"(captcha|just a moment|access denied|verify you are human|enable javascript|"
    r"checking your browser|unusual traffic|are you a robot)",
    re.I,
)


class Text(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.skip = 0
        self.parts = []

    def handle_starttag(self, tag, attrs):
        if tag in ("script", "style", "noscript", "template"):
            self.skip += 1

    def handle_endtag(self, tag):
        if tag in ("script", "style", "noscript", "template") and self.skip:
            self.skip -= 1

    def handle_data(self, data):
        if not self.skip:
            self.parts.append(data)


def words(text):
    return re.findall(r"\w+", text, re.UNICODE)


def independent(url):
    """(class, reason, http status, bytes, reference text or '')."""
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "*/*"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            status = r.status
            body = r.read(20 * 1024 * 1024)
            ctype = r.headers.get("Content-Type", "")
    except urllib.error.HTTPError as e:
        status = e.code
        if status in (401, 403, 429, 451):
            return "blocked", f"http {status}", status, 0, ""
        return "unavailable", f"http {status}", status, 0, ""
    except Exception as e:  # DNS, TLS, timeout, reset
        return "unavailable", type(e).__name__, 0, 0, ""
    head = body[:20000].decode("utf-8", "replace")
    if body[:5] == b"%PDF-" or "pdf" in ctype.lower():
        return ("accessible", "pdf", status, len(body), "") if len(body) > 1000 else (
            "unavailable", "empty pdf", status, len(body), "")
    if len(body) <= 1000:
        return "unavailable", "body under 1000 bytes", status, len(body), ""
    parser = Text()
    try:
        parser.feed(body.decode("utf-8", "replace"))
    except Exception:
        pass
    ref = " ".join(parser.parts)
    if BOT.search(head) and len(words(ref)) < 300:
        return "blocked", "bot-check page", status, len(body), ""
    return "accessible", "ok", status, len(body), ref


def furrowly(bin_path, cfg, url, env):
    t0 = time.time()
    p = subprocess.run(
        ["/usr/bin/time", "-l", bin_path, "--config", cfg, "fetch", "--no-index",
         "--format", "json", url],
        capture_output=True, text=True, env=env, timeout=180,
    )
    wall = time.time() - t0
    err = p.stderr
    m = re.search(r"(\d+)\s+maximum resident set size", err)
    rss = int(m.group(1)) if m else 0
    u = re.search(r"([\d.]+)\s+user", err)
    s = re.search(r"([\d.]+)\s+sys", err)
    cpu = (float(u.group(1)) if u else 0.0) + (float(s.group(1)) if s else 0.0)
    return p.returncode, p.stdout, err, wall, cpu, rss


def extracted_text(stdout):
    """The page text from the CLI's JSON, or '' (fields are looked up by name, not assumed)."""
    start = stdout.find("{")
    try:
        data = json.loads(stdout[start:]) if start >= 0 else {}
    except ValueError:
        return "", {}
    for key in ("markdown", "text", "content"):
        if isinstance(data.get(key), str) and data[key]:
            return data[key], data
    return "", data


def usable(text, ref):
    w = words(text)
    if len(w) < 100:
        return False, "under 100 words", "verified" if ref else "unverified"
    if BOT.search(text[:500]):
        return False, "bot-check or shell text", "verified" if ref else "unverified"
    rw = words(ref)
    if len(rw) >= 100:
        want = {x.lower() for x in rw[:3000] if len(x) >= 6}
        have = {x.lower() for x in w}
        if want:
            cover = len(want & have) / len(want)
            return cover >= 0.6, f"coverage {cover:.2f}", "verified"
    return True, "word count only", "unverified"


def pct(xs, p):
    xs = sorted(xs)
    return xs[max(0, min(len(xs) - 1, int(-(-p / 100 * len(xs) // 1)) - 1))] if xs else 0.0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--urls", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--pause", type=float, default=1.0)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--save-text", help="directory for per-URL furrowly output and reference text (for an outside judge)")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    rows = list(csv.DictReader(open(a.urls), delimiter="\t"))
    if a.limit:
        rows = rows[: a.limit]
    tmp = tempfile.mkdtemp(prefix="furrowly-accept-")
    cfg = os.path.join(tmp, "furrowly.toml")
    with open(cfg, "w") as f:
        f.write(f'data_dir = "{tmp}/data"\n')
    env = {"PATH": os.environ["PATH"], "HOME": tmp}
    last = {}
    res = []
    for i, r in enumerate(rows, 1):
        host = urllib.parse.urlparse(r["url"]).netloc
        wait = a.pause - (time.time() - last.get(host, 0))
        if wait > 0:
            time.sleep(wait)
        cls, why, status, nbytes, ref = independent(r["url"])
        rec = dict(r, cls=cls, reason=why, http=status, ref_bytes=nbytes)
        try:
            rc, out, err, wall, cpu, rss = furrowly(a.bin, cfg, r["url"], env)
        except subprocess.TimeoutExpired:
            rc, out, err, wall, cpu, rss = 124, "", "timeout", 180.0, 0.0, 0
        last[host] = time.time()
        text, data = extracted_text(out) if rc == 0 else ("", {})
        ok, note, ver = usable(text, ref) if rc == 0 else (False, f"fetch exit {rc}", "n/a")
        rec.update(rc=rc, fetch_s=round(wall, 2), cpu_s=round(cpu, 2), rss_kb=rss // 1024,
                   words=len(words(text)), usable=ok, note=note, verified=ver,
                   err=(err.strip().splitlines() or [""])[0][:160] if rc else "")
        if a.save_text:
            os.makedirs(a.save_text, exist_ok=True)
            for kind, body in (("fetched", text), ("reference", ref)):
                with open(os.path.join(a.save_text, f"{r['id']}.{kind}.txt"), "w") as f:
                    f.write(body)
        res.append(rec)
        print(f"{i}/{len(rows)} {cls:11} {'USABLE' if ok else 'no':6} {wall:5.1f}s {r['url']}",
              file=sys.stderr)
        with open(os.path.join(a.out, "results.jsonl"), "a") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    summary(res, a.out)


def summary(res, out):
    n = len(res)
    acc = [x for x in res if x["cls"] == "accessible"]
    bl = [x for x in res if x["cls"] == "blocked"]
    un = [x for x in res if x["cls"] == "unavailable"]
    ok_acc = [x for x in acc if x["usable"]]
    ver = [x for x in acc if x["verified"] == "verified"]
    ver_ok = [x for x in ver if x["usable"]]
    walls = [x["fetch_s"] for x in res]
    L = ["# Live acceptance", "",
         f"{n} URLs. Independent check: {len(acc)} accessible, {len(bl)} blocked, {len(un)} unavailable.", "",
         f"- Usable among accessible: {len(ok_acc)}/{len(acc)} = {100 * len(ok_acc) / max(1, len(acc)):.1f}%",
         f"- of which verified against an independent text reference: {len(ver_ok)}/{len(ver)}"
         f" = {100 * len(ver_ok) / max(1, len(ver)):.1f}%; word-count-only: "
         f"{len(ok_acc) - len(ver_ok)}/{len(acc) - len(ver)}",
         f"- Unconditional usable over all URLs: {sum(x['usable'] for x in res)}/{n}"
         f" = {100 * sum(x['usable'] for x in res) / max(1, n):.1f}%",
         f"- fetch wall time p50 {pct(walls, 50):.2f} s, p95 {pct(walls, 95):.2f} s;"
         f" CPU p50 {pct([x['cpu_s'] for x in res], 50):.2f} s, p95 {pct([x['cpu_s'] for x in res], 95):.2f} s;"
         f" peak RSS max {max(x['rss_kb'] for x in res) / 1024:.0f} MB; extracted words median "
         f"{pct([x['words'] for x in res], 50):.0f}", "",
         "| category | URLs | accessible | blocked | unavailable | usable / accessible |", "|---|---|---|---|---|---|"]
    for c in sorted({x["category"] for x in res}):
        g = [x for x in res if x["category"] == c]
        ga = [x for x in g if x["cls"] == "accessible"]
        L.append(f"| {c} | {len(g)} | {len(ga)} | {sum(x['cls'] == 'blocked' for x in g)} | "
                 f"{sum(x['cls'] == 'unavailable' for x in g)} | {sum(x['usable'] for x in ga)}/{len(ga)} |")
    L += ["", "## Reasons", ""]
    from collections import Counter
    for (k, v) in Counter((x["cls"], x["reason"]) for x in res if x["cls"] != "accessible").most_common():
        L.append(f"- {k[0]}: {k[1]} x{v}")
    L += ["", "## Accessible but not usable", ""]
    for x in acc:
        if not x["usable"]:
            L.append(f"- {x['id']} {x['category']} {x['url']}: {x['note']} {x['err']}")
    open(os.path.join(out, "summary.md"), "w").write("\n".join(L) + "\n")
    print("\n".join(L))


if __name__ == "__main__":
    main()
