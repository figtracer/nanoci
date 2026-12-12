#!/usr/bin/env python3
"""Benchmark nanoci against Rust build reuse setups when several agents share one machine.

Python 3 standard library only. See docs/benchmarking.md for the method and the reasons
behind each guard. Every sample is one line in OUT/results.jsonl; rerunning the same command
resumes and skips samples that are already recorded as valid.
"""

import argparse
import fcntl
import json
import os
import platform
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time

SETUPS = ["baseline", "shared", "sccache", "nanoci", "nanoci+shared", "nanoci+sccache"]
SCENARIOS = ["s1", "s2", "s3", "s3b", "s4", "s5"]
UNIT = re.compile(rb"^\s*(Compiling|Checking) ", re.M)
# Only the build directory lock means agents waiting on each other's compiles; the package
# cache lock is cargo checking the registry, and counted apart.
LOCK_WAIT = re.compile(rb"Blocking waiting for file lock on build directory")
CACHE_WAIT = re.compile(rb"Blocking waiting for file lock on (shared )?package cache")
REPLAYED = {"hit", "coalesced", "remote-hit", "remote-coalesced", "coalesced-failure"}
SCRUB = ["CARGO_TARGET_DIR", "RUSTC_WRAPPER", "SCCACHE_DIR", "SCCACHE_SERVER_PORT",
         "NANOCI_STORE", "NANOCI_REMOTE", "NANOCI_REPORT", "NANOCI_LEASE_HELD", "NANOCI_QUIET"]
CHILDREN = []


class Invalid(Exception):
    """A sample did not do the work its scenario requires, so its timing means nothing."""


def sh(args, **kw):
    return subprocess.run(args, check=True, capture_output=True, **kw).stdout.decode()


def load():
    return round(os.getloadavg()[0], 2)


def now_ms():
    return int(time.time() * 1000)


class Bench:
    def __init__(self, a):
        self.a = a
        self.out = os.path.abspath(a.out)
        self.work = os.path.join(self.out, "work")
        self.results = os.path.join(self.out, "results.jsonl")
        self.cores = os.cpu_count() or 1
        self.max_load = a.max_load if a.max_load is not None else self.cores * 0.25
        self.done = set()
        if os.path.exists(self.results):
            for line in open(self.results):
                r = json.loads(line)
                if r.get("valid"):
                    self.done.add(r["id"])
        self.sccache_port = None

    # ---------- guards ----------

    def quiet(self):
        """Wait for the machine to be quiet; return the load seen, and whether it was noisy."""
        deadline = time.time() + self.a.load_wait_s
        while load() > self.max_load and time.time() < deadline:
            time.sleep(5)
        seen = load()
        return seen, seen > self.max_load

    def warm_binaries(self):
        # macOS stalls 10-20 s the first time a new process launches a freshly linked binary.
        for argv in (["cargo", "--version"], ["git", "--version"], [self.a.nanoci, "--help"],
                     ["sccache", "--version"]):
            if shutil.which(argv[0]) or os.path.exists(argv[0]):
                subprocess.run(argv, capture_output=True)

    def machine(self):
        def tryout(args):
            try:
                return sh(args).strip()
            except Exception as error:  # noqa: BLE001 - recorded, not fatal
                return f"unavailable: {error}"
        info = {
            "platform": platform.platform(), "machine": platform.machine(), "cores": self.cores,
            "python": platform.python_version(), "cmd": self.a.cmd, "workers": self.a.workers,
            "repo_commit": tryout(["git", "-C", self.a.repo, "rev-parse", "HEAD"]),
            "rustc": tryout(["rustc", "-vV"]), "cargo": tryout(["cargo", "--version"]),
            "sccache": tryout(["sccache", "--version"]),
            "nanoci": tryout(["sh", "-c", f'ls -l "$(command -v {self.a.nanoci})"']),
            "max_load": self.max_load, "started_ms": now_ms(),
        }
        if sys.platform == "darwin":
            info["memory"] = tryout(["sysctl", "-n", "hw.memsize"])
            info["cpu"] = tryout(["sysctl", "-n", "machdep.cpu.brand_string"])
        else:
            info["cpu"] = tryout(["sh", "-c", "grep -m1 'model name' /proc/cpuinfo"])
            info["memory"] = tryout(["sh", "-c", "grep MemTotal /proc/meminfo"])
        with open(os.path.join(self.out, "machine.json"), "w") as f:
            json.dump(info, f, indent=1)

    # ---------- private state ----------

    def fresh(self, path):
        if os.path.exists(path):
            shutil.rmtree(path)
        os.makedirs(path)
        return path

    def clone(self):
        base = os.path.join(self.work, "base")
        if not os.path.exists(base):
            # A local clone: the benchmark never writes to the user's repository.
            subprocess.run(["git", "clone", "-q", "--no-checkout", self.a.repo, base], check=True)
            commit = sh(["git", "-C", self.a.repo, "rev-parse", "HEAD"]).strip()
            subprocess.run(["git", "-C", base, "fetch", "-q", self.a.repo, commit], check=True)
            self.commit = commit
        return base

    def worktree(self, name):
        base = self.clone()
        path = os.path.join(self.work, name)
        if os.path.exists(path):
            subprocess.run(["git", "-C", base, "worktree", "remove", "--force", path],
                           capture_output=True)
            shutil.rmtree(path, ignore_errors=True)
        subprocess.run(["git", "-C", base, "worktree", "prune"], capture_output=True)
        subprocess.run(["git", "-C", base, "worktree", "add", "-q", "--detach", path, self.commit],
                       check=True)
        return path

    def sccache_env(self, cache):
        if self.sccache_port is None:
            with socket.socket() as s:
                s.bind(("127.0.0.1", 0))
                self.sccache_port = s.getsockname()[1]
        return {"RUSTC_WRAPPER": "sccache", "SCCACHE_DIR": cache,
                "SCCACHE_SERVER_PORT": str(self.sccache_port), "SCCACHE_CACHE_SIZE": "50G"}

    def sccache(self, env, *args):
        full = {**self.base_env(), **env}
        return subprocess.run(["sccache", *args], env=full, capture_output=True)

    def sccache_owned(self, env):
        """True if the server on our port uses our cache dir. Never touch a foreign server."""
        out = self.sccache(env, "--show-stats", "--stats-format=json")
        return out.returncode == 0 and env["SCCACHE_DIR"] in out.stdout.decode()

    def sccache_start(self, env):
        self.sccache_stop(env)
        self.sccache(env, "--start-server")
        if not self.sccache_owned(env):
            raise SystemExit(f"sccache port {env['SCCACHE_SERVER_PORT']} is not ours; stopping")

    def sccache_stop(self, env):
        if self.sccache_owned(env):
            self.sccache(env, "--stop-server")

    def sccache_counts(self, env):
        out = self.sccache(env, "--show-stats", "--stats-format=json")
        stats = json.loads(out.stdout or b"{}").get("stats", {})

        def total(name):
            counts = stats.get(name, {}).get("counts", {})
            return sum(counts.values()) if isinstance(counts, dict) else 0
        return {"sccache_hits": total("cache_hits"), "sccache_misses": total("cache_misses")}

    def base_env(self):
        env = {k: v for k, v in os.environ.items() if k not in SCRUB}
        env["CARGO_TERM_COLOR"] = "never"
        return env

    # ---------- setups ----------

    def setup(self, name, state):
        """Environment and command prefix for one setup, using the scenario's private state."""
        env, prefix = {}, []
        if "shared" in name:
            env["CARGO_TARGET_DIR"] = state["shared_target"]
        if "sccache" in name:
            env.update(self.sccache_env(state["sccache"]))
        if name.startswith("nanoci"):
            env["NANOCI_STORE"] = state["store"]
            prefix = [self.a.nanoci, "run", "--runq", "off", "--"]
        return env, prefix

    def state(self, tag):
        root = self.fresh(os.path.join(self.work, f"state-{tag}"))
        return {"shared_target": os.path.join(root, "target"), "sccache": os.path.join(root, "sccache"),
                "store": os.path.join(root, "store")}

    # ---------- running ----------

    def launch(self, dirs, setup, state, logs):
        env_extra, prefix = self.setup(setup, state)
        if "sccache" in setup:
            if not self.sccache_owned(env_extra):
                self.sccache_start(env_extra)
            self.sccache(env_extra, "--zero-stats")
        procs = []
        start = time.monotonic()
        for d, log in zip(dirs, logs):
            env = {**self.base_env(), **env_extra, "NANOCI_REPORT": log + ".report"}
            if os.path.exists(env["NANOCI_REPORT"]):
                os.remove(env["NANOCI_REPORT"])
            p = subprocess.Popen(prefix + ["sh", "-c", self.a.cmd], cwd=d, env=env,
                                 stdout=open(log + ".out", "wb"), stderr=open(log + ".err", "wb"),
                                 start_new_session=True)
            CHILDREN.append(p)
            procs.append((p, time.monotonic()))
        walls = []
        for p, t0 in procs:
            p.wait()
            walls.append(round(time.monotonic() - t0, 3))
            CHILDREN.remove(p)
        total = round(time.monotonic() - start, 3)
        workers = []
        for (p, _), wall, log in zip(procs, walls, logs):
            err = open(log + ".err", "rb").read()
            report = {}
            if os.path.exists(log + ".report"):
                lines = open(log + ".report").read().splitlines()
                report = json.loads(lines[-1]) if lines else {}
            # A nanoci hit replays the original stderr, so its "Checking" lines are not new work.
            replayed = report.get("event") in REPLAYED
            workers.append({"exit": p.returncode, "wall_s": wall,
                            "units": 0 if replayed else len(UNIT.findall(err)),
                            "lock_waits": 0 if replayed else len(LOCK_WAIT.findall(err)),
                            "cache_waits": 0 if replayed else len(CACHE_WAIT.findall(err)),
                            "nanoci": report.get("event"), "report": report or None})
        extra = self.sccache_counts(env_extra) if "sccache" in setup else {}
        return total, workers, extra

    def sample(self, sid, scenario, setup, rep, dirs, state, expect, order):
        if sid in self.done:
            print(f"skip {sid} (recorded)")
            return
        seen, noisy = self.quiet()
        logs = [os.path.join(self.out, "logs", f"{sid}-w{i + 1}") for i in range(len(dirs))]
        os.makedirs(os.path.dirname(logs[0]), exist_ok=True)
        total, workers, extra = self.launch(dirs, setup, state, logs)
        after = load()
        problems = expect(workers)
        if any(w["exit"] != 0 for w in workers):
            problems.append("a worker failed: see " + logs[0] + ".err")
        row = {"id": sid, "scenario": scenario, "setup": setup, "rep": rep, "order": order,
               "total_s": total, "units": sum(w["units"] for w in workers),
               "lock_waits": sum(w["lock_waits"] for w in workers),
               "cache_waits": sum(w["cache_waits"] for w in workers),
               "key_ms": max((w["report"] or {}).get("key_ms", 0) for w in workers),
               "workers": workers,
               "load_before": seen, "load_after": after, "noisy": noisy or after > self.max_load,
               "valid": not problems, "problems": problems, "at_ms": now_ms(), **extra}
        with open(self.results, "a") as f:
            f.write(json.dumps(row) + "\n")
        flag = "" if row["valid"] else "  INVALID: " + "; ".join(problems)
        noise = "  (noisy)" if row["noisy"] else ""
        print(f"{sid:32} {total:8.2f}s units={row['units']:5} waits={row['lock_waits']}{noise}{flag}",
              flush=True)
        if not row["valid"] and not self.a.keep_going:
            raise Invalid(f"{sid}: {'; '.join(problems)}")

    def prime(self, setup, state, tag):
        """Untimed run that fills the setup's caches, as an earlier agent would have."""
        d = self.worktree(f"prime-{tag}")
        log = os.path.join(self.out, "logs", f"prime-{tag}")
        os.makedirs(os.path.dirname(log), exist_ok=True)
        _, workers, _ = self.launch([d], setup, state, [log])
        if workers[0]["exit"] != 0:
            raise Invalid(f"priming {tag} failed: see {log}.err")
        return d

    def edit(self, d, text):
        path = os.path.join(d, self.a.edit_file)
        with open(path, "a") as f:
            f.write(text)

    def revert(self, d):
        subprocess.run(["git", "-C", d, "checkout", "-q", "--", self.a.edit_file], check=True)


# ---------- expectations: a sample that skipped the work its scenario needs is invalid ----------

def expect_cold(workers):
    return [] if sum(w["units"] for w in workers) > 0 or any(w["nanoci"] for w in workers) \
        else ["cold run compiled nothing"]


def expect_nanoci(events):
    def check(workers):
        bad = [w["nanoci"] for w in workers if w["nanoci"] not in events]
        return [f"nanoci events {bad}, expected one of {sorted(events)}"] if bad else []
    return check


def expect_compiled(workers):
    return [] if any(w["units"] > 0 for w in workers) else ["edit did not cause any compile"]


def expect_none(workers):
    return []


def run_all(b):
    a = b.a
    setups = a.setups.split(",")
    scenarios = a.scenarios.split(",")
    nano = lambda setup: setup.startswith("nanoci")  # noqa: E731
    for rep in range(1, a.reps + 1):
        # Rotate the setup order each repetition, so drift (heat, other load) does not favor one.
        order = setups[(rep - 1) % len(setups):] + setups[:(rep - 1) % len(setups)]
        if rep % 2 == 0:
            order.reverse()
        for scenario in scenarios:
            for i, setup in enumerate(order):
                tag = f"{scenario}-{setup.replace('+', '_')}-r{rep}"
                state = b.state(tag)
                try:
                    one(b, scenario, setup, rep, tag, state, i, nano(setup))
                finally:
                    if "sccache" in setup:
                        b.sccache_stop(b.sccache_env(state["sccache"]))
                    shutil.rmtree(os.path.join(b.work, f"state-{tag}"), ignore_errors=True)


def one(b, scenario, setup, rep, tag, state, order, is_nano):
    a = b.a
    sid = tag
    if sid in b.done:
        print(f"skip {sid} (recorded)")
        return
    if scenario == "s1":
        # A fresh worktree with the same content and an empty target, after one agent primed.
        b.prime(setup, state, tag)
        d = b.worktree(f"{tag}-new")
        b.sample(sid, scenario, setup, rep, [d], state,
                 expect_nanoci({"hit"}) if is_nano else expect_none, order)
    elif scenario == "s2":
        d = b.prime(setup, state, tag)
        b.sample(sid, scenario, setup, rep, [d], state,
                 expect_nanoci({"hit"}) if is_nano else expect_none, order)
    elif scenario == "s3":
        # N worktrees with identical content and empty caches start at the same moment.
        dirs = [b.worktree(f"{tag}-w{i + 1}") for i in range(a.workers)]
        check = expect_cold
        if is_nano:
            once = expect_nanoci({"ran", "coalesced", "hit"})
            check = lambda w: once(w) + ([] if sum(x["nanoci"] == "ran" for x in w) == 1  # noqa: E731
                                         else ["expected exactly one nanoci run"])
        b.sample(sid, scenario, setup, rep, dirs, state, check, order)
    elif scenario == "s3b":
        # Warm caches, then N worktrees with the same new edit start together.
        b.prime(setup, state, tag)
        dirs = [b.worktree(f"{tag}-w{i + 1}") for i in range(a.workers)]
        for d in dirs:
            b.edit(d, f"\n// bench edit {tag}\n")
        check = expect_compiled
        if is_nano:
            once = expect_nanoci({"ran", "coalesced", "hit"})
            check = lambda w: once(w) + ([] if sum(x["nanoci"] == "ran" for x in w) == 1  # noqa: E731
                                         else ["expected exactly one nanoci run"])
        b.sample(sid, scenario, setup, rep, dirs, state, check, order)
    elif scenario in ("s4", "s5"):
        # One edit after S1 (s4), then the revert (s5). For nanoci alone the worktree's target
        # is empty, as after an S1 hit.
        b.prime(setup, state, tag)
        d = b.worktree(f"{tag}-new")
        if not is_nano:
            b.launch([d], setup, state, [os.path.join(b.out, "logs", f"{tag}-pre")])
        b.edit(d, f"\n// bench edit {tag}\n")
        s4 = expect_nanoci({"ran"}) if is_nano else expect_compiled
        if scenario == "s4":
            b.sample(sid, scenario, setup, rep, [d], state, s4, order)
        else:
            b.launch([d], setup, state, [os.path.join(b.out, "logs", f"{tag}-edit")])
            b.revert(d)
            b.sample(sid, scenario, setup, rep, [d], state,
                     expect_nanoci({"hit"}) if is_nano else expect_none, order)


def summarize(path):
    rows = [json.loads(line) for line in open(path)]
    valid = [r for r in rows if r["valid"]]
    groups = {}
    for r in valid:
        groups.setdefault((r["scenario"], r["setup"]), []).append(r)
    out = ["| scenario | setup | median s | min-max s | n | noisy | units | build lock waits "
           "| nanoci key ms |", "|---|---|---|---|---|---|---|---|---|"]
    for (scenario, setup), rs in sorted(groups.items(), key=lambda kv: (SCENARIOS.index(kv[0][0]),
                                                                       SETUPS.index(kv[0][1]))):
        t = [r["total_s"] for r in rs]
        out.append(f"| {scenario} | {setup} | {statistics.median(t):.2f} | {min(t):.2f}-{max(t):.2f} "
                   f"| {len(rs)} | {sum(r['noisy'] for r in rs)} "
                   f"| {statistics.median(r['units'] for r in rs):g} "
                   f"| {statistics.median(r['lock_waits'] for r in rs):g} "
                   f"| {statistics.median(r.get('key_ms', 0) for r in rs):g} |")
    bad = [r for r in rows if not r["valid"]]
    if bad:
        out.append(f"\n{len(bad)} invalid samples, excluded: " +
                   ", ".join(f"{r['id']} ({'; '.join(r['problems'])})" for r in bad))
    return "\n".join(out)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--repo", required=True, help="repository to benchmark; it is cloned, never written")
    p.add_argument("--cmd", required=True, help="workload, run with sh -c in each worktree")
    p.add_argument("--out", required=True, help="output dir; rerun with the same dir to resume")
    p.add_argument("--edit-file", default="src/lib.rs", help="file the edit scenarios append to")
    p.add_argument("--scenarios", default=",".join(SCENARIOS))
    p.add_argument("--setups", default=",".join(SETUPS))
    p.add_argument("--reps", type=int, default=3)
    p.add_argument("--workers", type=int, default=4)
    p.add_argument("--nanoci", default="nanoci")
    p.add_argument("--max-load", type=float, default=None,
                   help="load above which a sample waits, then is marked noisy (default cores/4)")
    p.add_argument("--load-wait-s", type=int, default=300)
    p.add_argument("--keep-going", action="store_true", help="record invalid samples and continue")
    p.add_argument("--summary", action="store_true", help="only print the table for --out")
    p.add_argument("--smoke", action="store_true",
                   help="1 rep, 2 workers, all scenarios: checks the harness, not performance")
    a = p.parse_args()
    if a.smoke:
        a.reps, a.workers = 1, 2
    out = os.path.abspath(a.out)
    os.makedirs(out, exist_ok=True)
    if a.summary:
        print(summarize(os.path.join(out, "results.jsonl")))
        return
    for name in a.setups.split(","):
        if name not in SETUPS:
            p.error(f"unknown setup {name}")
    for name in a.scenarios.split(","):
        if name not in SCENARIOS:
            p.error(f"unknown scenario {name}")
    # One harness per output dir: a second copy (a resumed agent, a stray relaunch) refuses.
    lock = open(os.path.join(out, ".lock"), "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"another harness is running on {out}")

    def stop(signum, _frame):
        for child in list(CHILDREN):
            try:
                os.killpg(child.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        sys.exit(128 + signum)
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    b = Bench(a)
    b.machine()
    b.warm_binaries()
    try:
        run_all(b)
    except Invalid as error:
        print(f"stopped: {error}", file=sys.stderr)
        sys.exit(2)
    finally:
        shutil.rmtree(b.work, ignore_errors=True)
    print(summarize(b.results))
    with open(os.path.join(out, "DONE"), "w") as f:
        f.write(f"{now_ms()}\n")


if __name__ == "__main__":
    main()
