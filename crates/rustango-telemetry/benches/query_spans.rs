//! What a query span costs, in nanoseconds: the line sqlx writes, taken alone,
//! and the whole way to an SQLite in memory and back.
//!
//! Each case is a process of its own, because the logs are global. Run it on a
//! quiet machine: `cargo bench -p rustango-telemetry --features sqlite --bench query_spans`

use std::hint::black_box;
use std::io::{Read as _, Write as _};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustango::sql::{raw_execute_pool, Pool};
use rustango_telemetry::Setup;
use tracing::Instrument as _;

/// Fewer than the crate sends in one second, so no limit makes it cheap.
const IN_A_SECOND: u32 = 1_900;
const SQL: &str = r#"SELECT "id", "title", "body", "author_id", "created_at", "updated_at" FROM "posts" WHERE "id" = $1 ORDER BY "created_at" DESC LIMIT 20"#;

/// As sqlx 0.9 does it, `QueryLogger::finish`.
fn line(sql: &str) {
    let on = log::log_enabled!(target: "sqlx::query", log::Level::Debug)
        || tracing::enabled!(target: "sqlx::query", tracing::Level::DEBUG);
    if !on {
        return;
    }
    let mut summary: String = sql.split_whitespace().take(4).collect::<Vec<_>>().join(" ");
    summary.push_str(" …");
    let (sql, elapsed) = (format!("\n\n{sql}\n"), Duration::from_micros(300));
    tracing::event!(
        target: "sqlx::query", tracing::Level::DEBUG,
        summary, db.statement = sql, rows_affected = 0_u64, rows_returned = 20_u64,
        ?elapsed, elapsed_secs = elapsed.as_secs_f64()
    );
}

/// Waits for a new second, then the best of a few rounds.
fn best(rounds: u32, mut round: impl FnMut()) -> f64 {
    (0..rounds)
        .map(|_| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let rest = u64::from(1_000_000_000 - now.subsec_nanos());
            std::thread::sleep(Duration::from_nanos(rest + 1_000_000));
            let start = Instant::now();
            round();
            start.elapsed().as_nanos() as f64 / f64::from(IN_A_SECOND)
        })
        .fold(f64::MAX, f64::min)
}

fn case(name: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let setup = Setup::new().query_spans(name != "off");
    let telemetry = runtime.block_on(async { setup.init().unwrap() });
    let page = if name == "idle" {
        tracing::Span::none()
    } else {
        tracing::info_span!("page")
    };
    let inside = page.enter();
    let event = best(5, || (0..IN_A_SECOND).for_each(|_| line(black_box(SQL))));
    let long = format!("{SQL}{}", " OR 1 = 1".repeat(55_000));
    let long = best(3, || {
        (0..IN_A_SECOND / 10).for_each(|_| line(black_box(&long)))
    }) * 10.0;
    let threads = best(3, || {
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let page = page.clone();
                scope.spawn(move || {
                    let _inside = page.enter();
                    (0..IN_A_SECOND / 8).for_each(|_| line(black_box(SQL)));
                });
            }
        });
    });
    drop(inside);
    let start = Instant::now();
    for _ in 0..5_000_000 {
        tracing::debug!(target: "another", "off");
    }
    let quiet = start.elapsed().as_nanos() as f64 / 5e6;
    let start = Instant::now();
    for _ in 0..5_000_000 {
        log::debug!(target: "another", "off");
    }
    let quiet_log = start.elapsed().as_nanos() as f64 / 5e6;
    let pool = runtime.block_on(Pool::connect("sqlite::memory:")).unwrap();
    let trip = best(7, || {
        let ask = async {
            for _ in 0..IN_A_SECOND {
                let sql = "SELECT 1 AS id, 'a title' AS title, 'a body' AS body";
                raw_execute_pool(sql, Vec::new(), &pool).await.unwrap();
            }
        };
        runtime.block_on(ask.instrument(page.clone()));
    });
    println!(
        "{name:12} line {event:7.0}  500 KB {long:9.0}  8 threads {threads:7.0}  \
         round trip {trip:7.0}  another line {quiet:.1}, through `log` {quiet_log:.1}"
    );
    drop(telemetry);
}

/// Says yes to everything.
fn collector() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let (mut got, mut part) = (Vec::new(), [0_u8; 65_536]);
                loop {
                    let n = stream.read(&mut part).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    got.extend_from_slice(&part[..n]);
                    let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
                    let length = head.split("content-length: ").nth(1).unwrap();
                    let length: usize = length.lines().next().unwrap().parse().unwrap();
                    if got.len() >= end + 4 + length {
                        got.clear();
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                    }
                }
            });
        }
    });
    url
}

fn main() {
    if let Ok(name) = std::env::var("CASE") {
        return case(&name);
    }
    let url = collector();
    println!("nanoseconds for one query");
    for name in ["off", "idle", "not-sampled", "sampled"] {
        let sampler = match name {
            "not-sampled" => "always_off",
            _ => "always_on",
        };
        let done = std::process::Command::new(std::env::current_exe().unwrap())
            .env("CASE", name)
            .env("RUST_LOG", "warn")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &url)
            .env("OTEL_TRACES_SAMPLER", sampler)
            .status();
        assert!(done.unwrap().success());
    }
}
