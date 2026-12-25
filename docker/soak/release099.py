"""Checks for what 0.62.0 to 0.99.0 added and fixed that needs a fleet.

`calm_checks` run inside the load, before chaos.py breaks anything:
tenant workers on a small budget, and tenants made and purged beside busy
ones. `judge_*` run after it, over what the load recorded: outages, the job
ledger, schedules, telemetry. The arithmetic is in analysis.py.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import time

import analysis
from driver import (APEX, OP_COOKIE, OPERATOR, REPORT, RESULTS, RUN_ID, TENANTS,
                    check_supervisor_retires, console_login, guarded, page_csrf,
                    set_cookie_value, tenant_host, verdict)

WORKERS = "tenant workers"
LIFECYCLE = "tenant lifecycle"
CHAOS = "chaos"
ROLLING = "rolling restart"
LEDGER = "job ledger"
SCHEDULES = "schedules"
TELEMETRY = "telemetry"


# ------------------------------------------------------------- the phases


def set_phase(phase):
    """Tell chaos.py how far the run is."""
    path = os.path.join(RESULTS, "phase.json")
    with open(path + ".part", "w") as fh:
        json.dump({"phase": phase, "at": time.time(), "run_id": RUN_ID}, fh)
    os.replace(path + ".part", path)


def forget_last_run():
    """An older run's steps must not excuse this run's errors."""
    for name in ("phase.json", "chaos.json", "samples.json"):
        try:
            os.remove(os.path.join(RESULTS, name))
        except FileNotFoundError:
            pass


def chaos():
    try:
        with open(os.path.join(RESULTS, "chaos.json")) as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return {"done": False, "events": []}


# ------------------------------------------------------------ job helpers


async def soak(client, base, host, path, body=None):
    """One `/_soak` call; raises on anything but a 2xx."""
    headers = {"Host": host} if host else None
    url = f"{base}/_soak/{path}"
    r = await (client.get(url, headers=headers) if body is None
               else client.post(url, headers=headers, json=body))
    r.raise_for_status()
    return r.json() if r.content else None


async def queue_slow(client, base, host, count, millis, queue=None):
    got = await soak(client, base, host, "jobs/slow",
                     {"count": count, "millis": millis, "queue": queue})
    return got["ids"]


async def wait_ok(client, base, host, ids, seconds):
    """The last run of each job once all ended well, or what there is."""
    deadline = time.time() + seconds
    while True:
        runs = await soak(client, base, host, "jobs/runs", {"ids": ids})
        done = [r for r in runs.values() if r["outcome"] == "ok"]
        if len(done) == len(ids) or time.time() > deadline:
            return runs
        await asyncio.sleep(0.5)


def waits(runs):
    """Seconds each run stood in the queue."""
    return [(r["started_ms"] - r["due_ms"]) / 1000 for r in runs.values() if r["due_ms"]]


# --------------------------------------------------- tenant workers, calm


# `check_supervisor_retires` switches this one off, so the load leaves it out.
VICTIM = TENANTS - 2


async def check_no_tenant_starves(client, name, base):
    """One tenant queues far more than the budget of 4 workers can take;
    every other tenant's one job must still start soon."""
    hog = await queue_slow(client, base, tenant_host(8), 60, 1000)
    others = [i for i in range(1, TENANTS + 1) if i not in (8, VICTIM)]
    ids = {}
    for i in others:
        ids[i] = await queue_slow(client, base, tenant_host(i), 1, 50)
    got = {i: await wait_ok(client, base, tenant_host(i), ids[i], 45) for i in others}
    late = {f"t{i:02d}": [round(w, 1) for w in waits(got[i])] or "never ran" for i in others
            if not got[i] or max(waits(got[i]), default=99) > 15}
    seen = sorted(w for r in got.values() for w in waits(r))
    REPORT.add("a busy tenant starves no other", WORKERS, "FAIL" if late else "PASS",
               f"waited over 15 s or never ran: {late}" if late else
               f"{len(others)} tenants beside {len(hog)} jobs of one: waited "
               f"p50 {analysis.median(seen):.1f}s, max {seen[-1]:.1f}s", name)
    runs = await wait_ok(client, base, tenant_host(8), hog, 120)
    left = len(hog) - sum(r["outcome"] == "ok" for r in runs.values())
    REPORT.add("the busy tenant's own jobs finish too", WORKERS, verdict(left == 0),
               f"{left} of {len(hog)} unfinished after 120 s" if left else "", name)


async def check_free_queue(client, name, base):
    """A tenant's `bulk` queue is full; a job for its other queue starts at
    once, not at the next idle look (5 s)."""
    host, seen = tenant_host(9), []
    for _ in range(5):
        await queue_slow(client, base, host, 2, 6000, "bulk")
        await asyncio.sleep(1)
        ids = await queue_slow(client, base, host, 1, 10)
        seen += waits(await wait_ok(client, base, host, ids, 20)) or [99.0]
    mid = analysis.median(seen)
    REPORT.add("a full queue holds up no free one", WORKERS, verdict(mid <= 2.0),
               f"waited {[round(w, 2) for w in seen]} s, median {mid:.2f} s (limit 2 s)", name)


# ------------------------------------------------- tenants come and go


class Console:
    """A signed-in operator on one process of an instance."""

    def __init__(self, client, base, session, token):
        self.client, self.base = client, base
        self.headers = {"Host": APEX, "Origin": f"http://{APEX}",
                        "Cookie": f"rustango_csrf={token}; {OP_COOKIE}={session}"}
        self.token = token

    @classmethod
    async def sign_in(cls, client, base):
        # The login limit per address may be used up by the checks before.
        for _ in range(4):
            r, session, token = await console_login(client, base, *OPERATOR)
            if r.status_code != 429:
                break
            await asyncio.sleep(min(int(r.headers.get("retry-after", 30)), 90) + 1)
        if not session:
            raise RuntimeError(f"operator sign-in answered {r.status_code}")
        return cls(client, base, session, token)

    async def get(self, path):
        return await self.client.get(f"{self.base}{path}", headers=self.headers)

    async def post(self, path, form):
        return await self.client.post(f"{self.base}{path}", headers=self.headers, timeout=120,
                                      data={**form, "_csrf": self.token})

    async def new_form(self):
        """The one-time token of a fresh New tenant page; notes where data can go."""
        page = await self.get("/orgs/new")
        m = re.search(r'name="form_token"\s+value="([^"]+)"', page.text)
        if not m:
            raise RuntimeError(f"New tenant page: {page.status_code}, no form token")
        # A database on the saved server; Postgres saves none and takes a schema.
        servers = re.search(r'<select id="server".*?</select>', page.text, re.S)
        server = re.search(r'<option value="([^"]+)"', servers[0]) if servers else None
        self.storage = ({"storage_mode": "database", "database_source": "server",
                         "server": server[1]} if server else {"storage_mode": "schema"})
        self.token = page_csrf(page) or set_cookie_value(page, "rustango_csrf") or self.token
        return m[1]

    async def create(self, form_token, name):
        """Send the form with a name and where the data goes; the run's id, or why not."""
        r = await self.post("/orgs/new", {**self.storage, "form_token": form_token,
                                         "display_name": name})
        m = re.search(r"provision/(\d+)", r.headers.get("location", ""))
        if r.status_code != 303 or not m:
            alert = re.search(r'alert-error[^>]*>([^<]+)', r.text)
            raise RuntimeError(f"create answered {r.status_code}: "
                               f"{alert[1].strip()[:200] if alert else r.text[:120]}")
        return m[1]

    async def finish(self, run, seconds=120):
        """The slug of a run that succeeded."""
        deadline = time.time() + seconds
        while True:
            page = await self.get(f"/orgs/provision/{run}")
            state = re.search(r'data-state="(\w+)"', page.text)
            slug = re.search(r"<h1>[^<]*<code>([^<]+)</code>", page.text)
            if state and slug and state[1] == "succeeded":
                return slug[1]
            if not state or state[1] == "failed" or time.time() > deadline:
                why = re.search(r'alert-error[^>]*>([^<]+)', page.text)
                raise RuntimeError(f"run {run} is {state[1] if state else page.status_code}: "
                                   f"{why[1].strip()[:200] if why else ''}")
            await asyncio.sleep(1)

    async def purge(self, slug):
        r = await self.post(f"/orgs/{slug}/purge", {"confirm": slug, "purge_database": "on"})
        m = re.search(r"provision/(\d+)", r.headers.get("location", ""))
        if not m:
            raise RuntimeError(f"purge answered {r.status_code} "
                               f"-> {r.headers.get('location', '')[:200]}")
        await self.finish(m[1])


async def rows_after_seed(client, bases, slug):
    """Seed four promotions in a new tenant through each process in turn;
    its row count after each. A tenant with another's rows, or a process
    with an old pool, counts wrong."""
    host = {"Host": f"{slug}.{APEX}"}
    out = []
    for base in bases:
        # A process may not know the new tenant yet: it looks every 2 s.
        for _ in range(20):
            r = await client.post(f"{base}/_soak/scopes/seed", headers=host)
            if r.status_code != 404:
                break
            await asyncio.sleep(2)
        out.append(r.json()["all_total"] if r.status_code == 200 else f"HTTP {r.status_code}")
    return out


async def gone_on(client, base, slug, seconds=30):
    for _ in range(seconds):
        r = await client.get(f"{base}/_soak/info", headers={"Host": f"{slug}.{APEX}"})
        if r.status_code == 404:
            return True
        await asyncio.sleep(1)
    return False


async def check_lifecycle(client, name, bases):
    """Tenants made from a name, twice at once, purged and made again, while
    the other tenants are under load (their requests judge the rest)."""
    base = bases[0]
    want = [4 * (i + 1) for i in range(len(bases))]
    made = []
    try:
        op = await Console.sign_in(client, base)
        title = f"Soak {name} {RUN_ID[-6:]}"

        # One page, sent twice at once: a double click.
        page = await op.new_form()
        runs = await asyncio.gather(op.create(page, title), op.create(page, title))
        first = await op.finish(runs[0])
        made.append(first)
        REPORT.add("a double click makes one tenant", LIFECYCLE, verdict(runs[0] == runs[1]),
                   f"runs {runs}, slug {first}", name)

        # Two pages with one name, sent at once: two tenants, two slugs.
        pages = [await op.new_form(), await op.new_form()]
        runs = await asyncio.gather(*(op.create(p, title + " twin") for p in pages),
                                    return_exceptions=True)
        refused = [str(r) for r in runs if isinstance(r, Exception)]
        twins = [await op.finish(r) for r in runs if not isinstance(r, Exception)]
        made += twins
        REPORT.add("one name sent twice at once makes two tenants", LIFECYCLE,
                   verdict(len(set(twins)) == 2), "; ".join([f"{twins}", *refused])[:300], name)

        counts = {s: await rows_after_seed(client, bases, s) for s in [first, *twins]}
        bad = {s: c for s, c in counts.items() if c != want}
        REPORT.add("a new tenant is up on every process and sees only its rows", LIFECYCLE,
                   "FAIL" if bad else "PASS",
                   f"want {want}, got {bad}" if bad else f"{len(counts)} tenants, {want} rows",
                   name)

        await op.purge(first)
        made.remove(first)
        away = [await gone_on(client, b, first) for b in bases]
        REPORT.add("a purged tenant is gone on every process", LIFECYCLE, verdict(all(away)),
                   f"404 on each of {len(bases)}: {away}", name)

        again = await op.finish(await op.create(await op.new_form(), title))
        made.append(again)
        got = await rows_after_seed(client, bases, again)
        REPORT.add("a purged tenant made again starts empty on every process", LIFECYCLE,
                   verdict(again == first and got == want),
                   f"slug {first} -> {again}, rows {got}, want {want}", name)
    finally:
        left = []
        for slug in made:
            try:
                await op.purge(slug)
            except Exception as e:  # noqa: BLE001 — reported below
                left.append(f"{slug}: {e}"[:200])
        if made:
            REPORT.add("the new tenants purge under load", LIFECYCLE, "FAIL" if left else "PASS",
                       f"{left}" if left else f"{len(made)} purged", name)


async def calm_checks(client, live_saas, peers):
    """All of them for each instance; instances side by side."""
    async def one(name, base):
        await guarded(check_no_tenant_starves, client, name, base, name=name)
        await guarded(check_free_queue, client, name, base, name=name)
        await guarded(check_lifecycle, client, name, peers.get(name, [base]), name=name)
        await guarded(check_supervisor_retires, client, name, base, name=name)
    await asyncio.gather(*(one(n, b) for n, b in live_saas.items()))


async def slow_job_loop(client, name, base, hosts, clock, out):
    """Always a few four-second jobs under way, so a killed worker holds some.
    Every job with an id must end well."""
    n = 0
    while time.time() < clock.until - 10:
        host = hosts[n % len(hosts)]
        n += 1
        try:
            out.setdefault((name, host), []).extend(
                await queue_slow(client, base, host, 2, 4000))
        except Exception:  # noqa: BLE001 — an outage; without an id there is no promise
            pass
        await asyncio.sleep(5)


# ------------------------------------------------------- after the load


def judge_steps(load, events):
    """One row per chaos step: what it broke, and how soon it was over."""
    if not events:
        for tag in (CHAOS, ROLLING):
            REPORT.add("steps of chaos.py", tag, "NOT-COVERED", "chaos.py did not run")
        return
    _, inside = analysis.split_errors(load.errors, events)
    for ev in events:
        tag = ROLLING if ev["kind"] == "rolling" else CHAOS
        live = [n for n in ev["instances"] if n in load.good]
        if not live:
            REPORT.add(ev["id"], tag, "NOT-COVERED", "no load on its instances")
            continue
        met = inside.get(ev["id"], [])
        bad = analysis.bad_in_step(ev, met)
        back = analysis.recovery_secs({**ev, "instances": live}, load.good)
        slow = {n: s for n, s in back.items() if s is None or s > analysis.GRACE}
        took = f"{ev['end'] - ev['start']:.0f} s"
        why = []
        if not ev["ok"]:
            why.append(f"the step failed: {ev['detail']}")
        if bad:
            why.append(f"not excused: {analysis.by_status(bad)}")
        if slow:
            why.append(f"no good answer within {analysis.GRACE:.0f} s after it: {slow}")
        REPORT.add(ev["id"], tag, "FAIL" if why else "PASS",
                   "; ".join(why) or f"{took}, {len(met)} errors {analysis.by_status(met)}, "
                   f"good answers again after {back} s", ",".join(live))


def history_rests(events, name):
    """When `name` may write no history: its table was out of reach, and the
    minute after."""
    return [(e["start"], (e["end"] or time.time()) + 90) for e in events
            if e["kind"] == "outage" and name in e["instances"]]


def unended(ids, runs, rests):
    """The jobs without a good end. No row at all is right for a job queued
    while the history rested; an id ends in that time, in microseconds."""
    def rested(job):
        at = int(job.split("-")[1]) / 1e6
        return job not in runs and any(a - 10 <= at <= b for a, b in rests)
    return [j for j in ids if runs.get(j, {}).get("outcome") != "ok" and not rested(j)]


async def judge_ledger(client, live, load, slow, events, since):
    """Every job a 202 promised ran, none is stuck, and the dead table, the
    attempts and the history agree."""
    for name, base in live.items():
        hosts = sorted({h for n, h in [*load.confirmed, *slow] if n == name}, key=str)
        hosts = hosts or [None]
        bad, orders, slow_n, lost, dead_n, unseen = [], 0, 0, 0, 0, 0
        for host in hosts:
            who = host.split(".")[0] if host else "all"
            ids = load.confirmed.get((name, host), [])
            orders += len(ids)
            # A lost worker's jobs come back after 45 s, and its sweep a minute later.
            for _ in range(36):
                book = await soak(client, base, host, f"jobs/ledger?since={int(since)}")
                if not book["running"] and not book["waiting"]:
                    break
                await asyncio.sleep(5)
            lost += book["lost_runs"]
            if book["waiting"]:
                bad.append(f"{who}: {book['waiting']} still waiting")
            stuck = [j for j in book["running"] if j["locked_secs"] > 60]
            if stuck:
                bad.append(f"{who}: stuck in running {stuck[:3]}")
            dead = book["dead"]
            dead_n += sum(map(len, dead.values()))
            for i in range(0, len(ids), 500):
                got = await soak(client, base, host, "jobs/verify", {"orders": ids[i:i + 500]})
                for key in ("unconfirmed", "uncaptured", "captured_but_must_fail"):
                    if got[key]:
                        bad.append(f"{who}: {len(got[key])} {key}, e.g. {got[key][:3]}")
                if got["foreign"]:
                    bad.append(f"{who}: {got['foreign']} rows of another tenant")
                for job, must in got["must_die"].items():
                    alive = set(must) - set(dead.get(job, []))
                    if alive:
                        bad.append(f"{who}: {len(alive)} {job} neither ran nor died")
            for job in ("commerce:payment_capture", "commerce:fatal_probe"):
                known = [o for o in dead.get(job, []) if o]
                if len(known) != len(set(known)):
                    bad.append(f"{who}: a {job} died twice")
            rests = history_rests(events, name)
            odd = [u for u in book["unbalanced"] if u["runs"] > u["attempts"]
                   or not any(a <= u["failed_at"] <= b for a, b in rests)]
            if odd and book["history_complete"]:
                bad.append(f"{who}: attempts and history differ on {len(odd)}: {odd[:2]}")
            mine = slow.get((name, host), [])
            slow_n += len(mine)
            for i in range(0, len(mine), 500):
                part = mine[i:i + 500]
                runs = await soak(client, base, host, "jobs/runs", {"ids": part})
                gone = unended(part, runs, rests)
                unseen += sum(j not in runs for j in part) - sum(j not in runs for j in gone)
                if gone:
                    bad.append(f"{who}: {len(gone)} slow jobs did not end well: {gone[:3]}")
        if not orders:
            REPORT.add("every promised job ran, once in the books", LEDGER, "NOT-COVERED",
                       "no order was confirmed", name)
        else:
            REPORT.add("every promised job ran, once in the books", LEDGER,
                       "FAIL" if bad else "PASS",
                       "; ".join(bad[:6]) if bad else
                       f"{orders} orders and {slow_n} slow jobs over {len(hosts)} queues, "
                       f"{dead_n} dead as planned, {lost} runs lost with their worker, "
                       f"{unseen} without a history row in an outage", name)
        kills = [e for e in events if e["id"].startswith("kill-worker") and name in e["instances"]]
        if kills:
            REPORT.add("a killed worker's running jobs are taken over", LEDGER,
                       "PASS" if lost and not bad else "NOT-COVERED" if not lost else "FAIL",
                       f"{lost} lost runs in the history" if lost else
                       "the kill met no running job", name)


async def judge_schedules(client, live_single, events, since):
    """One start for each minute, however many processes carry the clock."""
    for name, base in live_single.items():
        got = await soak(client, base, None, "schedules")
        # A kill at the clock's own moment costs the reclaim time plus a sweep.
        excused = [(e["start"] - 60, (e["end"] or time.time()) + 150) for e in events
                   if name in e["instances"] and e["kind"] != "rolling"]
        until = time.time() - 60
        twice, missed, n = analysis.slot_problems(
            got["slots"], got["every_secs"], since, until, excused)
        if n < 3:
            REPORT.add("a schedule starts once per slot", SCHEDULES, "FAIL",
                       f"{n} starts in {until - since:.0f} s, one a minute expected", name)
            continue
        started = [s["job"] for s in got["slots"]
                   if s["started"] and since <= s["due"] <= until]
        runs = await soak(client, base, None, "jobs/runs", {"ids": started[-500:]})
        idle = unended(started[-500:], runs, history_rests(events, name))
        why = [f"{label}: {rows[:5]}" for label, rows in
               (("started twice", twice), ("missed", missed), ("never ran", idle)) if rows]
        REPORT.add("a schedule starts once per slot", SCHEDULES, "FAIL" if why else "PASS",
                   "; ".join(why) or f"{n} minutes, one start each", name)


def judge_telemetry(load, events):
    """The process with a collector that never answers, beside its twin."""
    name = "saas-pg"
    mine = [e for e in events if name in e["instances"]]
    seen = {0: [], 1: []}
    for (n, peer, _), rows in load.latency.items():
        if n == name:
            seen[peer] += [ms for start, ms in rows
                           if not any(analysis.overlaps(e, start, start + ms / 1000)
                                      for e in mine)]
    off, on = analysis.percentiles(seen[0]), analysis.percentiles(seen[1])
    if min(off["n"], on["n"]) < 500:
        REPORT.add("a dead collector slows no request", TELEMETRY, "NOT-COVERED",
                   f"too few requests: {off['n']} without, {on['n']} with", name)
        return
    slow = [p for p in ("p50", "p95") if on[p] > off[p] * 1.5 + 20]
    REPORT.add("a dead collector slows no request", TELEMETRY, "FAIL" if slow else "PASS",
               f"without {off}, with {on} ms", name)
