#!/usr/bin/env python3
"""Check that Linux build and package-verification workflows use the same minimum OS."""
import pathlib
import re
import sys

root = pathlib.Path(__file__).resolve().parent.parent
wf = root / ".github" / "workflows"
errors = []

def jobs(name):
    text = (wf / name).read_text()
    body = text.split("\njobs:\n", 1)[1]
    result = {}
    parts = re.split(r"(?m)^  ([A-Za-z0-9_-]+):\s*$", body)
    for i in range(1, len(parts), 2):
        result[parts[i]] = parts[i + 1]
    return result

def runner(name, job):
    text = jobs(name).get(job, "")
    m = re.search(r"(?m)^    runs-on:\s*([^\s#]+)", text)
    return m.group(1) if m else None

build = runner("release-desktop.yml", "linux")
appimage = runner("verify-linux-packages.yml", "appimage")
deb = jobs("verify-linux-packages.yml").get("deb", "")
if build != appimage:
    errors.append(f"Linux build runner {build} differs from AppImage verification runner {appimage}")
m = re.match(r"ubuntu-(\d+\.\d+)$", build or "")
if not m or f'"ubuntu:{m.group(1)}"' not in deb:
    errors.append(f"deb verification matrix does not include the build runner's Ubuntu version ({build})")
for e in errors:
    print(e)
if errors:
    sys.exit(1)
print(f"Linux build and verification runners are consistent ({build})")
