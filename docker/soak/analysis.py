"""The arithmetic behind the load, chaos and growth verdicts.

Pure functions over recorded data, so `test_analysis.py` can prove each one
fails on bad numbers without a fleet. Used by driver.py (load, outages) and
finalize.py (growth). Standard library only.
"""

from __future__ import annotations

import math
from collections import Counter, defaultdict

# How long after an outage a request may still meet it.
GRACE = 15.0
# What a client may see while its database, registry or cache is away.
OUTAGE_STATUSES = {"503", "504"}


def percentile(sorted_values, p):
    """Nearest rank; None without values."""
    if not sorted_values:
        return None
    return sorted_values[max(0, math.ceil(p / 100 * len(sorted_values)) - 1)]


def percentiles(values):
    s = sorted(values)
    return {"n": len(s), **{f"p{p}": round(percentile(s, p), 1) for p in (50, 95, 99) if s}}


def overlaps(event, start, end, grace=GRACE):
    """Whether a request from `start` to `end` met the event or its grace."""
    stop = event.get("end") or float("inf")
    return start <= stop + grace and end >= event["start"]


def split_errors(errors, events, grace=GRACE):
    """Errors no chaos step explains, and per step the ones it does.

    `errors` are `(instance, group, status, start, end)`; a step explains an
    error only on an instance it touches.
    """
    outside, inside = [], defaultdict(list)
    for e in errors:
        instance, _, _, start, end = e
        hit = next((ev for ev in events
                    if instance in ev["instances"] and overlaps(ev, start, end, grace)), None)
        if hit is None:
            outside.append(e)
        else:
            inside[hit["id"]].append(e)
    return outside, inside


def bad_in_step(event, errors):
    """The errors a step does not excuse.

    `outage`: the database, registry or cache is away; 503 or 504, or a
    client that gave up waiting. `gone`: the only web process is away, so
    refused and cut connections too. `rolling`: one of two processes is
    always up, so nothing. `none`: only workers are touched, so nothing.
    """
    kind = event["kind"]
    allowed = set()
    if kind in ("outage", "gone"):
        allowed = OUTAGE_STATUSES | {"timeout"}
    if kind == "gone":
        allowed |= {"connect", "cut"}
    return [e for e in errors if e[2] not in allowed]


def by_status(errors):
    return dict(Counter(f"{e[0]} {e[1]} {e[2]}" for e in errors).most_common(8))


def recovery_secs(event, successes):
    """Seconds from the end of a step to the first good answer, per instance;
    None where none came. `successes` maps instance -> sorted end times."""
    out = {}
    for name in event["instances"]:
        after = [t for t in successes.get(name, []) if t >= event["end"]]
        out[name] = round(after[0] - event["end"], 1) if after else None
    return out


def median(values):
    s = sorted(values)
    return s[len(s) // 2] if s else 0


def grows(samples, warmup, rel, floor):
    """Whether a value climbs steadily after `warmup` seconds.

    `samples` are `(seconds, value)` of one process life. Three equal parts:
    each median above the one before, and the last above the first by `rel`
    and by `floor`. A sawtooth or a plateau is not growth. None: too few.
    """
    if not samples:
        return None
    t0 = samples[0][0]
    late = [v for t, v in samples if t - t0 >= warmup]
    third = len(late) // 3
    if third < 5:
        return None
    a, b, c = (median(late[i * third:(i + 1) * third]) for i in range(3))
    return a < b < c and c > a * (1 + rel) and c - a > floor


def lives(samples):
    """Split `(seconds, value, life)` where the process changed."""
    out, last = [], object()
    for t, v, life in samples:
        if life != last:
            out.append([])
            last = life
        out[-1].append((t, v))
    return out


def slot_problems(slots, every, since, until, excused):
    """Two starts of one due time, and due times without a start.

    `excused` are `(start, end)` in which a slot may be missed.
    """
    due = sorted(s["due"] for s in slots if s["started"] and since <= s["due"] <= until)
    twice = [d for d, n in Counter(due).items() if n > 1]
    missed = []
    for a, b in zip(due, due[1:]):
        at = a + every
        while at < b - every / 2:
            if not any(lo <= at <= hi for lo, hi in excused):
                missed.append(at)
            at += every
    return twice, missed, len(set(due))
