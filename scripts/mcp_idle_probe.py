#!/usr/bin/env python3
"""MCP stdio probe and offline index seeder for scripts/eval.sh. Python 3 stdlib only.

  scripts/mcp_idle_probe.py seed --data-dir DIR
  scripts/mcp_idle_probe.py idle --bin PATH --disabled-config FILE --enabled-config FILE --idle-secs N

`seed` writes three small documents into an index whose schema already exists (`furrowly
status` creates it). `idle` starts `furrowly --config FILE mcp`, speaks MCP JSON-RPC over
stdio (initialize, notifications/initialized, tools/call), and measures the core's RSS
with `ps -o rss=` (KiB) before and after the rerank worker unloads itself.

Exit status: 0 when every check passes, 1 on a failed check, 2 on a setup problem.
"""

import argparse
import json
import os
import queue
import signal
import sqlite3
import subprocess
import sys
import threading
import time

RERANK = "furrowly-rerank"
SETTLE_SECS = 5  # idle time before the first RSS read
SLACK_KIB = 5 * 1024  # allowed core growth with the worker unloaded
PROTOCOL = "2025-06-18"
QUERY = "furrowly"  # one term, so every seeded document matches


def ps_rss_kib(pid):
    out = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True
    )
    try:
        return int(out.stdout.strip())
    except ValueError:
        return None


def rerank_children(pid):
    """Pids of `furrowly-rerank` processes whose parent is `pid`."""
    out = subprocess.run(
        ["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True
    ).stdout
    found = []
    for line in out.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[1] == str(pid) and RERANK in parts[2]:
            found.append(int(parts[0]))
    return found


def alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    return True


def footprint(pid):
    """macOS `footprint` phys_footprint line, or None when unavailable."""
    try:
        out = subprocess.run(
            ["footprint", "-p", str(pid)], capture_output=True, text=True, timeout=30
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    for line in out.splitlines():
        if "phys_footprint" in line:
            return line.strip()
    return None


class Session:
    """One `furrowly mcp` child over stdio, killed with its whole process group."""

    def __init__(self, binary, config, err_path):
        self.err = open(err_path, "wb")
        self.proc = subprocess.Popen(
            [binary, "--config", config, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.err,
            start_new_session=True,
        )
        self.lines = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.next_id = 1

    def _read(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, message):
        self.proc.stdin.write((json.dumps(message) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params, timeout=180):
        rid = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.time() + timeout
        while True:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError("%s timed out after %s s" % (method, timeout))
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                raise TimeoutError("%s timed out after %s s" % (method, timeout))
            if line is None:
                raise RuntimeError("server exited during %s" % method)
            try:
                message = json.loads(line)
            except ValueError:
                sys.stderr.write("mcp: " + line.decode("utf-8", "replace"))
                continue
            if message.get("id") != rid:
                continue  # a notification or an unrelated response
            if "error" in message:
                raise RuntimeError("%s: %s" % (method, message["error"]))
            return message.get("result") or {}

    def handshake(self):
        self.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "eval-idle-probe", "version": "1"},
            },
        )
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            os.killpg(self.proc.pid, signal.SIGTERM)
        except OSError:
            try:
                self.proc.terminate()
            except OSError:
                pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except OSError:
                try:
                    self.proc.kill()
                except OSError:
                    pass
            self.proc.wait()
        self.err.close()


def hits_of(result):
    structured = result.get("structuredContent") or result.get("structured_content") or {}
    hits = structured.get("hits")
    if hits:
        return hits
    # The server sends one labelled text block per hit.
    blocks = [c.get("text", "") for c in result.get("content", []) if c.get("type") == "text"]
    return [b for b in blocks if b.startswith("Untrusted web content from ")]


def idle(args):
    # Turn SIGTERM into SystemExit so the `finally` blocks below still kill the children.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    failures = []

    def check(ok, text):
        print(("PASS " if ok else "FAIL ") + text)
        if not ok:
            failures.append(text)

    # 1. rerank disabled: the core's baseline idle RSS.
    session = Session(args.bin, args.disabled_config, os.path.join(args.work, "idle-off.err"))
    try:
        session.handshake()
        time.sleep(SETTLE_SECS)
        off = ps_rss_kib(session.proc.pid)
        fp = footprint(session.proc.pid)
    except Exception as err:
        print("FAIL idle: %s" % err)
        return 1
    finally:
        session.close()
    if off is None:
        print("FAIL could not read the furrowly RSS (rerank disabled)")
        return 1
    print(
        "idle, rerank disabled, after %s s: %s KiB (%.1f MB)%s"
        % (SETTLE_SECS, off, off / 1024.0, "; " + fp if fp else "")
    )

    # 2. rerank enabled: one search_local_index call, then wait for the unload.
    session = Session(args.bin, args.enabled_config, os.path.join(args.work, "idle-on.err"))
    try:
        session.handshake()
        result = session.request(
            "tools/call",
            {"name": "search_local_index", "arguments": {"query": QUERY, "limit": 10}},
        )
        hits = hits_of(result)
        on = ps_rss_kib(session.proc.pid)
        workers = rerank_children(session.proc.pid)
        fp = footprint(session.proc.pid)
        check(len(hits) >= 2, "search_local_index returned %d local hits (needs 2+)" % len(hits))
        if on is None:
            print("FAIL could not read the furrowly RSS (rerank enabled)")
            return 1
        print(
            "idle, rerank enabled, worker running: %s KiB (%.1f MB), worker pid %s%s"
            % (
                on,
                on / 1024.0,
                ",".join(str(p) for p in workers) or "none",
                "; " + fp if fp else "",
            )
        )
        check(bool(workers), "a furrowly-rerank child is running after search_local_index")
        time.sleep(args.idle_secs + 5)
        after = ps_rss_kib(session.proc.pid)
        left = [p for p in workers if alive(p)]
    except Exception as err:
        print("FAIL idle: %s" % err)
        return 1
    finally:
        session.close()
    if after is None:
        print("FAIL could not read the furrowly RSS after the idle wait")
        return 1
    print(
        "idle, rerank enabled, after %s s idle: %s KiB (%.1f MB), worker %s"
        % (
            args.idle_secs + 5,
            after,
            after / 1024.0,
            "still running: %s" % left if left else "gone",
        )
    )
    check(not left, "the furrowly-rerank pid is gone after idle_unload_secs + 5 s")
    check(
        after <= off + SLACK_KIB,
        "post-unload RSS %s KiB <= disabled %s KiB + %s KiB"
        % (after, off, SLACK_KIB),
    )
    return 1 if failures else 0


def seed(args):
    db = os.path.join(args.data_dir, "furrowly.db")
    if not os.path.exists(db):
        print(
            "seed: no database at %s; run `furrowly --config ... status` first" % db,
            file=sys.stderr,
        )
        return 2
    documents = [
        (
            "https://example.com/furrowly-rerank",
            "Furrowly reranker",
            "The furrowly reranker scores local index results with a cross-encoder.",
        ),
        (
            "https://example.com/furrowly-index",
            "Furrowly local index",
            "The furrowly local index stores passages for offline search.",
        ),
        (
            "https://example.com/furrowly-budget",
            "Furrowly research budget",
            "The furrowly research budget caps fetches, tokens and seconds.",
        ),
    ]
    now = int(time.time())
    con = sqlite3.connect(db)
    try:
        for n, (url, title, text) in enumerate(documents):
            cur = con.execute(
                "INSERT INTO documents"
                " (url, title, markdown, content_hash, source, fetched_at, last_accessed, host)"
                " VALUES (?, ?, ?, ?, 'eval-seed', ?, ?, 'example.com')",
                (url, title, "# %s\n\n%s" % (title, text), "eval-seed-%d" % n, now, now),
            )
            doc_id = cur.lastrowid
            passage = con.execute(
                "INSERT INTO passages (doc_id, ordinal, text) VALUES (?, 0, ?)",
                (doc_id, text),
            )
            con.execute(
                "INSERT INTO passages_fts (rowid, title, text) VALUES (?, ?, ?)",
                (passage.lastrowid, title, text),
            )
        con.commit()
    finally:
        con.close()
    print("seed: %d documents in %s" % (len(documents), db))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="mode", required=True)

    p_seed = sub.add_parser("seed", help="write three documents into an empty index")
    p_seed.add_argument("--data-dir", required=True)

    p_idle = sub.add_parser("idle", help="measure RSS with rerank off and on")
    p_idle.add_argument("--bin", required=True)
    p_idle.add_argument("--disabled-config", required=True)
    p_idle.add_argument("--enabled-config", required=True)
    p_idle.add_argument("--idle-secs", type=int, default=5)
    p_idle.add_argument("--work", default=".")

    args = parser.parse_args()
    if args.mode == "seed":
        return seed(args)
    return idle(args)


if __name__ == "__main__":
    sys.exit(main())
