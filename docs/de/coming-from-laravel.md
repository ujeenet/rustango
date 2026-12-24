# Von Laravel kommend

Du kennst Laravel. Diese Seite ordnet jede Laravel-Idee der passenden Rustango-Idee zu, mit einem kurzen Beispiel. Sie ist eine Landkarte, kein Tutorial: Jede Zeile verweist auf die Anleitung mit der ganzen Geschichte. Einen längeren Vergleich zu Modellen, Abfragen, Validierung, REST, Jobs und Deployment findest du in [Warum Rustango](why-rustango.md#ergonomie-im-direkten-vergleich).

> **Ein Begriff unklar?** *Handler*, *Extractor*, *Mandant*, *Codename* — siehe das [Glossar](glossary.md).

## Inhaltsverzeichnis

- [Routen und Controller](#routen-und-controller)
- [Eloquent und das ORM](#eloquent-und-das-orm)
- [Migrationen](#migrationen)
- [Artisan](#artisan)
- [Blade und Views](#blade-und-views)
- [Middleware](#middleware)
- [Validierung und Formulare](#validierung-und-formulare)
- [Auth, Guards und Policies](#auth-guards-und-policies)
- [Queues, Jobs und der Scheduler](#queues-jobs-und-der-scheduler)
- [Mail, Storage und Cache](#mail-storage-und-cache)
- [Konfiguration und .env](#konfiguration-und-env)
- [Tests](#tests)
- [Deployment](#deployment)
- [Was anders funktioniert](#was-anders-funktioniert)

---

## Routen und Controller

| Laravel | Rustango |
|---|---|
| `routes/web.php`, `Route::get(...)` | Ein axum-`Router` mit `.route("/posts/{id}", get(show))` |
| Eine Controller-Methode | Eine async-Funktion, ein *Handler*. Ihre Argumente sind *Extractor* (`State`, `Path`, `Json`) |
| `Route::resource('posts', ...)` | Ein [`ViewSet`](viewsets.md) für JSON, die [Template-Views](html-views.md) für HTML |
| Benannte Routen, `route('post.show', $id)` | `register_url!` und `reverse` ([URL-Namen](urls.md)) |
| `php artisan route:list` | `manage showurls` |

```rust
use axum::{extract::{Path, State}, routing::get, Router};
use rustango::prelude::*;
use rustango::sql::Pool;

async fn show(State(pool): State<Pool>, Path(id): Path<i64>) -> String {
    match Post::find_or_fail(id, &pool).await {
        Ok(post) => post.title,
        Err(_) => "not found".to_owned(),
    }
}

let app = Router::new().route("/posts/{id}", get(show)).with_state(pool);
```

Es gibt keine Routendatei, die das Framework für dich liest. Du baust den `Router` in Rust und übergibst ihn an `Cli::new().api(...)`. Ein Handler ist eine gewöhnliche Funktion, du kannst ihn also aus einem Test aufrufen.

## Eloquent und das ORM

Ein Modell ist ein Struct mit `#[derive(Model)]`. Das Struct ist das Schema: Es gibt keine `$fillable`-Liste und kein `$casts`-Array, weil jedes Feld schon einen Rust-Typ hat. Siehe [Modelle](models.md) und das [ORM-Kochbuch](orm.md).

Rustango hat auch die Shortcuts im Eloquent-Stil. Sie kommen aus `use rustango::prelude::*;` (die Traits `ModelShortcuts`, `PkShortcuts` und `SoftDeleteShortcuts`) und nehmen den Pool als letztes Argument:

| Laravel | Rustango |
|---|---|
| `Post::all()` | `Post::all(&pool)` |
| `Post::find(1)` | `Post::find(1, &pool)`, ein `Option` |
| `Post::findOrFail(1)` | `Post::find_or_fail(1, &pool)` |
| `Post::first()` / `latest('created_at')->first()` | `Post::first(&pool)` / `Post::latest("created_at", &pool)` |
| `Post::count()` / `exists()` | `Post::count(&pool)` / `Post::exists(&pool)` |
| `Post::pluck('title')` | `Post::pluck::<String>("title", &pool)` |
| `Post::paginate(15)` | `Post::paginate(page, 15, &pool)`, die Zeilen und die Gesamtzahl |
| `Post::chunk(100, fn)` | `Post::chunk(100, &pool, \|rows\| async move { Ok(()) })` |
| `$post->increment('views')` | `post.increment("views", 1, &pool)` |
| `$post->replicate()` | `post.replicate()` |
| `$post->fresh()` / `refresh()` | `post.fresh(&pool)` / `post.refresh_from_db(&pool)` |
| `firstOrCreate`, `updateOrCreate` | `get_or_create`, `first_or_create`, `update_or_create` an einer Abfrage |
| `upsert` | `post.upsert_on(&pool)`, `Post::bulk_upsert(..)` |
| `SoftDeletes` | Eine Spalte `deleted_at`; `soft_delete`, `restore`, `force_delete`, `with_trashed`, `only_trashed` |
| `DB::transaction(fn)` | `atomic(&pool, ..)` ([Transaktionen](transactions.md)) |

Filter und Eager Loading nutzen typisierte Spalten:

```rust
let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;
```

Ein falscher Spaltenname kompiliert nicht. Eine Relation lädt sich nie von selbst: `post.author.value()` ist `None`, bis du sie mit `select_related` lädst, es gibt also kein verstecktes N+1.

## Migrationen

| Laravel | Rustango |
|---|---|
| Eine Migrationsdatei, die du von Hand schreibst | `manage dbmigrate make`: Die Datei wird aus dem Modell-Diff erzeugt |
| `php artisan migrate` | `manage dbmigrate apply` (Engine v2) |
| `php artisan migrate:rollback` | `manage dbmigrate down` |
| `php artisan migrate:status` | `manage dbmigrate status` |
| `php artisan db:seed` | `Cli::seed(hook)`, läuft bei jedem Start von `runserver` |

Engine v2 ist die aktuelle Engine: Sie schreibt die Migration aus deinen Modellen, prüft sie und verweigert unsichere Schritte, etwa eine Tabelle zu löschen, auf die andere Tabellen verweisen. Siehe [Migrationen (Engine v2)](migrations-v2.md). Die älteren Verben `makemigrations` / `migrate` gehören zu Engine v1; siehe [Migrationen](migrations.md) und [Auf Engine v2 umstellen](migrations-v2-switch.md).

## Artisan

Dein Binary ist die Kommandozeile. `Cli::new()...run()` in `src/main.rs` gibt dir `manage <verb>`:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

| Artisan | Rustango |
|---|---|
| `artisan serve` | `cargo run -- runserver` |
| `artisan make:job`, `make:middleware`, `make:notification`, `make:test` | `manage make:job`, `make:middleware`, `make:notification`, `make:test` |
| `artisan queue:work` / `schedule:work` | `manage run-workers` |
| `artisan route:list` | `manage showurls` |
| `artisan db` | `manage dbshell` |
| `artisan tinker` | Gibt es nicht. Schreibe einen Test oder ein kleines `manage`-Verb |

Alle Verben stehen in der [`manage`-Referenz](manage.md).

## Blade und Views

Templates nutzen [Tera](https://keats.github.io/tera/), eine Engine im Jinja-Stil: `{{ title }}`, `{% for post in object_list %}`, `{% extends "base.html" %}`. Die Ausgabe wird escaped, wenn du Templates mit `html_tera_from_glob` lädst. Die [Template-Views](html-views.md) (`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`) übernehmen Paging, Filtern und Formulare für ein Modell:

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)
    .search_fields(&["title", "body"])
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

In einem Template ist `{{ url(name='post-detail', id=post.id) }}` der Ersatz für den `route()`-Helper. Blade-Komponenten oder `@can`-Direktiven gibt es nicht; nimm ein Tera-Macro oder ein Include.

## Middleware

Middleware ist ein tower-Layer. Du hängst sie mit `router.layer(..)` an. Für App-Code ist `from_fn` die kürzeste Form:

```rust
use axum::{body::Body, http::{HeaderValue, Request}, middleware::{from_fn, Next}, response::Response};

async fn add_app_version(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert("X-App-Version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    resp
}

let app = router.layer(from_fn(add_app_version));
```

| Laravel | Rustango |
|---|---|
| Middleware-Gruppen, `web` / `api` | Die Reihenfolge der `.layer(..)`-Aufrufe; der zuletzt hinzugefügte läuft zuerst |
| `throttle`, `cors`, `TrustHosts`, `VerifyCsrfToken` | Eingebaute Layer: Rate Limit, CORS, Host-Prüfung, CSRF, Security-Header |

Den Katalog und die Reihenfolge-Regeln findest du unter [Middleware](middleware.md).

## Validierung und Formulare

| Laravel | Rustango |
|---|---|
| Ein Form Request mit `rules()` | Ein Struct mit `#[derive(Serializer)]`; ein fehlerhafter Body ergibt `422` |
| `'title' => 'min:3'` | `#[serializer(validate = "title_min_3")]` ruft eine gewöhnliche Funktion auf |
| `$request->validated()` | Das deserialisierte Struct: Es hat schon die richtigen Typen |
| `php artisan make:request` | `manage make:serializer` / `make:form` |

Das [Serializer-Beispiel](why-rustango.md#request-bodies-und-validierung) zeigt alles zusammen. Regeln sind Rust-Code, keine Strings; ein Tippfehler im Regelnamen ist also ein Kompilierfehler. Siehe [Serializer](serializers.md).

## Auth, Guards und Policies

| Laravel | Rustango |
|---|---|
| `auth`-Middleware | `login_required("/login")`, oder `login_required_or_401()` für eine API |
| `can:`-Middleware / `Gate` | `permission_required("/login", "posts.change")`, oder die `_or_403`-Form für eine API |
| Eine Policy-Klasse | Permission-Codenamen, die zu Rollen gehören; `permissions_for_model::<Post>()` an einem ViewSet |
| Guards (`session`, `sanctum`) | Sessions, JWT, API-Keys und HMAC: [Sessions](auth-sessions.md), [JWT](auth-jwt.md), [API-Keys](auth-api-keys.md) |

```rust
use axum::{routing::get, Router};
use rustango::auth::decorators::login_required;

let app = Router::new()
    .route("/dashboard", get(dash))
    .layer(login_required("/login"));   // anonymous → 302 /login?next=...
```

Diese Gates brauchen das Feature `tenancy`.

Eine Policy ist Code; ein Codename sind Daten, die du zur Laufzeit im Admin ändern kannst. Eine Regel pro Zeile wie „nur der Autor darf bearbeiten“ braucht einen Object-Permission-Hook. Siehe [Zugriffs-Decorators](auth-decorators.md) und [Sicherheit](security.md).

## Queues, Jobs und der Scheduler

| Laravel | Rustango |
|---|---|
| Eine Job-Klasse mit `handle()` | Ein Struct, das `Job` implementiert, mit `async fn run` |
| `PostJob::dispatch($data)` | `queue.dispatch(&WelcomeEmail { to })` |
| `queue:work` unter Supervisor | `manage run-workers`, oder dieselben Worker in `runserver` |
| `Schedule::call(...)->hourly()` | `Scheduler::new()` und `s.every("name", period, \|\| async { prune().await })` |
| Tabelle für fehlgeschlagene Jobs, `tries` | Wiederholungen mit Backoff und ein `MAX_ATTEMPTS` pro Job |

Job, Queue und Scheduler werden in `Cli` verdrahtet, wie in [Warum Rustango](why-rustango.md#ein-job-in-der-warteschlange-und-der-scheduler). Der Scheduler kennt nur `every(period)`; Cron-Ausdrücke gibt es nicht. Siehe [Hintergrund-Jobs](jobs.md).

## Mail, Storage und Cache

| Laravel | Rustango |
|---|---|
| `Mail::to($u)->send(new Welcome)` | `Email::new().to(..).subject(..).body(..).send(&mailer).await?` |
| `Storage::put($path, $bytes)` | `store.save("avatars/7.png", &bytes).await?` |
| `Storage::url($path)` | `store.url("avatars/7.png")` |
| `Cache::remember($k, $ttl, fn)` | `get_or_set(&*cache, "k", \|\| async { compute().await }, Some(ttl))` |
| `Cache::get` / `put` / `forget` | `cache.get` / `cache.set` / `cache.delete` |

```rust
use rustango::email::Email;

let email = Email::new()
    .to("ada@example.com")
    .from("noreply@example.com")
    .subject("Welcome")
    .body("Thanks for signing up.");
email.send(&mailer).await?;
```

Das Backend (zum Beispiel SMTP oder eine Datei für Mail, lokale Platte oder S3 für Storage) ist eine Einstellung, kein Code. Siehe [E-Mail](email.md), [Dateien](files.md) und [Caching](caching.md).

## Konfiguration und .env

| Laravel | Rustango |
|---|---|
| `config/*.php` | `config/default.toml`, dazu `config/<tier>_settings.toml` für eine Stufe wie `prod` |
| `.env` und `env('X')` | `.env` wird beim Start geladen; jede Einstellung lässt sich als `RUSTANGO__SECTION__KEY` setzen |
| `config('mail.host')` | Ein typisiertes `Settings`-Struct, einmal beim Start gelesen |

Geheimnisse gehören nicht in git: Lege `RUSTANGO__MAIL__SMTP_PASSWORD` in `.env` oder im Secret-Speicher deines Hosts ab. Siehe [Erste Schritte](getting-started.md) und [Sicherheit](security.md).

## Tests

| Laravel | Rustango |
|---|---|
| `$this->get('/ping')->assertOk()` | `client.get("/ping").send().await` und `assert_eq!(res.status, 200)` |
| `RefreshDatabase` / `DatabaseTransactions` | `with_rollback!(&pool, \|tx\| { .. })`: Die Schreibvorgänge des Tests werden zurückgerollt |
| Pest / PHPUnit | `cargo test`, oder `cargo nextest run` |

```rust
use rustango::testkit::client::TestClient;

let client = TestClient::new(app());
let res = client.get("/ping").send().await;
assert_eq!(res.status, 200);
```

`TestClient` führt den Router im selben Prozess aus, durch deine echte Middleware und deine Handler, ohne Socket. Siehe [Tests](testing.md).

## Deployment

| Laravel | Rustango |
|---|---|
| PHP, PHP-FPM, Nginx, Composer auf dem Server | Ein Binary aus `cargo build --release` |
| `php artisan optimize` | Nichts aufzuwärmen |
| Supervisor für Queue-Worker | Dasselbe Binary: `run-workers` |
| `php artisan down` / `up` | Dein Load Balancer oder Orchestrator |

Binary kopieren, Umgebung setzen, `manage dbmigrate apply` ausführen, starten. Dasselbe Binary ist Webserver, Worker und Kommandozeile. Siehe [Deployment auf Kubernetes](deploying-kubernetes.md).

## Was anders funktioniert

- **Typen übernehmen die Prüfung.** Ein Feld hat einen Rust-Typ, eine Spalte ist ein typisierter Wert, ein Request-Body ist ein Struct. Das meiste, was Laravel beim Eintreffen einer Anfrage prüft, prüft Rustango beim Kompilieren.
- **Fehler beim Kompilieren, nicht zur Laufzeit.** Eine falsche Spalte, ein falscher Argumenttyp oder ein fehlendes `await` stoppt den Build. Der Preis ist ein langsamerer Zyklus aus Ändern und Starten: Du wartest auf den Compiler, nicht auf einen Reload.
- **Keine Laufzeit-Magie.** Es gibt keine Facades, kein `__call`, keine Model-Events, die von selbst feuern, kein Lazy Loading von Relationen. Wenn eine Abfrage läuft, findest du sie im Code. Ein Modell zu speichern sendet nicht von selbst ein `post_save`-Signal; du sendest es.
- **Den Pool übergeben.** Es gibt keine globale Datenbankverbindung. Abfragen nehmen einen `&Pool` (oder eine Transaktion), also ist an der Aufrufstelle immer sichtbar, welche Datenbank und welcher Mandant gemeint ist.
- **Mandantenfähigkeit gehört zum Framework.** Ein Schema oder eine Datenbank pro Mandant, mandantenbezogene Berechtigungen und Jobs pro Mandant sind eingebaut, kein Paket. Siehe [Mandantenfähigkeit](tenancy.md).
- **Wo Laravel vorne liegt.** Das Ökosystem ist weit größer, es gibt kein `tinker`, und der Scheduler ist einfacher. Siehe [Warum Rustango](why-rustango.md#wo-laravel-vorne-liegt).
