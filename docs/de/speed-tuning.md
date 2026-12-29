# Rustango auf axum schnell machen

Zuerst die gute Nachricht: Eine Rustango-App ist ab Werk schnell. Sie müssen
nichts tunen, um Zehntausende Requests pro Sekunde zu bedienen.

Diese Seite ist für den Tag, an dem Sie mehr wollen. Sie zeigt die wenigen
Stellschrauben, die wirklich zählen, was jede bringt und wie Sie es selbst
messen. Spoiler: Meistens ist die Datenbank die Grenze, nicht Ihr Rust-Code.

> **Ein Begriff ist neu?** *Pool*, *Middleware*, *Layer* — siehe das
> [Glossar](glossary.md). Die Zahlen neben anderen Frameworks stehen unter
> [Benchmarks](benchmarks.md).

## Inhaltsverzeichnis

- [Zuerst messen](#zuerst-messen)
- [Der Allocator: mimalloc](#der-allocator-mimalloc)
- [Der Pool: wenn die Datenbank die Grenze ist](#der-pool-wenn-die-datenbank-die-grenze-ist)
- [Einmal fragen, nicht in einer Schleife](#einmal-fragen-nicht-in-einer-schleife)
- [Worker-Threads](#worker-threads)
- [SQLite in der Entwicklung](#sqlite-in-der-entwicklung)
- [Middleware: was kostet, was bleibt](#middleware-was-kostet-was-bleibt)
- [Eine kurze Checkliste](#eine-kurze-checkliste)
- [Gemessene Zahlen](#gemessene-zahlen)
- [Siehe auch](#siehe-auch)

---

## Zuerst messen

Tunen Sie nie nach Gefühl. Messen, eine Sache ändern, wieder messen.

Drei Zahlen zählen:

- **Requests pro Sekunde (rps):** wie viele Requests die App pro Sekunde
  beantwortet.
- **Latenz:** wie lange ein Request dauert. Schauen Sie auf p50 (ein normaler
  Request) und p99 (der langsamste von 100). Nutzer spüren p99.
- **CPU pro Request:** wie viel Arbeit ein Request kostet. Weniger CPU heißt
  mehr Platz auf demselben Server und eine kleinere Cloud-Rechnung.

Ein einfaches Lastwerkzeug ist [oha](https://github.com/hatoo/oha). Einmal
installieren:

```bash
cargo install oha
```

Dann die App im Release-Modus bauen und einen Endpunkt beschießen:

```bash
cargo build --release
RUST_LOG=warn ./target/release/myapp &

# 64 clients at once, for 10 seconds.
oha -z 10s -c 64 http://127.0.0.1:8080/api/products
```

oha gibt die Requests pro Sekunde und die Verteilung der Latenz aus. Lassen Sie
es dreimal laufen und nehmen Sie das mittlere Ergebnis. Ein einzelner Lauf
kann schwanken.

Tipps gegen falsche Ergebnisse:

- **Immer `--release`.** Ein Debug-Build ist wie ein Sprinter in Skistiefeln.
  Die Zahlen sagen nichts.
- **Erst aufwärmen.** Die ersten Sekunden öffnen Verbindungen und füllen
  Caches. Lassen Sie oha einmal laufen und werfen Sie das Ergebnis weg.
- **CPU beobachten, während es läuft** (`top` oder `htop`). Steht Ihre App
  auf jedem Kern bei 100 %, ist die App die Grenze. Wenn nicht, ist es etwas
  anderes: oft die Datenbank oder der Pool.
- **An die Logs denken.** Das Access-Log schreibt pro Request eine Zeile auf
  Stufe `info`. `RUST_LOG=warn` schaltet das für den Test ab. In Produktion
  wollen Sie das Log meist haben, also messen Sie beide Varianten.

## Der Allocator: mimalloc

Jedes Rust-Programm fordert ständig kleine Speicherstücke an: hier ein String,
da eine Liste. Der **Allocator** ist der Teil, der sie ausgibt und
zurücknimmt.

Denken Sie an eine volle Küche, die Teller ausgibt. Der Standard-Allocator ist
ein Regal mit Tellern, das sich alle Köche teilen. Am Regal stoßen sie
zusammen. **mimalloc** gibt jedem Koch einen eigenen kleinen Tellerstapel.
Weniger Gedränge, schnellerer Service.

**So schalten Sie es ein.** Ein Projekt aus `cargo rustango new` hat es schon.
Schauen Sie in Ihre `Cargo.toml`:

```toml
[dependencies]
mimalloc = { version = "0.1", optional = true }

[features]
default = ["postgres", "mimalloc"]
mimalloc = ["dep:mimalloc"]
```

und oben in `src/main.rs`:

```rust
// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
```

Ein älteres Projekt kann diese Zeilen übernehmen. Beachten Sie: `mimalloc` ist
ein Feature **Ihrer** App, nicht von Rustango.

Zurück zum System-Allocator geht es mit einem Build ohne das Feature:

```bash
cargo build --release --no-default-features --features postgres
```

**Was es bringt:**

- Mehr Requests pro Sekunde, wo Ihre App die Arbeit selbst macht (Klartext,
  JSON, schnelle SQLite-Lesezugriffe): etwa 7–12 % mehr.
- Etwa gleiche rps, wo die Datenbank die Grenze ist. Aber jeder Request
  braucht weniger CPU (11–21 % weniger), also hat der Server mehr Platz für
  anderes.
- Es kostet etwas Speicher: ein paar MiB mehr pro Prozess.

Lassen Sie es also an. Es ist einer der billigsten Gewinne, die es gibt.

## Der Pool: wenn die Datenbank die Grenze ist

Ein **Pool** ist eine Menge offener Datenbankverbindungen, die sich die
Requests teilen. Stellen Sie sich einen Taxistand vor. Ein Request nimmt ein
Taxi (eine Verbindung), fährt zur Datenbank und gibt das Taxi zurück. Eine
neue Verbindung zu öffnen ist langsam, also lässt der Pool ein paar Taxis
warten.

Sind alle Taxis unterwegs, wartet der nächste Request in der Schlange. Das
meint „**der Pool ist die Grenze**“: Die App könnte mehr arbeiten, hat aber
keine Verbindung dafür.

Woran Sie es merken: Die CPU ist nicht voll, aber die Latenz wächst mit jedem
weiteren Client. In unserem Benchmark hatte der Pool auf den
Datenbank-Endpunkten 59–76 % der Zeit keine freie Verbindung. Und drei
verschiedene Web-Stacks stießen alle an dieselbe Decke von etwa 36.000 rps.
Die Datenbank war die Grenze, nicht der Code.

**Was Sie tun können:**

1. **Weniger Abfragen pro Request.** Das ist mit Abstand der größte Gewinn.
   Holen Sie verwandte Zeilen mit einer Abfrage statt mit einer pro Zeile
   (siehe [Das ORM](orm.md)). Eine Abfrage weniger schlägt jede Stellschraube
   auf dieser Seite.
2. **Den Pool dimensionieren.** Setzen Sie `pool_max_size` in `[database]`
   oder `RUSTANGO_DB_MAX_CONNECTIONS` in der Umgebung:

   ```toml
   [database]
   pool_max_size = 16
   ```

   Eine gute erste Schätzung ist etwa das Doppelte der CPU-Kerne des
   **Datenbank**-Servers. Dann messen. Ein größerer Pool ist nicht immer
   schneller: Ab einem Punkt jongliert die Datenbank nur mehr Verbindungen
   gleichzeitig.
3. **Jede Replik mitzählen.** Die Datenbank hat ihre eigene Grenze
   (PostgreSQL: oft 100). Zehn App-Server mit einem Pool von 16 brauchen 160
   Verbindungen. Siehe [`pool_max_size`](database-tuning.md#pool_max_size).

**Bei Multi-Tenancy (Schema-Modus)** bekommt jeder Tenant einen eigenen kleinen
Pool: standardmäßig 3 Verbindungen (`scoped_pool_max_connections` in
`TenantPoolsConfig`). Ein sehr aktiver Tenant kann diese Grenze erreichen,
lange bevor die Datenbank ausgelastet ist. Die Einstellungen der Tenant-Pools
stehen in [manage](manage.md).

**Prüfen Sie, dass die Einstellungen ankommen.** `Cli::with_settings(...)` und
`Cli::with_settings_from_env()` wenden `[database]` auf jeden Pool an. Hat Ihr
`Cli` keine Settings (die einfache API-Vorlage), rufen Sie das als Erstes in
`run()` auf:

```rust
rustango::sql::configure_pools(rustango::sql::PoolTuning::default());
```

Es schaltet auch die Speicherstatistik von SQLite ab (siehe die nächsten
Abschnitte). Die Umgebungsvariablen wirken so oder so.

## Einmal fragen, nicht in einer Schleife

Du hast eine Liste von IDs und willst die Zeilen dazu. Starte nicht eine
Abfrage pro ID. Jede Abfrage ist ein Weg zur Datenbank und zurück.

Das ist wie beim Einkaufen: Nimm den ganzen Zettel einmal mit. Fahre nicht nach
jeder Tomate nach Hause.

```rust
// Slow: 50 ids, 50 trips to the database.
let mut products = Vec::new();
for id in &ids {
    products.extend(Product::objects().where_(Product::id.eq(*id)).fetch(&pool).await?);
}

// Fast: 50 ids, one trip.
let products = Product::objects().where_(Product::id.is_in(ids)).fetch(&pool).await?;
```

Die Zeilen können in beliebiger Reihenfolge kommen: Nimm `.order_by(...)`, wenn
sie wichtig ist. Eine leere Liste ist erlaubt und liefert keine Zeilen. Für
verknüpfte Zeilen nimm `select_related` oder `prefetch_related`: siehe
[ORM](orm.md).

## Worker-Threads

Ein **Worker-Thread** ist einer der Threads, die Ihre Request-Handler
ausführen. `#[rustango::main]` startet einen pro CPU-Kern. Das passt meistens.

Um die Zahl zu ändern, setzen Sie eine Umgebungsvariable:

```bash
TOKIO_WORKER_THREADS=4 ./target/release/myapp
```

Wann ändern:

- **In einem Container mit CPU-Limit.** Passen Sie die Zahl an das Limit an.
  Vier Threads, die sich zwei Kerne teilen, sind wie vier Leute auf zwei
  Stühlen.
- **Wenn die Datenbank auf demselben Rechner läuft.** Lassen Sie ihr ein paar
  Kerne.

Mehr Threads als Kerne machen die App nicht schneller. Sie wechseln nur mehr
hin und her.

## Eine Laufzeit pro Kern

Dieser Abschnitt ist zurzeit nur auf Englisch beschrieben:
[One runtime per core](https://github.com/ujeenet/rustango/blob/main/docs/speed-tuning.md#one-runtime-per-core).

## SQLite in der Entwicklung

SQLite ist toll für Entwicklung und Tests: kein Server, nur eine Datei.
Rustango stellt es schon auf Tempo ein:

- **WAL-Modus** für eine Datenbankdatei. Leser blockieren den Schreiber nicht.
- **`synchronous = NORMAL`** unter WAL. Ein Commit überspringt das langsame
  Schreiben auf die Platte. Ein Absturz der App verliert nichts. Ein
  Stromausfall kann die letzten Commits verlieren.
- **Speicherstatistik aus.** Ist sie an, nimmt jede Speicheranforderung von
  SQLite eine Sperre für den ganzen Prozess. Ein viel genutzter
  Listen-Endpunkt steht dann die meiste Zeit dafür an. `configure_pools`
  schaltet sie beim Start ab (siehe
  [den Abschnitt zum Pool](#der-pool-wenn-die-datenbank-die-grenze-ist)).
  Lassen Sie `sqlite_memory_stats` auf `false`.
- **Ein WAL-Checkpoint jede Sekunde,** damit die WAL-Datei nicht endlos wächst.

Denken Sie daran: SQLite hat **einen Schreiber zur Zeit**, egal wie groß der
Pool ist. Ein größerer Pool hilft beim Lesen, nie beim Schreiben. Für
Produktion mit vielen Schreibern nehmen Sie PostgreSQL oder MySQL. Details
stehen in [Datenbank-Tuning](database-tuning.md#backends-unterscheiden-sich).

## Middleware: was kostet, was bleibt

**Middleware** ist Code, der um jeden Request herum läuft: vor Ihrem Handler
und danach. Jedes Stück ist ein **Layer**. Mehr Layer, mehr Arbeit pro
Request. Die ganze Liste steht in [Middleware](middleware.md).

Wir haben den ganzen Stack gemessen, den `Cli` einhängt, nicht jeden Layer
einzeln. Auf Endpunkten ohne Datenbankarbeit ist der Stack ein echter Teil der
CPU-Kosten. Auf Endpunkten mit Datenbank ist er klein neben der Abfrage.

**Behalten Sie diese.** Sie sind billig und schützen Sie. Sie für einen
Benchmark abzuschalten ist, als würde man die Bremsen ausbauen, damit das Auto
leichter wird.

| Layer | Warum behalten |
|---|---|
| Security-Header | Stoppt Clickjacking, Sniffing und Co. Siehe [Security-Header](middleware.md#security-header). |
| Request-id | Verbindet alle Log-Zeilen eines Requests. |
| Fehlerformat | Jede Fehlerantwort hat dieselbe Form, Panics eingeschlossen. |
| Panic-Schutz | Ein Panic im Handler wird ein 500, keine abgebrochene Verbindung. |
| Body-Limit, Request-Timeout | Verhindern, dass ein riesiger Upload oder ein hängender Request den Server auffrisst. |
| Erlaubte Hosts, CSRF | Blocken gefälschte Requests. |

**Schauen Sie sich diese an.** Sie kosten mehr oder helfen nur manchen Apps.

| Layer | Was Sie wissen sollten |
|---|---|
| Access-Log | Eine Log-Zeile pro Request. In Produktion behalten, aber Logs schnell ausgeben (stdout, keine langsame Datei). `[logging] access_log = false` schaltet es ab. Siehe [Das Access-Log](logging.md#das-access-log). |
| Kompression | Kostet CPU bei jeder großen Antwort. Oft besser im Proxy (nginx, ein CDN). |
| ETag | Hasht den Antwort-Body. Hilft nur, wenn Clients `If-None-Match` schicken. |
| CSP-Nonce | Mit dem Feature `admin` hängt `Cli` es an jede Antwort. Eine reine API-App kann ohne `admin` bauen. |
| Debug-Panel, Live-Reload | Nur in der Entwicklung. Nie in Produktion. |

## Eine kurze Checkliste

1. Mit `--release` bauen. Immer.
2. mimalloc anlassen.
3. Die Abfragen pro Request zählen. Die unnötigen entfernen.
4. Den Pool an die Datenbank anpassen und jede Replik mitzählen.
5. Sicherstellen, dass `configure_pools` vor dem ersten Pool läuft.
6. Worker-Threads an die CPU anpassen, die Sie wirklich haben.
7. Die Schutz-Layer behalten. Nur die reinen Entwicklungs-Layer weglassen.
8. Wieder messen. Feiern. Vielleicht mit einem Kaffee (einem schnellen).

<!-- measured-version -->
## Gemessene Zahlen

Diese Zahlen stammen aus einem Benchmark-Lauf, gemessen mit Version 0.97.1 am
2026-12-19. Rechner: Apple M3 Pro, 4 Worker-Threads, ein Pool von 16 (SQLite:
10), oha auf demselben Rechner, jede Zahl die mittlere von 3 Läufen. Von
Release zu Release ändern sie sich ein wenig. Die vollen Tabellen stehen auf
der Seite [Benchmarks](benchmarks.md).

**Requests pro Sekunde, 64 Clients, mimalloc an:**

| Endpunkt | PostgreSQL | MySQL | SQLite |
|---|--:|--:|--:|
| Klartext | 192.690 | 193.865 | 194.490 |
| JSON | 193.102 | 194.262 | 194.359 |
| Eine Zeile per id | 35.888 | 34.325 | 137.513 |
| Liste mit 50 Zeilen | 30.815 | 16.337 | 58.414 |
| Eine Zeile anlegen | 22.458 | 7.979 | 29.698 |

**mimalloc gegen den System-Allocator:**

| | Klartext / JSON | Eine Zeile | Liste | Anlegen | CPU pro Request (eine Zeile, Liste) |
|---|--:|--:|--:|--:|--:|
| PostgreSQL | +7 % | +1 % | +2 % | -1 % | -11 % |
| MySQL | +8 % | +1 % | +2 % | 0 % | -14 bis -21 % |
| SQLite | +8 % | +12 % | +10 % | -1 % | -11 % |

Der höchste Speicherverbrauch (RSS) stieg mit mimalloc um 2–4 MiB pro Prozess.

**Der Pool:** Auf PostgreSQL hatte der Pool von 16 auf den
Datenbank-Endpunkten 59–76 % der Zeit keine freie Verbindung. Jeder ORM-Aufruf
war genau ein Weg zur Datenbank und zurück.

**Der Middleware-Stack:** Dasselbe ORM, ausgeliefert über actix-web ohne die
`Cli`-Layer, brauchte bei Klartext etwa 22 % weniger CPU pro Request, bei
gleichen rps. Siehe [Rustango mit actix-web](actix-web.md#gemessene-zahlen).

## Siehe auch

- [Datenbank-Tuning](database-tuning.md): jede Pool-Einstellung.
- [Middleware](middleware.md): alle eingebauten Layer.
- [Logging](logging.md): das Access-Log und die Log-Stufen.
- [Benchmarks](benchmarks.md): Rustango neben anderen Frameworks.
- [Rustango mit actix-web](actix-web.md): das ORM ohne axum.
