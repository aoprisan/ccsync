#!/usr/bin/env python3
"""Runs the Blood and Rust ccsync binaries on the same scratch homes and compares results.

    cargo build && (cd blood && blood build ccsync.main -o ./ccsync)
    python3 blood/tests/parity.py target/debug/ccsync blood/ccsync

Everything happens in a temporary directory; no real ~/.claude is read.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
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

# 5. Another tool's state in a Rust snapshot is skipped, never mistaken for Claude Code's.
cody = ROOT / "t/cody"
write(cody / ".claude/CLAUDE.md", "c\n")
write(cody / ".codex/config.toml", 'model = "x"\n')
run(RUST, cody, "init")
text = (cfg(cody) / "config.toml").read_text()
write(cfg(cody) / "config.toml", text.replace("[codex]\nenabled = false", "[codex]\nenabled = true"))
run(RUST, cody, "snapshot")
out = run(BLOOD, cody, "restore", "--yes")
check("codex state is skipped with a warning", "skipped ccsync-codex/" in out and not (cody / ".claude/ccsync-codex").exists(), out)
out = run(BLOOD, cody, "backup", "--remote", str(remote), ok=False)
check("a snapshot that would drop codex state is refused", "[codex]" in out, out)

# 6. Links aren't followed, even when an include entry is one.
linus = ROOT / "l/linus"
write(linus / "dots/x/SKILL.md", "x")
write(linus / "sessions/-a/s.jsonl", "{}\n")
(linus / ".claude").mkdir()
for name, target in (("skills", "../dots"), ("projects", "../sessions"), ("commands", "../gone")):
    os.symlink(target, linus / ".claude" / name)
outs = [(run(t, linus, "snapshot"), manifest(linus)["files"], roots(manifest(linus))) for t in (RUST, BLOOD)]
check("linked include entries are skipped alike", outs[0] == outs[1] and not outs[0][1] and "3 symlink(s) skipped" in outs[0][0], outs)

shutil.rmtree(ROOT)
print(f"{failures} failure(s)")
sys.exit(1 if failures else 0)
