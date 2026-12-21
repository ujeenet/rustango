# Rustango mit actix-web

Der Webserver von Rustango baut auf axum auf. Die Datenbank-Hälfte von Rustango
braucht axum aber gar nicht. Sie können das ORM, den Pool, den Cache und die
Migrationen aus einer [actix-web](https://actix.rs)-App nutzen.

Diese Seite baut Schritt für Schritt einen kleinen Shop auf actix-web. Am Ende
haben Sie eine lauffähige App: eine Produktliste, einen Endpunkt zum Anlegen
von Produkten, einen Warenkorb in einer Session und Migrationen.

> **Ein Begriff ist neu?** *Pool*, *Migration*, *Handler*, *Session* — siehe
> das [Glossar](glossary.md).

## Inhaltsverzeichnis

- [Sollten Sie actix-web nehmen?](#sollten-sie-actix-web-nehmen)
- [Was geht und was nicht](#was-geht-und-was-nicht)
- [Schritt 1: Cargo.toml](#schritt-1-cargotoml)
- [Schritt 2: das Model](#schritt-2-das-model)
- [Schritt 3: zuerst die Pool-Einstellungen](#schritt-3-zuerst-die-pool-einstellungen)
- [Schritt 4: Handler zum Auflisten und Anlegen](#schritt-4-handler-zum-auflisten-und-anlegen)
- [Schritt 5: eine kleine Session im Datenbank-Cache](#schritt-5-eine-kleine-session-im-datenbank-cache)
- [Schritt 6: main und Migrationen](#schritt-6-main-und-migrationen)
- [Starten](#starten)
- [Gemessene Zahlen](#gemessene-zahlen)
- [Siehe auch](#siehe-auch)

---

## Sollten Sie actix-web nehmen?

Kurze Antwort: Nehmen Sie axum, wenn nichts dagegen spricht.

**Geschwindigkeit ist kein Grund.** Rustango auf actix-web schafft genauso
viele Requests pro Sekunde wie Rustango auf axum. Die meisten echten Endpunkte
warten auf die Datenbank. Der Datenbank ist es egal, welches Web-Framework die
Abfrage schickt. Wie zwei Lieferwagen im selben Stau: Der stärkere Motor hilft
nicht.

actix-web braucht pro Request etwas weniger CPU und Speicher. Sein HTTP-Stack
ist kleiner, und es läuft keine der Schutz-Schichten von Rustango
(Security-Header, Fehlerformat, Panic-Schutz und so weiter). Ein Teil der
Ersparnis ist also Arbeit, die Sie selbst wieder einbauen müssten.

**Gute Gründe für actix-web:**

- Sie haben schon eine actix-web-App und wollen ein besseres ORM darin.
- Ihr Team kennt actix-web gut.
- Sie wollen nur das ORM und die Migrationen, kein ganzes Framework.

**Gute Gründe, bei axum zu bleiben:** Sie wollen den Admin, fertige Sessions
und Login, Multi-Tenancy, die `manage`-Kommandozeile oder die sicheren
Voreinstellungen. Nichts davon läuft auf actix-web.

## Was geht und was nicht

**Läuft auf actix-web** (ganz ohne axum im Build):

| Teil | Hinweise |
|---|---|
| Das ORM | `#[derive(Model)]`, `find`, `objects().where_(..).order_by(..).limit(..).fetch(..)`, `save`, Transaktionen. Siehe [Das ORM](orm.md). |
| `rustango::sql::Pool` | Ein Pool für alle actix-Worker. |
| `DatabaseCache` | Ein Key/Value-Cache in einer Datenbanktabelle. Feature `cache`. Siehe [Caching](caching.md). |
| Migrationen | `rustango::manage::migrate::run` gibt Ihnen `dbmigrate make`, `dbmigrate apply`, `dbmigrate status` und die anderen Befehle. Siehe [Migrations-Engine v2](migrations-v2.md). |
| Alle drei Datenbanken | PostgreSQL, MySQL und SQLite. |

**Nur axum** (läuft nicht auf actix-web):

| Teil | Was Sie stattdessen tun |
|---|---|
| `manage::Cli` und `#[rustango::main]` | `#[actix_web::main]` nehmen und `manage::migrate::run` selbst aufrufen ([Schritt 6](#schritt-6-main-und-migrationen)). |
| Der Admin | Kein Ersatz. |
| `SessionLayer`, `CurrentSession`, Login-Abläufe | Eine kleine Session selbst bauen ([Schritt 5](#schritt-5-eine-kleine-session-im-datenbank-cache)). |
| `rustango::http::Json`, `ShortcutError` | actix' `web::Json` und einen eigenen Fehlertyp nehmen. |
| Tenancy-Extractors | Kein Ersatz. |
| Middleware: Security-Header, CSRF, Fehlerformat, Access-Log | actix-Middleware nehmen oder selbst schreiben. |

## Schritt 1: Cargo.toml

Das Wichtigste ist `default-features = false`. Die Standard-Features von
Rustango enthalten den Webserver. Schalten Sie sie ab und wählen Sie dann eine
Datenbank und den Cache.

```toml
[package]
name = "shop"
version = "0.1.0"
edition = "2021"

[dependencies]
# Pick one or more: "postgres", "mysql", "sqlite". "cache" gives DatabaseCache.
rustango = { version = "0.98", default-features = false, features = ["postgres", "cache"] }
actix-web = { version = "4", default-features = false, features = ["macros", "cookies"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", default-features = false, features = ["serde", "clock"] }
uuid = { version = "1", features = ["v4"] }
```

Wollen Sie prüfen, ob axum wirklich weg ist? Führen Sie `cargo tree | grep axum`
aus. Es gibt nichts aus.

## Schritt 2: das Model

Ein Model ist ein Rust-Struct, das zu einer Tabelle gehört. Ein Struct, eine
Tabelle. Alle Code-Stücke dieser Seite kommen in eine Datei, `src/main.rs`, in
dieser Reihenfolge.

```rust
use chrono::{DateTime, Utc};
use rustango::prelude::*;
use serde::Serialize;

#[derive(Model, Clone, Debug, Serialize)]
#[rustango(table = "products")]
pub struct Product {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    /// Money as whole cents: 1999 means 19.99. No rounding surprises.
    pub price_cents: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

`Auto<..>` heißt: „Das füllt die Datenbank aus.“ Die id kommt von der
Datenbank, und `created_at` wird beim ersten Speichern gesetzt.

## Schritt 3: zuerst die Pool-Einstellungen

Ein **Pool** ist eine Menge offener Datenbankverbindungen, die sich die
Requests teilen. Denken Sie an einen Taxistand: Ein Request nimmt ein Taxi
(eine Verbindung), fährt zur Datenbank und gibt das Taxi zurück. Eine neue
Verbindung zu öffnen ist langsam, also lässt der Pool ein paar Taxis warten.

Auf axum richtet `Cli` den Pool für Sie ein. Auf actix-web machen Sie das
selbst, mit einem Aufruf, **vor** dem ersten `Pool::connect`:

```rust
// The first lines of `main` (the whole `main` is in Step 6).
let mut tuning = rustango::sql::PoolTuning::default();
tuning.max_connections = Some(16); // the size of the taxi rank
rustango::sql::configure_pools(tuning);
```

Warum zuerst? Aus zwei Gründen.

1. **Jeder Pool liest diese Einstellungen, wenn er öffnet.** Ein früher
   geöffneter Pool nutzt stattdessen die Voreinstellungen, und Rustango
   schreibt eine Warnung ins Log.
2. **Auf SQLite schaltet dieser Aufruf die Speicherstatistik von SQLite ab.**
   Ist sie an, nimmt jede Speicheranforderung von SQLite eine Sperre, die der
   ganze Prozess teilt. Ein viel genutzter Listen-Endpunkt steht dann die
   meiste Zeit in der Schlange vor dieser Sperre. Ist schon ein SQLite-Pool
   offen, kann der Aufruf sie nicht mehr abschalten.

Nur der erste Aufruf zählt. Umgebungsvariablen wie
`RUSTANGO_DB_MAX_CONNECTIONS` gewinnen trotzdem über die übergebenen Werte. So
können Sie die Größe beim Deployment ändern. Alle Einstellungen stehen in
[Datenbank-Tuning](database-tuning.md#die-parameter).

## Schritt 4: Handler zum Auflisten und Anlegen

Zuerst ein Fehlertyp. actix-web macht daraus eine HTTP-Antwort.

```rust
use actix_web::http::StatusCode;
use actix_web::ResponseError;

#[derive(Debug)]
enum ApiError {
    NotFound,
    Db(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::Db(e) => f.write_str(e),
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Any error with a message becomes a 500.
fn db<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Db(e.to_string())
}
```

Eine echte App sollte den Fehler loggen und eine kurze Meldung schicken, nicht
den Text der Datenbank. Hier halten wir es kurz.

Jetzt der gemeinsame Zustand und zwei Handler. `AppState` hält den Pool und
den Cache. actix-web gibt jedem Handler über `web::Data` eine Referenz darauf.

```rust
use actix_web::{get, post, web, HttpResponse};
use rustango::cache::DatabaseCache;
use rustango::sql::Pool;
use serde::Deserialize;

struct AppState {
    pool: Pool,
    cache: DatabaseCache,
}

type ApiResult = Result<HttpResponse, ApiError>;

/// GET /products: the first 50 products, by name.
#[get("/products")]
async fn list_products(st: web::Data<AppState>) -> ApiResult {
    let products = Product::objects()
        .order_by(Product::name.asc())
        .limit(50)
        .fetch(&st.pool)
        .await
        .map_err(db)?;
    Ok(HttpResponse::Ok().json(products))
}

#[derive(Deserialize)]
struct NewProduct {
    name: String,
    price_cents: i64,
}

/// POST /products with {"name": "Teapot", "price_cents": 1999}.
#[post("/products")]
async fn create_product(st: web::Data<AppState>, input: web::Json<NewProduct>) -> ApiResult {
    let input = input.into_inner();
    if input.name.trim().is_empty() || input.price_cents < 0 {
        return Ok(HttpResponse::BadRequest().body("need a name and a price of 0 or more"));
    }
    let mut product = Product {
        id: Auto::default(),
        name: input.name,
        price_cents: input.price_cents,
        created_at: Auto::default(),
    };
    product.save(&st.pool).await.map_err(db)?;
    Ok(HttpResponse::Created().json(product))
}
```

`save` sieht, dass `id` noch nicht gesetzt ist, und fügt eine neue Zeile ein.
Nach dem Aufruf enthalten `product.id` und `product.created_at` die Werte, die
die Datenbank gewählt hat.

## Schritt 5: eine kleine Session im Datenbank-Cache

Mit einer **Session** merkt sich ein Server einen Besucher zwischen zwei
Requests. Der Browser hält eine zufällige id in einem Cookie. Der Server hält
die Daten unter dieser id. Wie an der Garderobe: Sie haben die Marke, die
Garderobe hat den Mantel.

Die fertigen Sessions von Rustango gibt es nur auf axum. Eine kleine Session
auf `DatabaseCache` ist aber schnell gebaut. Hier hält sie einen Warenkorb.

```rust
use std::time::Duration;

use actix_web::cookie::{Cookie, SameSite};
use actix_web::HttpRequest;
use rustango::cache::Cache;

const CART_COOKIE: &str = "cart";
const CART_TTL: Duration = Duration::from_secs(7 * 24 * 3600); // one week

#[derive(Default, Serialize, Deserialize)]
struct Cart {
    product_ids: Vec<i64>,
}

/// The visitor's cart id and cart. A new visitor gets a fresh id and an empty cart.
async fn load_cart(cache: &DatabaseCache, req: &HttpRequest) -> Result<(String, Cart), ApiError> {
    if let Some(cookie) = req.cookie(CART_COOKIE) {
        let id = cookie.value().to_owned();
        if let Some(raw) = cache.get(&format!("cart:{id}")).await.map_err(db)? {
            return Ok((id, serde_json::from_str(&raw).map_err(db)?));
        }
    }
    // 122 random bits from the OS: nobody can guess another visitor's id.
    Ok((uuid::Uuid::new_v4().simple().to_string(), Cart::default()))
}

/// POST /cart/{product_id}: put one product in the cart.
#[post("/cart/{product_id}")]
async fn add_to_cart(
    st: web::Data<AppState>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> ApiResult {
    let product_id = path.into_inner();
    if Product::find(product_id, &st.pool).await.map_err(db)?.is_none() {
        return Err(ApiError::NotFound);
    }
    let (id, mut cart) = load_cart(&st.cache, &req).await?;
    cart.product_ids.push(product_id);
    let raw = serde_json::to_string(&cart).map_err(db)?;
    st.cache
        .set(&format!("cart:{id}"), &raw, Some(CART_TTL))
        .await
        .map_err(db)?;
    let cookie = Cookie::build(CART_COOKIE, id)
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .finish();
    Ok(HttpResponse::Ok().cookie(cookie).json(cart))
}

/// GET /cart: what is in the cart.
#[get("/cart")]
async fn show_cart(st: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    let (_, cart) = load_cart(&st.cache, &req).await?;
    Ok(HttpResponse::Ok().json(cart))
}
```

Für einen Warenkorb reicht das. Für Logins reicht es **nicht**. Eine
Login-Session braucht zusätzlich eine neue id nach dem Login, CSRF-Schutz, ein
„überall abmelden“ und `.secure(true)` am Cookie hinter HTTPS. Die
[Sessions](auth-sessions.md) von Rustango auf axum erledigen das alles für Sie.

## Schritt 6: main und Migrationen

`main` macht drei Dinge, in dieser Reihenfolge: Pool-Einstellungen, dann der
Pool, dann der Server. Dieselbe Binary führt auch Migrationen aus, wenn Sie sie
mit `manage` aufrufen.

```rust
use std::path::Path;

use actix_web::{App, HttpServer};
use rustango::sql::{configure_pools, PoolTuning};

#[actix_web::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Pool settings, before any pool exists (Step 3).
    let mut tuning = PoolTuning::default();
    tuning.max_connections = Some(16);
    configure_pools(tuning);

    // `cargo run -- manage dbmigrate apply` and friends.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("manage") {
        return manage(&args[1..]).await;
    }

    // 2. One pool for the whole app.
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    let cache = DatabaseCache::new(pool.clone(), "shop_cache");
    cache.ensure_table().await?; // creates the cache table if it is missing
    let state = web::Data::new(AppState { pool, cache });

    // 3. The server. This closure runs once per worker thread,
    //    so it only clones the handle. Never open a pool in here.
    HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .service(list_products)
            .service(create_product)
            .service(add_to_cart)
            .service(show_cart)
    })
    .bind(("127.0.0.1", 8080))?
    .run()
    .await?;
    Ok(())
}

/// Rustango's migration commands, without `manage::Cli`.
async fn manage(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let dir = Path::new("migrations");
    // Commands that need no database, such as `--help`.
    if let Some(done) = rustango::manage::migrate::run_pool_free(args, dir, &mut std::io::stdout()) {
        return Ok(done?);
    }
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    rustango::manage::migrate::run(&pool, dir, args.to_vec()).await?;
    Ok(())
}
```

Warum ein Pool für alle Worker? actix-web startet einen Worker-Thread pro
CPU-Kern und ruft die Closure von `HttpServer::new` in jedem einmal auf. Ein
Pool dort drin gäbe Ihnen einen Taxistand pro Worker: 8 Worker × 16
Verbindungen = 128 Verbindungen, und Ihre Datenbank erlaubt vielleicht nur 100.

Wollen Sie die Migrationen lieber in die Binary einbauen, ohne
`migrations/`-Ordner auf dem Server? Nehmen Sie `embed_migrations!` und
`migrate_embedded_v2`: siehe [Einbetten](migrations-v2.md#einbetten).

## Starten

Fangen Sie mit SQLite an, der einfachsten Datenbank zum Ausprobieren. Stellen
Sie das Feature in `Cargo.toml` auf `"sqlite"` um, dann:

```bash
export DATABASE_URL="sqlite://shop.db?mode=rwc"

cargo run -- manage dbmigrate make     # writes the first migration from your model
cargo run -- manage dbmigrate apply    # creates the products table
cargo run -- manage dbmigrate status   # shows what is applied

cargo run --release                    # starts the shop on 127.0.0.1:8080
```

In einem zweiten Terminal:

```bash
curl -X POST localhost:8080/products \
  -H 'content-type: application/json' \
  -d '{"name": "Teapot", "price_cents": 1999}'
# {"id":1,"name":"Teapot","price_cents":1999,"created_at":"..."}

curl localhost:8080/products
# [{"id":1,"name":"Teapot",...}]

curl -c jar.txt -b jar.txt -X POST localhost:8080/cart/1
curl -c jar.txt -b jar.txt localhost:8080/cart
# {"product_ids":[1]}
```

`-c` und `-b` lassen curl das Cookie behalten, wie ein Browser. Ohne sie ist
jeder Request ein neuer Besucher mit leerem Warenkorb. (Sehr gerecht, aber
schlecht fürs Geschäft.)

Für PostgreSQL oder MySQL ändern Sie das Feature und die URL. Sonst ändert sich
nichts.

<!-- measured-version -->
## Gemessene Zahlen

Diese Zahlen stammen aus einem Benchmark-Lauf, gemessen mit Version 0.97.1 am
2026-12-19. Rechner: Apple M3 Pro, 4 Worker-Threads, ein Pool von 16, das
Lastwerkzeug auf demselben Rechner. Von Release zu Release ändern sie sich ein
wenig. Die vollen Tabellen stehen auf der Seite [Benchmarks](benchmarks.md).

| | actix-web | axum (`Cli`) |
|---|--:|--:|
| Requests pro Sekunde, Datenbank-Endpunkte (PostgreSQL und MySQL) | gleich | gleich |
| CPU pro Request, Klartext, 64 Clients | etwa 22 % weniger | Basis |
| Speicher-Allokationen pro Request, eine Zeile lesen | 41 | 119 |
| Speicher (RSS), eine Zeile lesen auf PostgreSQL | 16 MiB | 23 MiB |

- Der ORM-Teil kostet auf beiden gleich viel. Der Unterschied ist der
  HTTP-Stack und die Schichten, die `Cli` hinzufügt.
- Die selbst gebaute Session oben war etwa 1,5-mal schneller als die
  axum-Session von Rustango. Das liegt nicht an actix-web. Sie liest 2 Zeilen
  pro Request, die Session von Rustango 3, weil sie auch prüft, ob die Sessions
  des Nutzers widerrufen wurden. Weniger Arbeit ist schneller, aber auch
  weniger sicher.
- Eine actix-web-App ohne `configure_pools` lief beim SQLite-Listen-Endpunkt 7-
  bis 10-mal langsamer. Das ist die Sperre aus
  [Schritt 3](#schritt-3-zuerst-die-pool-einstellungen).

## Siehe auch

- [Rustango auf axum schnell machen](speed-tuning.md): mimalloc, Pool-Größe, Worker.
- [Datenbank-Tuning](database-tuning.md): jede Pool-Einstellung.
- [Das ORM](orm.md): Abfragen, Filter, Transaktionen.
- [Migrations-Engine v2](migrations-v2.md): alle `dbmigrate`-Befehle.
- [Caching](caching.md): `DatabaseCache` und die anderen Cache-Backends.
