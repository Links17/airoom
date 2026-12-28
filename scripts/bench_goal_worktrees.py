#!/usr/bin/env python3
"""Git-worktree half of a LayerFS vs Git feasibility measurement.

Synthetic temp repo only. JSON on stdout. Python 3.9+ stdlib. No shell, no
downloads, no LayerFS commands, no writes outside the run temp dir.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import plistlib
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

FIXTURE = {"version": 2, "name": "airoom-git-half", "rust_edition": "2021", "node": "stdlib-only", "asset": "icon.bin-v1"}


def run(cmd, cwd, env=None, timeout=180):
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(cmd, cwd=str(cwd), env=env, capture_output=True,
                              timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"cmd": cmd, "code": 124 if isinstance(error, subprocess.TimeoutExpired) else 127,
                "seconds": round(time.perf_counter() - t0, 6), "stdout": "", "stderr": str(error)[-400:]}
    return {"cmd": cmd, "code": proc.returncode, "seconds": round(time.perf_counter() - t0, 6),
            "stdout": proc.stdout.decode("utf-8", "replace")[-400:],
            "stderr": proc.stderr.decode("utf-8", "replace")[-400:]}


def git(repo, *args, env=None):
    return run(("git",) + args, repo, env=env, timeout=60)


def tree_size(path):
    total = 0
    for dirpath, _dirs, names in os.walk(path, followlinks=False):
        for name in names:
            fp = Path(dirpath) / name
            try:
                if not fp.is_symlink():
                    total += fp.stat().st_size
            except OSError:
                pass
    return total


def child_rss():
    try:
        import resource
        rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
        return rss if platform.system() == "Darwin" else rss * 1024
    except Exception:
        return None


def cpu_and_fs(tmp):
    system, cpu, fs = platform.system(), platform.processor() or None, None
    if system == "Linux":
        try:
            for line in Path("/proc/cpuinfo").read_text(errors="replace").splitlines():
                if line.lower().startswith("model name"):
                    cpu = line.split(":", 1)[1].strip()
                    break
            real, best, blen = os.path.realpath(tmp), None, -1
            for line in Path("/proc/mounts").read_text(errors="replace").splitlines():
                parts = line.split()
                if len(parts) < 3:
                    continue
                mnt, fst = parts[1].replace("\\040", " "), parts[2]
                if real == mnt or real.startswith(mnt.rstrip("/") + "/"):
                    if len(mnt) > blen:
                        best, blen = fst, len(mnt)
            fs = best
        except OSError:
            pass
    elif system == "Darwin":
        brand = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True, timeout=5)
        if brand.returncode == 0 and brand.stdout.strip():
            cpu = brand.stdout.strip()
        try:
            rows = subprocess.check_output(["df", "-P", tmp], text=True, timeout=5).splitlines()
            device = rows[-1].split()[0]
            info = subprocess.check_output(["/usr/sbin/diskutil", "info", "-plist", device],
                                           stderr=subprocess.DEVNULL, timeout=5)
            fs = plistlib.loads(info).get("FilesystemType")
        except (OSError, ValueError, subprocess.SubprocessError, IndexError, plistlib.InvalidFileException):
            fs = None
    return cpu, fs


def host_info(tmp):
    usage, system, mem = shutil.disk_usage(tmp), platform.system(), {"total": None, "available": None}
    try:
        if system == "Linux":
            info = {}
            for line in Path("/proc/meminfo").read_text().splitlines():
                key, val = line.split(":", 1)
                info[key] = int(val.strip().split()[0]) * 1024
            mem = {"total": info.get("MemTotal"), "available": info.get("MemAvailable")}
        elif system == "Darwin":
            total = subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True, timeout=5)
            if total.returncode == 0:
                mem["total"] = int(total.stdout.strip())
    except (OSError, ValueError):
        pass
    cpu, fs = cpu_and_fs(tmp)
    return {"os": system, "release": platform.release(), "machine": platform.machine(), "cpu": cpu,
            "cpu_count": os.cpu_count(), "python": platform.python_version(), "filesystem": fs,
            "disk_free_bytes": usage.free, "memory": mem}


def toolchain():
    found = {}
    for name, args in (("git", ["git", "--version"]), ("rustc", ["rustc", "--version"]),
                       ("cargo", ["cargo", "--version"]), ("node", ["node", "--version"])):
        path = shutil.which(name)
        if not path:
            found[name] = {"present": False, "version": None}
            continue
        result = run(args, Path.cwd(), timeout=15)
        found[name] = {"present": result["code"] == 0,
                       "version": (result["stdout"] or result["stderr"]).strip()}
    return found


def rust_source(value):
    return ('fn main() {\n    println!("' + value + '");\n'
            '    println!("{}", env!("CARGO_MANIFEST_DIR"));\n}\n')


def write_fixture(root: Path):
    for rel in ("src", "mobile", "assets"):
        (root / rel).mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n\n[[bin]]\nname = "fixture"\npath = "src/main.rs"\n')
    (root / "Cargo.lock").write_text('version = 3\n\n[[package]]\nname = "fixture"\nversion = "0.1.0"\n')
    (root / "src" / "main.rs").write_text(rust_source("fixture-ok"))
    (root / "package.json").write_text('{"name":"fixture","private":true,"version":"0.0.0"}\n')
    (root / "check.js").write_text(
        "const fs=require('fs');const p=require('path');\n"
        "const s=fs.readFileSync(p.join(__dirname,'assets','marker.txt'),'utf8').trim();\n"
        "if(s!=='marker-v1'){console.error('bad marker');process.exit(1);} console.log('node-ok');\n")
    (root / "assets" / "marker.txt").write_text("marker-v1\n")
    (root / "mobile" / "icon.bin").write_bytes(b"\x89AIROOMICON\n")
    (root / "mobile" / "probe.py").write_text(
        "import hashlib, os, sys\nfrom pathlib import Path\n"
        "root=Path(__file__).resolve().parent.parent\n"
        "icon=(root/'mobile'/'icon.bin').read_bytes()\n"
        "if hashlib.sha256(icon).hexdigest()!=hashlib.sha256(b'\\x89AIROOMICON\\n').hexdigest(): sys.exit(2)\n"
        "if not (root/'mobile'/'icon.link').is_symlink(): sys.exit(3)\n"
        "if not os.access(root/'mobile'/'run.sh', os.X_OK): sys.exit(4)\n"
        "print('mobile-ok')\n")
    link = root / "mobile" / "icon.link"
    link.symlink_to("icon.bin")
    script = root / "mobile" / "run.sh"
    script.write_text("#!/bin/sh\necho mobile-run\n")
    script.chmod(0o755)
    (root / ".gitignore").write_text("target/\n.cache/\n")


def init_repo(root: Path, env):
    # Produce the same commit in separate, otherwise equivalent fixture runs.
    env = dict(env, GIT_AUTHOR_DATE="2024-01-01T00:00:00Z", GIT_COMMITTER_DATE="2024-01-01T00:00:00Z")
    created = git(root, "init", "-b", "main", env=env)
    if created["code"] != 0:
        created = git(root, "init", env=env)
        if created["code"] != 0:
            raise RuntimeError(created["stderr"])
        git(root, "symbolic-ref", "HEAD", "refs/heads/main", env=env)
    git(root, "config", "user.email", "bench@example.invalid", env=env)
    git(root, "config", "user.name", "bench", env=env)
    added, committed = git(root, "add", "-A", env=env), git(root, "commit", "-m", "fixture", env=env)
    rev = git(root, "rev-parse", "HEAD", env=env)
    if added["code"] or committed["code"] or rev["code"]:
        raise RuntimeError(committed["stderr"] or rev["stderr"] or added["stderr"])
    return rev["stdout"].strip()


def base_env(cache: Path):
    env = os.environ.copy()
    for key in list(env):
        if key.startswith(("GIT_", "CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_BUILD_")):
            env.pop(key, None)
    for key in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER",
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "CARGO_TARGET_DIR", "RUSTC", "RUSTFLAGS",
                "CARGO_ENCODED_RUSTFLAGS", "CARGO_INCREMENTAL", "NODE_OPTIONS"):
        env.pop(key, None)
    env.update({"GIT_TERMINAL_PROMPT": "0", "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": os.devnull, "CARGO_NET_OFFLINE": "true",
                "CARGO_HOME": str(cache / "cargo-home"), "CARGO_BUILD_JOBS": "1"})
    return env


def verified_build(work: Path, env, expected):
    build = run(["cargo", "build", "--locked", "--offline", "--quiet"], work, env=env)
    if build["code"]:
        return build
    target = Path(env.get("CARGO_TARGET_DIR", work / "target"))
    result = run([str(target / "debug" / "fixture")], work, env=env, timeout=15)
    if result["code"]:
        return result
    # The second line is compiled into the binary. A reused target built
    # under a different checkout cannot pass merely by returning zero.
    lines = result["stdout"].splitlines()
    if len(lines) != 2 or lines[0] != expected:
        return {"code": 1, "stderr": "unexpected Rust output"}
    if not Path(lines[1]).is_absolute() or Path(lines[1]).resolve() != work.resolve():
        return {"code": 1, "stderr": "stale Rust manifest directory"}
    return {"code": 0, "stderr": "", "output": expected}


def run_checks(work: Path, env):
    steps, skipped = [], []
    missing = [name for name in ("node", "cargo", "rustc") if not shutil.which(name)]
    for name in missing:
        skipped.append(name)
        steps.append({"cmd": [name], "code": 127, "seconds": 0.0, "stdout": "", "stderr": f"{name} not found"})
    if shutil.which("node"):
        steps.append(run(["node", "check.js"], work, env=env, timeout=30))
    steps.append(run([sys.executable, "mobile/probe.py"], work, env=env, timeout=30))
    if shutil.which("cargo"):
        steps.append(verified_build(work, env, "fixture-ok"))
    for step in steps:
        cmd = step.get("cmd", [])
        if step["code"] == 0 and len(cmd) > 1 and cmd[1] in ("check.js", "mobile/probe.py"):
            expected = "node-ok" if cmd[1] == "check.js" else "mobile-ok"
            if step["stdout"].strip() != expected:
                step.update(code=1, stderr="unexpected fixture output: " + cmd[1])
    failed = [s for s in steps if s["code"] != 0]
    return {"ok": not failed, "skipped": skipped, "errors": [s["stderr"] for s in failed]}


def sample_once(base: Path, mode: str, cache: Path):
    work = base.parent / f"wt-{mode}-{time.time_ns()}-{threading.get_ident()}"
    env = base_env(cache)
    if mode == "cache":
        target = cache / "cargo-target"
        target.mkdir(parents=True, exist_ok=True)
        env["CARGO_TARGET_DIR"] = str(target)
    metrics = {}
    t0 = time.perf_counter()
    added = git(base, "worktree", "add", "--detach", str(work), "HEAD", env=env)
    metrics["add_s"] = added["seconds"]
    if added["code"] != 0 or not work.is_dir():
        return {"valid": False, "phase": "worktree-add", "error": added["stderr"], "metrics": metrics}
    stale = [rel for rel in ("check.js", "src/main.rs", "mobile/probe.py") if str(base) in (work / rel).read_text(errors="replace")]
    before = tree_size(work)
    t_check = time.perf_counter()
    checks = run_checks(work, env)
    metrics["first_check_s"] = round(time.perf_counter() - t_check, 6)
    metrics["time_to_result_s"] = round(time.perf_counter() - t0, 6)
    inc_code = None
    if shutil.which("cargo"):
        (work / "src" / "main.rs").write_text(rust_source("fixture-ok-2"))
        t_inc = time.perf_counter()
        inc = verified_build(work, env, "fixture-ok-2")
        if inc["code"]:
            checks["errors"].append(inc["stderr"])
        metrics["incremental_build_s"] = round(time.perf_counter() - t_inc, 6)
        inc_code = inc["code"]
    t_cp = time.perf_counter()
    staged = git(work, "add", "-A", env=env)
    checkpoint = git(work, "commit", "-m", "checkpoint", env=env)
    metrics["checkpoint_s"] = round(time.perf_counter() - t_cp, 6)
    (work / "dirty.txt").write_text("dirty\n")
    (work / "src" / "main.rs").write_text('fn main() {\n    println!("dirty");\n}\n')
    t_rec = time.perf_counter()
    # Save the uncommitted tracked and untracked files without a shared
    # stash ref. Restore the dirty tree, then recover the last checkpoint.
    saved = git(work, "add", "-A", env=env)
    dirty = git(work, "write-tree", env=env)
    restore = git(work, "read-tree", "--reset", "-u", "HEAD", env=env)
    clean = not (work / "dirty.txt").exists() and (work / "src" / "main.rs").read_text() == rust_source("fixture-ok-2")
    replay = git(work, "read-tree", "--reset", "-u", dirty["stdout"].strip(), env=env)
    dirty_ok = (clean and not any(x["code"] for x in (saved, dirty, restore, replay))
                and (work / "dirty.txt").is_file() and (work / "dirty.txt").read_text() == "dirty\n"
                and (work / "src" / "main.rs").read_text() == 'fn main() {\n    println!("dirty");\n}\n')
    checkout = git(work, "read-tree", "--reset", "-u", "HEAD", env=env)
    metrics["recovery_s"] = round(time.perf_counter() - t_rec, 6)
    recovered = (dirty_ok and checkout["code"] == 0 and not (work / "dirty.txt").exists()
                 and (work / "src" / "main.rs").read_text() == rust_source("fixture-ok-2"))
    marker_ok = (base / "assets" / "marker.txt").read_text() == "marker-v1\n"
    link_path = work / "mobile" / "icon.link"
    symlink_ok = link_path.is_symlink() and os.readlink(link_path) == "icon.bin"
    exe_ok = os.access(work / "mobile" / "run.sh", os.X_OK)
    delta = tree_size(work) - before
    t_rm = time.perf_counter()
    removed = git(base, "worktree", "remove", "--force", str(work), env=env)
    metrics["cleanup_s"] = round(time.perf_counter() - t_rm, 6)
    metrics["total_s"] = round(time.perf_counter() - t0, 6)
    valid = (staged["code"] == checkpoint["code"] == removed["code"] == 0 and checks["ok"] and inc_code == 0
             and recovered and marker_ok and symlink_ok and exe_ok and not stale)
    return {"valid": valid, "metrics": metrics, "skipped": checks["skipped"], "errors": checks["errors"],
            "symlink_ok": symlink_ok, "executable_ok": exe_ok, "stale_absolute_paths": stale,
            "dirty_recovered": recovered, "dirty_replayed": dirty_ok,
            "outputs_verified": checks["ok"] and inc_code == 0, "base_marker_ok": marker_ok, "disk_delta_bytes": delta,
            "incremental_code": inc_code, "checkpoint_code": checkpoint["code"], "cleanup_code": removed["code"],
            "child_rss_bytes": child_rss()}


def quantile(xs, q):
    if not xs:
        return None
    ys = sorted(xs)
    return ys[min(len(ys) - 1, max(0, int(round(q * (len(ys) - 1)))))]


def summarize(rows):
    keys = ("add_s", "first_check_s", "time_to_result_s", "incremental_build_s", "checkpoint_s", "recovery_s", "cleanup_s", "total_s")
    valid = [r for r in rows if r.get("valid")]
    summary = {}
    for key in keys:
        xs = [r["metrics"][key] for r in valid if key in r.get("metrics", {})]
        summary[key] = {"n": len(xs), "median": statistics.median(xs) if xs else None,
                        "p95": quantile(xs, 0.95), "max": max(xs) if xs else None}
    return {"runs": len(rows), "valid": len(valid), "summary": summary, "raw": rows}


def resources_allow(n, host):
    mem = (host.get("memory") or {}).get("available")
    need_disk, need_mem = n * 80 * 1024 * 1024, n * 128 * 1024 * 1024
    disk_ok = host["disk_free_bytes"] >= need_disk + 256 * 1024 * 1024
    mem_ok = mem >= need_mem if mem is not None else n == 1
    return disk_ok and mem_ok, {"need_disk_bytes": need_disk, "need_mem_bytes": need_mem,
                                "disk_ok": disk_ok, "mem_ok": mem_ok, "mem_known": mem is not None}


def break_even(clean, cold, warm):
    if clean is None or cold is None or warm is None or clean <= warm:
        return None
    return max(1, math.ceil((cold - warm) / (clean - warm)))


WATCH = r"""
const fs = require("fs");
const [left, right] = process.argv.slice(1);
const target = "marker.txt";
const file = root => require("path").join(root, target);
const token = require("crypto").randomBytes(16).toString("hex");
const read = root => fs.readFileSync(file(root), "utf8");
if (read(left) !== "marker-v1\n" || read(right) !== "marker-v1\n") process.exit(2);
const roots = [left,right];
const timeout = setTimeout(() => process.exit(3), 5000);
// Register both watchers before starting either write. A truncate event
// may arrive before the bytes, so validate the files after both promises.
const events = roots.map(root => new Promise((resolve, reject) => {
  const watcher = fs.watch(root, (_, name) => {
    if (name != null && name !== target) return;
    watcher.close();
    resolve();
  });
  watcher.on("error", reject);
}));
const writes = roots.map((root,i) => fs.promises.writeFile(file(root), token+i));
Promise.all([...events, ...writes]).then(() => {
  if (!roots.every((root, i) => read(root) === token+i)) process.exit(5);
  clearTimeout(timeout);
  console.log("watch-ok");
}).catch(() => process.exit(4));
"""


def watch_edits(base, a, b, env):
    result = run(["node", "-e", WATCH, str(a / "assets"), str(b / "assets")],
                 base, env=env, timeout=10)
    return result["code"] == 0 and result["stdout"].strip() == "watch-ok"


def isolate(base: Path, env):
    a, b = base.parent / "iso-a", base.parent / "iso-b"
    ra, rb = git(base, "worktree", "add", "--detach", str(a), "HEAD", env=env), git(base, "worktree", "add", "--detach", str(b), "HEAD", env=env)
    if ra["code"] or rb["code"]:
        return {"ok": False, "error": (ra["stderr"] or rb["stderr"])}
    (a / "only-a.txt").write_text("a\n")
    (a / "assets" / "marker.txt").write_text("changed-in-a\n")
    same = (b / "assets" / "marker.txt").read_text() == "marker-v1\n" and (base / "assets" / "marker.txt").read_text() == "marker-v1\n"
    leaked = (b / "only-a.txt").exists() or (base / "only-a.txt").exists()
    (a / "assets" / "marker.txt").write_text("marker-v1\n")
    watched = watch_edits(base, a, b, env)
    same = same and (base / "assets" / "marker.txt").read_text() == "marker-v1\n"
    removals = [git(base, "worktree", "remove", "--force", str(root), env=env) for root in (a, b)]
    cleaned = all(row["code"] == 0 for row in removals)
    return {"ok": same and not leaked and watched and cleaned, "peers_unchanged": same,
            "leaked": leaked, "independent_watch_events": watched, "cleanup_ok": cleaned}


def concurrency(base, cache, levels, cap, host):
    reports, stop = [], False
    for n in levels:
        if stop:
            reports.append({"requested": n, "kind": "simulated_admission", "ran": False, "reason": "stopped_after_earlier_level"})
            continue
        allowed, detail = resources_allow(n, host)
        if n > cap or not allowed:
            reports.append({"requested": n, "kind": "simulated_admission", "ran": False,
                            "reason": "concurrency_cap" if n > cap else "resource_gate", **detail})
            continue
        t0 = time.perf_counter()
        if n == 1:
            rows = [sample_once(base, "clean", cache)]
        else:
            with ThreadPoolExecutor(max_workers=n) as pool:
                rows = [fut.result() for fut in [pool.submit(sample_once, base, "clean", cache) for _ in range(n)]]
        passed = sum(1 for row in rows if row.get("valid"))
        reports.append({"requested": n, "kind": "measured", "ran": True, "parallel": n > 1,
                        "seconds": round(time.perf_counter() - t0, 6), "valid": passed, "of": n, "results": summarize(rows), **detail})
        if passed != n:
            stop = True
    return reports


def emit(payload):
    json.dump(payload, sys.stdout, indent=2)
    sys.stdout.write("\n")


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="bench_goal_worktrees.py",
        description="Measure clean vs cache-aware Git worktrees on a synthetic Rust/Node/mobile fixture. "
                    "Git half only: LayerFS is never invoked. Default concurrency is 1.")
    parser.add_argument("--samples", type=int, default=3, help="repeats per mode after one cold prime (1..30, default 3)")
    parser.add_argument("--concurrency", type=int, default=1, help="max worktrees run at once (1..50, default 1)")
    parser.add_argument("--levels", default="1,10,25,50", help="admission levels to consider (default 1,10,25,50)")
    args = parser.parse_args(argv)
    if not 1 <= args.samples <= 30:
        parser.error("--samples must be between 1 and 30")
    if not 1 <= args.concurrency <= 50:
        parser.error("--concurrency must be between 1 and 50")
    try:
        levels = [int(part) for part in args.levels.split(",") if part.strip()]
    except ValueError:
        parser.error("--levels must be comma-separated integers")
    if not levels or any(n < 1 or n > 50 for n in levels):
        parser.error("--levels entries must be in 1..50")
    tools = toolchain()
    parent = Path(tempfile.mkdtemp(prefix="airoom-git-wt-"))
    host = host_info(str(parent))
    if not tools["git"]["present"]:
        shutil.rmtree(parent, ignore_errors=True)
        emit({"ok": False, "error": "git-missing", "layerfs_measured": False, "host": host, "toolchain": tools,
              "unsupported": [{"case": "git", "reason": "git not on PATH"}]})
        return 2
    cache = parent / "cache"
    cache.mkdir()
    env = base_env(cache)
    try:
        base = parent / "base"
        base.mkdir()
        t_prep = time.perf_counter()
        allowed, limits = resources_allow(1, host)
        if not allowed or host["os"] not in ("Darwin", "Linux"):
            emit({"ok": False, "layerfs_measured": False, "host": host, "limits": limits,
                  "unsupported": [{"case": "baseline", "reason": "host or resource gate"}]})
            return 2
        try:
            write_fixture(base)
        except OSError as error:
            emit({"ok": False, "layerfs_measured": False, "host": host,
                  "unsupported": [{"case": "fixture", "reason": error.strerror}]})
            return 2
        sha = init_repo(base, env)
        prep_s = round(time.perf_counter() - t_prep, 6)
        t_ref = time.perf_counter()
        cloned = run(["git", "clone", "--local", "--quiet", str(base), str(parent / "base-refresh")], parent, env=env, timeout=60)
        refresh_s = round(time.perf_counter() - t_ref, 6)
        primes, modes = {}, {}
        for mode in ("clean", "cache"):
            primes[mode] = sample_once(base, mode, cache)
            modes[mode] = summarize([sample_once(base, mode, cache) for _ in range(args.samples)])
        iso = isolate(base, env)
        conc = concurrency(base, cache, levels, args.concurrency, host)
        end_sha = git(base, "rev-parse", "HEAD", env=env)["stdout"].strip()
        clean_m = modes["clean"]["summary"]["total_s"]["median"]
        warm_m = modes["cache"]["summary"]["total_s"]["median"]
        cold_m = primes["cache"].get("metrics", {}).get("total_s") if primes["cache"].get("valid") else None
        blockers = []
        if end_sha != sha:
            blockers.append("base HEAD moved")
        if cloned["code"] != 0:
            blockers.append("base refresh clone failed")
        if not iso.get("ok"):
            blockers.append("cross-workspace isolation failed")
        for mode, row in primes.items():
            if not row.get("valid"):
                blockers.append(f"cold prime failed: {mode}")
        for report in conc:
            if report.get("kind") == "measured" and report.get("valid") != report.get("of"):
                blockers.append(f"measured concurrency failed: {report.get('requested')}")
        for mode, blob in modes.items():
            if blob["valid"] != blob["runs"]:
                blockers.append(f"{mode}: invalid sample")
            for row in blob["raw"] + [primes[mode]]:
                if row.get("stale_absolute_paths"):
                    blockers.append(f"{mode}: stale absolute path")
                if row.get("symlink_ok") is False:
                    blockers.append(f"{mode}: symlink not preserved")
                if row.get("executable_ok") is False:
                    blockers.append(f"{mode}: executable bit not preserved")
                if row.get("dirty_recovered") is False:
                    blockers.append(f"{mode}: dirty recovery failed")
        unsupported = [
            {"case": "layerfs", "reason": "not measured; no LayerFS command is invented or run"},
            {"case": "interrupted_mount", "reason": "git worktree has no mount step; not treated as a pass"},
            {"case": "second_os", "reason": "this process records only " + (host["os"] or "unknown")},
        ]
        for missing in ("node", "cargo", "rustc"):
            if not tools[missing]["present"]:
                unsupported.append({"case": missing, "reason": "not on PATH; no download attempted"})
        payload = {
            "experiment": "links17-airoom-git-worktree-half", "ok": not blockers, "layerfs_measured": False,
            "defaults_changed": False, "fixture": FIXTURE, "source_sha": sha, "source_sha_unchanged": end_sha == sha,
            "lock_sha256": hashlib.sha256((base / "Cargo.lock").read_bytes()).hexdigest(),
            "concurrency_cap": args.concurrency, "cargo_jobs": 1,
            "cache_policy": {"clean": "cargo target inside each worktree",
                             "cache": "shared CARGO_TARGET_DIR in the run temp dir",
                             "cargo_home": "redirected into the run temp dir", "network": "none; cargo --offline"},
            "host": host, "toolchain": tools, "samples": args.samples, "prepare_base_s": prep_s,
            "refresh_prepared_base_s": refresh_s, "refresh_ok": cloned["code"] == 0,
            "prime_cold": primes,
            "modes": modes, "isolation": iso, "concurrency": conc, "shared_cache_bytes": tree_size(cache),
            "child_rss_bytes": child_rss(), "unsupported": unsupported,
            "adoption": {"host": host["os"], "workload": "synthetic-rust-node-mobile", "decision": "no-adoption-change",
                         "git_fallback": "keep Git worktrees; this run does not change defaults",
                         "break_even_reuse_count_cache_vs_clean": None if blockers else break_even(clean_m, cold_m, warm_m),
                         "correctness_blockers": sorted(set(blockers)),
                         "note": "Break-even is cache-aware Git versus clean Git only. LayerFS was not measured."},
            "limitations": [
                "Child RSS is process-wide ru_maxrss (Linux KiB converted to bytes; macOS bytes), not a cgroup peak.",
                "macOS available memory is not read, so concurrency above 1 stays a simulated admission there.",
                "disk_delta_bytes omits the shared cargo cache; see shared_cache_bytes.",
                "kind=simulated_admission rows were not executed. Failed checks are excluded from medians.",
            ],
        }
        emit(payload)
        return 0 if payload["ok"] else 1
    finally:
        shutil.rmtree(parent, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
