//! A collector in this process, and the app under test as a child process:
//! the logs and the exporters are global, so each case needs its own process.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, AggregationTemporality};
use opentelemetry_proto::tonic::trace::v1::Span;
use prost::Message as _;

/// One request the collector got.
pub struct Received {
    pub path: String,
    /// The request line and headers, lowercase.
    pub head: String,
    pub body: Vec<u8>,
}

/// How the collector answers.
#[derive(Clone)]
pub enum Answer {
    Ok,
    /// Takes the connection and never says a word.
    Hang,
    /// Says yes after a while.
    Slow(Duration),
    RedirectTo(String),
}

pub struct Collector {
    pub url: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Collector {
    pub fn start() -> Self {
        Self::answering(Answer::Ok)
    }

    pub fn answering(answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (store, answer) = (Arc::clone(&store), answer.clone());
                std::thread::spawn(move || serve(stream.unwrap(), &answer, &store));
            }
        });
        Self { url, received }
    }

    fn bodies<T>(&self, path: &str, read: impl Fn(&[u8]) -> T) -> Vec<T> {
        let received = self.received.lock().unwrap();
        received
            .iter()
            .filter(|r| r.path == path)
            .map(|r| read(&r.body))
            .collect()
    }

    pub fn spans(&self) -> Vec<Span> {
        self.bodies("/v1/traces", |b| {
            ExportTraceServiceRequest::decode(b).unwrap()
        })
        .into_iter()
        .flat_map(|r| r.resource_spans)
        .flat_map(|r| r.scope_spans)
        .flat_map(|s| s.spans)
        .collect()
    }

    /// The one span named `name`.
    pub fn span(&self, name: &str) -> Span {
        let spans = self.spans();
        let names: Vec<_> = spans.iter().map(|s| s.name.clone()).collect();
        let mut found = spans.into_iter().filter(|s| s.name == name);
        let span = found
            .next()
            .unwrap_or_else(|| panic!("no {name}: {names:?}"));
        assert!(found.next().is_none(), "two of {name}: {names:?}");
        span
    }

    /// Who sent it: the facts of every batch, of all three kinds, once each.
    pub fn senders(&self) -> Vec<String> {
        let mut out = self.bodies("/v1/traces", |b| {
            let batch = ExportTraceServiceRequest::decode(b).unwrap();
            let sent = batch.resource_spans.into_iter();
            sent.filter_map(|r| r.resource).collect::<Vec<_>>()
        });
        out.extend(self.bodies("/v1/metrics", |b| {
            let batch = ExportMetricsServiceRequest::decode(b).unwrap();
            let sent = batch.resource_metrics.into_iter();
            sent.filter_map(|r| r.resource).collect()
        }));
        out.extend(self.bodies("/v1/logs", |b| {
            let batch = ExportLogsServiceRequest::decode(b).unwrap();
            let sent = batch.resource_logs.into_iter();
            sent.filter_map(|r| r.resource).collect()
        }));
        let mut out: Vec<String> = out
            .iter()
            .flatten()
            .map(|r| labels(&r.attributes))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn logs(&self) -> Vec<LogRecord> {
        self.bodies("/v1/logs", |b| ExportLogsServiceRequest::decode(b).unwrap())
            .into_iter()
            .flat_map(|r| r.resource_logs)
            .flat_map(|r| r.scope_logs)
            .flat_map(|s| s.log_records)
            .collect()
    }

    /// The last values of a metric: its labels, and its sum or its count.
    pub fn metric(&self, name: &str) -> Vec<(String, i64)> {
        use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value as Number;
        let mut last = Vec::new();
        let batches = self.bodies("/v1/metrics", |b| {
            ExportMetricsServiceRequest::decode(b).unwrap()
        });
        for batch in batches {
            let metrics = batch
                .resource_metrics
                .into_iter()
                .flat_map(|r| r.scope_metrics)
                .flat_map(|s| s.metrics)
                .filter(|m| m.name == name);
            for metric in metrics {
                last = match metric.data {
                    Some(Data::Sum(s)) => s
                        .data_points
                        .iter()
                        .map(|p| match p.value {
                            Some(Number::AsInt(n)) => (labels(&p.attributes), n),
                            _ => panic!("{name} is not a whole number"),
                        })
                        .collect(),
                    Some(Data::Histogram(h)) => h
                        .data_points
                        .iter()
                        .map(|p| (labels(&p.attributes), i64::try_from(p.count).unwrap()))
                        .collect(),
                    other => panic!("{name}: {other:?}"),
                };
            }
        }
        last
    }

    /// How the histogram `name` counts: since the start, or since the last report.
    pub fn is_delta(&self, name: &str) -> bool {
        let batches = self.bodies("/v1/metrics", |b| {
            ExportMetricsServiceRequest::decode(b).unwrap()
        });
        let resources = batches.into_iter().flat_map(|b| b.resource_metrics);
        let scopes = resources.flat_map(|r| r.scope_metrics);
        let metric = scopes.flat_map(|s| s.metrics).find(|m| m.name == name);
        match metric.expect(name).data {
            Some(Data::Histogram(h)) => {
                h.aggregation_temporality == AggregationTemporality::Delta as i32
            }
            other => panic!("{name}: {other:?}"),
        }
    }

    /// `true` when `text` is anywhere in what the collector got.
    pub fn has(&self, text: &str) -> bool {
        let received = self.received.lock().unwrap();
        received.iter().any(|r| {
            r.body
                .windows(text.len())
                .any(|bytes| bytes == text.as_bytes())
        })
    }

    pub fn heads(&self) -> Vec<String> {
        let received = self.received.lock().unwrap();
        received.iter().map(|r| r.head.clone()).collect()
    }
}

fn serve(mut stream: TcpStream, answer: &Answer, store: &Mutex<Vec<Received>>) {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            return;
        }
        buf.extend(&chunk[..read]);
        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |n| n.trim().parse().unwrap());
            if buf.len() < end + 4 + length {
                break;
            }
            let mut body = buf[end + 4..end + 4 + length].to_vec();
            if head.contains("content-encoding: gzip") {
                let mut unpacked = Vec::new();
                let mut packed = flate2::read::GzDecoder::new(&body[..]);
                packed.read_to_end(&mut unpacked).unwrap();
                body = unpacked;
            }
            buf.drain(..end + 4 + length);
            let path = head.split(' ').nth(1).unwrap().to_owned();
            store.lock().unwrap().push(Received { path, head, body });
            let _ = match answer {
                Answer::Ok => stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"),
                Answer::Hang => Ok(()),
                Answer::Slow(wait) => {
                    std::thread::sleep(*wait);
                    stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                }
                Answer::RedirectTo(url) => write!(
                    stream,
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: {url}/v1/traces\r\ncontent-length: 0\r\n\r\n"
                ),
            };
        }
    }
}

/// The attributes as `key=value` words, sorted.
pub fn labels(attributes: &[KeyValue]) -> String {
    let mut out: Vec<_> = attributes
        .iter()
        .map(|a| {
            format!(
                "{}={}",
                a.key,
                text(a.value.as_ref().and_then(|v| v.value.as_ref()))
            )
        })
        .collect();
    out.sort();
    out.join(" ")
}

pub fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::StringValue(s)) => s.clone(),
        Some(Value::IntValue(n)) => n.to_string(),
        Some(Value::BoolValue(b)) => b.to_string(),
        other => format!("{other:?}"),
    }
}

pub fn attribute(span: &Span, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|a| a.key == key)
        .map(|a| text(a.value.as_ref().and_then(|v| v.value.as_ref())))
}

/// One request to an app of rustango, with every layer it has.
#[allow(dead_code)] // Not every test has an app in its own process.
pub async fn ask(api: axum::Router, path: &str) {
    use tower::ServiceExt as _;
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let app = rustango::manage::Cli::new()
        .with_settings(&rustango::config::Settings::default())
        .api(api)
        .__served_router(pool)
        .unwrap();
    let request = axum::http::Request::get(path).header("host", "localhost");
    let request = request.body(axum::body::Body::empty()).unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), 200);
}

/// The app, in a folder of its own.
pub struct App {
    dir: Arc<tempfile::TempDir>,
    env: Vec<(String, String)>,
}

impl App {
    /// It exports to `endpoint` and logs at `warn`, plus the line with its port.
    pub fn new(endpoint: &str) -> Self {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        std::fs::create_dir(dir.path().join("config")).unwrap();
        std::fs::create_dir(dir.path().join("migrations")).unwrap();
        std::fs::write(
            dir.path().join("config/default.toml"),
            "[server]\nrequest_timeout_secs = 3\n",
        )
        .unwrap();
        let app = Self {
            dir,
            env: Vec::new(),
        };
        let db = app.database("app");
        app.with("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
            .with("DATABASE_URL", &db)
            .with("OTEL_SERVICE_NAME", "shop")
            .with("RUST_LOG", "warn,rustango::server=info")
    }

    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.env.retain(|(n, _)| n != name);
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn database(&self, name: &str) -> String {
        let path: PathBuf = self.dir.path().join(format!("{name}.db"));
        format!("sqlite://{}?mode=rwc", path.display())
    }

    fn command(&self, args: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        // The verb comes first, as in a real app; to the test runner it is one more
        // name to look for.
        cmd.args(args.split(' ').next())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .current_dir(self.dir.path())
            .env("TEL_CHILD", args)
            .env("RUSTANGO_BIND", "127.0.0.1:0")
            .env("RUSTANGO_APEX_DOMAIN", "localhost")
            .env("NO_COLOR", "1")
            .env_remove("RUSTANGO_ENV")
            .env_remove("OTEL_RESOURCE_ATTRIBUTES")
            .envs(self.env.iter().map(|(n, v)| (n, v)));
        cmd
    }

    /// Run a management command to its end.
    pub fn run(&self, args: &str) -> Ended {
        let out = self.command(args).output().unwrap();
        Ended {
            ok: out.status.success(),
            out: String::from_utf8_lossy(&out.stdout).into_owned(),
            err: String::from_utf8_lossy(&out.stderr).into_owned(),
            took: Duration::ZERO,
        }
    }

    /// The server picks a free port and says which.
    pub fn serve(&self) -> Server {
        let output = self.dir.path().join("output");
        let file = std::fs::File::create(&output).unwrap();
        let mut child = self
            .command("runserver")
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        let start = Instant::now();
        let port = loop {
            let said = std::fs::read_to_string(&output).unwrap();
            if let Some(port) = port(&said) {
                break port;
            }
            let ended = child.try_wait().unwrap();
            if ended.is_some() || start.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                panic!("the server did not start: {ended:?}\n{said}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Server {
            child,
            port,
            output,
            _dir: Arc::clone(&self.dir),
        }
    }
}

/// The port in the server's "listening on" line, once the line is whole.
fn port(output: &str) -> Option<u16> {
    let rest = output.split("listening on http://127.0.0.1:").nth(1)?;
    let (line, _) = rest.split_once('\n')?;
    line.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

pub struct Ended {
    pub ok: bool,
    pub out: String,
    /// Of a server: stdout too.
    pub err: String,
    pub took: Duration,
}

pub struct Server {
    child: Child,
    port: u16,
    output: PathBuf,
    /// The server's folder outlives an `App` that was dropped first.
    _dir: Arc<tempfile::TempDir>,
}

impl Server {
    /// The response's body.
    pub fn get(&self, path: &str, headers: &[&str]) -> String {
        self.send("GET", path, headers, Duration::from_secs(30))
    }

    /// Hang up after `wait` when there is no answer; `""` then.
    pub fn send(&self, method: &str, path: &str, headers: &[&str], wait: Duration) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(wait)).unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|h| h.starts_with("Host:")) {
            request.push_str("Host: localhost\r\n");
        }
        for header in headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
            .split_once("\r\n\r\n")
            .map_or_else(String::new, |(_, body)| body.to_owned())
    }

    /// Stop it as a server manager does, with SIGTERM.
    pub fn stop(mut self) -> Ended {
        let start = Instant::now();
        Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        let ok = self.child.wait().unwrap().success();
        Ended {
            ok,
            out: String::new(),
            err: std::fs::read_to_string(&self.output).unwrap(),
            took: start.elapsed(),
        }
    }
}

/// A test that failed must not leave its server running.
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
