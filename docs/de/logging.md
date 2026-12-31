# Logging

Logs sind die Art, wie eine laufende Anwendung berichtet, was sie getan hat.
**Rustango** baut auf [`tracing`](https://docs.rs/tracing) auf — derselbe
Zuschnitt wie eine klassische Logging-Konfiguration, aber
strukturiert: ein Event trägt benannte Felder (`status=500`, `tenant=acme`)
statt eines formatierten Satzes, sodass ein Log-Aggregator danach filtern kann.

Ein per Scaffolder erzeugtes Projekt loggt bereits. Auf dieser Seite geht es um
das, was Sie einstellen: welches Level, welche Subsysteme, welches Format, wohin
die Ausgabe geht — und wie Sie den Verkehr eines Mandanten von dem eines anderen
unterscheiden.

> **Neu bei **Rustango**?** Das [Glossar](glossary.md) erklärt die Bausteine des
> Frameworks. Das Logging-Vokabular — *Level*, *Target*, *Span* — wird auf
> dieser Seite erklärt, wo es auftaucht.

> **Quelle:** `rustango::logging` (`setup`, `setup_for_env`, `Setup`,
> `Rotation`, `DEFAULT_FILTER`) — das Modul ist ungegated, aber jeder Installer
> braucht das Feature `runtime`. `Setup::from_settings` braucht zusätzlich
> `config`. `rustango::middleware::access_log`, `rustango::middleware::tenant_log`,
> `rustango::middleware::tracing_layer` und `rustango::middleware::request_id` brauchen `manage`,
> `admin` **oder** `tenancy`.
>
> **Ausführbare Version:** die Settings und Defaults hier sind abgesichert durch
> [`logging_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_doc.rs)
> (`cargo test -p rustango --test logging_doc`), die Datei-Senke durch
> [`logging_file_appender_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_file_appender_live.rs)
> und das Mandantenfeld des Access-Logs durch
> [`access_log_tenant_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/access_log_tenant_sqlite_live.rs).

## Inhaltsverzeichnis

- [Was Sie bereits haben](#was-sie-bereits-haben)
- [Level und der Filter, der sie auswählt](#level-und-der-filter-der-sie-auswählt)
- [Targets: das Subsystem benennen](#targets-das-subsystem-benennen)
- [Ein Format wählen](#ein-format-wählen)
- [Logging aus den Settings konfigurieren](#logging-aus-den-settings-konfigurieren)
- [In eine Datei schreiben](#in-eine-datei-schreiben)
- [Das Access-Log](#das-access-log)
- [Welcher Mandant war das?](#welcher-mandant-war-das)
- [Metriken für Prometheus](#metriken-für-prometheus)
- [Request-Spans und OpenTelemetry](#request-spans-und-opentelemetry)
- [Logging in Tests](#logging-in-tests)
- [Es kommt nichts heraus](#es-kommt-nichts-heraus)

---

## Metriken für Prometheus

Prometheus ist ein Werkzeug, das alle paar Sekunden eine Seite voller Zahlen abruft und daraus Graphen zeichnet. `MetricsRegistry` sammelt Zähler (Zahlen, die nur steigen), Gauges (Zahlen, die steigen und fallen, wie eine Tankanzeige) und Histogramme (wie lange etwas dauerte), und `metrics_router` liefert sie unter `/metrics` aus.

```rust
use rustango::auth::access::RouteAccess;
use rustango::metrics::{metrics_router, MetricsRegistry};

let reg = MetricsRegistry::new();
let app = axum::Router::new().merge(metrics_router(reg.clone(), RouteAccess::allow_anonymous()));

reg.counter("http_requests_total", &[("path", "/api/posts"), ("status", "200")]).inc();
reg.histogram("http_request_duration_seconds", &[("path", "/api/posts")]).observe(0.024);
```

Du musst festlegen, wer `/metrics` lesen darf. `RouteAccess::allow_anonymous()` lässt jeden hinein, der den Port erreicht, also biete ihn auf einem internen Port an; `RouteAccess::superuser()` (mit `tenancy`) verlangt einen angemeldeten Superuser. Die Histogramm-Buckets reichen von 5 ms bis 10 s. Es gibt keine Summaries: Berechne Quantile in Prometheus. `metrics_router` braucht das Feature `admin`.

### Gauges

Nimm einen Gauge für das, was gerade jetzt stimmt: wartende Jobs, offene Verbindungen, freier Speicherplatz.

```rust
// Setz ihn, wenn du die Zahl kennst.
let depth = reg.gauge("queue_depth", &[("queue", "mail")]);
depth.set(12.0);

// Oder zähl, was kommt und geht.
let open = reg.gauge("uploads_open", &[]);
open.inc(); // ein Upload beginnt
open.dec(); // er endet
```

`/metrics` zeigt dann:

```text
# TYPE queue_depth gauge
queue_depth{queue="mail"} 12
# TYPE uploads_open gauge
uploads_open 0
```

- Ein Gauge beginnt bei 0 und darf unter 0 fallen. `value()` liest ihn.
- Gleicher Name und gleiche Labels geben dir denselben Gauge, du kannst ihn also überall erneut holen.
- Ruf `dec()` auf jedem Weg hinaus auf, auch nach einem Fehler. Ein vergessener Aufruf lässt die Zahl bis zum Neustart zu hoch.
- Jeder Prozess hat eigene Gauges. Bei drei Servern addierst du sie in Prometheus: `sum(uploads_open)`.
- Nimm einen Zähler für das, was nur wächst, etwa bediente Anfragen. Gib Gauge und Zähler verschiedene Namen.

---

## Was Sie bereits haben

`#[rustango::main]` installiert einen Subscriber, bevor Ihr Code läuft. Ein per
Scaffolder erzeugtes Projekt bekommt das geschenkt — deshalb gibt `cargo run`
ohne jeden Setup-Aufruf Logs aus:

```rust,ignore
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Ein `tracing_subscriber::fmt`-Subscriber ist hier bereits installiert.
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

Er verwendet `RUST_LOG`, wenn gesetzt, sonst `info,sqlx=warn` — den Wert von
`rustango::logging::DEFAULT_FILTER`. Dieser Default ist Absicht: sqlx loggt
jedes Statement auf `info`, ein ungefiltertes `info` begräbt Ihre eigenen Events
also unter SQL.

Für JSON-Logs setzen Sie `RUSTANGO__LOGGING__FORMAT=json` (auch `pretty`, `compact`, `full`). Wie `RUST_LOG` wird es aus der Umgebung gelesen, sonst aus `./.env`.

Um mehr als das Level einzustellen, installieren Sie den Subscriber selbst.
Jeder Installer ist idempotent (darunter `try_init`), ein zusätzlicher Aufruf
ist also ein No-op und kein Panic:

```rust,ignore
fn main() {
    rustango::logging::setup();   // full, Env-Filter, "info,sqlx=warn"
    // ...
}
```

## Level und der Filter, der sie auswählt

Fünf Level, das leiseste zuletzt: `error`, `warn`, `info`, `debug`, `trace`. Ein
Filter benennt die maximale Ausführlichkeit — global oder pro Modul:

```sh
RUST_LOG=info                                  # alles ab info
RUST_LOG=debug,sqlx=warn,hyper=warn            # debug für Sie, ruhige Deps
RUST_LOG=warn,rustango::tenancy=debug          # ein Subsystem, laut
RUST_LOG=rustango=info                         # nur das Framework
```

Setzen Sie den Fallback für den Fall, dass `RUST_LOG` fehlt — das ist in den
meisten Produktionsumgebungen so, wo der Filter in die Konfiguration gehört und
nicht in die Umgebung:

```rust,ignore
rustango::logging::Setup::new()
    .with_default_env_filter("info,sqlx=warn,hyper=warn")
    .install();
```

`RUST_LOG` gewinnt immer gegen diesen Fallback. Einen Filter, den die Umgebung
nicht überschreiben kann, gibt es bewusst nicht — wer einen laufenden Vorfall
debuggt, soll dafür keinen Build ausliefern müssen.

**Welches Level wo zu erwarten ist.** `warn`-Events des Frameworks haben meist
dieselbe Form, und die ist einen Alarm wert: *rustango hat etwas anderes getan
als das, worum Sie gebeten haben*. Ein unbekanntes `format` in den Settings,
eine Index-Klausel, die das Backend nicht ausdrücken kann und die deshalb
entfällt, eine Admin-Route, die kollidierte und übersprungen wurde, ein
`update`-Aufruf mit leerer Feldliste — all das läuft weiter, und das `warn` ist
das einzige Zeichen dafür.

## Targets: das Subsystem benennen

Jedes Event trägt ein **Target**, und genau darauf passt
`RUST_LOG=<target>=<level>`. Events des Frameworks liegen unter der Wurzel
`rustango::`, `RUST_LOG=rustango=warn` erreicht also alle:

| Target | Wofür |
|---|---|
| `rustango::admin` | Admin-Routing und -Registrierung |
| `rustango::admin::audit` | Audit-Log-Schreibvorgänge |
| `rustango::admin::sso` | Admin-SSO |
| `rustango::atomic_request` | Eine Anfrage-Transaktion, die einen Konflikt verlor (503), oder ein abgelehnter Schreibzugriff für einen nicht aufgelösten Tenant |
| `rustango::cache` | Cache-Backends |
| `rustango::cache_page` | Page-Cache-Middleware |
| `rustango::cors` | CORS-Entscheidungen |
| `rustango_dynmodels` | Laufzeitmodelle: eine View mit eigenen Codenames, die die Codename-Prüfung des Routers trotzdem sperrt |
| `rustango::email::smtp` | SMTP-Transport |
| `rustango::email_jobs` | Zwei Queues auf einer Jobs-Tabelle mit verschiedenen Mailern |
| `rustango::error` | Die Ursache eines 5xx, die der Response-Body zurückhält |
| `rustango::errors` | Ein Fehlerseiten-Template, das nicht renderte, oder ein Template-Verzeichnis, das nicht lud |
| `rustango::http` | Eine fehlgeschlagene Erneuerung des Access Tokens einer aufgerufenen API |
| `rustango::http::errors` | Ein Framework-Fehler, im Fehlerformat der App gerendert (`debug`) |
| `rustango::auth` | Ein Audit-Eintrag zu einer Kontoaktion, etwa einer Passwortänderung, der nicht geschrieben wurde |
| `rustango::auth_flows` | Vom Cache abgewiesene Einmal-Auth-Links |
| `rustango::aead` | Ein leerer vorheriger Geheimschlüssel oder ein Dev-Schlüssel, der sich nicht speichern lässt |
| `rustango::hmac_auth` | Einrichtung der HMAC-Request-Authentifizierung |
| `rustango::humanize` | Humanize-Filter |
| `rustango::i18n` | Übersetzungsschlüssel, die nicht in der Datenbank landen; fehlgeschlagenes Neuladen des Katalogs |
| `rustango::jobs` | Hintergrund-Job-Queues |
| `rustango::jobs::pg` | Datenbank-Job-Queue: Start, Fehler beim Abholen, eine Tabelle ohne ihre Spalte `context` |
| `rustango::jobs::runs` | Lauf-Historie: eine Zeile, die nicht geschrieben wurde, ein Aufräumen, das fehlschlug |
| `rustango::jti_store` | Der In-Memory-Speicher für JWT-Sperren ist voll |
| `rustango::login` | Login-Drossel- und Sperrzustand, den ein Tenant-Purge nicht löschen konnte |
| `rustango::logging` | Warnungen dieses Subsystems selbst |
| `rustango::manage` | `manage`-Verben |
| `rustango::mcp` | Ein Skill bekam ein Tool, das dieser Prozess nicht registriert hat |
| `rustango::media::auth` | Ablehnungen der Media-Router-Autorisierung |
| `rustango::messages` | Flash-Messages |
| `rustango::migrate` | Migrations-Runner |
| `rustango::object_permissions` | Scan-Grenze des `"view"`-Hooks in einer Liste erreicht |
| `rustango::outbound` | Geprüfte ausgehende Aufrufe (SSO, Slack, Webhooks) |
| `rustango::passkey` | Vom Cache abgewiesene Passkey-Challenges |
| `rustango::passwords` | Passwort-Hash-Upgrades beim Login |
| `rustango::rate_limit` | Rate-Limiting |
| `rustango::real_ip` | Weitergeleitete Header ohne vertrauenswürdige Proxys |
| `rustango::request_timeout` | Request-Timeout |
| `rustango::scheduler` | Cron / geplante Tasks |
| `rustango::security_stores` | Sicherheits-Stores, die beim Start pro Prozess zählen, und ein nicht erreichbares `[cache]`-Redis |
| `rustango::semaphore` | `Semaphore`-Permits, die nicht erneuert werden konnten oder verloren gingen |
| `rustango::server` | Serverstart und -shutdown |
| `rustango::session` | Session- und Schlüsseldateien: geladen, erzeugt, Rechte verschärft |
| `rustango::shutdown` | Signalbehandlung und Shutdown-Hooks |
| `rustango::sql` | Query-Ausführung |
| `rustango::sql::pool` | Verbindungspool: fehlgeschlagene Pings, Fehler in `after_connect`, SQLite-WAL-Checkpoints |
| `rustango::sql::lock` | Row-Lock-Klauseln |
| `rustango::sql::temp` | Aufräumen der Temp-Tabellen einer unfertigen `TempConn` |
| `rustango::sse` | Nachrichten eines anderen Prozesses für `KeyedEventBus`, die nicht lesbar waren |
| `rustango::sse::pg` | `ClusterEventBus::connect_postgres`: eine verlorene oder fehlgeschlagene `LISTEN`-Verbindung |
| `rustango::sse::table` | `ClusterEventBus::table`: fehlgeschlagene Abfragen und Events mit falscher Signatur |
| `rustango::sso` | SSO-Kontoverknüpfung |
| `rustango::sso::landing` | SSO-Landing-Regeln: eine übersprungene Regel (nur ID und Tenant) oder eine unlesbare Regeltabelle |
| `rustango::stamped_cache` | `StampedCache`: Der gemeinsame Cache fiel aus, oder eine Invalidierung ging verloren |
| `rustango::static_files` | Statische Datei-Mounts |
| `rustango::storage` | Disks aus den Einstellungen: ein S3-Disk ohne Schlüssel |
| `rustango::template_views` | Template-basierte Views |
| `rustango::tenancy` | Mandantenfähigkeit, allgemein |
| `rustango::tenancy::admin` | Mandanten-Admin |
| `rustango::tenancy::audit` | Mandanten-Änderungen, die nicht ins Audit-Log geschrieben werden konnten |
| `rustango::tenancy::decommission` | Mandanten-Stilllegung und -Bereinigung |
| `rustango::tenancy::first_admin` | Der erste Admin eines neuen Mandanten und sein Link |
| `rustango::tenancy::login` | Anmeldefeld der Mandantenbenutzer und E-Mail-Prüfungen |
| `rustango::tenancy::logins` | Datenbank-Logins der Mandanten: Übernahme, Rotation, Definer-Objekte |
| `rustango::tenancy::migrate_run` | Migrationen pro Mandant |
| `rustango::tenancy::operation` | Mandanten-Purge und Passwortrotation |
| `rustango::tenancy::operator_console` | Operator-Konsole |
| `rustango::tenancy::pools` | Lebenszyklus der Mandanten-Pools |
| `rustango::tenancy::provision` | Mandanten-Provisionierung |
| `rustango::tenancy::provision_webhook` | Provisionierungs-Webhooks |
| `rustango::tenancy::resolver` | Mandanten-Auflösung |
| `rustango::tenancy::secrets` | Versiegelte Mandanten-Geheimnisse |
| `rustango::tenancy::server_admin` | Mandanten-Datenbanken auf einem gespeicherten Server |
| `rustango::tenancy::sso` | Mandanten-SSO |
| `rustango::tenancy::sweep` | Aufbewahrungs-Sweeps |
| `rustango::tenancy::totp` | Zwei-Faktor-Geräte der Tenant-Benutzer und Code-Schritt |
| `rustango::viewset` | ViewSets mit offenen Schreibaktionen |
| `rustango::workers` | `run-workers`: Start und ein regelmäßiges Lebenszeichen |

Änderungen in der Konsole gehen zusätzlich an
`rustango::tenancy::operator_console::action`, ein Event pro Änderung; mit
`RUST_LOG=rustango::tenancy::operator_console::action=info` sehen Sie nur diese.

Das sind die Subsystem-Targets. Alle anderen Events des Frameworks setzen fest
den Modulpfad, in dem sie geschrieben wurden, was dieselbe Form ergibt —
`rustango::access_log` und `rustango::tracing_layer` sind genauso erreichbar wie
die Zeilen oben und behalten ihr Target, wenn Code verschoben wird.

> **Ein Target ist ein String, kein Pfad.** `target: "crate::cache"` kompiliert
> anstandslos und liegt dann in einem Namensraum, auf den kein Filter passt.
> Achtundvierzig Aufrufstellen waren so abgedriftet, bevor
> [`tracing_targets.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/tracing_targets.rs)
> anfing, den Build daran scheitern zu lassen. Wenn Sie in eigenem Code Targets
> vergeben, nehmen Sie den echten Namen Ihres Crates.

## Ein Format wählen

| Format | Wofür | Wie |
|---|---|---|
| `full` | Der Default — eine Zeile pro Event, mit Span-Kontext | Default |
| `pretty` | Entwicklung — mehrzeilig, ein Feld pro Zeile, Quellposition | `.with_format(Format::Pretty)` |
| `compact` | Entwicklung — knappere Einzelzeile, Span-Felder am Ende | `.with_format(Format::Compact)` |
| `json` | Produktion — ein Objekt pro Event, für Loki / CloudWatch / Datadog | `.json()` |

Alle vier rendern unterschiedlich.

### Farbe

Farbe ist an, wenn stdout ein Terminal ist, und aus, wenn nicht — das Umleiten
in eine Datei oder ein Lauf unter CI braucht keine Konfiguration. `NO_COLOR`
wird beachtet. `json` und die Datei-Senke sind nie farbig.

| `color` | Verhalten |
|---|---|
| `auto` | Farbe genau dann, wenn stdout ein Terminal ist und `NO_COLOR` nicht gesetzt ist. Der Default |
| `always` | Farbe auch beim Umleiten |
| `never` | Nie Farbe |

```rust,ignore
rustango::logging::Setup::new()
    .json()
    .with_default_env_filter("info")
    .install();
```

Oder überlassen Sie die Wahl der Stufe. `setup_for_env()` liest `RUSTANGO_ENV`
und nimmt JSON, wenn der Wert `prod` oder `production` ist, sonst `full`:

```rust,ignore
rustango::logging::setup_for_env();
```

Zwei Darstellungs-Schalter lohnen sich: `.with_line_numbers()` ergänzt
Quellpositionen (nützlich in der Entwicklung, laut in Produktion), und
`.without_targets()` blendet die Target-Spalte aus — tun Sie das nur, wenn Sie
das Filtern danach aufgegeben haben. `.with_thread_ids()` ergänzt die
Thread-ID, und `.with_color(Color::Never)` setzt die Farbe im Code. Unter
`#[rustango::main]` folgt die Farbe immer der `auto`-Regel, weil das Makro
zuerst installiert.

Ein Management-Verb (`dumpdata`, `migrate`, …) schickt Terminal-Logs nach
stderr, damit sein stdout sauber bleibt: `cargo run -- dumpdata > fixtures.json`
funktioniert. Der Server loggt weiter nach stdout.

> Jeder Format-Wert erreicht seinen eigenen Formatter. `compact` wurde früher
> akzeptiert und dann wie der Default gerendert — das ist behoben.

## Logging aus den Settings konfigurieren

Alles oben hat ein TOML-Äquivalent, damit ein Deployment sein Logging ohne
Rebuild ändern kann. Der Abschnitt heißt `[logging]`:

```toml
# config/dev_settings.toml
[logging]
level             = "info,sqlx=warn"
format            = "pretty"
color             = "auto"
with_line_numbers = true
```

```toml
# config/prod_settings.toml
[logging]
level         = "info"
format        = "json"
file_dir      = "/var/log/myapp"
file_prefix   = "app"
file_rotation = "daily"
```

| Schlüssel | Typ | Default | Hinweise |
|---|---|---|---|
| `level` | String | `info,sqlx=warn` | `RUST_LOG`-Syntax. Nur genutzt, wenn `RUST_LOG` fehlt |
| `format` | String | `full` | `full` / `pretty` / `compact` / `json`. Unbekannte Werte fallen mit einem `warn` auf `full` zurück |
| `color` | String | `auto` | `auto` / `always` / `never`. `auto` färbt nur ein Terminal und respektiert `NO_COLOR` |
| `access_log` | bool | `true` | Eine Zeile pro Request, plus die Span, die `tenant` in Handler-Events trägt |
| `with_thread_ids` | bool | `false` | Thread-ID an jedem Event |
| `with_line_numbers` | bool | `false` | Quellzeile an jedem Event |
| `without_targets` | bool | `false` | Target-Spalte ausblenden |
| `file_dir` | String | nicht gesetzt | Setzen aktiviert die Datei-Senke |
| `file_prefix` | String | `app` | Dateinamens-Stamm |
| `file_rotation` | String | `daily` | `daily` / `hourly` / `minutely` / `never`. Unbekannte Werte fallen mit einem `warn` auf `daily` zurück |
| `file_only` | bool | `false` | stdout weglassen. No-op ohne `file_dir` |

Angewendet wird das mit einem Aufruf auf der `Cli`:

```rust,ignore
rustango::manage::Cli::new()
    .with_settings_from_env()
    .with_logging()               // installiert aus Settings.logging
    .api(urls::api())
    .run()
    .await
```

`with_logging()` ist Opt-in — standardmäßig aus, damit ein Projekt, das selbst
`logging::setup()` aufruft, keinen zweiten Installer bekommt. Die Reihenfolge in
der Kette spielt keine Rolle: installiert wird bei `run()`, gegen die
endgültigen Settings.

> **Sag `#[rustango::main]`, dass es Platz machen soll.** Das Makro installiert
> einen Subscriber, noch bevor die Runtime gebaut ist, und jeder Installer nutzt
> `try_init`, also gewinnt der erste. Übergib `logging = false`, dann installiert
> sich deiner zuerst:
>
> ```rust,ignore
> #[rustango::main(logging = false)]
> async fn main() -> Result<(), Box<dyn std::error::Error>> {
>     rustango::manage::Cli::new()
>         .with_settings_from_env()
>         .with_logging()
>         .run().await
> }
> ```
>
> Ohne das wird der Abschnitt `[logging]` gelesen und verworfen. Früher geschah
> das still; `install()` warnt jetzt auf stderr und über `tracing`, wenn es
> bereits einen Subscriber vorfindet.

Jeder Schlüssel lässt sich pro Deployment per Umgebungsvariable überschreiben,
mit Abschnitt und Schlüssel als Pfadsegmenten:

```sh
RUSTANGO__LOGGING__LEVEL=debug
RUSTANGO__LOGGING__FORMAT=json
```

Wenn Sie den Subscriber selbst aus demselben Abschnitt bauen wollen — etwa weil
Sie den zurückgegebenen Guard brauchen, siehe unten — nehmen Sie
`Setup::from_settings`:

```rust,ignore
let settings = rustango::config::Settings::load_from_env()?;
let _guard = rustango::logging::Setup::from_settings(&settings.logging).install();
```

## In eine Datei schreiben

Logs gehen nach stdout, solange Sie nichts anderes verlangen — für einen
Container ist das richtig. Wenn Sie Dateien brauchen, schreibt `with_file`
zusätzlich in einen rollierenden Appender:

```rust,ignore
use rustango::logging::{Rotation, Setup};

let _guard = Setup::new()
    .json()
    .with_file("/var/log/myapp", "app", Rotation::Daily)
    .install();
```

Dateien landen bei `Daily` unter `{dir}/{prefix}.YYYY-MM-DD`, das Verzeichnis
wird beim ersten Schreiben angelegt. `Rotation` kennt `Daily`, `Hourly`,
`Minutely` und `Never`. `.file_only()` entfernt die stdout-Schicht — für einen
Headless-Worker oder einen daemonisierten Prozess, wo ohnehin niemand stdout
liest.

> **Halten Sie den Guard am Leben.** `install()` liefert
> `Option<tracing_appender::non_blocking::WorkerGuard>` — `Some`, wenn eine
> Datei-Senke konfiguriert ist. Der Datei-Writer ist nicht blockierend, eine
> hängende Platte kann die Request-Verarbeitung also nicht anhalten; der Preis
> ist, dass gepufferte Events erst beim Droppen des Guards geflusht werden.
> Binden Sie ihn für die Lebensdauer des Prozesses (ein `static`, ein
> `OnceLock`, oder ein `let` in `main`, das alles überlebt).
> `let _ = ...install();` droppt ihn sofort, und Sie verlieren Schreibvorgänge.
> `Cli::with_logging()` hält ihn für Sie.

## Das Access-Log

Ein Event pro abgeschlossenem Request, mit den Feldern, nach denen im Betrieb
gesucht wird:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};

let app = router.access_log(AccessLogLayer::default());
```

```text
INFO rustango::access_log: http.request.method=GET url.path=/api/posts url.query=page=2 http.response.status_code=200 duration_ms=12.4 client.address=192.0.2.1 tenant=acme
```

Das Level trägt Bedeutung, Alarmierung kann also daran ansetzen:

| Bedingung | Level |
|---|---|
| Normale Antwort | `info` |
| Status >= 400 | `warn` |
| Langsamer als `slow_threshold_ms` (Default 1000) | `warn`, Meldung `slow request` |

Einstellen:

```rust,ignore
AccessLogLayer::default()
    .errors_only()               // 2xx/3xx ganz überspringen
    .slow_threshold_ms(250)      // was als langsam gilt
    .without_ip()                // Client-IP weglassen
    .use_real_ip(true)           // TrustedRealIp aus RealIpLayer, nie rohe Header
    .skip_paths(["/health", "/ready"]) // keine Zeile für Probes; ganze Segmente
```

`RealIpLayer` muss vor dem Access-Log laufen. Mit `server::Builder` übergeben Sie
ihn an `.real_ip(layer)`; ein Layer am API-Router läuft zu spät.

Query-Parameter, die Zugangsdaten tragen, werden vor dem Schreiben mit
`[redacted]` maskiert. Ein Schlüssel wird maskiert, wenn er ein geheimes Wort
enthält, wortweise verglichen; also zählen `api_key`, `reset_token` und
`X-Api-Key`. Zu den Wörtern gehören `password`, `pass`, `pwd`, `token`, `jwt`,
`secret`, `key`, `signature`, `auth`, `credential`, `cookie`, `session`,
`otp`, dazu die OAuth-Namen `code`, `state` und `assertion`. Erweitern mit
`.redact_additional("ref")`, oder die ganze Liste ersetzen mit
`.redact(vec![...])`; die Zugangsdaten-Wörter (`password`, `passwd`, `token`, `secret`, `api_key`, `encryption_key`, ...),
`signature` und `code` bleiben in jedem Fall maskiert, auch in einem
zusammengesetzten Schlüssel (`secretary` enthält `secret`); eine eigene Liste hebt das nicht auf. Das `url.query` des Request-Spans wird genauso maskiert. Das betrifft **nur Query-Strings**; für den Rest siehe
[security.md](security.md#secrets-aus-deinen-logs-heraushalten).

### Weitere Query-Parameter aus den Einstellungen maskieren

Gibt deine App `?ref=abc` weiter, und das soll auch verborgen werden? Trag den Namen in `[audit]` ein, statt Code zu ändern:

```toml
[audit]
redact_query_params = ["ref", "invite"]
```

Diese Namen kommen zur eingebauten Liste hinzu, sie ersetzen sie nie. Übergib die geladenen Einstellungen mit `AccessLogLayer::default().with_audit_settings(&settings.audit)` an den Layer. Das `url.query` des Request-Spans nutzt dieselbe Liste.

## Welcher Mandant war das?

`tenant` benennt den Mandanten, zu dem der Request aufgelöst wurde, und ist `-`,
wenn keiner aufgelöst wurde — ein Request auf die Apex-Domain oder die
Operator-Konsole, oder eine Anwendung ohne Mandantenfähigkeit. Das Feld ist nie
leer, „kein Mandant“ liest sich also anders als ein Feld, das verloren ging.

Nichts zu verdrahten: `ChainResolver` veröffentlicht die Identität, sobald er
eine auflöst, und das Access-Log liest sie zurück. Der Mechanismus ist
[`rustango::middleware::tenant_log`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/middleware/tenant_log.rs),
ein Slot pro Request — nötig, weil die Mandantenidentität in einem Extractor
lebt, also innerhalb des Handlers und unterhalb der Middleware, die sie loggen
möchte.

Der Slug wird vom Betreiber vergeben und ist oft der Kundenname. Wenn Logs Ihre
Infrastruktur verlassen, labeln Sie stattdessen per ID:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, TenantField};

AccessLogLayer::default().tenant_field(TenantField::Id)     // tenant=42
AccessLogLayer::default().tenant_field(TenantField::Both)   // tenant=acme#42
AccessLogLayer::default().tenant_field(TenantField::Off)    // tenant=-
```

> **Nur der Request-Pfad.** Ein Hintergrund-Job läuft außerhalb des Requests,
> der ihn eingereiht hat, und hat keinen Mandanten zu loggen — der Slot gilt pro
> Task, und `tokio::spawn` erbt ihn nicht. Das ist eine bekannte Lücke.

## Request-Spans und OpenTelemetry

`TracingLayer` legt um jeden Request einen Span nach den
[semantischen Konventionen von OpenTelemetry v1.30](https://opentelemetry.io/docs/specs/semconv/http/http-spans/),
sodass ein Collector keine Attribut-Umbenennungsregeln braucht:

```rust,ignore
use rustango::middleware::tracing_layer::TracingLayer;
use tower::ServiceBuilder;

let app = ServiceBuilder::new().layer(TracingLayer::new()).service(router);
```

Der Span trägt `http.request.method`, `url.path`, `url.query`,
`network.protocol.version`, `user_agent.original`,
`http.response.status_code`, `http.response.body.size`, `duration_ms` sowie
`tenant` / `org_id`, sobald ein Mandant aufgelöst ist. Kommt der Request mit
einem W3C-`traceparent`-Header, werden zusätzlich `trace_id`, `parent_span_id`
und `trace_flags` aufgezeichnet — genau das greift eine
`tracing-opentelemetry`-Schicht ab, um sich in den Trace einzuklinken.

Status, Body-Größe und Dauer werden erst aufgezeichnet, wenn die Response
zurückkommt — dann sind die Events des Requests schon geschrieben. Der
`fmt`-Subscriber gibt Span-Felder nur an Events aus, zeigt diese drei also nie.
Lies sie aus der Access-Log-Zeile oder aus einer OpenTelemetry-Schicht, die den
Span beim Schließen ausliest.

Schon wegen des Mandantenfelds lohnt sich diese Schicht: weil die Felder am
*Span* hängen, trägt jedes während des Requests emittierte Event — auch die des
ORM — sie im Span-Kontext, ohne dass irgendein Subsystem wissen muss, was ein
Mandant ist.

**`Cli` installiert sie für Sie**, auf jedem Serving-Pfad, zusammen mit dem Access-Log.

`[logging] access_log = false` schaltet **nur das Access-Log** ab. Der Request-Span und der Header `X-Request-Id` bleiben gemountet. Die Einstellung benennt das Log, und der Dienst, für den es existiert — einer, der Requests am Rand loggt —, will genau Trace-Kontext und Request-Korrelation behalten.

`server::Builder` mountet sie ebenfalls, wenn `Cli` ihm die Konfiguration übergibt, was auf den Tenancy-Serving-Pfaden geschieht — der Tenant-Admin und die Operator-Konsole liegen hinter einem Host-Dispatch, den der Api-Router nie sieht, daher kommen die Layer auf den äußersten Router statt auf den, den Sie übergeben. Wer einen `server::Builder` komplett von Hand baut, mountet keinen der Layer, die `Cli` hinzufügt: Rufen Sie `.observability(..)` für Span und Access-Log auf sowie `.security_headers(..)`, `.allowed_hosts(..)` und `.ssl_redirect(..)` für die `[security]`-Layer — jeder ist aus, bis Sie es tun.

## Logging in Tests

Installer nutzen `try_init`, ein `logging::setup()` aus einem Test ist also auch
dann unbedenklich, wenn ein anderer Test bereits installiert hat. Um Ausgabe zu
prüfen, nehmen Sie lieber einen begrenzten Subscriber als einen globalen:

```rust,ignore
let subscriber = tracing_subscriber::fmt()
    .with_writer(make_writer)
    .with_max_level(tracing::Level::INFO)
    .finish();
let _guard = tracing::subscriber::set_default(subscriber);
```

`set_default` ist thread-lokal und liefert einen Guard, der den vorherigen
Subscriber wiederherstellt — parallele Tests geraten sich so nicht in die Quere.
`#[tokio::test]` läuft auf einer Current-Thread-Runtime, was das gesamte Future
auf dem Thread hält, den der Guard abdeckt.

## Es kommt nichts heraus

- **`RUST_LOG` gesetzt, trotzdem still.** Der Filter wird einmal gelesen, bei
  der Installation. Die Variable nach dem `setup()` zu setzen ändert nichts.
- **Das eigene Crate ist bei `info` still.** `RUST_LOG=info` gilt für jedes
  Target; wer `RUST_LOG=rustango=info` setzt, hat den eigenen Code
  herausgefiltert. Beides benennen: `RUST_LOG=info,rustango=warn`.
- **Ein Filter auf `crate::something` passt auf nichts.** Targets sind Strings,
  siehe den Hinweis unter [Targets](#targets-das-subsystem-benennen).
- **Datei nach einem Absturz leer.** Der Guard aus `install()` wurde gedroppt,
  oder der Prozess starb vor dem Flush des Appenders. Siehe
  [In eine Datei schreiben](#in-eine-datei-schreiben).
- **Zwei Subscriber, der zweite ignoriert.** `try_init` heißt: der erste
  gewinnt, stillschweigend. Wer `logging::setup()` *und* `Cli::with_logging()`
  aufruft, verliert den aus den Settings. `install()` warnt, wenn das passiert — suchen Sie auf stderr nach `logging setup ignored`. Unter `#[rustango::main]` fügen Sie `logging = false` hinzu.
