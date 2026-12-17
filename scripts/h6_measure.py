#!/usr/bin/env python3
"""Isolated H6 resource measurement and soak harness (Python stdlib only)."""

import argparse
import csv
import datetime
import hashlib
import http.server
import json
import os
import platform
import queue
import random
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

WORDS = "orchard barley clover meadow harvest river garden forest amber winter".split()
COLUMNS = "ts_iso elapsed_s leg pid rss_kib cpu_pct threads fds children disk_bytes wal_bytes errors_cumulative note".split()


def command(args, **kwargs):
    return subprocess.run(args, capture_output=True, text=True, timeout=30, **kwargs)


def output(args):
    try:
        p = command(args)
        return p.stdout.strip() if p.returncode == 0 else "unknown"
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def child_pids(pid):
    text = output(["pgrep", "-P", str(pid)])
    return [int(x) for x in text.split() if x.isdigit()]


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def hits(result):
    structured = result.get("structuredContent") or result.get("structured_content") or {}
    return structured.get("hits") or [c for c in result.get("content", [])
                                      if c.get("text", "").startswith("Untrusted web content from ")]


def size_tree(path):
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(root, name))
            except OSError:
                pass
    return total


# Seed SQL and newline-delimited MCP protocol adapted from mcp_idle_probe.py.
def seed(db, count, generation=0):
    rng = random.Random(91827)
    with sqlite3.connect(db, timeout=30) as con:
        for i in range(count):
            url = "https://example.invalid/doc/%d" % i
            title = "Document %d %s" % (i, rng.choice(WORDS))
            text = "furrowly " + " ".join(rng.choices(WORDS, k=30))
            if generation:
                text += " refreshmarker%d" % generation
            digest = hashlib.sha256(text.encode()).hexdigest()
            now = 1700000000
            if generation:
                row = con.execute("SELECT id FROM documents WHERE url=?", (url,)).fetchone()
                if row:
                    doc_id = row[0]
                    old_title = con.execute("SELECT title FROM documents WHERE id=?", (doc_id,)).fetchone()[0]
                    passages = con.execute("SELECT id, text FROM passages WHERE doc_id=?", (doc_id,)).fetchall()
                    for (pid, old_text) in passages:
                        # passages_fts is contentless (schema v1): a row leaves it through the
                        # 'delete' command with the values it was indexed with.
                        con.execute("INSERT INTO passages_fts (passages_fts, rowid, title, text)"
                                    " VALUES ('delete', ?, ?, ?)", (pid, old_title, old_text))
                    con.execute("DELETE FROM passages WHERE doc_id=?", (doc_id,))
                    con.execute("UPDATE documents SET title=?, markdown=?, content_hash=? WHERE id=?",
                                (title, "# %s\n\n%s" % (title, text), digest, doc_id))
                else:
                    raise RuntimeError("seed document missing: " + url)
            else:
                doc_id = con.execute(
                    "INSERT INTO documents (url,title,markdown,content_hash,source,fetched_at,last_accessed,host)"
                    " VALUES (?,?,?,?, 'eval-seed',?,?, 'example.invalid')",
                    (url, title, "# %s\n\n%s" % (title, text), digest, now, now)).lastrowid
            pid = con.execute("INSERT INTO passages (doc_id,ordinal,text) VALUES (?,0,?)", (doc_id, text)).lastrowid
            con.execute("INSERT INTO passages_fts (rowid,title,text) VALUES (?,?,?)", (pid, title, text))


class Fixture(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/redirect":
            self.send_response(302)
            self.send_header("Location", "/p1")
            self.end_headers()
        elif self.path in {"/p%d" % i for i in range(1, 21)}:
            body = ("<html><title>Fixture</title><body>%s orchard</body></html>" % self.path).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)

    def log_message(self, *args):
        pass


class Session:
    def __init__(self, harness, config=None):
        self.h = harness
        self.proc = harness.spawn("mcp", config=config, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.lines = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self.read, daemon=True).start()
        self.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "h6-measure", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        tools = self.request("tools/list", {}).get("tools", [])
        self.tools = {t["name"]: t for t in tools}
        self.search = next((n for n in self.tools if n == "search_local_index"), None)
        self.search = self.search or next((n for n in self.tools if "search" in n), None)
        if not self.search:
            raise RuntimeError("MCP search tool not found")

    def read(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, message):
        self.proc.stdin.write((json.dumps(message) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        rid = self.next_id
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.monotonic() + 30
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise TimeoutError("MCP %s timed out" % method)
            if line is None:
                raise RuntimeError("MCP exited during " + method)
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(str(msg["error"]))
                return msg.get("result") or {}

    def call(self, name, args):
        return self.request("tools/call", {"name": name, "arguments": args})

    def query(self, term):
        result = self.call(self.search, {"query": term, "limit": 10})
        if result.get("isError") or result.get("is_error"):
            raise RuntimeError(str(result))
        return result


class Harness:
    def __init__(self, args):
        self.args = args
        self.binary = str(Path(args.bin).resolve())
        if not os.path.isfile(self.binary) or not os.access(self.binary, os.X_OK):
            raise RuntimeError("binary missing or not executable: " + self.binary)
        self.work = tempfile.mkdtemp(prefix="h6-")
        self.procs = []
        self.failures = []
        self.errors = 0
        self.rows = 0
        self.rss = []
        self.idle = []
        self.points = []
        self.lock = threading.Lock()
        self.start = time.monotonic()
        self.server = None
        self.file = None
        for d in ("home", "data", "config", "run"):
            os.mkdir(os.path.join(self.work, d), 0o700)
        self.data = os.path.join(self.work, "data")
        self.db = os.path.join(self.data, "furrowly.db")
        self.socket = os.path.join(self.work, "run", "core.sock")
        self.config = os.path.join(self.work, "absent.toml")
        self.env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": os.path.join(self.work, "home"),
                    "FURROWLY_DATA_DIR": self.data, "FURROWLY_CONFIG_DIR": os.path.join(self.work, "config"),
                    "FURROWLY_SOCKET": self.socket, "FURROWLY_SERVE_IDLE_SECS": "600"}
        self.err = open(os.path.join(self.work, "process.err"), "ab")

    def spawn(self, subcommand, idle=None, config=None, **kwargs):
        env = self.env.copy()
        if idle is not None:
            env["FURROWLY_SERVE_IDLE_SECS"] = str(idle)
        p = subprocess.Popen([self.binary, "--config", config or self.config, subcommand], env=env,
                             stderr=self.err, stdout=kwargs.pop("stdout", subprocess.DEVNULL), **kwargs)
        self.procs.append(p)
        return p

    def stop(self, p):
        if p.stdin and not p.stdin.closed:
            try:
                p.stdin.close()
            except OSError:
                pass
        if p.poll() is None:
            p.terminate()
        try:
            p.wait(timeout=10)
            return True
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait(timeout=10)
            return False

    def fail(self, text):
        self.failures.append(text)
        with self.lock:
            self.errors += 1

    def setup(self):
        p = command([self.binary, "--config", self.config, "status"], env=self.env)
        if p.returncode:
            raise RuntimeError("status failed: " + p.stderr[:500])
        t = time.monotonic()
        seed(self.db, self.args.seed_docs)
        seed_seconds = time.monotonic() - t
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:%d/p1" % self.server.server_port
        self.file = open(self.args.out, "w", newline="", encoding="utf-8")
        binary_hash = hashlib.sha256(Path(self.binary).read_bytes()).hexdigest()
        stripped = {}
        with tempfile.TemporaryDirectory() as tmp:
            copy = Path(tmp) / "furrowly"
            shutil.copy2(self.binary, copy)
            if subprocess.run(["strip", str(copy)], capture_output=True).returncode == 0:
                stripped = {"stripped_binary_bytes": copy.stat().st_size,
                            "stripped_binary_sha256": hashlib.sha256(copy.read_bytes()).hexdigest()}
        metadata = {"dirty_tree": bool(output(["git", "status", "--porcelain"]).strip()), **stripped, "commit": output(["git", "rev-parse", "HEAD"]), "sw_vers": output(["sw_vers"]),
                    "cpu": output(["sysctl", "-n", "machdep.cpu.brand_string"]),
                    "mem_bytes": output(["sysctl", "-n", "hw.memsize"]), "arch": platform.machine(),
                    "uname": platform.uname()._replace(node="redacted"), "binary_bytes": os.path.getsize(self.binary),
                    "binary_sha256": binary_hash, "seed_docs": self.args.seed_docs,
                    "seed_seconds": seed_seconds, "label": self.args.label}
        for k, v in metadata.items():
            self.file.write("# %s=%s\n" % (k, " ".join(str(v).splitlines())))
        self.writer = csv.DictWriter(self.file, fieldnames=COLUMNS)
        self.writer.writeheader()
        self.file.flush()

    def sample(self, leg, pid=None, note=""):
        rss = cpu = threads = fds = children = ""
        if pid and alive(pid):
            val = output(["ps", "-o", "rss=", "-p", str(pid)])
            rss = int(val) if val.isdigit() else ""
            val = output(["ps", "-o", "%cpu=", "-p", str(pid)])
            cpu = val if val != "unknown" else ""
            val = output(["ps", "-o", "thcount=", "-p", str(pid)])
            threads = val if val.isdigit() else ""
            if not threads and platform.system() == "Darwin":
                val = output(["ps", "-M", "-p", str(pid)])
                if val != "unknown":
                    threads = max(0, len(val.splitlines()) - 1)
            try:
                fds = len(os.listdir("/proc/%d/fd" % pid))
            except OSError:
                try:
                    p = command(["lsof", "-p", str(pid)])
                    fds = max(0, len(p.stdout.splitlines()) - 1) if p.returncode == 0 else ""
                except (OSError, subprocess.SubprocessError):
                    pass
            children = len(child_pids(pid))
        disk = size_tree(self.data)
        wal = self.db + "-wal"
        try:
            wal_bytes = os.path.getsize(wal)
        except OSError:
            wal_bytes = 0
        elapsed = time.monotonic() - self.start
        row = dict(ts_iso=datetime.datetime.now(datetime.timezone.utc).isoformat(), elapsed_s=round(elapsed, 3),
                   leg=leg, pid=pid or "", rss_kib=rss, cpu_pct=cpu, threads=threads, fds=fds,
                   children=children, disk_bytes=disk, wal_bytes=wal_bytes,
                   errors_cumulative=self.errors, note=note)
        with self.lock:
            self.writer.writerow(row)
            self.file.flush()
            self.rows += 1
            if rss != "":
                self.rss.append(rss)
                if leg == "idle":
                    self.idle.append(rss)
                    self.points.append((elapsed, rss, disk))
        return rss

    def fetch(self):
        try:
            p = command([self.binary, "--config", self.config, "fetch", self.url], env=self.env)
            text = " ".join(p.stderr.split())[:120]
            refused = any(x in text.lower() for x in ("policy", "private", "ssrf", "loopback", "refus"))
            outcome = "ok" if not p.returncode else ("policy_refused" if refused else "failed")
            self.sample("crawl", note="status=%s exit=%d stderr=%s" % (outcome, p.returncode, text))
        except subprocess.TimeoutExpired:
            outcome = "timeout"
            self.sample("crawl", note="status=timeout")
        return outcome

    def burst(self, session, count):
        stop = threading.Event()
        def sampler():
            while not stop.is_set():
                self.sample("search", session.proc.pid)
                stop.wait(0.2)
        thread = threading.Thread(target=sampler)
        thread.start()
        try:
            for i in range(count):
                try:
                    session.query(WORDS[i % len(WORDS)])
                except (OSError, RuntimeError, TimeoutError) as e:
                    with self.lock:
                        self.errors += 1
                    self.sample("search_error", session.proc.pid, str(e)[:120])
                    if session.proc.poll() is not None:
                        break
        finally:
            stop.set()
            thread.join(timeout=40)

    def lifecycle(self, cap):
        p = self.spawn("serve", idle=2 if cap == 20 else 5)
        start = time.monotonic()
        children = set()
        socket_seen = False
        while time.monotonic() - start < cap and p.poll() is None:
            children.update(child_pids(p.pid))
            if os.path.exists(self.socket):
                socket_seen = True
                self.sample("serve_idle", p.pid)
            time.sleep(0.5)
        if not socket_seen:
            self.fail("serve socket not observed")
        reaped = p.poll() is not None
        if not reaped:
            self.fail("serve did not exit naturally")
            self.stop(p)
        elif p.returncode != 0:
            self.fail("serve idle exit was not clean")
        seconds = time.monotonic() - start
        deadline = time.monotonic() + 5
        while any(alive(pid) for pid in children) and time.monotonic() < deadline:
            time.sleep(0.2)
        orphan = any(alive(pid) for pid in children)
        if orphan:
            self.fail("serve child survived parent")
        self.sample("serve_exit", note="reaped=%s seconds=%.3f orphan=%s" % (reaped, seconds, orphan))
        p = self.spawn("serve", idle=600)
        deadline = time.monotonic() + 10
        while not os.path.exists(self.socket) and p.poll() is None and time.monotonic() < deadline:
            time.sleep(0.1)
        if p.poll() is not None or not os.path.exists(self.socket):
            self.fail("serve restart failed")
        if not self.stop(p) or p.returncode != 0:
            self.fail("serve SIGTERM did not exit cleanly within 10s")
        session = Session(self)
        try:
            result = session.query("furrowly")
            checkpoint = bool(hits(result))
        except (OSError, RuntimeError, TimeoutError):
            checkpoint = False
        if not checkpoint:
            self.fail("checkpoint search returned no seeded document")
        self.sample("checkpoint", session.proc.pid, "checkpoint_ok=%s" % checkpoint)
        return session, reaped, checkpoint

    def cleanup(self):
        for p in reversed(self.procs):
            try:
                if p.poll() is None:
                    self.stop(p)
            except (OSError, subprocess.SubprocessError):
                pass
        if self.server:
            self.server.shutdown()
            self.server.server_close()
        if self.file:
            self.file.close()
        self.err.close()
        if not self.args.keep_workdir:
            shutil.rmtree(self.work)
        else:
            print("workdir=" + self.work, file=sys.stderr)


def slope(points, index):
    if len(points) < 2:
        return None
    xs = [p[0] / 3600 for p in points]
    ys = [p[index] for p in points]
    mx, my = sum(xs) / len(xs), sum(ys) / len(ys)
    denom = sum((x - mx) ** 2 for x in xs)
    return sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / denom if denom else None


def run(args):
    h = Harness(args)
    try:
        h.setup()
        outcome = h.fetch()
        session = Session(h)
        time.sleep(1 if args.self_check else 5)
        for _ in range(3):
            h.sample("idle", session.proc.pid)
            time.sleep(0.1)
        h.burst(session, 50)
        fetch_tool = next((n for n in session.tools if "fetch" in n), None)
        if fetch_tool:
            try:
                result = session.call(fetch_tool, {"url": h.url})
                h.sample("mcp_fetch", session.proc.pid, "result=" + " ".join(json.dumps(result).split())[:200])
            except (RuntimeError, TimeoutError, OSError) as e:
                h.sample("mcp_fetch", session.proc.pid, "status=error " + str(e)[:120])
        else:
            h.sample("mcp_fetch", note="status=not_available")
        browser = next((shutil.which(n) for n in ("chromium", "chromium-browser", "google-chrome")
                        if shutil.which(n)), None)
        browser = browser or next((p for p in ("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                                                "/Applications/Chromium.app/Contents/MacOS/Chromium")
                                   if os.path.isfile(p)), None)
        render = "browser_open" if "browser_open" in session.tools else next(
            (n for n in session.tools if "render" in n), None)
        if browser and render:
            try:
                result = session.call(render, {"url": h.url})
                h.sample("browser", session.proc.pid, "result=" + " ".join(json.dumps(result).split())[:200])
            except (RuntimeError, TimeoutError, OSError) as e:
                h.sample("browser", note="status=error " + str(e)[:120])
        else:
            h.sample("browser", note="status=not_available" if not browser else "status=tool_not_available")
        worker = os.path.join(os.path.dirname(h.binary), "furrowly-rerank")
        if os.access(worker, os.X_OK):
            config = os.path.join(h.work, "rerank.toml")
            Path(config).write_text("[rerank]\nenabled = true\nidle_unload_secs = 5\n")
            try:
                rerank = Session(h, config)
                rerank.query("furrowly")
                children = child_pids(rerank.proc.pid)
                h.sample("rerank_worker", rerank.proc.pid,
                         "status=" + ("child_started" if children else "not_started"))
                if not h.stop(rerank.proc):
                    h.fail("rerank MCP shutdown timed out")
            except (OSError, RuntimeError, TimeoutError) as e:
                h.sample("rerank_worker", note="status=error " + str(e)[:120])
        else:
            h.sample("rerank_worker", note="status=not_available")
        if not h.stop(session.proc):
            h.fail("MCP shutdown timed out")
        session, reaped, checkpoint = h.lifecycle(20 if args.self_check else 45)
        budget = args.hours * 3600 if args.mode == "soak" else args.minutes * 60
        generation = 0
        while time.monotonic() - h.start < budget:
            if session.proc.poll() is not None:
                h.sample("restart", note="MCP exited; restarting")
                session = Session(h)
            h.burst(session, 20 if args.mode == "soak" else 50)
            if args.mode == "soak":
                generation += 1
                seed(h.db, min(50, args.seed_docs), generation)
                try:
                    result = session.query("refreshmarker%d" % generation)
                    if not hits(result):
                        h.fail("refreshed term not searchable round %d" % generation)
                except (OSError, RuntimeError, TimeoutError) as e:
                    h.fail("refresh search failed: " + str(e)[:120])
                outcome = h.fetch()
            h.sample("idle", session.proc.pid)
            interval = args.interval_secs if args.mode == "soak" else 5
            time.sleep(max(0, min(interval, budget - (time.monotonic() - h.start))))
        if not h.stop(session.proc):
            h.fail("MCP shutdown timed out")
        elapsed = time.monotonic() - h.start
        idle = h.idle[0] if h.idle else None
        peak = max(h.rss) if h.rss else None
        summary = {"idle_rss_kib": idle, "idle_rss_mib": idle / 1024 if idle is not None else None,
                   "peak_rss_kib": peak, "peak_rss_mib": peak / 1024 if peak is not None else None,
                   "binary_bytes": os.path.getsize(h.binary), "minutes_run": elapsed / 60, "rows": h.rows,
                   "invariant_failures": h.failures, "errors_cumulative": h.errors,
                   "crawl_leg_outcome": outcome, "reaped": reaped, "checkpoint_ok": checkpoint,
                   "csv_path": os.path.abspath(args.out)}
        if args.mode == "soak":
            first = h.points[0] if h.points else None
            last = h.points[-1] if h.points else None
            rss_slope = slope(h.points, 1)
            summary.update(duration_h=elapsed / 3600, idle_rss_first_mib=first[1] / 1024 if first else None,
                           idle_rss_last_mib=last[1] / 1024 if last else None,
                           idle_growth_mib=(last[1] - first[1]) / 1024 if first and last else None,
                           disk_start_bytes=first[2] if first else None, disk_end_bytes=last[2] if last else None,
                           rss_slope_mib_per_hour=rss_slope / 1024 if rss_slope is not None else None,
                           disk_slope_bytes_per_hour=slope(h.points, 2))
        if args.self_check:
            summary["ok"] = not h.failures and h.errors == 0
        print(json.dumps(summary))
        return 1 if h.failures else 0
    finally:
        h.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-check", action="store_true")
    parser.add_argument("--bin", help="binary for self-check")
    sub = parser.add_subparsers(dest="mode")
    for mode in ("measure", "soak"):
        p = sub.add_parser(mode)
        p.add_argument("--bin", required=True)
        p.add_argument("--out", required=True)
        p.add_argument("--seed-docs", type=int, default=2000)
        p.add_argument("--keep-workdir", action="store_true")
        if mode == "measure":
            p.add_argument("--minutes", type=float, default=10)
            p.add_argument("--label", choices=("smoke", "soak"), default="smoke")
        else:
            p.add_argument("--hours", type=float, default=4)
            p.add_argument("--interval-secs", type=float, default=60)
    args = parser.parse_args()
    if args.self_check:
        if not args.bin or args.mode:
            parser.error("--self-check requires --bin and no subcommand")
        args.mode, args.seed_docs, args.minutes, args.label, args.keep_workdir = "measure", 60, 0.2, "smoke", False
        args.out = os.path.join(tempfile.gettempdir(), "h6-self-check-%d.csv" % os.getpid())
    elif not args.mode:
        parser.error("choose measure or soak")
    if args.mode == "soak":
        args.label = "soak"
    if args.seed_docs < 1 or (args.mode == "measure" and args.minutes <= 0) or (
            args.mode == "soak" and (args.hours <= 0 or args.interval_secs <= 0)):
        parser.error("duration, interval and seed-docs must be positive")
    try:
        return run(args)
    except (OSError, RuntimeError, TimeoutError, sqlite3.Error, subprocess.SubprocessError) as e:
        print("h6_measure: setup/runtime error: " + str(e), file=sys.stderr)
        return 2


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    sys.exit(main())
