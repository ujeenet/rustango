#!/usr/bin/env python3
"""Makes a known number of visits, then asks Jaeger and Prometheus for them.

    docker compose up --detach --scale traffic=0
    python3 check.py                 # everything must be there
    python3 check.py --after-restart # then: one copy was started again
    python3 check.py --shared-id     # deploy/shared-id.yml: the sum must be WRONG
    python3 check.py --kubernetes    # each pod has its name and its id

It compares whole numbers, so it needs a fresh start.
"""

import collections
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

SITE, JAEGER, PROMETHEUS = (
    "http://127.0.0.1:" + os.environ.get(name, usual)
    for name, usual in [("SITE_PORT", "8080"), ("JAEGER_PORT", "16686"), ("PROMETHEUS_PORT", "9090")]
)
VISITS = 60
SECRET = "zzleak"
# How long a number or a trace may take to arrive.
PATIENCE = 90


def get(url, **headers):
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=20) as answer:
        return answer.read()


def visit(path, status=200, data=None):
    """One visit on a connection of its own, so both copies get some."""
    request = urllib.request.Request(
        f"{SITE}{path}",
        data=data,
        headers={"Host": "acme.localhost", "User-Agent": "check"},
    )
    try:
        with urllib.request.urlopen(request, timeout=20) as answer:
            got = answer.status
    except urllib.error.HTTPError as error:
        got = error.code
    assert got == status, f"{path} answered {got}, not {status}"


def number(query):
    asked = urllib.parse.urlencode({"query": query})
    found = json.loads(get(f"{PROMETHEUS}/api/v1/query?{asked}"))["data"]["result"]
    return [(r["metric"], float(r["value"][1])) for r in found]


def attributes(of):
    return {a["key"]: next(iter(a["value"].values())) for a in of.get("attributes", [])}


def traces(operation, service="telemetry-demo", details=False):
    """The traces with such a span: a list of (service, instance, span) for each,
    or of (all facts about the sender, span)."""
    now = time.time()
    stamp = lambda t: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))
    asked = urllib.parse.urlencode(
        {
            "query.service_name": service,
            "query.operation_name": operation,
            "query.start_time_min": stamp(now - 1800),
            "query.start_time_max": stamp(now + 60),
            "query.num_traces": 200,
        }
    )
    try:
        answer = json.loads(get(f"{JAEGER}/api/v3/traces?{asked}"))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return []
        raise
    out = collections.defaultdict(list)
    for found in answer["result"]["resourceSpans"]:
        who = attributes(found["resource"])
        for scope in found["scopeSpans"]:
            for span in scope["spans"]:
                sender = (who,) if details else (who["service.name"], who["service.instance.id"])
                out[span["traceId"]].append((*sender, span))
    return list(out.values())


def wait_for(what, ask):
    """Asks until the answer is true: data needs some seconds to arrive."""
    until = time.time() + PATIENCE
    while True:
        found = ask()
        if found:
            print(f"ok    {what}")
            return found
        if time.time() > until:
            sys.exit(f"FAIL  {what}")
        time.sleep(3)


def check(what, holds, seen=""):
    if not holds:
        sys.exit(f"FAIL  {what}: {seen}")
    print(f"ok    {what}")


def named(trace, name):
    return [span for _, _, span in trace if span["name"] == name]


# Each start has an id of its own and counts from zero, so the most a copy ever
# said is right also after it is gone.
COUNT = (
    'sum(max_over_time(http_server_request_duration_seconds_count'
    '{job="telemetry-demo",http_route="/articles/{id}"}[30m]))'
)


def total():
    found = number(COUNT)
    return found[0][1] if found else 0


def shared_id():
    """The control: without an id for each copy the numbers must be wrong."""
    for n in range(VISITS):
        visit(f"/articles/{n % 100 + 1}")
    wait_for("some visits are counted", lambda: total() > 0)
    # Three more reports of each copy.
    time.sleep(35)
    check("with one id for both copies visits are lost", total() < VISITS, total())


def main():
    for n in range(VISITS):
        visit(f"/articles/{n % 100 + 1}?token={SECRET}")
    visit(f"/{SECRET}/wp-login.php", status=404)
    visit("/n-plus-one")
    visit("/one-query")
    visit("/price/7")
    visit("/broken", status=500)
    visit("/newsletter", data=b"")

    wait_for(f"Prometheus counts {VISITS} visits", lambda: total() == VISITS)
    copies = number(COUNT.replace("sum(", "sum by (instance) ("))
    check("both copies counted", len(copies) == 2, copies)
    buckets = {m["le"] for m, _ in number(
        "count by (le) (http_server_request_duration_seconds_bucket)")}
    check("the buckets are seconds", {"0.005", "10"} <= {b.removesuffix(".0") for b in buckets}, buckets)
    sizes = number('count({__name__=~"http_server_.*body_size.*"})')
    check("body sizes are off", not sizes, sizes)
    missing = number('sum(http_server_request_duration_seconds_count{http_response_status_code="404"})')
    check("an unknown address is counted", missing and missing[0][1] >= 1, missing)

    many = wait_for("Jaeger has /n-plus-one", lambda: traces("GET /n-plus-one"))[0]
    slow = len(named(many, "SELECT author"))
    check("/n-plus-one asks 50 times for an author", slow == 50, slow)
    page = named(many, "GET /n-plus-one")[0]
    facts = attributes(page)
    check("a request says its route and tenant",
          (facts["http.route"], facts["tenant"]) == ("/n-plus-one", "acme"), facts)
    steps = {s["spanId"] for s in named(many, "load_author")}
    check("a query is inside the step that asked",
          all(s["parentSpanId"] in steps for s in named(many, "SELECT author")))

    one = wait_for("Jaeger has /one-query", lambda: traces("GET /one-query"))[0]
    check("/one-query asks once", len(named(one, "SELECT article author")) == 1,
          [s["name"] for _, _, s in one])

    price = wait_for(
        "one trace goes over both services",
        lambda: [t for t in traces("GET /price/{id}") if len({who for who, _, _ in t}) == 2],
    )[0]
    asked = named(price, "GET prices")[0]
    answered = named(price, "GET /prices/{article}")[0]
    ids = {s["spanId"]: s for _, _, s in price}
    above = answered
    while above.get("parentSpanId") in ids and above is not asked:
        above = ids[above["parentSpanId"]]
    check("the second service is inside the step that asked it", above is asked)

    broken = wait_for("Jaeger has /broken", lambda: traces("GET /broken"))[0]
    failed = attributes(named(broken, "INSERT article")[0])
    check("the failed query has the database's code",
          failed.get("db.response.status_code") == "23505", failed)
    check("the failed request is an error",
          named(broken, "GET /broken")[0]["status"].get("code") in (2, "STATUS_CODE_ERROR"))

    job = wait_for("Jaeger has the job", lambda: traces("process send_newsletter"))[0]
    links = named(job, "process send_newsletter")[0].get("links", [])
    sent = wait_for("Jaeger has /newsletter", lambda: traces("POST /newsletter"))[0]
    check("the job is linked to its request",
          [link["traceId"] for link in links] == [sent[0][2]["traceId"]], links)
    web = {i for t in traces("GET /articles/{id}") for _, i, _ in t}
    worker = {i for _, i, _ in job}
    check("two copies and the worker have three ids",
          len(web) == 2 and len(worker) == 1 and not web & worker, (web, worker))

    everything = json.dumps([traces(op) for op in (
        "GET /articles/{id}", "GET /n-plus-one", "GET /broken", "process send_newsletter")])
    for word in (SECRET, "news-1", "SELECT \\\"", "INSERT INTO", "duplicate key"):
        check(f"nobody sees {word!r}", word not in everything)


def after_restart():
    """A copy that starts again counts from zero, under a new id."""
    for n in range(VISITS):
        visit(f"/articles/{n % 100 + 1}")
    wait_for(f"Prometheus counts {2 * VISITS} visits", lambda: total() == 2 * VISITS)
    copies = number(COUNT.replace("sum(", "sum by (instance) ("))
    check("the copy that started again has a new id", len(copies) == 3, copies)


def kubernetes():
    """The visits come from the traffic program; the pods were replaced once."""

    def pods():
        found = {
            (who["k8s.pod.name"], who["service.instance.id"], who["k8s.namespace.name"])
            for trace in traces("GET /articles/{id}", details=True)
            for who, _ in trace
            if who["service.name"] == "telemetry-demo"
        }
        return found if len({name for name, _, _ in found}) > 1 else None

    found = wait_for("spans of more than one pod", pods)
    check("each pod has one name and one id",
          len(found) == len({n for n, _, _ in found}) == len({i for _, i, _ in found}), found)
    check("the pods say who they are",
          all(n.startswith("web-") and s == "telemetry-demo" for n, _, s in found), found)
    wait_for("one trace goes over two pods",
             lambda: [t for t in traces("GET /price/{id}") if len({i for _, i, _ in t}) == 2])
    wait_for("Prometheus knows the pods",
             lambda: number('count(target_info{k8s_pod_name=~"web-.*"})'))


if __name__ == "__main__":
    modes = {
        "--after-restart": after_restart,
        "--shared-id": shared_id,
        "--kubernetes": kubernetes,
    }
    modes[sys.argv[1]]() if len(sys.argv) > 1 else main()
