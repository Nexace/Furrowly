#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --self-test ]]; then
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  mkdir -p "$d/Library/Application Support/dev.furrowly.furrowly" "$d/Library/LaunchAgents" "$d/.local/bin" "$d/.cursor" "$d/.config/opencode" "$d/.codex"
  touch "$d/Library/LaunchAgents/dev.furrowly.core.plist" "$d/.local/bin/furrowly" "$d/sentinel"
  printf '%s\n' '{"mcpServers":{"furrowly":{},"other":{"command":"keep"}}}' >"$d/.claude.json"
  cp "$d/.claude.json" "$d/.cursor/mcp.json"
  printf '%s\n' '{"mcp":{"furrowly":{},"other":{"command":"keep"}}}' >"$d/.config/opencode/opencode.json"
  printf '%s\n' 'other = true' '# furrowly:begin' '[mcp_servers.furrowly]' 'command = "furrowly"' '# furrowly:end' >"$d/.codex/config.toml"
  env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --home "$d"
  [[ -f $d/.local/bin/furrowly && -f $d/sentinel ]]
  env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --yes --home "$d"
  [[ ! -e $d/.local/bin/furrowly && ! -e $d/Library/LaunchAgents/dev.furrowly.core.plist && -f $d/sentinel ]]
  python3 - "$d" <<'PY'
import glob, json, os, sys
d = sys.argv[1]
assert json.load(open(os.path.join(d, ".claude.json"))) == {"mcpServers": {"other": {"command": "keep"}}}
assert len(glob.glob(os.path.join(d, ".claude.json.furrowly-backup-*"))) == 1
assert json.load(open(os.path.join(d, ".cursor/mcp.json"))) == {"mcpServers": {"other": {"command": "keep"}}}
assert json.load(open(os.path.join(d, ".config/opencode/opencode.json"))) == {"mcp": {"other": {"command": "keep"}}}
assert open(os.path.join(d, ".codex/config.toml")).read() == "other = true\n"
for name in [".cursor/mcp.json", ".config/opencode/opencode.json", ".codex/config.toml"]:
    assert len(glob.glob(os.path.join(d, name + ".furrowly-backup-*"))) == 1
assert not os.path.exists(os.path.join(d, "Library/Application Support/dev.furrowly.furrowly"))
PY
  echo "uninstall self-test ok"
  exit
fi
home=${HOME:-} apply=0 mode=
while (($#)); do
  case $1 in
    --dry-run|--yes) [[ -z $mode ]] || { echo "choose one mode" >&2; exit 2; }; mode=$1; [[ $1 != --yes ]] || apply=1; shift ;;
    --home) [[ $# -ge 2 ]] || exit 2; home=$2; shift 2 ;;
    *) echo "usage: $0 [--dry-run | --yes] [--home DIR]" >&2; exit 2 ;;
  esac
done
[[ -n $home && $home != / && -d $home ]] || { echo "invalid home" >&2; exit 2; }
home=$(cd "$home" && pwd -P)
[[ $home != / ]] || exit 2
export FURROWLY_UNINSTALL_HOME=$home FURROWLY_UNINSTALL_APPLY=$apply
python3 <<'PY'
import json, os, pathlib, shutil, subprocess, sys, time
home = pathlib.Path(os.environ["FURROWLY_UNINSTALL_HOME"])
apply = os.environ["FURROWLY_UNINSTALL_APPLY"] == "1"
stamp = str(int(time.time()))
def safe(path):
    path = pathlib.Path(path)
    if not path.is_absolute() or not path.resolve().is_relative_to(home) or path.resolve() == home:
        sys.exit(f"unsafe target: {path}")
    return path
data = safe(os.environ.get("FURROWLY_DATA_DIR") or home / "Library/Application Support/dev.furrowly.furrowly")
config = safe(os.environ.get("FURROWLY_CONFIG_DIR") or home / "Library/Application Support/dev.furrowly.furrowly")
if any(p.name != "dev.furrowly.furrowly" for p in (data, config)):
    sys.exit("unsafe data/config directory basename")
agents = [(safe(home / "Library/LaunchAgents" / (label + ".plist")), label) for label in ("dev.furrowly.crawl", "dev.furrowly.core")]
binary = safe(home / ".local/bin/furrowly")
clients = [(safe(home / p), key) for p, key in [(".claude.json", "mcpServers"), (".cursor/mcp.json", "mcpServers"), (".config/opencode/opencode.json", "mcp"), (".codex/config.toml", None)]]
for path, label in agents:
    if path.exists():
        print(("remove " if apply else "would remove ") + str(path))
        if apply:
            subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{label}"], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) if shutil.which("launchctl") else None
            path.unlink()
for path in dict.fromkeys((data, config, binary)):
    if path.exists():
        print(("remove " if apply else "would remove ") + str(path))
        if apply:
            if path in (data, config) and path.is_dir() and not path.is_symlink(): shutil.rmtree(path)
            else: path.unlink()
for path, key in clients:
    if not path.exists(): continue
    original = path.read_text()
    if key:
        obj = json.loads(original)
        servers = obj.get(key, {})
        if not isinstance(servers, dict) or "furrowly" not in servers: continue
        del servers["furrowly"]
        updated = json.dumps(obj, indent=2, ensure_ascii=False) + "\n"
    else:
        begin, end = "# furrowly:begin", "# furrowly:end"
        if begin not in original and end not in original: continue
        if original.count(begin) != 1 or original.count(end) != 1 or original.index(begin) > original.index(end):
            sys.exit(f"invalid markers: {path}")
        start = original.index(begin)
        finish = original.index(end) + len(end)
        if finish < len(original) and original[finish] == "\n": finish += 1
        updated = original[:start] + original[finish:]
    print(("edit " if apply else "would edit ") + str(path))
    if apply:
        backup = safe(str(path) + ".furrowly-backup-" + stamp)
        with open(backup, "x") as f: f.write(original)
        path.write_text(updated)
found = shutil.which("furrowly")
if found and not pathlib.Path(found).resolve().is_relative_to(home):
    print(f"Remove system binary manually if desired: {found}")
PY
