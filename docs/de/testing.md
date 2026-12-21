# Testen

Schnelle, zuverlässige Tests müssen deine App so ansteuern, wie es ein Client tut — ohne
einen Server zu booten oder das Netzwerk zu berühren. **Rustango**s `TestClient` führt deinen
Router **in-process** aus: du rufst `client.get("/path")` auf, es routet die Anfrage
durch den echten Stack (Extractors, Middleware, Handler) und gibt dir die
Antwort zum Assertieren zurück. Füge Transaction-Rollback-Isolation für Datenbanktests und
ein Set von Response-Assertions hinzu, und ein ganzer Request-Ablauf ist ohne
Socket testbar.

[![Testen in Rustango: TestClient umschließt deinen Router und sendet In-process-Anfragen durch den echten Handler-Stack; die TestResponse macht Status, Text und JSON zum Assertieren verfügbar — kein Socket, kein Server](../img/testing.png)](../img/testing.png)

> **Neu bei einem Begriff hier?** *router*, *handler*, *fixture*, *rollback* — siehe das
> [Glossar](glossary.md).

> **Quelle:** `rustango::testkit::client` (`TestClient`, `TestResponse`) — braucht
> das Feature `admin` oder das kleine `test-client`, weil es einen `axum::Router` umhüllt. `rustango::testkit::db`
> (`with_rollback`) ist ungegated. `rustango::testkit::assertions` wird immer
> kompiliert, aber seine Response-Helfer (`assert_status_2xx`, `assert_redirects`,
> `assert_cookie_set`, …) brauchen ein HTTP-Feature wie `admin` oder `manage`.
>
> **Lauffähige Version:** die untenstehenden Snippets *sind* ein bestehender Test —
> [`testing_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/testing_doc.rs)
> (`cargo test -p rustango --test testing_doc`). Nahezu jede andere `*_doc.rs`
> in diesem Repo verwendet `TestClient` auf dieselbe Weise.

## Inhaltsverzeichnis

- [Schritt 1 — Steuere deine App mit TestClient an](#schritt-1--steuere-deine-app-mit-testclient-an)
- [Schritt 2 — Assertiere auf die Response](#schritt-2--assertiere-auf-die-response)
- [JSON, Header und Bodies senden](#json-header-und-bodies-senden)
- [Eine echte API testen](#eine-echte-api-testen)
- [Datenbanktests mit Rollback](#datenbanktests-mit-rollback)
- [Mit Fixtures befüllen](#mit-fixtures-befüllen)
- [Live-Suites, und warum ein grüner Lauf nichts beweisen muss](#live-suites-und-warum-ein-grüner-lauf-nichts-beweisen-muss)
- [Response-Assertion-Helper](#response-assertion-helper)
- [Siehe auch](#siehe-auch)

---

## Schritt 1 — Steuere deine App mit TestClient an

Umschließe einen beliebigen `axum::Router` in einem `TestClient` und sende Anfragen — kein Socket wird gebunden,
kein Server-Task gestartet. Die Anfrage fließt durch deine echte Middleware und
Handler:

```rust
use rustango::testkit::client::TestClient;

let client = TestClient::new(app());          // app() returns your Router

let res = client.get("/ping").send().await;   // routed in-process
assert_eq!(res.status, 200);
```

`TestClient` hat `get` / `post` / `put` / `patch` / `delete` / `head` /
`query`, dazu `request(method, path)`, jeweils einen Builder zurückgebend, den
du mit `.send().await` abschließt.

Der Client verhält sich wie ein Browser auf `http://testserver`:

- **Ein Cookie-Jar.** `Set-Cookie` wird gespeichert und bei späteren Requests
  an passende Pfade zurückgeschickt. Lies ihn mit `cookie(name)` oder
  `cookies()`, befülle ihn mit `set_cookie`, leere ihn mit `clear_cookies`.
- **`Host: testserver`** und ein same-origin `Origin` bei unsicheren Methoden,
  sofern der Request keine eigenen setzt.
- **Peer-Adresse `127.0.0.1`.** Pro Request änderbar mit `.remote_addr(addr)`.
- **CSRF wird durchgesetzt.** Sende das Token mit `.with_csrf()` (Header
  `X-CSRF-Token`) oder einem `_csrf`-Formularfeld; `csrf_token()` liest es.

---

## Schritt 2 — Assertiere auf die Response

`TestResponse` macht den Status und Body in jeder Form verfügbar, die du brauchst:

```rust
let res = client.get("/ping").send().await;

res.status;                 // u16 — e.g. 200
res.text();                 // body as a String
res.header("content-type"); // Option<&str>
```

```rust
// JSON, two ways:
let res = client.post("/echo").json(&json!({ "name": "Ada" })).send().await;
assert_eq!(res.json_value()["name"], "Ada");   // untyped

#[derive(serde::Deserialize)]
struct Out { name: String }
let out: Out = res.json();                       // typed
assert_eq!(out.name, "Ada");
```

---

## JSON, Header und Bodies senden

Der Request-Builder verkettet alles vor `.send()`:

```rust
let res = client
    .post("/api/posts")
    .header("authorization", "Bearer <token>")   // auth, content negotiation, …
    .json(&json!({ "title": "Hello", "body": "..." }))
    .send()
    .await;
assert_eq!(res.status, 201);
```

Nutze `.form(&[("k", "v")])` für einen Formular-Body, `.body(...)` für rohe
Bytes, und eine fehlende Route gibt ein echtes `404` zurück — verifiziert im
zugrunde liegenden Test.

`.send_following_redirects(max_hops)` folgt bis zu so vielen Redirects wie ein
Browser und gibt die letzte Antwort mit der `(status, location)`-Kette zurück.
`client.get_following_redirects(path, max_hops)` ist die `GET`-Abkürzung.

### Anmelden

- `client.login(path, &[("username", "ada"), ("password", "…")])` meldet über
  das Formular an: Es holt `path` für ein CSRF-Token, wenn der Jar keines hat,
  und sendet dann die Felder. Das Session-Cookie bleibt im Jar.
- `client.logout(Some(path))` postet an die Logout-Route; `logout(None)` leert
  nur den Jar.
- Mit `tenancy` legen `force_login_tenant_user(&secret, &tenant, &user, ttl_secs)`
  und `force_login_operator(&secret, &operator, ttl_secs)` ein Session-Cookie
  ohne Formular in den Jar. Die Zeile muss gespeichert sein.

---

## Eine echte API testen

`app()` in deinen Tests ist einfach dein Router. Für eine DB-gestützte API baue ihn genau
so, wie es `main.rs` tut, aber mit einem Test-Pool — das Muster, das die meisten `*_doc.rs`-Tests verwenden:

```rust
/// A private, empty in-memory SQLite database with a table for every model.
async fn test_pool() -> rustango::sql::Pool {
    let pool = rustango::sql::Pool::connect("sqlite::memory:").await.unwrap();
    rustango::migrate::apply_all(&pool).await.unwrap();
    pool
}

async fn app() -> axum::Router {
    PostViewSet::router("/api/posts", test_pool().await)
}

#[tokio::test]
async fn create_then_list() {
    let client = TestClient::new(app().await);
    let created = client.post("/api/posts")
        .json(&json!({ "title": "Hi", "body": "b" }))
        .send().await;
    assert_eq!(created.status, 201);

    let list = client.get("/api/posts").send().await;
    assert!(list.json_value()["results"].is_array());
}
```

`test_pool()` gibt jedem Test seine eigene Datenbank: eine private, leere SQLite-Datenbank im Arbeitsspeicher. `apply_all` legt für jedes Modell, das deine Crate registriert, eine Tabelle an. So berührt ein Test nie deine Entwicklungsdatenbank und sieht nie die Zeilen eines anderen Tests. Dafür braucht es das Feature `sqlite`; ein Projekt für PostgreSQL führt also `cargo test --no-default-features --features sqlite` aus. `apply_all` führt deinen Ordner `migrations/` nicht aus; um auf PostgreSQL oder MySQL zu testen, verbinde dich mit einer eigenen Testdatenbank und wende die Migrationen dort an.

Dies ist der [ViewSets](viewsets.md)-Test aus jenem Leitfaden — derselbe `TestClient`.

### Ein Szenario, drei Backends

`tri_dialect_test!` fächert eine Liste von Szenariofunktionen in einen `#[tokio::test]` pro Backend auf. Jedes Szenario ist eine `async fn(&Pool)`:

```rust
tri_dialect_test! {
    model: Account,
    scenarios: [credits_the_balance, refuses_a_negative_balance],
}
```

Das erzeugt `tri_postgres::credits_the_balance`, `tri_mysql::credits_the_balance` und `tri_sqlite::credits_the_balance` und so weiter. Jeder Test nimmt ein gemeinsames Lock, öffnet sein Backend, legt die Tabelle des Modells aus seinem Schema an und ruft das Szenario auf. `setup: path` anstelle von `model:` führt Ihre eigene `async fn(&Pool)` aus, und `sqlite: file` gibt SQLite eine dateibasierte Datenbank.

Die Backends hängen an den Features von **rustango**, nicht an denen Ihrer App: Ein rustango-Build ohne `mysql` hat gar keine MySQL-Tests, statt Tests, die überspringen. Ein Backend, das gebaut ist, aber keine URL hat (`DATABASE_URL` für PostgreSQL, `MYSQL_TEST_URL` für MySQL), überspringt, und eine gesetzte, aber nicht erreichbare URL lässt den Test fehlschlagen. SQLite läuft immer, im Speicher. Nutzen Sie `by_dialect!` in einem Szenario für eine Assertion, die je Backend abweicht; ein fehlender Arm kompiliert nicht. Das Makro braucht das Feature `testkit`.

### Ein Test mit angemeldetem Benutzer (eine Datenbank)

Mit einer Datenbank und dem JWT-Login aus [Erste Schritte](getting-started.md) (Schritt 14) gibt es keine Session, die man erzwingen könnte. Registriere dich, melde dich an und sende das Token, so wie es ein echter Client tut. Dieser Test hängt die Routen aus Schritt 14 unter `/api` ein und setzt seinen eigenen Signierschlüssel, weil ein Test keine `.env` lädt:

```rust
use rustango::testkit::client::TestClient;
use serde_json::json;

#[tokio::test]
async fn a_signed_in_user_can_write_a_post() {
    // The Step 14 signing key; a test loads no `.env`.
    std::env::set_var("JWT_SECRET", "test-only-jwt-secret-at-least-32-bytes-long");
    let app = axum::Router::new().nest("/api", myblog::urls::rest_api(test_pool().await));
    let client = TestClient::new(app);
    let credentials = json!({ "username": "ada", "password": "correct-Horse-battery-9" });

    let registered = client.post("/api/register").json(&credentials).send().await;
    assert_eq!(registered.status, 201);

    let login = client.post("/api/login").json(&credentials).send().await;
    assert_eq!(login.status, 200);
    let token = login.json_value()["access_token"].as_str().unwrap().to_owned();

    let created = client
        .post("/api/posts")
        .header("authorization", &format!("Bearer {token}"))
        .json(&json!({ "title": "Hi", "content": "b" }))
        .send()
        .await;
    assert_eq!(created.status, 201);
    assert_eq!(created.json_value()["author_id"], registered.json_value()["id"]);
}
```

Das Beispielprojekt prüft mit `tests/auth_flow.rs` jeden Fall aus Schritt 14 auf diese Weise.

### Zwei Tenants, jeder Modus

Ein tenantübergreifender Test braucht zwei Tenants mit unterschiedlichen Daten, sonst kann er nicht fehlschlagen. `testkit::two_tenants::TwoTenants` baut sie: eine eigene Registry, zwei migrierte Orgs mit verschiedenen IDs, und am Ende wird alles gelöscht. Der Datenbankmodus läuft auf jedem Backend, der Schema-Modus auf PostgreSQL, mit `hstore` in `public`. `two_tenants_test!` führt jede `async fn(&TwoTenants<DB>)` auf jedem Zweig aus, der gebaut und konfiguriert ist:

```rust
use rustango::testkit::two_tenants::{Side, TwoTenants};

async fn notes_stay_home<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Note::SCHEMA]).await.unwrap();
    let mut note = Note { id: Auto::Unset, body: "a1".into() };
    note.insert(&tt.pool(Side::A).await.unwrap()).await.unwrap();
    assert!(tt.rows::<Note, String>(Side::B, "body").await.unwrap().is_empty());
}

rustango::two_tenants_test! { scenarios: [notes_stay_home] }
```

Das Fixture legt außerdem Nutzer an, vergleicht die Zeilen eines Tenants mit einer exakten Liste, prüft, dass eine Tabelle nicht in der Registry liegt, und prüft im Schema-Modus den Suchpfad eines Tenants. Braucht die Features `testkit` und `tenancy`.

---

## Datenbanktests mit Rollback

Tests, die in eine Datenbank schreiben, dürfen keinen Zustand ineinander lecken lassen.
`testkit::db::with_rollback` führt deinen Test innerhalb einer Transaktion aus und **rollt sie zurück**
am Ende, sodass jeder Test vom selben sauberen Zustand startet und nichts persistiert wird:

```rust
use rustango::testkit::db::with_rollback;

#[tokio::test]
async fn creating_a_post_persists_it() {
    with_rollback(&pool, |tx| Box::pin(async move {
        // ... insert + assert against `&mut *tx.lock().await?` ...
        // everything here is rolled back when the closure returns
        Ok(())
    })).await.unwrap();
}
```

Das `Box::pin` ist Pflicht, keine Stilfrage: Die Schranke ist
`for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<…> + Send + 'tx>>`,
so darf die Closure `tx` über ihre eigenen Await-Punkte hinweg ausleihen. Ein
`atomic()` auf demselben Pool innerhalb der Closure ist ein Savepoint und wird
ebenfalls zurückgerollt; gib den Guard davor oder vor einem `bulk_insert_pool`
frei, sonst schlagen sie mit `NestedAtomic` fehl. Die Closure liefert
`Result<T, ExecError>`, ebenso `with_rollback` — das Rollback passiert so oder
so, das `unwrap` betrifft also deine Assertions, nicht das Aufräumen.

Für SQLite verwenden die `*_sqlite_live.rs`-Tests überall in diesem Repo stattdessen eine In-Memory-
Datenbank pro Test — ebenfalls vollständig isoliert, mit null externem Setup.

Code, der wirklich committen muss (Signale, `on_commit`-Hooks), läuft nicht
unter einem Rollback. Nutze `with_truncate_after(&pool, &["posts"], || async move { … })`:
Der Body committet, danach werden die genannten Tabellen geleert, auch wenn der
Body panict. Führe solche Tests nacheinander hinter einem gemeinsamen
`tokio::sync::Mutex` aus. `truncate_tables(&pool, &[…])` ist das Leeren allein.

### Weitere Helfer

| Modul | Was es dir gibt |
|---|---|
| `testkit::server::LiveServer` (`admin`) | Ein echter Socket: `LiveServer::spawn(router)`, dann `url(path)` |
| `testkit::factory` | `Sequence` (ein Zähler, der Werte baut) und der Trait `Factory` mit `build_batch(n)` |
| `testkit::data` | `setup_test_data!` / `setup_test_data_async!`: ein Fixture, einmal pro Prozess gebaut |
| `testkit::settings` (`config`) | `with_overridden(settings, future)`: `Settings::load` gibt in der Future `settings` zurück |
| `testkit::filter` | `tags!("slow")` am Anfang eines Tests; `RUSTANGO_TEST_TAGS` / `RUSTANGO_TEST_EXCLUDE_TAGS` wählen aus, was läuft |
| `testkit::sql` (`testkit`) | `query`, `query_as`, `query_scalar`, `raw_sql`: rohes sqlx auf zur Laufzeit gebautem SQL-Text, den sqlx 0.9 ohne `AssertSqlSafe` ablehnt. Nur für Tests; Werte gehören in Binds |

---

## Mit Fixtures befüllen

Eine Fixture ist eine JSON-Datei mit Zeilen, die vor einem Test in eine Tabelle kommen, wie Stühle, die man vor einem Treffen aufstellt. Sie ist ein Array von Objekten, eines pro Zeile.

```rust
use rustango::orm::fixtures::{load_all, Fixture};

let users = Fixture::new("users").from_file("fixtures/users.json")?;
let posts = Fixture::new("posts").from_value(serde_json::json!([
    {"title": "Hello", "author_id": 1}
]))?;

// Parents first, so foreign keys hold. Returns the number of rows inserted.
let n = load_all(&[("rustango_users", &users), ("blog_post", &posts)], &pool).await?;
```

`load_into(table, &pool)` lädt eine einzelne Fixture. Alle Zeilen einer Fixture laufen in einer Transaktion. Besitzt ein registriertes Modell die Tabelle, müssen die Schlüssel seine Felder sein, und die Werte werden daraus typisiert; Werte werden immer als Parameter gebunden, nie in SQL eingefügt. Das ist nicht das Format der Verben `dumpdata` und `loaddata`, die jede Zeile als `{"model", "pk", "fields"}` verpacken; siehe [manage](manage.md).

---

## Live-Suites, und warum ein grüner Lauf nichts beweisen muss

Tests mit dem Namen `*_live.rs` sprechen mit einer echten Datenbank. Die meisten
brauchen nichts von dir; der Rest braucht eine Umgebungsvariable, und **wenn sie
fehlt, schlagen sie nicht fehl. Sie machen ein `return`, und der Lauf meldet
Erfolg.**

Das ist Absicht — es hält `cargo test` auf einem Laptop ohne Server lauffähig —
aber es bedeutet, dass ein bestandener Lauf kein Beleg dafür ist, dass die Suite
gelaufen ist. Gut zu wissen, bevor du ein grünes Ergebnis als Abdeckung liest.

### Welche Variable jede Suite will

| Variable | Suites | Was sie brauchen |
|---|---:|---|
| *(keine)* | 236 | Nichts — eine In-Memory- oder temporäre Datei-SQLite. Laufen immer. |
| `DATABASE_URL` | 265 | Ein erreichbarer PostgreSQL-Server. |
| `MYSQL_TEST_URL` | 198 | Ein erreichbarer MySQL-8+-Server. **Nicht** `DATABASE_URL`. |
| `REDIS_TEST_URL` | 2 | Ein erreichbares Redis. |

Eine Suite, die zwei Variablen liest, wird unter beiden gezählt, die Spalte
summiert sich also nicht auf die Anzahl der Dateien.

Die `*_tri.rs`-Suiten werden unter beiden Server-Variablen gezählt. Sie lesen
selbst keine Variable — `Backend::pool()` übernimmt das — und ihr SQLite-Arm
läuft auch ohne gesetzte Variablen. Sie als „braucht nichts“ zu zählen wäre
deshalb formal haltbar und praktisch falsch: Die beiden Arme, die einen Server
brauchen, sind der Grund für diese Suiten. Starte beide Server, sonst meldet
eine Tri-Suite eine gesunde Trefferzahl und hat ein Backend von dreien geprüft.

MySQL ist das, worüber Leute stolpern: es liest seine eigene Variable, also führt
eine Shell, in der nur `DATABASE_URL` gesetzt ist, die Postgres-Suites aus und
überspringt stillschweigend jede MySQL-Suite.

### Nacheinander ausführen

Die Live-Suiten teilen sich eine Datenbank, und die meisten löschen oder leeren
die Framework-Tabellen im Setup, parallel ausgeführt kämpfen sie also um den
Katalog. Nutze das Profil `live`, das `test-threads = 1` setzt:

```bash
cargo nextest run --profile live --workspace --all-features
```

Ohne es gibt es viele Fehlschläge, und keiner davon ist echt: 758 gegen
PostgreSQL, 95 gegen MySQL, mit dem Profil in beiden Fällen 0. Die
`tokio::sync::Mutex`-Guards in diesen Suiten helfen nicht, weil nextest jeden
Test in seinem eigenen Prozess ausführt und ein Mutex in einem Prozess keinen
anderen erreicht.

Das ist ein Workaround, keine Lösung — Datenbanken pro Prozess würden die
Parallelität zurückbringen.

### Einen Skip von einem Pass unterscheiden

Die meisten Skips sind ein nacktes frühes `return` ganz ohne Ausgabe. Eine
Minderheit gibt zuvor eine Zeile auf stderr aus, die `cargo test` versteckt,
solange du nicht danach fragst:

```bash
cargo test --test <name> -- --nocapture
```

Das verlässliche Signal ist die Anzahl. Eine Live-Suite, die `0 passed` meldet —
oder weit weniger, als die Datei enthält —, hat übersprungen.
`running 2 tests … 2 passed` ohne laufenden Server heißt, dass diese beiden Tests
früh zurückgekehrt sind.

Wenn du willst, dass eine Suite fehlschlägt statt zu überspringen, wenn ihr
Server fehlt, setze die Variable auf eine absichtlich falsche URL: sie schlägt
dann beim Verbinden fehl, was ein lauteres und ehrlicheres Signal ist als ein
Skip.

---

## Response-Assertion-Helper

Für rohe `axum::Response`-Werte (z. B. aus `tower::oneshot`) liefert `testkit::assertions`
fertige Prüfungen für Status, Redirects und Cookies:

```rust
use rustango::testkit::assertions::{assert_status_2xx, assert_redirects, assert_cookie_set};

assert_status_2xx(&res);
assert_redirects(&res, "/login?next=/dashboard");
assert_cookie_set(&res, "rustango_session", None);
```

Ebenfalls verfügbar: `assert_status` / `assert_status_in` / `assert_status_4xx` /
`assert_status_5xx`, `assert_header`, `assert_content_type`,
`assert_redirect_chain`, `assert_cookie_not_set` und `assert_messages`.

Zum Zählen von Abfragen nutze `rustango::sql::query_counter` (`assert_num_queries`, `QueryCounter`): Jede Abfrage erhöht ihn, darum liegt er in `sql`. `testkit::assertions::query_counter` exportiert ihn erneut.

---

## Siehe auch

- [ViewSets](viewsets.md) · [HTML-Views](html-views.md) — worauf du den
  `TestClient` richtest.
- [Middleware](middleware.md) — `TestClient` übt auch die Layer aus (DB-frei,
  via `tower::oneshot` in `middleware.rs`).
- [Erste Schritte](getting-started.md) — Schritt 16 schreibt den ersten Test.
- [`manage` CLI](manage.md) — `make:test` scaffoldet ein Test-Modul.
