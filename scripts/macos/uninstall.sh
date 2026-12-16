#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --self-test ]]; then
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  mkdir -p "$d/Library/Application Support/dev.furrowly.furrowly" "$d/Library/LaunchAgents" "$d/.local/bin" "$d/.cursor" "$d/.config/opencode" "$d/.codex"
  touch "$d/Library/LaunchAgents/dev.furrowly.core.plist" "$d/.local/bin/furrowly" "$d/sentinel"
  printf '%s\n' '{"zz":1,"mcpServers":{"furrowly":{"command":"/x/furrowly","args":["mcp"]},"other":{"command":"keep"}},"aa":2}' >"$d/.claude.json"
  chmod 600 "$d/.claude.json"
  cp "$d/.claude.json" "$d/.cursor/mcp.json"
  printf '%s\n' '{"mcp":{"furrowly":{"type":"local","command":["/x/furrowly","mcp"]},"other":{"command":"keep"}}}' >"$d/.config/opencode/opencode.json"
  printf '%s\n' 'other = true' '# furrowly:begin' '[mcp_servers.furrowly]' 'command = "furrowly"' '# furrowly:end' >"$d/.codex/config.toml"
  env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --home "$d"
  [[ -f $d/.local/bin/furrowly && -f $d/sentinel ]]
  printf data >"$d/Library/Application Support/dev.furrowly.furrowly/index.db"
  env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --yes --home "$d"
  [[ ! -e $d/.local/bin/furrowly && ! -e $d/Library/LaunchAgents/dev.furrowly.core.plist && -f $d/sentinel ]]
  # --yes alone must keep user data.
  [[ -f "$d/Library/Application Support/dev.furrowly.furrowly/index.db" ]]
  # --delete-data without --yes is refused.
  ! env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --delete-data --home "$d" 2>/dev/null
  [[ -f "$d/Library/Application Support/dev.furrowly.furrowly/index.db" ]]
  # A furrowly binary running `serve` blocks --delete-data; a command line that only
  # mentions "furrowly serve", or a furrowly process doing something else, does not.
  mkdir -p "$d/bin" && cp "$(command -v sleep)" "$d/bin/furrowly"
  bash -c 'exec -a "$1/bin/furrowly serve" "$1/bin/furrowly" 30' _ "$d" & core=$!
  sleep 0.5
  ! env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --yes --delete-data --home "$d" 2>/dev/null
  [[ -f "$d/Library/Application Support/dev.furrowly.furrowly/index.db" ]]
  kill "$core"; wait "$core" 2>/dev/null || true
  bash -c 'exec -a "vim notes-on-furrowly serve" sleep 30' & decoy1=$!
  bash -c 'exec -a "$1/bin/furrowly mcp" "$1/bin/furrowly" 30' _ "$d" & decoy2=$!
  sleep 0.5
  env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --yes --delete-data --home "$d"
  kill "$decoy1" "$decoy2"; wait "$decoy1" "$decoy2" 2>/dev/null || true
  python3 - "$d" <<'PY'
import glob, json, os, sys
d = sys.argv[1]
assert json.load(open(os.path.join(d, ".claude.json"))) == {"zz": 1, "mcpServers": {"other": {"command": "keep"}}, "aa": 2}
assert list(json.load(open(os.path.join(d, ".claude.json")))) == ["zz", "mcpServers", "aa"]
import stat
for f in glob.glob(os.path.join(d, ".claude.json*")):
    assert stat.S_IMODE(os.stat(f).st_mode) == 0o600, f
assert len(glob.glob(os.path.join(d, ".claude.json.furrowly-backup-*"))) == 1
assert json.load(open(os.path.join(d, ".cursor/mcp.json"))) == {"zz": 1, "mcpServers": {"other": {"command": "keep"}}, "aa": 2}
assert json.load(open(os.path.join(d, ".config/opencode/opencode.json"))) == {"mcp": {"other": {"command": "keep"}}}
assert open(os.path.join(d, ".codex/config.toml")).read() == "other = true\n"
for name in [".cursor/mcp.json", ".config/opencode/opencode.json", ".codex/config.toml"]:
    assert len(glob.glob(os.path.join(d, name + ".furrowly-backup-*"))) == 1
assert not os.path.exists(os.path.join(d, "Library/Application Support/dev.furrowly.furrowly"))
PY
  # Malformed client config: nothing at all is deleted.
  d2=$(mktemp -d)
  mkdir -p "$d2/Library/Application Support/dev.furrowly.furrowly" "$d2/.config/opencode" "$d2/.local/bin"
  touch "$d2/.local/bin/furrowly" "$d2/Library/Application Support/dev.furrowly.furrowly/index.db"
  printf '%s\n' '{ // jsonc' '}' >"$d2/.config/opencode/opencode.json"
  ! env -u FURROWLY_DATA_DIR -u FURROWLY_CONFIG_DIR bash "$0" --yes --delete-data --home "$d2" 2>/dev/null
  [[ -f $d2/.local/bin/furrowly && -f "$d2/Library/Application Support/dev.furrowly.furrowly/index.db" ]]
  rm -rf "$d2"
  echo "uninstall self-test ok"
  exit
fi
home=${HOME:-} apply=0 mode= delete_data=0
while (($#)); do
  case $1 in
    --dry-run|--yes) [[ -z $mode ]] || { echo "choose one mode" >&2; exit 2; }; mode=$1; [[ $1 != --yes ]] || apply=1; shift ;;
    --delete-data) delete_data=1; shift ;;
    --home) [[ $# -ge 2 ]] || exit 2; home=$2; shift 2 ;;
    *) echo "usage: $0 [--dry-run | --yes [--delete-data]] [--home DIR]" >&2; exit 2 ;;
  esac
done
((! delete_data || apply)) || { echo "--delete-data requires --yes" >&2; exit 2; }
[[ -n $home && $home != / && -d $home ]] || { echo "invalid home" >&2; exit 2; }
home=$(cd "$home" && pwd -P)
[[ $home != / ]] || exit 2
export FURROWLY_UNINSTALL_HOME=$home FURROWLY_UNINSTALL_APPLY=$apply FURROWLY_UNINSTALL_DATA=$delete_data
python3 <<'PY'
import json, os, pathlib, re, shutil, stat, subprocess, sys, time
home = pathlib.Path(os.environ["FURROWLY_UNINSTALL_HOME"])
apply = os.environ["FURROWLY_UNINSTALL_APPLY"] == "1"
delete_data = os.environ["FURROWLY_UNINSTALL_DATA"] == "1"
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
def is_ours(value):
    cmd = value.get("command") if isinstance(value, dict) else None
    if isinstance(cmd, list) and cmd:
        cmd = cmd[0]
    return isinstance(cmd, str) and pathlib.PurePath(cmd).name in ("furrowly", "furrowly.exe")
# Phase 1: parse and validate every client config before touching anything.
edits = []
for path, key in clients:
    if not path.exists(): continue
    original = path.read_text()
    if key:
        try: obj = json.loads(original)
        except ValueError as e: sys.exit(f"cannot parse {path} ({e}); nothing was changed")
        servers = obj.get(key, {}) if isinstance(obj, dict) else None
        if not isinstance(servers, dict): sys.exit(f"unexpected structure in {path}; nothing was changed")
        if "furrowly" not in servers: continue
        if not is_ours(servers["furrowly"]):
            print(f"keeping {path}: its furrowly entry does not look like Furrowly's (remove it manually)")
            continue
        del servers["furrowly"]
        updated = json.dumps(obj, indent=2, ensure_ascii=False) + "\n"
    else:
        begin, end = "# furrowly:begin", "# furrowly:end"
        if begin not in original and end not in original: continue
        if original.count(begin) != 1 or original.count(end) != 1 or original.index(begin) > original.index(end):
            sys.exit(f"invalid markers: {path}; nothing was changed")
        start = original.index(begin)
        finish = original.index(end) + len(end)
        if finish < len(original) and original[finish] == "\n": finish += 1
        updated = original[:start] + original[finish:]
    edits.append((path, original, updated))
data_paths = [p for p in dict.fromkeys((data, config)) if p.exists()]
if apply and delete_data and data_paths:
    # A process named exactly `furrowly` whose first argument is `serve`; any other command
    # line that merely contains the words is not a core.
    def core_running():
        if not shutil.which("pgrep"): return False
        pids = subprocess.run(["pgrep", "-x", "furrowly"], capture_output=True, text=True).stdout.split()
        for pid in pids:
            args = subprocess.run(["ps", "-o", "args=", "-p", pid], capture_output=True, text=True).stdout.strip()
            if re.search(r"(^|/)furrowly serve( |$)", args): return True
        return False
    if core_running(): sys.exit("a 'furrowly serve' process is running; stop it first. Nothing was changed")
def size(p):
    if p.is_file(): return p.stat().st_size
    return sum(f.stat().st_size for f in p.rglob("*") if f.is_file() and not f.is_symlink())
# Phase 2: act.
for path, label in agents:
    if path.exists():
        print(("remove " if apply else "would remove ") + str(path))
        if apply:
            subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{label}"], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) if shutil.which("launchctl") else None
            path.unlink()
if binary.exists():
    print(("remove " if apply else "would remove ") + str(binary))
    if apply: binary.unlink()
for path in data_paths:
    if delete_data:
        print(("remove " if apply else "would remove ") + f"{path} ({size(path)} bytes of index/config)")
        if apply:
            if path.is_dir() and not path.is_symlink(): shutil.rmtree(path)
            else: path.unlink()
    else:
        print(f"keeping {path} ({size(path)} bytes): your index, models and provider keys. Run `furrowly backup` first if you want a copy, then re-run with --yes --delete-data to remove it.")
for path, original, updated in edits:
    print(("edit " if apply else "would edit ") + str(path))
    if apply:
        mode = stat.S_IMODE(path.stat().st_mode)
        backup = safe(str(path) + ".furrowly-backup-" + stamp)
        fd = os.open(backup, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
        with os.fdopen(fd, "w") as f: f.write(original)
        os.chmod(backup, mode)
        tmp = safe(str(path) + ".furrowly-tmp-" + str(os.getpid()))
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
        with os.fdopen(fd, "w") as f: f.write(updated); f.flush(); os.fsync(f.fileno())
        os.chmod(tmp, mode)
        os.replace(tmp, path)
found = shutil.which("furrowly")
if found and not pathlib.Path(found).resolve().is_relative_to(home):
    print(f"Remove system binary manually if desired: {found}")
PY
