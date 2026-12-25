#!/usr/bin/env python3
"""Break things while the load runs, and sample every container meanwhile.

    python3 docker/soak/chaos.py                 # every step, one after another
    python3 docker/soak/chaos.py --steps kill-worker-pg,pause-pg --gap 40
    python3 docker/soak/chaos.py --steps none    # samples only

Runs on the host, because it needs Docker and no container should have its
socket. Start it next to the driver: it waits for the driver's load phase
and stops with it. Each step's start and end go to `chaos.json`, the samples
to `samples.json`, both in the `soak-results` volume. The driver reads the
first to judge the requests, `finalize.py` reads both.

It only touches containers of the compose project (`SOAK_PROJECT`).
Standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

PROJECT = os.environ.get("SOAK_PROJECT", "rustango-soak")
PG = ["single-pg", "saas-pg"]
MY = ["single-my", "saas-my"]
EVERY = ["single-pg", "single-my", "single-sq", "saas-pg", "saas-my", "saas-sq"]


def sh(args, timeout=60, stdin=None):
    try:
        return subprocess.run(args, capture_output=True, text=True, timeout=timeout, input=stdin)
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(args, 124, "", "timed out")


def box(service):
    return f"{PROJECT}-{service}-1"


def docker(verb, *services, extra=(), timeout=90):
    """`docker <verb>` on services of this project; raises when it fails."""
    r = sh(["docker", verb, *extra, *map(box, services)], timeout)
    if r.returncode != 0:
        raise RuntimeError(f"docker {verb} {' '.join(services)}: {r.stderr.strip()[:200]}")


def wait_healthy(service, seconds=90):
    """Until Docker calls the container healthy; the image's check needs an
    answer from the web server."""
    deadline = time.time() + seconds
    while time.time() < deadline:
        r = sh(["docker", "inspect", "-f", "{{.State.Health.Status}}", box(service)], 10)
        if r.stdout.strip() == "healthy":
            return
        time.sleep(0.5)
    raise RuntimeError(f"{service} not healthy after {seconds}s")


# ---------------------------------------------------------------- steps


def kill_and_start(*services, away=5):
    docker("kill", *services)
    time.sleep(away)
    docker("start", *services)


def paused(service, seconds):
    docker("pause", service)
    try:
        time.sleep(seconds)
    finally:
        docker("unpause", service)


def crash_web(service):
    docker("kill", service)
    docker("start", service)
    wait_healthy(service)


def roll(*services):
    """One after the other, each back before the next goes."""
    for s in services:
        docker("stop", s, extra=("-t", "45"))
        docker("start", s)
        wait_healthy(s)


def restart(service):
    docker("restart", service, extra=("-t", "5"))
    wait_healthy(service)


# id -> (kind, instances it touches, action). `analysis.bad_in_step` says what
# each kind excuses.
STEPS = {
    "kill-worker-pg": ("none", PG, lambda: kill_and_start("worker-single-pg", "worker-saas-pg")),
    "kill-worker-my": ("none", MY, lambda: kill_and_start("worker-single-my", "worker-saas-my")),
    "crash-web-pg": ("gone", ["single-pg"], lambda: crash_web("web-single-pg")),
    "crash-web-saas-my": ("gone", ["saas-my"], lambda: crash_web("web-saas-my")),
    "rolling-saas-pg": ("rolling", ["saas-pg"], lambda: roll("web-saas-pg", "web-saas-pg-b")),
    "rolling-single-my": ("rolling", ["single-my"],
                          lambda: roll("web-single-my", "web-single-my-b")),
    "pause-pg": ("outage", PG, lambda: paused("pg", 15)),
    "pause-my": ("outage", MY, lambda: paused("my", 15)),
    "pause-registry-my": ("outage", ["saas-my"], lambda: paused("registry-my", 15)),
    "restart-pg": ("outage", PG, lambda: restart("pg")),
    "restart-redis": ("outage", EVERY, lambda: restart("redis")),
}


# --------------------------------------------------------------- volume


def driver_box():
    """The running driver's container, or None."""
    r = sh(["docker", "ps", "-q", "--filter", f"label=com.docker.compose.project={PROJECT}",
            "--filter", "label=com.docker.compose.service=driver"], 15)
    return r.stdout.split()[0] if r.stdout.split() else None


def read_result(name):
    d = driver_box()
    r = sh(["docker", "exec", d, "cat", f"/results/{name}"], 15) if d else None
    try:
        return json.loads(r.stdout) if r and r.returncode == 0 else None
    except ValueError:
        return None


def write_result(name, value):
    """Through a file beside it, so a reader never sees half of one."""
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, name)
        with open(path, "w") as fh:
            json.dump(value, fh)
        d = driver_box()
        if d:
            with open(path) as fh:
                sh(["docker", "exec", "-i", d, "sh", "-c",
                    f"cat > /results/{name}.part && mv /results/{name}.part /results/{name}"],
                   30, fh.read())
            return
        # The driver is done: the volume outlives it.
        sh(["docker", "run", "--rm", "--entrypoint", "cp", "-v", f"{PROJECT}_soak-results:/results",
            "-v", f"{tmp}:/in:ro", "rustango-soak/driver:latest", f"/in/{name}",
            f"/results/{name}"], 60)


# ------------------------------------------------------------- sampling


# Resident memory and open files of the app itself, which is PID 1.
PROBE = "grep VmRSS /proc/1/status; ls /proc/1/fd | wc -l"


def app_boxes():
    """[(service, container, start time, address)] of the running apps."""
    r = sh(["docker", "ps", "-q", "--filter", f"label=com.docker.compose.project={PROJECT}"], 15)
    if not r.stdout.split():
        return []
    fmt = ('{{index .Config.Labels "com.docker.compose.service"}}\t{{.Name}}\t{{.State.StartedAt}}'
           '\t{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}')
    r = sh(["docker", "inspect", "-f", fmt, *r.stdout.split()], 15)
    rows = [ln.split("\t") for ln in r.stdout.splitlines()]
    return [row for row in rows if len(row) == 4 and re.match(r"(web|worker)-", row[0])]


def probe(row):
    service, name, started, address = row
    r = sh(["docker", "exec", name.lstrip("/"), "sh", "-c", PROBE], 10)
    m = re.search(r"VmRSS:\s+(\d+) kB\s+(\d+)", r.stdout)
    if not m:
        return None
    return service, started, address, int(m[1]) // 1024, int(m[2])


def connections():
    """{client address: open connections} over both servers; {} while one is away."""
    out = {}
    pg = sh(["docker", "exec", box("pg"), "psql", "-U", "rustango", "-d", "commerce", "-Atc",
             "select host(client_addr), count(*) from pg_stat_activity "
             "where client_addr is not null group by 1"], 6)
    for ln in pg.stdout.splitlines():
        addr, _, n = ln.partition("|")
        out[addr] = out.get(addr, 0) + int(n)
    my = sh(["docker", "exec", box("my"), "sh", "-c",
             'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -N -e "select '
             "substring_index(host, ':', 1), count(*) from information_schema.processlist "
             'where host like \'%:%\' group by 1"'], 6)
    for ln in my.stdout.splitlines():
        addr, _, n = ln.partition("\t")
        if n.isdigit():
            out[addr] = out.get(addr, 0) + int(n)
    return out if pg.returncode == 0 and my.returncode == 0 else None


class Sampler(threading.Thread):
    """Every few seconds: memory, open files and connections of each app."""

    def __init__(self, every):
        super().__init__(daemon=True)
        self.every = every
        self.rows = []
        self.stop = threading.Event()

    def run(self):
        with ThreadPoolExecutor(4) as pool:
            while not self.stop.is_set():
                began = time.time()
                boxes = app_boxes()
                conns = connections()
                for got in pool.map(probe, boxes):
                    if got:
                        service, life, address, mb, files = got
                        self.rows.append({
                            "t": round(began, 1), "service": service, "life": life,
                            "mb": mb, "files": files,
                            "connections": None if conns is None else conns.get(address, 0)})
                self.stop.wait(max(0.5, self.every - (time.time() - began)))


# ----------------------------------------------------------------- main


def wait_phase(want, seconds):
    deadline = time.time() + seconds
    while time.time() < deadline:
        phase = read_result("phase.json")
        if phase and phase.get("phase") in want:
            return phase["phase"]
        time.sleep(2)
    return None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    ap.add_argument("--steps", default=",".join(STEPS), help="comma-separated, or `none`")
    ap.add_argument("--gap", type=int, default=75, help="seconds between two steps")
    ap.add_argument("--every", type=float, default=5, help="seconds between two samples")
    ap.add_argument("--wait", type=int, default=2400, help="seconds to wait for the load phase")
    args = ap.parse_args()
    steps = [] if args.steps == "none" else args.steps.split(",")
    unknown = [s for s in steps if s not in STEPS]
    if unknown:
        ap.error(f"unknown steps {unknown}; have {list(STEPS)}")

    print("waiting for the driver's load phase")
    if not wait_phase({"load", "chaos"}, args.wait):
        print("the driver never reached its load phase")
        return 2
    sampler = Sampler(args.every)
    sampler.start()
    events, failed = [], False
    # The driver runs its calm checks first, then says `chaos`.
    ready = bool(steps) and wait_phase({"chaos", "drain"}, 900) == "chaos"
    if steps and not ready:
        print("the driver never opened its chaos phase")
        failed = True
    for step in steps if ready else []:
        kind, instances, action = STEPS[step]
        event = {"id": step, "kind": kind, "instances": instances,
                 "start": time.time(), "end": None, "ok": False, "detail": ""}
        events.append(event)
        write_result("chaos.json", {"done": False, "events": events})
        print(f"{time.strftime('%H:%M:%S')} start {step}", flush=True)
        try:
            action()
            event["ok"] = True
        except Exception as e:  # noqa: BLE001 — the report names it
            event["detail"], failed = str(e), True
        event["end"] = time.time()
        write_result("chaos.json", {"done": False, "events": events})
        print(f"{time.strftime('%H:%M:%S')} end   {step} "
              f"{event['end'] - event['start']:.1f}s {event['detail']}", flush=True)
        time.sleep(args.gap)
    write_result("chaos.json", {"done": True, "events": events})

    # Sample on through the rest of the load.
    while driver_box() and (read_result("phase.json") or {}).get("phase") != "drain":
        time.sleep(3)
    sampler.stop.set()
    sampler.join(30)
    write_result("samples.json", sampler.rows)
    print(f"{len(events)} steps, {len(sampler.rows)} samples")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
