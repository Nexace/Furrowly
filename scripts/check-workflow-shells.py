#!/usr/bin/env python3
"""Fail if a workflow step that runs under sh uses bash-only syntax.

GitHub Actions runs `run` steps inside a job `container:` with `sh` unless the step
(or a defaults.run.shell) picks another shell. On Ubuntu and Debian, sh is dash, which
rejects bash syntax such as `set -o pipefail` and `[[ ... ]]`. The Furrowly v1.0.0 and
v1.2.1 "Verify Linux packages" runs both failed this way in the deb job (ubuntu:22.04 and
debian:12): `set: Illegal option -o pipefail`.

This is a line-based scan of the workflow files (no YAML library needed). It understands
the indentation style used in this repository: jobs at 2 spaces, job keys at 4, steps
written as a "- " list under "steps:".

Usage: scripts/check-workflow-shells.py [workflow.yml ...]
       (default: every .yml/.yaml file in .github/workflows)
"""
import glob
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

BASHISMS = [
    (re.compile(r"\bset\s+-[a-zA-Z]*o\s+pipefail|\bset\s+-o\s+pipefail"), "pipefail"),
    (re.compile(r"(^|[\s;(])\[\[\s"), "[[ ]]"),
    (re.compile(r"<<<"), "here-string <<<"),
    (re.compile(r"(^|[\s;&|(])source\s"), "source (use '.')"),
]


def indent(line):
    return len(line) - len(line.lstrip(" "))


def shell_kind(value):
    value = value.strip().strip("'\"")
    return value.split()[0] if value else None


def scan(path):
    lines = open(path, encoding="utf-8").read().splitlines()
    steps = []  # dicts: job, name, shell, container, runs_on, run(list of lines)
    wf_default = None
    in_jobs = False
    job = None
    jobs = {}
    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            i += 1
            continue
        ind = indent(line)
        if ind == 0:
            in_jobs = stripped == "jobs:"
            if stripped.startswith("defaults:"):
                # workflow-level defaults.run.shell
                j = i + 1
                while j < len(lines) and (not lines[j].strip() or indent(lines[j]) > 0):
                    m = re.match(r"\s*shell:\s*(.+)$", lines[j])
                    if m:
                        wf_default = shell_kind(m.group(1))
                    j += 1
            i += 1
            continue
        if in_jobs and ind == 2 and stripped.endswith(":"):
            job = stripped[:-1]
            jobs[job] = {"container": False, "runs_on": "", "default": None, "steps": []}
            i += 1
            continue
        if job is None:
            i += 1
            continue
        info = jobs[job]
        if ind == 4:
            if stripped.startswith("container:"):
                info["container"] = True
            elif stripped.startswith("runs-on:"):
                info["runs_on"] = stripped.split(":", 1)[1].strip()
            elif stripped == "defaults:":
                j = i + 1
                while j < len(lines) and (not lines[j].strip() or indent(lines[j]) > 4):
                    m = re.match(r"\s*shell:\s*(.+)$", lines[j])
                    if m:
                        info["default"] = shell_kind(m.group(1))
                    j += 1
            elif stripped == "steps:":
                j = i + 1
                step = None
                step_indent = None
                while j < len(lines):
                    l = lines[j]
                    if l.strip() and indent(l) <= 4:
                        break
                    if l.strip().startswith("- ") and (step_indent is None or indent(l) == step_indent):
                        step_indent = indent(l)
                        step = {"job": job, "name": "", "shell": None, "run": [], "line": j + 1}
                        info["steps"].append(step)
                        l = " " * (step_indent + 2) + l.strip()[2:]
                    if step is not None:
                        m = re.match(r"\s*name:\s*(.+)$", l)
                        if m and not step["name"]:
                            step["name"] = m.group(1).strip()
                        m = re.match(r"\s*shell:\s*(.+)$", l)
                        if m:
                            step["shell"] = shell_kind(m.group(1))
                        m = re.match(r"(\s*)run:\s*(.*)$", l)
                        if m:
                            rest = m.group(2)
                            if rest and rest[0] not in "|>":
                                step["run"].append(rest)
                            else:
                                k = j + 1
                                base = len(m.group(1))
                                while k < len(lines) and (not lines[k].strip() or indent(lines[k]) > base):
                                    step["run"].append(lines[k])
                                    k += 1
                                j = k - 1
                    j += 1
                i = j
                continue
        i += 1
    problems = []
    checked = 0
    for job_id, info in jobs.items():
        for step in info["steps"]:
            if not step["run"]:
                continue
            shell = step["shell"] or info["default"] or wf_default
            if shell is None:
                if info["container"]:
                    shell = "sh"
                elif "windows" in info["runs_on"]:
                    shell = "pwsh"
                else:
                    shell = "bash"
            if shell != "sh":
                continue
            checked += 1
            for raw in step["run"]:
                code = raw.strip()
                if code.startswith("#"):
                    continue
                for pattern, label in BASHISMS:
                    if pattern.search(code):
                        problems.append(
                            f"{os.path.relpath(path, ROOT)}:{step['line']}: job '{job_id}', step "
                            f"'{step['name']}': runs under sh but uses {label}: {code}"
                        )
    return problems, checked


def main(argv):
    files = argv or sorted(
        glob.glob(os.path.join(ROOT, ".github", "workflows", "*.yml"))
        + glob.glob(os.path.join(ROOT, ".github", "workflows", "*.yaml"))
    )
    problems = []
    checked = 0
    for path in files:
        p, c = scan(path)
        problems += p
        checked += c
    for p in problems:
        print(p)
    if problems:
        print(f"check-workflow-shells: {len(problems)} problem(s). Add 'shell: bash' or use POSIX sh syntax.")
        return 1
    print(f"check-workflow-shells: OK ({checked} sh step(s) checked in {len(files)} workflow file(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
