# Telemetry demo

A small news site that shows what [`rustango-telemetry`](../../crates/rustango-telemetry) gives you. Click a page, then
see the same request in **Jaeger** (one request as a tree) and in **Grafana** (all requests as graphs).

**Not for production.** It uses plain HTTP, and Jaeger and Prometheus have no login. All ports are open only on your own
computer.

## Start

You need Docker. The first start builds the app and takes about 10 minutes, on a slow computer longer.

```bash
cd examples/telemetry_demo
docker compose up
```

That is all. It makes the tables, two tenants and their articles, and then a small program visits the pages three times a
second, so the graphs are not empty. Open the start page:

**<http://acme.localhost:8080>**

It has a link to each case and says what to look for.

| Address | What it is |
|---|---|
| <http://acme.localhost:8080>, <http://globex.localhost:8080> | The site, for two tenants |
| <http://localhost:16686> | Jaeger: the traces |
| <http://localhost:3000/d/telemetry-demo> | Grafana: the graphs |
| <http://localhost:9090> | Prometheus: the numbers behind Grafana |

Does a browser not find `acme.localhost`? Then add `127.0.0.1 acme.localhost globex.localhost` to your hosts file.

Stop it with Ctrl-C. This removes the containers and the data too:

```bash
docker compose down --volumes
rm secrets/.env
```

## The cases

| Page | What it shows |
|---|---|
| `/articles/7` | A normal page with three steps, and the query in each |
| `/n-plus-one` | One query for each row: 51 queries where one is enough |
| `/one-query` | The same page done right |
| `/report` | A slow page, and which step is slow |
| `/broken` | A failed request. It is red, and so is the query that failed |
| `/price/7` | A second service answers inside the same trace |
| `/newsletter` | A job in the background. Another program runs it, so it has a trace of its own, with a link to the request |

Each query is there without a line in the app, such as `SELECT comment`. You never see its SQL, or a value from it. The
steps with names like `load_comments` are the app's own spans.

## The lesson: a few lines in `main.rs`

Without telemetry:

```rust
#[rustango::main]
async fn main() -> std::process::ExitCode { /* calls run() */ }

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new()
        .tenancy()
        .api(urls::api()?)
        .run()
        .await
}
```

With telemetry:

```rust
#[rustango::main(logging = false)]                      // changed
async fn main() -> std::process::ExitCode { /* calls run() */ }

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;       // new
    rustango::manage::Cli::new()
        .tenancy()
        .api(rustango_telemetry::trace(urls::api()?))   // changed
        .run()
        .await
}
```

Where to send it is not in the code. It is in two variables in `docker-compose.yml`: `OTEL_SERVICE_NAME` and
`OTEL_EXPORTER_OTLP_ENDPOINT`. The rest is normal `tracing`: `.instrument(tracing::info_span!("load_comments"))`.

## Check it

[`check.py`](check.py) makes a known number of visits and asks Jaeger and Prometheus if all of them arrived, from both
copies. Our CI runs it. It needs Python and nothing else, and a fresh start without the traffic program:

```bash
docker compose down --volumes
docker compose up --detach --scale traffic=0
python3 check.py
```

## How it fits together

```text
traffic ──> gateway ──> app (two copies) ──> prices
                          │                    │
                          │   worker           │
                          │     │              │
                          └──> collector <─────┘
                                │      │
                             Jaeger  Prometheus
                                       │
                                    Grafana
```

- `app`, `worker`, `prices` and `traffic` are one program with different arguments.
- There are **two copies** of the site and one `worker` for the jobs. All three are the service `telemetry-demo`. Each start
  gets an id of its own, so their numbers do not mix. See "Requests by copy" in Grafana. For more copies:
  `docker compose up --scale app=4`.
- The app sends everything to the **collector**. The collector gives the traces to Jaeger and the numbers to Prometheus.
- Grafana draws the numbers. It has links to Jaeger, but cannot search it: Jaeger 2.23 no longer has the address that
  Grafana 13.2 asks.
- The first start writes random passwords to `secrets/.env`. Git ignores that file. Everybody on this computer can look at
  Grafana. To change something there, sign in as `admin` with `GF_SECURITY_ADMIN_PASSWORD` from the file.

## On Kubernetes

The files are in [`deploy/kubernetes`](deploy/kubernetes): two web pods, a worker, `prices` and a collector. They bring a
small database, Jaeger and Prometheus too, so you can try it on your own computer with
[kind](https://kind.sigs.k8s.io). Start Docker Compose once before, because it builds the image. Then:

```bash
kind create cluster --name telemetry-demo
kind load docker-image rustango-telemetry-demo --name telemetry-demo
kubectl create namespace telemetry-demo
kubectl -n telemetry-demo create secret generic telemetry-demo \
  --from-literal=DB_PASSWORD="$(openssl rand -hex 16)" \
  --from-literal=RUSTANGO_SECRET_KEY="$(openssl rand -base64 32)" \
  --from-literal=RUSTANGO_SESSION_SECRET="$(openssl rand -base64 32)" \
  --from-literal=RUSTANGO_TENANT_ROLE_SECRET="$(openssl rand -base64 32)"
kubectl apply -k deploy
kubectl -n telemetry-demo wait --for=condition=available deployment --all --timeout=5m
kubectl -n telemetry-demo port-forward service/web 8080:8080      # the site
kubectl -n telemetry-demo port-forward service/jaeger 16686:16686 # in a second terminal
```

In the first minute some pods start again: the database is not ready yet. The small traffic program keeps its connection
open, so most of its visits go to one pod.

Look at `OTEL_RESOURCE_ATTRIBUTES` in [`web.yaml`](deploy/kubernetes/web.yaml): that is how a pod learns its name. In Jaeger
you find it under "Process" of each span. `kind delete cluster --name telemetry-demo` removes everything.

## On one server

[`deploy/systemd/telemetry-demo.service`](deploy/systemd/telemetry-demo.service) starts the site with systemd. Copy it for
the worker. A collector on the same server listens on `http://localhost:4318`.

The guide explains both: [Where the app runs](../../docs/telemetry.md#where-the-app-runs).

## This one or the small one?

There is a second example, [`crates/rustango-telemetry/examples/app`](../../crates/rustango-telemetry/examples/app). It has
two pages and one SQLite file, and the [guide](../../docs/telemetry.md) quotes its code. Read that one to learn the crate.
Start this one to see the tools.
