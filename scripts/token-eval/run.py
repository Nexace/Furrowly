#!/usr/bin/env python3
"""H5 token-savings evaluation: the same agent tasks with and without Furrowly's local index
and budgeted passages. Stdlib only (the repo takes no new dependencies).

Arms (same model, prompt shape, turn cap and tasks; order shuffled per repeat):
  full           tool fetch_page: the whole page (max_tokens 16000), fresh empty data dir.
  passages_cold  tools index_url, search_passages, get_passage; fresh empty data dir.
  passages_warm  same tools; data dir already holds every task source (indexed before the run,
                 not counted).

Commands:
  estimate   print the expected and worst-case cost; makes no request.
  selftest   local fixture site + scripted fake model: checks the plumbing; no network, no cost.
  run        real model calls. --via api (default) uses the Messages API and needs
             ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN (billed to the key). --via claude-code runs
             `claude -p` signed in with the user's Claude plan (no key; API key variables are
             dropped). Both stop starting new task runs once --max-usd (actual or estimated) is spent.
  selftest --via claude-code   the same check through a fake `claude` and the MCP proxy.
"""
import argparse
import hashlib
import json
import os
import random
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
ARMS = ("full", "passages_cold", "passages_warm")
API_URL = "https://api.anthropic.com/v1/messages"
API_VERSION = "2026-10-21"
# USD per million tokens (input, output), Anthropic first-party prices as listed on 2026-11-03.
# Check the current price list before a paid run.
PRICES = {
    "claude-opus-5-5": (4.00, 20.00),
    "claude-sonnet-5-5": (2.00, 10.00),
    "claude-haiku-5-5": (0.10, 0.50),
}
MAX_TURNS = 6
MAX_TOKENS = 16000
FETCH_MAX_TOKENS = 16000

SYSTEM = (
    "You answer a factual question from the web page(s) named in the question, using only the "
    "tools given. Read only what you need. When you are done, end your reply with two lines:\n"
    "ANSWER: <short answer>\nSOURCES: <the page URL(s) the answer came from, comma separated>"
)

TOOLS = {
    "fetch_page": {
        "name": "fetch_page",
        "description": "Fetch a web page and return its text (long pages are cut at about 16000 tokens).",
        "input_schema": {"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]},
    },
    "index_url": {
        "name": "index_url",
        "description": "Fetch a web page and add it to the local search index (returns a short status, not the text).",
        "input_schema": {"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]},
    },
    "search_passages": {
        "name": "search_passages",
        "description": ("Search the local index and return the best-matching passages (about 2000 tokens "
                        "in total by default) with refs and a next_cursor for more."),
        "input_schema": {"type": "object", "properties": {
            "query": {"type": "string", "description": "Words to search for."},
            "cursor": {"type": "string", "description": "next_cursor from an earlier call."},
            "token_budget": {"type": "integer", "description": "Token budget (default 2000, max 8000)."},
        }, "required": ["query"]},
    },
    "get_passage": {
        "name": "get_passage",
        "description": "Read one passage by its ref (doc:N#pM), optionally from a character offset.",
        "input_schema": {"type": "object", "properties": {
            "ref": {"type": "string"}, "offset": {"type": "integer"}}, "required": ["ref"]},
    },
}
ARM_TOOLS = {
    "full": ["fetch_page"],
    "passages_cold": ["index_url", "search_passages", "get_passage"],
    "passages_warm": ["search_passages", "get_passage"],
}
ARM_HINT = {
    "full": "",
    "passages_cold": " The page is not in the local index yet: index it first.",
    "passages_warm": " The page is already in the local index.",
}


# ---------- Furrowly server ----------

def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Furrowly:
    """`furrowly api` on a throwaway data dir (copied from `template` when given)."""

    def __init__(self, binary, root, template=None, allow_private=False):
        self.root = root
        if template:
            shutil.copytree(template, root, symlinks=True)
        for d in ("data", "config", "home"):
            os.makedirs(os.path.join(root, d), exist_ok=True)
        env = {k: v for k, v in os.environ.items()
               if k.lower() not in ("http_proxy", "https_proxy", "all_proxy")
               and not k.startswith("ANTHROPIC_") and k != "FURROWLY_API_TOKEN"}
        env.update(FURROWLY_DATA_DIR=os.path.join(root, "data"), FURROWLY_CONFIG_DIR=os.path.join(root, "config"),
                   HOME=os.path.join(root, "home"), NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost")
        if allow_private:
            env["FURROWLY_TEST_ALLOW_PRIVATE"] = "1"
        self.env = env
        self.token = subprocess.run([binary, "api", "token"], env=env, check=True, capture_output=True,
                                    text=True).stdout.strip()
        self.port = free_port()
        self.err = open(os.path.join(root, "api.err"), "w")
        self.proc = subprocess.Popen([binary, "api", "--port", str(self.port)], env=env,
                                     stdout=subprocess.DEVNULL, stderr=self.err)
        self.base = f"http://127.0.0.1:{self.port}"
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        self.opener = opener
        for _ in range(200):
            try:
                opener.open(self.base + "/api/v1/ping", timeout=1).read()
                return
            except OSError:
                time.sleep(0.05)
        self.stop()
        raise RuntimeError("furrowly api did not start; see " + os.path.join(root, "api.err"))

    @classmethod
    def attach(cls, base, token):
        """A client for an already running `furrowly api` (used by mcp-proxy)."""
        fw = cls.__new__(cls)
        fw.base, fw.token = base, token
        fw.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        return fw

    def tool(self, name, args):
        """Returns (ok, text). The text is every content text block, as an MCP client would see it."""
        req = urllib.request.Request(self.base + "/api/v1/tools/" + name, data=json.dumps(args).encode(),
                                     headers={"Authorization": "Bearer " + self.token,
                                              "Content-Type": "application/json"}, method="POST")
        try:
            with self.opener.open(req, timeout=180) as r:
                body = json.loads(r.read())
        except urllib.error.HTTPError as e:
            try:
                return False, json.loads(e.read()).get("error", f"HTTP {e.code}")
            except ValueError:
                return False, f"HTTP {e.code}"
        except OSError as e:
            return False, f"request failed: {e}"
        texts = [b.get("text", "") for b in body.get("content", []) if b.get("type") == "text"]
        return True, "\n\n".join(texts)

    def stop(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self.err.close()


def call_tool(fw, name, args):
    if name == "fetch_page":
        return fw.tool("fetch_page", {"url": args.get("url", ""), "max_tokens": FETCH_MAX_TOKENS})
    if name == "index_url":
        return fw.tool("index_url", {"url": args.get("url", "")})
    if name == "search_passages":
        a = {"query": args.get("query", "")}
        for k in ("cursor", "token_budget"):
            if k in args:
                a[k] = args[k]
        return fw.tool("search_passages", a)
    if name == "get_passage":
        a = {"ref": args.get("ref", "")}
        if "offset" in args:
            a["offset"] = args["offset"]
        return fw.tool("get_passage", a)
    return False, "unknown tool: " + name


# ---------- models ----------

class SpendCapExceeded(RuntimeError):
    """A paid request was refused because its worst-case cost could not fit --max-usd."""


class Budget:
    """Real spend plus worst-case reservations, capped by --max-usd."""

    def __init__(self, max_usd, prices):
        self.max_usd = max_usd
        self.prices = prices
        self.spent = 0.0
        self.reserved = 0.0

    def reserve(self, payload_bytes, max_tokens):
        pi, po = self.prices
        # Prompt tokens cannot exceed payload bytes; reserve a little framing room and the
        # request's real output cap.
        worst_usd = ((payload_bytes + 1024) * pi + max_tokens * po) / 1e6
        if self.max_usd and self.spent + self.reserved + worst_usd > self.max_usd:
            raise SpendCapExceeded(
                f"request could cost ${worst_usd:.4f}: spent ${self.spent:.4f} + "
                f"reserved ${self.reserved:.4f} would exceed --max-usd {self.max_usd}"
            )
        self.reserved += worst_usd
        return worst_usd

    def settle(self, reserved, usd):
        self.reserved -= reserved
        self.spent += usd

    def release(self, reserved):
        self.reserved -= reserved


class ClaudeModel:
    def __init__(self, model, effort):
        self.model, self.effort = model, effort
        key, tok = os.environ.get("ANTHROPIC_API_KEY"), os.environ.get("ANTHROPIC_AUTH_TOKEN")
        if key:
            self.auth = {"x-api-key": key}
        elif tok:
            self.auth = {"Authorization": "Bearer " + tok}
        else:
            sys.exit("run: set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN (never printed)")

    def respond(self, system, tools, messages, task, arm, budget=None):
        body = {"model": self.model, "max_tokens": MAX_TOKENS, "system": system, "tools": tools,
                "messages": messages, "output_config": {"effort": self.effort}}
        payload = json.dumps(body).encode()
        reservation = budget.reserve(len(payload), body["max_tokens"]) if budget else 0.0
        headers = {"content-type": "application/json", "anthropic-version": API_VERSION, **self.auth}
        for attempt in range(4):
            req = urllib.request.Request(API_URL, data=payload, headers=headers, method="POST")
            try:
                with urllib.request.urlopen(req, timeout=600) as r:
                    resp = json.loads(r.read())
                if budget:
                    u = resp.get("usage", {})
                    inp = (u.get("input_tokens", 0) + u.get("cache_read_input_tokens", 0)
                           + u.get("cache_creation_input_tokens", 0))
                    out = u.get("output_tokens", 0)
                    pi, po = budget.prices
                    budget.settle(reservation, inp * pi / 1e6 + out * po / 1e6)
                return resp
            except urllib.error.HTTPError as e:
                if e.code in (429, 500, 502, 503, 529) and attempt < 3:
                    time.sleep(float(e.headers.get("retry-after") or 2 ** (attempt + 2)))
                    continue
                detail = e.read()[:300].decode("utf-8", "replace")
                if budget:
                    budget.release(reservation)
                raise RuntimeError(f"API HTTP {e.code}: {detail}")
            except Exception:
                if budget:
                    budget.release(reservation)
                raise


def fake_plan(task, arm):
    url = task["sources"][0]
    return {"full": [("fetch_page", {"url": url})],
            "passages_cold": [("index_url", {"url": url}), ("search_passages", {"query": task["fixture_query"]})],
            "passages_warm": [("search_passages", {"query": task["fixture_query"]})]}[arm]


class FakeModel:
    """Scripted stand-in for selftest: drives each arm's tools in the intended order and answers
    from the last tool output, so a plumbing fault shows up as a wrong answer."""

    def __init__(self):
        self.model = "fake"

    @staticmethod
    def _usage(messages, out):
        return {"input_tokens": len(json.dumps(messages)) // 4, "output_tokens": out}

    def respond(self, system, tools, messages, task, arm, budget=None):
        tool_turns = sum(1 for m in messages if m["role"] == "user" and isinstance(m["content"], list))
        last = ""
        if tool_turns:
            last = "".join(b.get("content", "") for b in messages[-1]["content"])
        url = task["sources"][0]
        plan = fake_plan(task, arm)
        if tool_turns < len(plan):
            name, inp = plan[tool_turns]
            return {"stop_reason": "tool_use", "usage": self._usage(messages, 40),
                    "content": [{"type": "tool_use", "id": f"t{tool_turns}", "name": name, "input": inp}]}
        m = re.search(task["fixture_fact"], last)
        ans = m.group(0) if m else "not found"
        return {"stop_reason": "end_turn", "usage": self._usage(messages, 30),
                "content": [{"type": "text", "text": f"ANSWER: {ans}\nSOURCES: {url}"}]}


class ClaudeCodeModel:
    """Runs each task through Claude Code (`claude -p`) signed in with the user's Claude plan, so
    no API key is needed. The arm's tools come from `run.py mcp-proxy`, a stdio MCP server that
    exposes exactly the same tool definitions and forwards to the same `furrowly api`. Claude Code
    adds its own request scaffolding, which is the same for every arm; compare arms within one
    run, not against API-mode numbers. Under a plan, total_cost_usd is Claude Code's estimate at
    list prices and nothing is billed; it still drives --max-usd."""

    def __init__(self, model, effort, cmd, max_usd, extra_env=None):
        self.model, self.effort, self.cmd, self.max_usd = model, effort, cmd, max_usd
        self.extra_env = extra_env or {}
        self.spent = 0.0

    def run_task(self, fw, task, arm, prices):
        root = fw.root
        cfg = os.path.join(root, "mcp.json")
        with open(cfg, "w") as f:
            json.dump({"mcpServers": {"fe": {
                "type": "stdio", "command": sys.executable,
                "args": ["-I", os.path.abspath(__file__), "mcp-proxy", "--arm", arm],
                "env": {"FE_BASE": fw.base, "FE_TOKEN": fw.token}}}}, f)
        work = os.path.join(root, "cwd")
        os.makedirs(work, exist_ok=True)
        allowed = ",".join("mcp__fe__" + t for t in ARM_TOOLS[arm])
        q = f"{task['question']} Source: {', '.join(task['sources'])}.{ARM_HINT[arm]}"
        cmd = self.cmd + ["-p", "--model", self.model, "--effort", self.effort, "--system-prompt", SYSTEM,
                          "--tools", "", "--strict-mcp-config", "--mcp-config", cfg,
                          "--allowedTools", allowed, "--permission-mode", "dontAsk",
                          "--setting-sources", "local", "--no-session-persistence",
                          "--max-turns", str(MAX_TURNS), "--output-format", "stream-json", "--verbose"]
        if self.max_usd:
            cmd += ["--max-budget-usd", f"{max(0.01, self.max_usd - self.spent):.2f}"]
        # The plan sign-in, never an API key: drop key variables so nothing is billed to a key.
        env = {k: v for k, v in os.environ.items()
               if k not in ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN") and not k.startswith("FURROWLY_")}
        env.update(ENABLE_TOOL_SEARCH="false", DISABLE_AUTOUPDATER="1", **self.extra_env)
        env.update({"FE_FAKE_TASK": json.dumps(task), "FE_FAKE_ARM": arm} if self.extra_env.get("FE_FAKE") else {})
        t0 = time.time()
        try:
            p = subprocess.run(cmd, input=q, cwd=work, env=env, capture_output=True, text=True, timeout=900)
        except subprocess.TimeoutExpired:
            raise RuntimeError("claude -p timed out after 900 s")
        rec = parse_stream(p.stdout, task, arm)
        rec["seconds"] = round(time.time() - t0, 2)
        if rec.get("result_missing"):
            raise RuntimeError(f"claude -p exited {p.returncode} with no result: {p.stderr.strip()[-300:]}")
        self.spent += rec["usd"]
        return rec


def parse_stream(out, task, arm):
    """Turns `claude -p --output-format stream-json --verbose` output into the same record as API mode."""
    usage, order, tool_ids, results = {}, [], set(), {}
    final = None
    for line in out.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "assistant":
            msg = ev.get("message", {})
            mid = msg.get("id")
            if mid not in usage:
                order.append(mid)
            usage[mid] = msg.get("usage") or usage.get(mid) or {}
            for b in msg.get("content", []):
                if b.get("type") == "tool_use":
                    tool_ids.add(b.get("id"))
        elif ev.get("type") == "user":
            for b in (ev.get("message", {}).get("content") or []):
                if isinstance(b, dict) and b.get("type") == "tool_result":
                    c = b.get("content", "")
                    text = c if isinstance(c, str) else "".join(x.get("text", "") for x in c if isinstance(x, dict))
                    results[b.get("tool_use_id")] = (len(text.encode()), bool(b.get("is_error")))
        elif ev.get("type") == "result":
            final = ev
    rec = {"task": task["id"], "arm": arm, "requests": len(order), "input_tokens": 0, "output_tokens": 0,
           "tool_calls": len(tool_ids), "tool_errors": sum(e for _, e in results.values()),
           "tool_output_bytes": sum(n for n, _ in results.values()), "tool_output_tokens": 0}
    prev = None
    for mid in order:
        u = usage[mid]
        inp = u.get("input_tokens", 0) + u.get("cache_read_input_tokens", 0) + u.get("cache_creation_input_tokens", 0)
        rec["input_tokens"] += inp
        rec["output_tokens"] += u.get("output_tokens", 0)
        if prev is not None:
            rec["tool_output_tokens"] += max(0, inp - prev)
        prev = inp + u.get("output_tokens", 0)
    if final is None:
        rec.update(result_missing=True, usd=0.0, stop=None)
        return rec
    rec["stop"] = final.get("subtype")
    rec["usd"] = round(float(final.get("total_cost_usd") or 0.0), 6)
    text = final.get("result") or ""
    rec["answer"], rec["correct"], rec["cited"], rec["citation_ok"] = score(task, text)
    if final.get("is_error") and rec["stop"] == "success":
        rec["stop"] = "error"
    return rec


def mcp_proxy(arm):
    """Stdio MCP server (newline-delimited JSON-RPC) exposing one arm's tools over `furrowly api`."""
    fw = Furrowly.attach(os.environ["FE_BASE"], os.environ["FE_TOKEN"])
    names = ARM_TOOLS[arm]

    def send(obj):
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        mid, method, params = msg.get("id"), msg.get("method"), msg.get("params") or {}
        if mid is None:
            continue  # notifications
        if method == "initialize":
            res = {"protocolVersion": params.get("protocolVersion", "2025-06-18"),
                   "capabilities": {"tools": {}}, "serverInfo": {"name": "furrowly-eval", "version": "1"}}
        elif method == "tools/list":
            res = {"tools": [{"name": t, "description": TOOLS[t]["description"],
                              "inputSchema": TOOLS[t]["input_schema"]} for t in names]}
        elif method == "tools/call":
            name = params.get("name")
            if name not in names:
                ok, text = False, "unknown tool: " + str(name)
            else:
                ok, text = call_tool(fw, name, params.get("arguments") or {})
            res = {"content": [{"type": "text", "text": text}], "isError": not ok}
        elif method == "ping":
            res = {}
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}})
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": res})


def fake_claude():
    """Stand-in for `claude -p` in selftest: starts the MCP server from --mcp-config, drives the
    arm's tools in the intended order and prints stream-json events like Claude Code."""
    argv = sys.argv[2:]
    cfg = json.load(open(argv[argv.index("--mcp-config") + 1]))["mcpServers"]["fe"]
    task, arm = json.loads(os.environ["FE_FAKE_TASK"]), os.environ["FE_FAKE_ARM"]
    prompt = sys.stdin.read()
    srv = subprocess.Popen([cfg["command"], *cfg["args"]], env={**os.environ, **cfg["env"]},
                           stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def rpc(i, method, params):
        srv.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
        srv.stdin.flush()
        return json.loads(srv.stdout.readline())["result"]

    def emit(obj):
        print(json.dumps(obj), flush=True)

    rpc(0, "initialize", {"protocolVersion": "2025-06-18"})
    listed = [t["name"] for t in rpc(1, "tools/list", {})["tools"]]
    assert listed == ARM_TOOLS[arm], listed
    ctx, last = len(prompt) // 4 + 500, ""
    for k, (name, inp) in enumerate(fake_plan(task, arm)):
        emit({"type": "assistant", "message": {"id": f"m{k}", "usage": {"input_tokens": ctx, "output_tokens": 40},
              "content": [{"type": "tool_use", "id": f"t{k}", "name": "mcp__fe__" + name, "input": inp}]}})
        r = rpc(2 + k, "tools/call", {"name": name, "arguments": inp})
        last = r["content"][0]["text"]
        emit({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": f"t{k}",
              "content": last, "is_error": r["isError"]}]}})
        ctx += 40 + len(last) // 4
    m = re.search(task["fixture_fact"], last)
    text = f"ANSWER: {m.group(0) if m else 'not found'}\nSOURCES: {task['sources'][0]}"
    emit({"type": "assistant", "message": {"id": "mz", "usage": {"input_tokens": ctx, "output_tokens": 30},
          "content": [{"type": "text", "text": text}]}})
    emit({"type": "result", "subtype": "success", "is_error": False, "result": text, "total_cost_usd": 0.0})
    srv.stdin.close()
    srv.wait(10)


# ---------- one task run ----------

def norm_url(u):
    return u.strip().rstrip("/.,;)").split("#")[0].lower()


def score(task, text):
    ans = re.search(r"ANSWER:\s*(.*)", text or "")
    srcs = re.search(r"SOURCES:\s*(.*)", text or "")
    answer = ans.group(1).strip() if ans else ""
    correct = bool(answer) and any(re.search(p, answer, re.I) for p in task["answer"])
    cited = [norm_url(u) for u in re.findall(r"https?://\S+", srcs.group(1))] if srcs else []
    allowed = {norm_url(u) for u in task["sources"]}
    citation_ok = bool(cited) and all(c in allowed for c in cited)
    return answer, correct, cited, citation_ok


def run_task(model, fw, task, arm, prices, budget):
    tools = [TOOLS[t] for t in ARM_TOOLS[arm]]
    q = f"{task['question']} Source: {', '.join(task['sources'])}.{ARM_HINT[arm]}"
    messages = [{"role": "user", "content": q}]
    rec = {"task": task["id"], "arm": arm, "requests": 0, "input_tokens": 0, "output_tokens": 0,
           "tool_calls": 0, "tool_errors": 0, "tool_output_bytes": 0, "tool_output_tokens": 0,
           "stop": None, "final_text": ""}
    prev_total = None
    t0 = time.time()
    for _ in range(MAX_TURNS):
        resp = model.respond(SYSTEM, tools, messages, task, arm, budget)
        u = resp.get("usage", {})
        inp = u.get("input_tokens", 0) + u.get("cache_read_input_tokens", 0) + u.get("cache_creation_input_tokens", 0)
        rec["requests"] += 1
        rec["input_tokens"] += inp
        rec["output_tokens"] += u.get("output_tokens", 0)
        if prev_total is not None:  # growth of the prompt = tool results added since the last call
            rec["tool_output_tokens"] += max(0, inp - prev_total)
        prev_total = inp + u.get("output_tokens", 0)
        rec["stop"] = resp.get("stop_reason")
        content = resp.get("content", [])
        messages.append({"role": "assistant", "content": content})  # thinking blocks passed back unchanged
        if rec["stop"] != "tool_use":
            rec["final_text"] = "\n".join(b.get("text", "") for b in content if b.get("type") == "text")
            break
        results = []
        for b in content:
            if b.get("type") != "tool_use":
                continue
            ok, text = call_tool(fw, b["name"], b.get("input") or {})
            rec["tool_calls"] += 1
            rec["tool_errors"] += 0 if ok else 1
            rec["tool_output_bytes"] += len(text.encode())
            results.append({"type": "tool_result", "tool_use_id": b["id"], "content": text, "is_error": not ok})
        messages.append({"role": "user", "content": results})
    else:
        rec["stop"] = "turn_cap"
    rec["seconds"] = round(time.time() - t0, 2)
    pi, po = prices
    rec["usd"] = round(rec["input_tokens"] * pi / 1e6 + rec["output_tokens"] * po / 1e6, 6)
    rec["answer"], rec["correct"], rec["cited"], rec["citation_ok"] = score(task, rec["final_text"])
    return rec


# ---------- harness ----------

def build_warm_template(binary, root, tasks, allow_private):
    fw = Furrowly(binary, root, allow_private=allow_private)
    failed = []
    try:
        for url in sorted({u for t in tasks for u in t["sources"]}):
            ok, text = fw.tool("index_url", {"url": url})
            if not ok:
                failed.append({"url": url, "error": text[:200]})
    finally:
        fw.stop()
    os.remove(os.path.join(root, "api.err"))
    return failed


def harness(args, model, tasks, prices, allow_private=False):
    os.makedirs(args.out, exist_ok=True)
    work = tempfile.mkdtemp(prefix="furrowly-token-eval-")
    raw = open(os.path.join(args.out, "results.jsonl"), "a")
    budget = Budget(args.max_usd, prices)
    recs, bad_in_row = [], 0
    try:
        template = os.path.join(work, "warm")
        failed = build_warm_template(args.bin, template, tasks, allow_private)
        meta = {"started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "model": model.model, "via": getattr(model, "via", "api"),
                "effort": getattr(model, "effort", None), "repeats": args.repeats, "seed": args.seed,
                "tasks": len(tasks), "warm_index_failures": failed, "max_turns": MAX_TURNS,
                "fetch_max_tokens": FETCH_MAX_TOKENS, "binary_sha256": sha256(args.bin)}
        print(json.dumps({"meta": meta}), flush=True)
        raw.write(json.dumps({"meta": meta}) + "\n")
        rng = random.Random(args.seed)
        for rep in range(args.repeats):
            order = [(t, a) for t in tasks for a in ARMS]
            rng.shuffle(order)
            for task, arm in order:
                if args.max_usd and budget.spent >= args.max_usd:
                    print(json.dumps({"stopped": f"--max-usd {args.max_usd} reached",
                                      "spent": round(budget.spent, 4)}))
                    return recs, meta
                root = os.path.join(work, f"run-{rep}-{task['id']}-{arm}")
                fw = Furrowly(args.bin, root, template if arm == "passages_warm" else None, allow_private)
                spent_before = budget.spent
                stopped = None
                try:
                    if hasattr(model, "run_task"):
                        # Claude Code sign-in path: the model object prices its own turns.
                        rec = model.run_task(fw, task, arm, prices)
                        budget.spent += rec.get("usd", 0.0)
                    else:
                        rec = run_task(model, fw, task, arm, prices, budget)
                except SpendCapExceeded as e:
                    stopped = str(e)
                    rec = {"task": task["id"], "arm": arm, "error": str(e)[:300], "usd": 0.0,
                           "correct": False, "citation_ok": False}
                except RuntimeError as e:
                    rec = {"task": task["id"], "arm": arm, "error": str(e)[:300], "usd": 0.0,
                           "correct": False, "citation_ok": False}
                finally:
                    fw.stop()
                    shutil.rmtree(root, ignore_errors=True)
                rec["repeat"] = rep
                bad_in_row = bad_in_row + 1 if "error" in rec else 0
                rec.pop("final_text", None)
                # Every finished response is already in budget.spent, even if the task failed.
                rec["usd"] = round(budget.spent - spent_before, 6)
                recs.append(rec)
                raw.write(json.dumps(rec) + "\n")
                raw.flush()
                print(json.dumps(rec), flush=True)
                if stopped:
                    print(json.dumps({"stopped": stopped, "spent": round(budget.spent, 4)}))
                    return recs, meta
                if bad_in_row >= 3:
                    print(json.dumps({"stopped": "3 runs in a row failed; see the error field"}))
                    return recs, meta
    finally:
        raw.close()
        shutil.rmtree(work, ignore_errors=True)
    return recs, meta


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def summarize(recs, meta, out):
    lines = [f"# Token-savings evaluation ({meta['model']} via {meta['via']}, effort {meta['effort']})", "",
             f"Started {meta['started']}, {meta['tasks']} tasks x {len(ARMS)} arms x {meta['repeats']} repeats, "
             f"seed {meta['seed']}, binary sha256 {meta['binary_sha256'][:16]}. Warm-index failures: "
             f"{len(meta['warm_index_failures'])}.", "",
             "| arm | runs | errors | correct | citations ok | median input tok | median tool-output tok "
             "| median requests | total USD |", "|---|---|---|---|---|---|---|---|---|"]
    by = {a: [r for r in recs if r["arm"] == a] for a in ARMS}
    acc = {}
    for a, rs in by.items():
        ok = [r for r in rs if "error" not in r]
        med = (lambda k: statistics.median([r[k] for r in ok]) if ok else 0)
        acc[a] = sum(r["correct"] for r in rs) / len(rs) if rs else 0
        cit = sum(r["citation_ok"] for r in rs) / len(rs) if rs else 0
        lines.append(f"| {a} | {len(rs)} | {len(rs) - len(ok)} | {acc[a]:.0%} | {cit:.0%} | {med('input_tokens'):.0f} "
                     f"| {med('tool_output_tokens'):.0f} | {med('requests'):.0f} | "
                     f"{sum(r.get('usd', 0) for r in rs):.4f} |")
    lines += ["", "Parity (a token-savings claim needs the passages arm at least as correct as full):"]
    for a in ("passages_cold", "passages_warm"):
        lines.append(f"- {a}: {'PARITY' if by[a] and acc[a] >= acc['full'] else 'NO PARITY'} "
                     f"({acc[a]:.0%} vs full {acc['full']:.0%})")
    text = "\n".join(lines) + "\n"
    with open(os.path.join(out, "summary.md"), "w") as f:
        f.write(text)
    print(text)


# ---------- estimate ----------

# Per task-run token assumptions (input, output), from the tool budgets: full = prompt + one
# capped page (16000) resent once; passages = prompt + 2-3 small results (about 2000 each).
EXPECTED = {"full": (19000, 700), "passages_cold": (12000, 900), "passages_warm": (9000, 700)}


def estimate(args, tasks):
    n = len(tasks) * args.repeats
    # Worst case per run: MAX_TURNS requests, each resending every earlier capped tool result,
    # and each allowed the request's real output cap (MAX_TOKENS).
    worst_in = {"full": sum(1500 + k * FETCH_MAX_TOKENS for k in range(MAX_TURNS)),
                "passages_cold": sum(1500 + k * 8000 for k in range(MAX_TURNS)),
                "passages_warm": sum(1500 + k * 8000 for k in range(MAX_TURNS))}
    worst_out = MAX_TURNS * MAX_TOKENS
    print(f"{len(tasks)} tasks x {len(ARMS)} arms x {args.repeats} repeats = {n * len(ARMS)} task runs")
    print("| model | expected USD | worst-case USD |\n|---|---|---|")
    for m, (pi, po) in PRICES.items():
        exp = sum(n * (i * pi + o * po) / 1e6 for i, o in EXPECTED.values())
        worst = sum(n * (worst_in[a] * pi + worst_out * po) / 1e6 for a in ARMS)
        print(f"| {m} | {exp:.2f} | {worst:.2f} |")
    print("Expected figures are assumptions, not measurements; `run --max-usd` reserves each "
          "request's worst-case cost and refuses one that could exceed it.")


# ---------- selftest fixture ----------

FACTS = [
    ("alpha", "Alpha Harbour Survey", "harbour pilots",
     "The Alpha harbour survey records a pilot boarding fee of 4172 crowns."),
    ("beta", "Beta Orchard Records", "orchard frost",
     "Beta orchard records show the first frost arrived on day 287."),
    ("gamma", "Gamma Bridge Inspection", "bridge cables",
     "The Gamma bridge inspection counted 6931 cable strands in the north span."),
]
FILLER = ["The archive keeps several decades of notes on weather, trade and local works.",
          "Volunteers transcribed the ledgers by hand and checked each page twice.",
          "Some entries describe ordinary days; others describe storms, fairs and repairs.",
          "Readers often consult the index first and then turn to the dated sections.",
          "The committee meets each spring to review corrections sent in by readers."]


def fixture_html(slug, title, topic, fact):
    paras = []
    for i in range(120):
        s = " ".join(FILLER[(i + j) % len(FILLER)] for j in range(3))
        paras.append(f"<p>Section {i + 1} about {topic}: {s}</p>")
    paras.insert(77, f"<p>{fact}</p>")
    return (f"<!doctype html><html lang=\"en\"><head><title>{title}</title></head><body><main>"
            f"<h1>{title}</h1>{''.join(paras)}</main></body></html>").encode()


def selftest(args):
    pages = {f"/{s}": fixture_html(s, t, topic, f) for s, t, topic, f in FACTS}

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            if self.path == "/robots.txt":
                body, ctype, code = b"User-agent: *\nAllow: /\n", "text/plain", 200
            elif self.path in pages:
                body, ctype, code = pages[self.path], "text/html; charset=utf-8", 200
            else:
                body, ctype, code = b"not found", "text/plain", 404
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    site = f"http://127.0.0.1:{srv.server_address[1]}"
    query = {"alpha": "pilot boarding fee", "beta": "first frost", "gamma": "cable strands"}
    fact = {"alpha": r"\b4172\b", "beta": r"day \d+", "gamma": r"\b6931\b"}
    tasks = [{"id": f"fixture-{s}", "question": f"What does the {t} record?", "sources": [f"{site}/{s}"],
              "answer": [re.escape(re.search(r"\d+", f).group(0))], "fixture_query": query[s],
              "fixture_fact": fact[s]} for s, t, topic, f in FACTS]
    try:
        if args.via == "claude-code":
            model = ClaudeCodeModel("fake", "medium", [sys.executable, "-I", os.path.abspath(__file__), "fake-claude"],
                                    args.max_usd, extra_env={"FE_FAKE": "1"})
            model.via = "claude-code (fake)"
        else:
            model = FakeModel()
        recs, meta = harness(args, model, tasks, (0.0, 0.0), allow_private=True)
    finally:
        srv.shutdown()
    summarize(recs, meta, args.out)
    bad = [r for r in recs if not r.get("correct") or not r.get("citation_ok") or r.get("tool_errors")]
    print("SELFTEST", "FAIL" if bad or len(recs) != len(tasks) * len(ARMS) * args.repeats else "PASS")
    return 1 if bad else 0


def main():
    if sys.argv[1:2] == ["mcp-proxy"]:
        return mcp_proxy(sys.argv[sys.argv.index("--arm") + 1])
    if sys.argv[1:2] == ["fake-claude"]:
        return fake_claude()
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=("estimate", "selftest", "run"))
    ap.add_argument("--bin", default=os.environ.get("FURROWLY_BIN", ""), help="furrowly binary")
    ap.add_argument("--tasks", default=os.path.join(HERE, "tasks.json"))
    ap.add_argument("--model", default="claude-opus-5-5", choices=sorted(PRICES))
    ap.add_argument("--effort", default="medium", choices=("low", "medium", "high", "xhigh", "max"))
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--seed", type=int, default=8)
    ap.add_argument("--max-usd", type=float, default=10.0, help="stop starting runs once this is spent")
    ap.add_argument("--out", default="token-eval-out")
    ap.add_argument("--via", default="api", choices=("api", "claude-code"),
                    help="api: Messages API with a key; claude-code: `claude -p` with your Claude sign-in")
    ap.add_argument("--claude-bin", default="claude", help="Claude Code executable for --via claude-code")
    args = ap.parse_args()
    tasks = json.load(open(args.tasks))["tasks"]
    if args.command == "estimate":
        return estimate(args, tasks)
    if not args.bin or not os.access(args.bin, os.X_OK):
        sys.exit("need --bin or FURROWLY_BIN pointing at a furrowly binary")
    if args.command == "selftest":
        args.repeats = min(args.repeats, 1)
        return selftest(args)
    if args.via == "claude-code":
        model = ClaudeCodeModel(args.model, args.effort, [args.claude_bin], args.max_usd)
        model.via = "claude-code"
    else:
        model = ClaudeModel(args.model, args.effort)
    recs, meta = harness(args, model, tasks, PRICES[args.model])
    summarize(recs, meta, args.out)


if __name__ == "__main__":
    sys.exit(main())
