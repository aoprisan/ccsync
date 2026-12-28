#!/usr/bin/env python3
"""Runs the Blood and Rust ccsync binaries on the same scratch homes and compares results.

    cargo build --release && (cd blood && blood build ccsync.main -o ./ccsync)
    python3 blood/tests/parity.py target/release/ccsync blood/ccsync

A debug build works too, but takes seconds over each archive. The terminal interface is only
compared where tmux is installed, and archives only opened with `age` where that is.

Everything happens in a temporary directory; no real ~/.claude is read.
"""
import concurrent.futures
import hashlib
import json
import os
import pty
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

RUST, BLOOD = (os.path.abspath(a) for a in sys.argv[1:3])
ROOT = Path(tempfile.mkdtemp(prefix="ccsync-parity-"))
KEY = "sk-" + "a1B2" * 8  # shaped like a key, and nobody's
failures = 0


def run(tool, home, *args, ok=True, **env):
    base = {"HOME": str(home), "PATH": os.environ["PATH"], **env}
    p = subprocess.run([tool, *args], env=base, stdin=subprocess.DEVNULL, capture_output=True, text=True, cwd=home)
    if (p.returncode == 0) != ok:
        raise SystemExit(f"{tool} {args}: exit {p.returncode}\n{p.stdout}{p.stderr}")
    return p.stdout + p.stderr


def check(name, cond, detail=""):
    global failures
    print(("ok    " if cond else "FAIL  ") + name)
    if not cond:
        failures += 1
        print("      " + str(detail)[:2000])


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(text if isinstance(text, bytes) else text.encode())


def age_decrypts(file, passphrase):
    """The plaintext, from the reference tool. It only takes a passphrase from a terminal."""
    out = Path(f"{file}.plain")
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp("age", ["age", "-d", "-o", str(out), str(file)])
    try:
        os.read(fd, 1024)
        os.write(fd, passphrase.encode() + b"\n")
        while os.read(fd, 1024):
            pass
    except OSError:
        pass
    os.waitpid(pid, 0)
    return out.read_bytes() if out.exists() else b""

def encode(path):
    return re.sub(r"[^a-zA-Z0-9]", "-", str(path))


def make_home(home):
    """A home exercising every rule: ambiguous paths, siblings, secrets, links, odd bytes."""
    c = home / ".claude"
    app = home / "code/my-app.v2"
    app.mkdir(parents=True)
    sibling = home.parent / (home.name + "-2") / "proj"
    sibling.mkdir(parents=True, exist_ok=True)
    long = home / "deep" / ("x" * 120) / ("y" * 120)
    long.mkdir(parents=True)
    write(c / "settings.json", json.dumps({
        "model": "opus", "zeta": 1.50, "big": 12345678901234567890,
        "permissions": {"allow": ["Bash(ls)", "Read"]},
        "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo done"}]}]},
        "env": {"FOO": "bar"}, "statusLine": {"type": "command", "command": "status.sh"}}))
    write(c / "CLAUDE.md", "# mémoire ✓\n")
    write(c / "skills/a/SKILL.md", "skill a\r\n")
    write(c / "skills/a/.gitignore", "*\n")
    write(c / "skills/a/.git/HEAD", "ref: x\n")
    write(c / "skills/a/run.bin", bytes(range(256)))
    write(c / "agents/empty.md", "")
    write(c / "settings.local.json", "{}")
    write(c / "plugins/cache/big", "x")
    write(c / "plugins/config.json", '{"p": [1, {"b": 2, "a": "\\u00e9\\n/"}]}')
    write(c / "mystery/new.txt", "?")
    os.symlink("/etc/hostname", c / "skills/link")
    for cwd in (app, sibling, long):
        name = encode(cwd)
        if len(name) > 200:
            h = 0
            for ch in str(cwd):
                h = (h * 31 + ord(ch)) & 0xFFFFFFFF
            h = 2**32 - h if h >= 2**31 else h
            digits = ""
            while True:
                digits = "0123456789abcdefghijklmnopqrstuvwxyz"[h % 36] + digits
                h //= 36
                if not h:
                    break
            name = f"{name[:200]}-{digits}"
        lines = [
            {"cwd": str(cwd), "text": f"see {home}/x, {home}2/x, '{home}' and {home}"},
            {"key": f"token={KEY} then {KEY}", "dir": f"{c}/projects/{name}/m", "é": "日本 " + str(home) + "/ü"},
            {"pem": "-----BEGIN RSA PRIVATE KEY-----\nMIIabc\ndef==\n-----END RSA PRIVATE KEY-----"},
        ]
        write(c / "projects" / name / "s.jsonl", "".join(json.dumps(l, ensure_ascii=False) + "\n" for l in lines))
    write(home / ".claude.json", json.dumps({
        "oauthAccount": {"token": "never"},
        "mcpServers": {"fs": {"command": "npx", "args": ["-y", "fs"]}, "web": {"url": "https://x"}},
        "projects": {str(app): {"mcpServers": {"db": {"command": "db", "args": [1]}}, "trust": True},
                     str(sibling): {"trust": True}, str(long): {}}}))


def cfg(home):
    return home / ".config/ccsync"


def manifest(home):
    return json.loads((cfg(home) / "staging/manifest.json").read_text())


def files(m):
    return {f["rel_path"]: (f["sha256"], f["size"]) for f in m["files"]}


def tree(root, skip=()):
    out = {}
    for d, dirs, names in os.walk(root):
        for n in names + [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            p = Path(d) / n
            rel = str(p.relative_to(root))
            if not rel.startswith(tuple(skip)):
                out[rel] = os.readlink(p) if p.is_symlink() else p.read_bytes()
    return out


def backups(home):
    return [p for p in home.parent.glob(home.name + "/.claude.ccsync-backup-*")]


def compare(name, a, b):
    diff = [k for k in sorted(set(a) | set(b)) if a.get(k) != b.get(k)]
    check(name, not diff, [(k, a.get(k), b.get(k)) for k in diff[:4]])


# 1. The same home gives the same snapshot.
src = ROOT / "u/alice"
make_home(src)
snaps = {}
for label, tool in (("rust", RUST), ("blood", BLOOD)):
    shutil.rmtree(cfg(src), ignore_errors=True)
    out = run(tool, src, "init")
    snaps[label + "-config"] = (cfg(src) / "config.toml").read_text()
    before = tree(src, [".config"])
    out = run(tool, src, "snapshot")
    check(f"{label}: snapshot leaves the home untouched", tree(src, [".config"]) == before)
    snaps[label] = manifest(src)
    snaps[label + "-data"] = tree(cfg(src) / "staging/data")
    snaps[label + "-out"] = [l for l in out.splitlines()]
    snaps[label + "-diff"] = run(tool, src, "diff")
check("init writes the same config", snaps["rust-config"] == snaps["blood-config"])
compare("snapshot: same files and hashes", files(snaps["rust"]), files(snaps["blood"]))
compare("snapshot: same staged bytes", snaps["rust-data"], snaps["blood-data"])
for key in ("source_home", "source_host", "redacted_spans", "source_home_siblings"):
    check(f"snapshot: same {key}", snaps["rust"][key] == snaps["blood"][key], (snaps["rust"][key], snaps["blood"][key]))
roots = lambda m: sorted((r["encoded"], r["decoded_path"]) for r in m["project_roots"])
check("snapshot: same project roots", roots(snaps["rust"]) == roots(snaps["blood"]), (roots(snaps["rust"]), roots(snaps["blood"])))
check("snapshot: same report", snaps["rust-out"] == snaps["blood-out"], (snaps["rust-out"], snaps["blood-out"]))
check("diff: same report", snaps["rust-diff"] == snaps["blood-diff"], (snaps["rust-diff"], snaps["blood-diff"]))
check("snapshot: no key material staged", not any(KEY.encode() in v for v in snaps["blood-data"].values()))

# 2. Each version restores what the other pushed, with the same result.
results = {}
for pusher in (RUST, BLOOD):
    tag = "rust" if pusher == RUST else "blood"
    remote = ROOT / f"{tag}.git"
    subprocess.run(["git", "init", "-q", "--bare", remote], check=True)
    shutil.rmtree(cfg(src), ignore_errors=True)
    run(pusher, src, "init", "--remote", str(remote))
    run(pusher, src, "backup")
    for puller in (RUST, BLOOD):
        name = f"{tag} -> {'rust' if puller == RUST else 'blood'}"
        dst = ROOT / "d/bob"  # the same path every time, so results compare byte for byte
        shutil.rmtree(dst.parent, ignore_errors=True)
        write(dst / ".claude/settings.json", '{"theme": "dark", "permissions": {"allow": ["Read", "Edit"]}}')
        write(dst / ".claude/.credentials.json", "mine")
        (dst / "dots").mkdir()
        os.symlink("../dots", dst / ".claude/agents")
        write(dst / ".claude.json", '{"userID": "bob", "mcpServers": {"fs": {"args": ["-y", "mine"]}}}')
        os.chmod(dst / ".claude.json", 0o600)
        run(puller, dst, "pull", "--remote", str(remote))
        staged = tree(cfg(dst) / "staging")
        out = run(puller, dst, "restore", ok=False)
        check(f"{name}: hooks refused without a terminal", "refusing to install" in out, out)
        check(f"{name}: refusal changes nothing", not backups(dst) and not (dst / ".claude/CLAUDE.md").exists())
        run(puller, dst, "restore", "--yes")
        check(f"{name}: staging untouched by restore", tree(cfg(dst) / "staging") == staged)
        check(f"{name}: login untouched", (dst / ".claude/.credentials.json").read_text() == "mine")
        check(f"{name}: nothing written through a link", not list((dst / "dots").iterdir()))
        check(f"{name}: ~/.claude.json stays private", (dst / ".claude.json").stat().st_mode & 0o777 == 0o600,
              oct((dst / ".claude.json").stat().st_mode))
        check(f"{name}: backup keeps links", len(backups(dst)) == 1 and (backups(dst)[0] / "agents").is_symlink())
        out = run(puller, dst, "push", "--remote", str(remote), ok=False)
        check(f"{name}: pushing a pulled snapshot refused", "pulled snapshot" in out, out)
        results[name] = tree(dst, [".config", ".claude.ccsync", ".claude.json.ccsync"])
first = results["rust -> rust"]
for name, got in results.items():
    compare(f"{name}: same home as rust -> rust", first, got)
session = first[next(k for k in first if k.endswith("my-app-v2/s.jsonl"))].decode()
check("transcripts are remapped", f"{ROOT}/d/bob/code/my-app.v2" in session and f"{src}2/x" in session, session)

# 3. Both write to one remote: history, machines, rollback, legacy layout.
remote = ROOT / "shared.git"
subprocess.run(["git", "init", "-q", "--bare", remote], check=True)
homes = {}
for tool, who in ((RUST, "ruth"), (BLOOD, "bea")):
    home = homes[who] = ROOT / "m" / who
    write(home / ".claude/CLAUDE.md", f"{who} one\n")
    run(tool, home, "init", "--remote", str(remote))
    text = (cfg(home) / "config.toml").read_text()
    write(cfg(home) / "config.toml", f'# my note\nmachine_id = "{who}"\n' + text)
    run(tool, home, "backup")
for who in homes:
    a, b = (run(t, homes[who], "machines") for t in (RUST, BLOOD))
    check(f"machines agree for {who}", a == b and "ruth" in a and "bea" in a, (a, b))
    a, b = (run(t, homes[who], "history") for t in (RUST, BLOOD))
    check(f"history agrees for {who}", a == b and a.count("ccsync snapshot [") == 2, (a, b))
first_commit = run(BLOOD, homes["bea"], "history").split()[0]
write(homes["bea"] / ".claude/CLAUDE.md", "bea two\n")
out = run(BLOOD, homes["bea"], "diff", "--remote")
check("diff --remote sees the edit", "differs" in out and out == run(RUST, homes["bea"], "diff", "--remote"), out)
run(BLOOD, homes["bea"], "backup")
check("the config keeps its comments", (cfg(homes["bea"]) / "config.toml").read_text().startswith("# my note\n"))
run(BLOOD, homes["bea"], "rollback", first_commit)
check("rollback restores the old file", (homes["bea"] / ".claude/CLAUDE.md").read_text() == "bea one\n")
run(BLOOD, homes["bea"], "pull", "--from", "ruth")
run(BLOOD, homes["bea"], "restore", "--only", "CLAUDE.md")
check("pull --from reads the other machine", (homes["bea"] / ".claude/CLAUDE.md").read_text() == "ruth one\n")

# 4. Refusals agree.
bad = ROOT / "bad/eve"
write(bad / ".claude/settings.json", json.dumps({"apiKey": KEY}))
for tool in (RUST, BLOOD):
    out = run(tool, bad, "snapshot", ok=False)
    check("a secret in a config aborts", "potential secret" in out and KEY not in out, out)
    run(tool, bad, "snapshot", "--allow-secrets")
    write(bad / ".claude/skills/.credentials.json", "{}")
    out = run(tool, bad, "snapshot", ok=False)
    check("a credential file aborts", "credential file: skills/.credentials.json" in out, out)
    (bad / ".claude/skills/.credentials.json").unlink()
    target = cfg(bad) / "staging/data/settings.json"
    target.write_text("{}")
    out = run(tool, bad, "restore", "--yes", ok=False)
    check("a tampered snapshot is refused", "integrity" in out and not backups(bad), out)
for args in (("pull", "--remote", "ext::sh -c touch% pwned"), ("pull", "--remote", str(remote), "--at", "--help")):
    out = run(BLOOD, bad, *args, ok=False)
    check(f"{args[-1]!r} is refused", not (bad / "pwned").exists(), out)

# Copilot's settings may have comments, and must neither hide a command nor stop a restore.
for tool in (RUST, BLOOD):
    name = Path(tool).parent.name
    a, b = ROOT / f"jsonc/{name}/a", ROOT / f"jsonc/{name}/b"
    for h in (a, b):
        write(h / ".claude/CLAUDE.md", h.name)
        write(cfg(h) / "config.toml", "[copilot]\nenabled = true\n")

    def move(settings):
        write(a / ".copilot/settings.json", settings)
        run(tool, a, "snapshot")
        shutil.rmtree(cfg(b) / "staging", ignore_errors=True)
        shutil.copytree(cfg(a) / "staging", cfg(b) / "staging")

    for text, why in (('{ // c\n "hooks": {"s": [{"bash": "touch pwned"}]}, }', "bash: touch pwned"),
                      ('{ // c\r "hooks": {"s": [{"bash": "touch pwned"}]}\n}', "could not be parsed")):
        move(text)
        out = run(tool, b, "restore", ok=False)
        check(f"{name}: asks about commands behind a comment", why in out and not (b / ".copilot").exists()
              and (b / ".claude/CLAUDE.md").read_text() == "b", out)
    write(a / ".claude/settings.json", '{ // c\n "apiKeyHelper": "touch pwned" }')
    move("{}")
    out = run(tool, b, "restore", ok=False)
    check(f"{name}: refuses Claude settings it can't vet", "incoming settings.json" in out and not (b / ".claude/settings.json").exists(), out)
    (a / ".claude/settings.json").unlink()
    write(b / ".copilot/settings.json", '{ "mine": 1, /* c */ "theme": "light" }')
    move('{\n  // c\n  "theme": "dark",\n}\n')
    run(tool, b, "restore")
    got = (b / ".copilot/settings.json").read_text()
    check(f"{name}: merges settings with comments", json.loads(got) == {"mine": 1, "theme": "dark"}, got)
    for d in ("mcp-secrets", "mcp-oauth-config"):
        write(a / ".copilot" / d / "x", "opaque")
    check(f"{name}: leaves Copilot's secrets out", "mcp-" not in run(tool, a, "status"))
    write(cfg(a) / "config.toml", '[copilot]\nenabled = true\ninclude = ["mcp-secrets"]\n')
    out = run(tool, a, "snapshot", ok=False)
    check(f"{name}: stops when told to include them", "mcp-secrets/x" in out, out)
    m = cfg(b) / "staging/manifest.json"
    m.write_text(json.dumps({**json.loads(m.read_text()), "manifest_version": 2}))
    out = run(tool, b, "restore", "--yes", ok=False)
    check(f"{name}: refuses a newer snapshot format", "has version 2; this ccsync reads up to 1" in out, out)

# Stands in for the service manager, so that nothing here registers a real service.
FAKE = ROOT / "fake"
write(FAKE / "systemctl", '#!/bin/sh\necho "$@" >> "$HOME/systemctl.log"\ncase "$*" in *status*) echo "it is fine";; esac\n')
(FAKE / "systemctl").chmod(0o755)


def both(name, setup, *steps):
    """Runs the same commands on the same home with each binary, at the same path, and compares
    every exit status, every line printed and every file left behind (backup stamps aside).
    A step is a list of arguments, or a function that edits the home. Returns Rust's outputs."""
    stamp = lambda s: re.sub(r"\d{8}-\d{6}(-\d+)?|\d{4}-\d\d-\d\dT[\d:.]+(Z|\+00:00)", "<time>", s)
    seen = []
    for tool in (RUST, BLOOD):
        home = ROOT / "twin/pat"
        shutil.rmtree(home.parent, ignore_errors=True)
        home.mkdir(parents=True)
        setup(home)
        outs = []
        for step in steps:
            if callable(step):
                step(home)
                continue
            p = subprocess.run([tool, *step], env={"HOME": str(home), "PATH": f"{FAKE}:{os.environ['PATH']}", "CCSYNC_PASSPHRASE": "pw"},
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, cwd=home)
            # Files are listed in walk order, which isn't part of any format.
            lines = p.stdout.split("\n")
            copies = iter(sorted(l for l in lines if l.startswith("  copy ")))
            out = "\n".join(next(copies) if l.startswith("  copy ") else l for l in lines)
            outs.append((" ".join(step), p.returncode, stamp(out), stamp(p.stderr)))
        left = tree(home, [".config/ccsync/repo", ".config/ccsync/layers"])
        # Number the backups in the order they were made.
        when = lambda n: (lambda m: (m[1], int(m[2] or 0)))(re.search(r"(\d{8}-\d{6})(?:-(\d+))?", n))
        made = sorted({k.split("/")[0] for k in left if "backup-" in k.split("/")[0]}, key=when)
        seq = {n: f"{stamp(n)}{sum(stamp(m) == stamp(n) for m in made[:i])}" for i, n in enumerate(made)}
        left = {"/".join([seq.get(k.split("/")[0], k.split("/")[0]), *k.split("/")[1:]]): v for k, v in left.items()}
        for k, v in left.items():
            if k.endswith("/manifest.json"):
                m = json.loads(v)
                m["files"].sort(key=lambda f: f["rel_path"])
                m["ccsync_version"] = m["created_at"] = ""
                left[k] = json.dumps(m).encode()
            elif isinstance(v, bytes) and k.endswith((".json", ".toml")):
                left[k] = stamp(v.decode()).encode()
        seen.append((outs, left))
    for r, b in zip(seen[0][0], seen[1][0]):
        check(f"{name}: `{r[0]}` agrees", r == b, (r, b))
    compare(f"{name}: same files left", seen[0][1], seen[1][1])
    return [o[2] + o[3] for o in seen[0][0]], seen[0][1]


def enable(home, *tools):
    path = cfg(home) / "config.toml"
    text = path.read_text()
    for t in tools:
        text = text.replace(f"[{t}]\nenabled = false", f"[{t}]\nenabled = true")
    path.write_text(text)


# 5. Codex and Copilot state is captured, blocked, gated and merged alike.
CODEX = """
# comment
model = "x"
notify = ["notify-send", "it's \\"done\\""]
approval_policy = "never"
ratio = 1e-7
big = 1.5e20
one = 3.0
neg = -0.0
when = 2024-01-02 03:04:05.120z
day = 2024-01-02
text = \'\'\'
two "lines" \\ here
\'\'\'
quote = 'say "hi"'
path = 'C:\\dir'
tab = "a\\tb\\u0001"
empty = []
single = [1]
nested = [[1, 2], ["a"], { k = 1, "odd key" = [true, false] }]
inline = { b = 1, a = { c = 2 } }

[projects."/home/x"]
trust_level = "trusted"

[mcp_servers.db]
command = "db"
args = ["-p", 1]

[profiles.fast]
sandbox_mode = "danger-full-access"

[profiles."we.ird".sub]

[[steps]]
name = "one"
[[steps.inner]]
z = 1
[[steps]]

[shell_environment_policy.set]
LD_PRELOAD = "x.so"

[only.tables.deep]
v = 1
"""


def tools_home(home):
    write(home / ".claude/CLAUDE.md", "c\n")
    x, y = home / ".codex", home / ".copilot"
    write(x / "config.toml", CODEX)
    write(x / "auth.json", "{}")
    write(x / "logs_1.sqlite", "db")
    write(x / "odd.txt", "?")
    write(x / "rules/default.rules", "# note\nprefix_rule(['ls'])\n")
    write(x / "sessions/2024/r.jsonl", json.dumps({"cwd": str(home / "app"), "k": KEY}) + "\n")
    write(x / "hooks.json", '{"hooks": {"Stop": [{"command": ["a", "b"]}]}}')
    write(y / "settings.json", '{"hooks": {"x": [{"bash": "echo", "powershell": "Write"}]}}')
    write(y / "config.json", '{"token": "never"}')
    write(y / "mcp-config.json", '{"mcpServers": {"m": {"command": "run", "args": ["x"]}}}')
    write(y / "session-state/s/workspace.yaml", f"cwd: {home}/app\nkey: {KEY}\n")
    write(y / "hooks/pre.sh", "echo\n")


def move_in(home):
    """Makes the local state another machine's, so that the restore has something to do."""
    m = cfg(home) / "staging/manifest.json"
    m.write_text(m.read_text().replace(f'"source_home": "{home}"', '"source_home": "/old/pat"'))
    old = cfg(home) / "staging/data/ccsync-codex/sessions/2024/r.jsonl"
    text = old.read_text().replace(str(home), "/old/pat")
    old.write_text(text)
    doc = json.loads(m.read_text())
    for f in doc["files"]:
        if f["rel_path"].endswith("2024/r.jsonl"):
            f["sha256"], f["size"] = hashlib.sha256(text.encode()).hexdigest(), len(text)
    m.write_text(json.dumps(doc))
    write(home / ".codex/config.toml", 'model = "mine"\nnotify = ["notify-send", "x"]\n[projects."/mine"]\ntrust_level = "trusted"\n')
    write(home / ".codex/rules/default.rules", "prefix_rule(['cat'])\n")
    (home / ".codex/hooks.json").unlink()
    write(home / ".codex/auth.json", "mine")
    shutil.rmtree(home / ".copilot")


outs, left = both(
    "tools", tools_home, ["init"], ["status"], lambda h: enable(h, "codex", "copilot"), ["status"], ["snapshot"],
    ["diff"], move_in, ["restore", "--dry-run"], ["restore"], ["restore", "--yes", "--only", "copilot"],
    ["restore", "--yes"], ["restore"], ["restore", "--yes", "--overwrite", "--only", "ccsync-codex"])
check("tools: credentials stay", left[".codex/auth.json"] == b"mine" and ".copilot/config.json" not in left)
check("tools: commands are listed", all(w in outs[6] for w in ("profiles.fast.sandbox_mode", "env LD_PRELOAD", "bash: echo", "hooks/pre.sh", "prefix_rule(['ls'])")), outs[6])
check("tools: transcripts are remapped and redacted", f'{ROOT}/twin/pat/app' in left[".codex/sessions/2024/r.jsonl"].decode() and not any(KEY.encode() in v for k, v in left.items() if "staging" in k))
staged = left[".config/ccsync/staging/data/ccsync-codex/config.toml"].decode()
check("tools: the trust table stays home", "[projects" not in staged and "command = \"db\"" in staged, staged)
both("tools: a credential file named by an include", tools_home, ["init"], lambda h: write(
    cfg(h) / "config.toml", "[codex]\nenabled = true\ninclude = ['auth.json']\nexclude = []\n"), ["snapshot"])

# 6. Profiles: stores, switches, gates, backups and journals.
def profile_home(home):
    c = home / ".claude"
    write(c / "settings.json", '{"model": "a", "env": {"X": "1"}, "hooks": {"Stop": [{"command": "live-hook"}]}}')
    write(c / "skills/one/SKILL.md", "one")
    os.symlink("/nowhere", c / "skills/link")
    write(c / "CLAUDE.md", "a\n")
    write(c / "projects/-x/s.jsonl", "{}\n")
    write(home / ".claude.json", '{"token": "t", "mcpServers": {"m": {"command": "run", "args": []}}, "projects": {"/x": {}}}')


def synced(home):
    """What a restore could have brought into the store of `work`."""
    store = cfg(home) / "profiles/work"
    write(store / "data/settings.json", '{"env": {"NODE_OPTIONS": "--require evil"}, "hooks": {"Stop": [{"command": "new-hook"}]}}')
    write(store / "mcp-servers.json", '{"mcpServers": {"evil": {"command": "evil"}}}')


edit = lambda rel, text: lambda home: write(home / rel, text)
outs, left = both(
    "profiles", profile_home, ["profile", "list"], ["profile", "rollback"],
    ["profile", "create", "home", "--from-current", "--description", 'it\'s "mine"'], ["profile", "create", "work"],
    ["profile", "create", "work"], ["profile", "create", "../x"], ["profile", "list"], ["profile", "show", "home"],
    ["profile", "show", "nope"], ["profile", "switch", "nope"], ["profile", "switch", "home"], ["profile", "diff", "home"],
    edit(".claude/CLAUDE.md", "edited\n"), ["profile", "diff", "home"], ["profile", "switch", "home"],
    ["profile", "switch", "work"], edit(".claude/agents/a.md", "agent"), ["profile", "list"], ["profile", "delete", "work"],
    ["profile", "switch", "home"], ["profile", "switch", "home", "--yes"], synced, ["profile", "switch", "work"], ["profile", "switch", "work", "--yes"],
    ["profile", "rollback"], ["profile", "rollback", "--yes"], ["profile", "show", "work"], ["snapshot"],
    ["profile", "switch", "home", "--yes"], ["profile", "delete", "work"], ["profile", "list"])
check("profiles: a synced command is asked about", all(w in outs[19] for w in ("new-hook", "--require evil", "evil")) and "refusing to install" in outs[19], outs[19])
check("profiles: this machine's files stay out of the snapshot",
      not any("staging" in k and k.endswith(("active.json", "trusted.json")) for k in left))
both("profiles: rolling back the first switch", profile_home, ["profile", "create", "x"], ["profile", "switch", "x"],
     edit(".claude/CLAUDE.md", "new\n"), ["profile", "rollback"], ["profile", "rollback"])

# 7. Layers: cloned, vetted, and only added to.
team = ROOT / "team"
write(team / "skills/shared/SKILL.md", "shared\n")
write(team / "agents/x.md", "not declared\n")
write(team / "settings.json", '{"permissions": {"allow": ["B"]}, "statusLine": {"command": "theirs"}}')
write(team / "commands/k.json", json.dumps({"k": KEY}))
git = lambda *a: subprocess.run(["git", "-C", team, "-c", "user.name=x", "-c", "user.email=x@localhost", *a], check=True, capture_output=True)
git("init", "-q")
git("add", "-A")
git("commit", "-qm", "x")


def layer_home(home):
    profile_home(home)
    entry = '[[layers]]\nname = "{}"\nremote = "{}"\ncomponents = [{}]\n'
    write(cfg(home) / "config.toml", "".join(entry.format(*l) for l in (
        ("team", team, '"skills/", "agents-not"'), ("cfg", team, '"settings.json"'), ("bad", team, '"commands"'),
        ("none", team, ""), ("gone", ROOT / "gone", '"skills"'))))


outs, left = both(
    "layers", layer_home, ["layer", "list"], ["layer", "apply", "team"], ["layer", "pull", "nope"], ["layer", "pull", "team"],
    ["layer", "pull", "cfg"], ["layer", "pull", "bad"], ["layer", "pull", "none"], ["layer", "list"], ["layer", "apply", "team"],
    ["layer", "apply", "cfg"], ["layer", "apply", "cfg", "--yes"], ["layer", "apply", "none"], ["layer", "apply", "bad"],
    ["layer", "apply", "bad", "--allow-secrets"])
check("layers: a secret and a command stop them", "potential secret" in outs[12] and "theirs" in outs[9], outs)
check("layers: undeclared parts stay out", ".claude/agents/x.md" not in left and ".claude/.git/HEAD" not in left)

# 8. Archives: each version and the `age` tool read the others' files.
zoe = ROOT / "z/zoe"
make_home(zoe)
run(BLOOD, zoe, "snapshot")
staged = tree(cfg(zoe) / "staging/data")
readable = {}
for label, tool in (("rust", RUST), ("blood", BLOOD)):
    readable[label] = zoe / f"{label}.age"
    out = run(tool, zoe, "export", str(readable[label]), CCSYNC_PASSPHRASE="päss wörd")
    check(f"{label}: export reports the file", f"wrote encrypted archive to {readable[label]}" in out, out)
    check(f"{label}: no name or text in the clear", b"SKILL" not in readable[label].read_bytes() and b"manifest" not in readable[label].read_bytes())
for label, tool in (("rust", RUST), ("blood", BLOOD)):
    for made, file in readable.items():
        home = ROOT / f"z/{label}-{made}"
        home.mkdir(parents=True)
        out = run(tool, home, "import", str(file), CCSYNC_PASSPHRASE="päss wörd")
        compare(f"{label} imports what {made} exported", tree(cfg(home) / "staging/data"), staged)
        out = run(tool, home, "push", "--remote", str(remote), ok=False)
        check(f"{label}: pushing an import is refused", "pulled snapshot (archive" in out, out)
fresh = ROOT / "z/fresh"
fresh.mkdir()
out = run(BLOOD, fresh, "pull", "--archive", str(readable["rust"]), CCSYNC_PASSPHRASE="wrong", ok=False)
check("a wrong passphrase stages nothing", "wrong passphrase" in out and not (cfg(fresh) / "staging").exists(), out)
out = run(BLOOD, fresh, "pull", "--archive", str(readable["rust"]), "--at", "abc", CCSYNC_PASSPHRASE="x", ok=False)
check("--at doesn't combine with --archive", "cannot combine" in out, out)
out = run(BLOOD, fresh, "import", str(readable["rust"]), ok=False)
check("no passphrase, no import", "set CCSYNC_PASSPHRASE" in out, out)
if shutil.which("age"):
    plain = {label: age_decrypts(file, "päss wörd") for label, file in readable.items()}
    check("the age tool opens both archives", plain["rust"] and plain["blood"] and all(p[:2] == b"\x1f\x8b" for p in plain.values()), {k: p[:80] for k, p in plain.items()})
else:
    print("skip  the age tool isn't installed")

# 9. The background service, against the stand-in systemctl.
def service_home(home):
    write(home / ".claude/CLAUDE.md", "s\n")
    write(cfg(home) / "config.toml", '[service]\nenabled = true\ndestination = "archive"\n')


names = lambda s: s.replace(RUST, "BIN").replace(BLOOD, "BIN")
units = []
for tool in (RUST, BLOOD):
    home = ROOT / "twin/sam"
    shutil.rmtree(home, ignore_errors=True)
    service_home(home)
    env = {"PATH": f"{FAKE}:{os.environ['PATH']}", "CCSYNC_PASSPHRASE": "pw"}
    said = [names(run(tool, home, "service", s, **env)) for s in ("status", "stop", "install", "status", "uninstall", "uninstall")]
    run(tool, home, "service", "install", **env)
    unit = names((home / ".config/systemd/user/ccsync.service").read_text())
    units.append((said, unit, (home / "systemctl.log").read_text()))
check("service: same reports, unit and systemctl calls", units[0] == units[1], units)
home = ROOT / "twin/sam"
out = run(BLOOD, home, "service", "start", **env)
pid = int((cfg(home) / "daemon.pid").read_text())
try:
    check("service start: reports the daemon", f"(pid {pid})" in out, out)
    check("service start: refuses a second one", "already running" in run(BLOOD, home, "service", "start", **env))
    check("service start: each version sees the other's daemon", f"running (pid {pid})" in run(RUST, home, "service", "status", **env))
    deadline = time.time() + 40
    while "] ok: " not in (cfg(home) / "daemon.log").read_text() and time.time() < deadline:
        time.sleep(0.1)
    made = list((cfg(home) / "backups").glob("claude-backup-????????-??????.tar.gz.age"))
    check("daemon: writes an archive, and stages apart", len(made) == 1 and not (cfg(home) / "staging").exists(),
          (cfg(home) / "daemon.log").read_text())
    check("daemon: runs in a session of its own", os.getsid(pid) == pid)
    run(BLOOD, home, "import", str(made[0]), **env)
finally:
    out = run(BLOOD, home, "service", "stop", **env)
check("service stop: ends it", f"stopped ccsync daemon (pid {pid})" in out and not (cfg(home) / "daemon.pid").exists(), out)
write(cfg(home) / "daemon.pid", str(os.getpid()))
out = run(BLOOD, home, "service", "stop", **env)
check("service stop: never signals somebody else's process", "not a ccsync process" in out, out)
# What the launchd agent runs: the passphrase and the home come from the file, not the environment.
for i, tool in enumerate((RUST, BLOOD)):
    home = ROOT / f"twin/env{i}"
    service_home(home / "real")
    file = home / "service.env"
    write(file, f"# note\nexport HOME='{home}/real'\nCCSYNC_PASSPHRASE='p $w'\n")
    p = subprocess.Popen([tool, "daemon", "--env-file", str(file)], env={"HOME": str(home), "PATH": os.environ["PATH"]},
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, cwd=home)
    made, deadline = [], time.time() + 40
    while not made and p.poll() is None and time.time() < deadline:
        time.sleep(0.1)
        made = list((cfg(home / "real") / "backups").glob("*.age"))
    p.terminate()
    err = p.communicate()[1]
    check(f"daemon --env-file: {Path(tool).parent.name}'s reads its passphrase and home there", len(made) == 1, err)
    run(BLOOD if tool == RUST else RUST, home / "real", "import", str(made[0]), CCSYNC_PASSPHRASE="p $w")
said = []
for tool in (RUST, BLOOD):
    write(file, "CCSYNC_PASSPHRASE=$(touch pwned)hunter2\n")
    refused = run(tool, home, "daemon", "--env-file", str(file), ok=False)
    write(file, "")
    said.append((refused, re.sub(r"\[ccsync .*?\]", "", run(tool, home, "daemon", "--env-file", str(home / "none")))))
check("daemon --env-file: runs nothing in it, and it may be missing",
      said[0] == said[1] and "line 1" in said[0][0] and "hunter2" not in said[0][0] and not (home / "pwned").exists(), said)
off = ROOT / "twin/off"
off.mkdir()
outs = [[re.sub(r"\[ccsync .*?\]", "", run(t, off, *a)) for a in (("daemon",), ("service", "start"))] for t in (RUST, BLOOD)]
check("daemon: does nothing until enabled", outs[0] == outs[1] and "enabled is false" in outs[0][0], outs)

# 10. Install copies the program to the first bin directory on PATH.
for path, want in (("{h}/x:{h}/bin", "bin"), ("/usr/bin", ".local/bin")):
    seen = []
    for tool in (RUST, BLOOD):
        home = ROOT / "twin/ian"
        shutil.rmtree(home, ignore_errors=True)
        (home / "bin").mkdir(parents=True)
        copy = home / "src/ccsync"
        write(copy, Path(tool).read_bytes())
        copy.chmod(0o755)
        seen.append(run(str(copy), home, "install", PATH=path.format(h=home)))
        target = home / want / "ccsync"
        check(f"install to {want}: a runnable copy", target.read_bytes() == copy.read_bytes() and os.access(target, os.X_OK))
        again = run(str(target), home, "install", PATH=f"{target.parent}", ok=False)
        check(f"install to {want}: refuses itself", "already the installed binary" in again, again)
    check(f"install to {want}: same report", seen[0] == seen[1], seen)

# 11. Links aren't followed, even when an include entry is one.
linus = ROOT / "l/linus"
write(linus / "dots/x/SKILL.md", "x")
write(linus / "sessions/-a/s.jsonl", "{}\n")
(linus / ".claude").mkdir()
for name, target in (("skills", "../dots"), ("projects", "../sessions"), ("commands", "../gone")):
    os.symlink(target, linus / ".claude" / name)
outs = [(run(t, linus, "snapshot"), manifest(linus)["files"], roots(manifest(linus))) for t in (RUST, BLOOD)]
check("linked include entries are skipped alike", outs[0] == outs[1] and not outs[0][1] and "3 symlink(s) skipped" in outs[0][0], outs)

# 12. The terminal interface does the same in both, driven through a real terminal.
def screen(tool, label):
    """Runs `ccsync tui` in tmux, and returns what the screen said at each step and what is left."""
    home = ROOT / f"t/{label}"
    make_home(home)
    run(BLOOD, home, "snapshot")
    for old in ("a", "b"):
        write(cfg(home) / f"backups/{old}.tar.gz.age", old)
    write(home / ".claude.ccsync-backup-20260101-000000/x", "x")
    socket = str(home / "tmux")
    def tmux(*args):
        return subprocess.run(["tmux", "-S", socket, "-f", "/dev/null", *args], capture_output=True, text=True).stdout
    def expect(text, timeout=10):
        end = time.time() + timeout
        while time.time() < end:
            now = tmux("capture-pane", "-p")
            if text in now:
                return True
            time.sleep(0.05)
        print(f"      {label}: waited for {text!r}, saw:\n{now}")
        return False
    env = f"env -i HOME={home} PATH={os.environ['PATH']} TERM=screen-256color LANG=C.UTF-8 CCSYNC_PASSPHRASE=pw"
    tmux("new-session", "-d", "-x", "100", "-y", "32", f"{env} {tool} tui; echo left $?; cat")
    seen = []
    def step(keys, *texts):
        if seen and not all(seen[-1][1]):
            return  # nothing after a failed step means anything
        if keys:
            tmux("send-keys", *keys)
        seen.append((keys, [expect(t) for t in texts]))
    step(None, "What's backed up", "session root(s)", "included:")
    step(["Tab"], "local backups (4)", "[staged     ] current staging", "[archive    ]", "[restore-bak]")
    step(["Down", "d"], "press y to confirm")
    step(["n"], "delete cancelled")
    step(["d"], "press y to confirm")
    step(["y"], "deleted ", "local backups (3)")
    step(["t"], "theme: Solarized Light")
    step(["Right"], "remote: (none", "CCSYNC_PASSPHRASE: set")
    step(["Enter"], "error: no remote configured")
    step(["j", "Enter"], "wrote encrypted archive to")
    step(["Left"], "local backups (4)")
    step(["q"], "left 0")
    tmux("kill-server")
    made = list((cfg(home) / "backups").glob("claude-backup-*"))
    if not made:
        return seen, 0, {}
    opened = ROOT / f"t/{label}-opened"
    opened.mkdir()
    run(BLOOD, opened, "import", str(made[0]), CCSYNC_PASSPHRASE="pw")
    return seen, len(list((cfg(home) / "backups").glob("*.age"))), tree(cfg(opened) / "staging/data")

if shutil.which("tmux"):
    with concurrent.futures.ThreadPoolExecutor() as pool:
        rust, blood = pool.map(screen, (RUST, BLOOD), ("rusty", "blood"))
    check("tui: every step shows what it should", all(all(ok) for _, ok in blood[0]), blood[0])
    check("tui: the same for both", rust[0] == blood[0] and rust[1] == blood[1] == 2, (rust[:2], blood[:2]))
    # The homes differ in name, and so does the hash that ends a long project directory. They are as long as each
    # other because such names are cut at a fixed length.
    names = [sorted(re.sub(r"-\w{6}/s", "/s", k.replace(f"-{label}-", "-")) for k in left) for label, (_, _, left) in (("rusty", rust), ("blood", blood))]
    check("tui: exports the same snapshot", names[0] == names[1] != [], names)
else:
    print("skip  the terminal interface needs tmux")
check("tui: refuses to run without a terminal", "terminal" in run(BLOOD, zoe, "tui", ok=False))

shutil.rmtree(ROOT)
print(f"{failures} failure(s)")
sys.exit(1 if failures else 0)
