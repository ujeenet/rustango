# Warum Rustango: ein ehrlicher Vergleich

Rustango ist ein Web-Framework für Rust, das alles Nötige mitbringt: Du deklarierst ein Modell einmal und bekommst daraus ein ORM, Migrationen, ein Admin, eine REST-API und Mandantenfähigkeit. Diese Seite zeigt, was es gut kann, wie es im Vergleich zu den üblichen Frameworks dasteht, die Benchmark-Zahlen und wann du besser etwas anderes nimmst.

## Kurz gesagt

- **Nimm Rustango**, wenn du die Produktivität eines Frameworks mit allem Drum und Dran willst, dazu Geschwindigkeit, wenig Speicherverbrauch und Prüfungen beim Kompilieren durch Rust, und ein einziges Binary zum Ausliefern.
- **Nimm etwas anderes**, wenn dein Team kein Rust schreibt, wenn du heute schon ein riesiges Paket-Ökosystem brauchst oder ein Framework mit zehn Jahren Produktionsgeschichte willst.

## Was dabei ist

| Bereich | Rustango |
|---|---|
| ORM | Ein Modell, korrektes SQL für PostgreSQL, MySQL 8+ und SQLite; Relationen, Aggregate, Soft Delete |
| Migrationen | Erzeugt durch Vergleich deiner Modelle mit dem letzten Snapshot, dann angewendet |
| Admin | Ein automatisch erzeugtes Admin mit Suche, Filtern, Audit-Log und Berechtigungen |
| APIs | ViewSets und Serializer für REST, daraus erzeugtes OpenAPI |
| Anmeldung | Sessions, JWT, OAuth2 / OIDC, Single Sign-On, API-Keys, HMAC, TOTP, Passkeys |
| Mandanten | Ein Schema pro Mandant (PostgreSQL) oder eine Datenbank pro Mandant (alle drei Datenbanken) |
| Hintergrundarbeit | Jobs, geplante Aufgaben, Signale, E-Mail, Dateispeicher |
| Sicherheit | CSRF, Rate-Limits, Login-Drosselung, Security-Header, CORS, erlaubte Hosts |
| KI-Agenten | Ein eingebauter MCP-Server |
| Werkzeuge | Ein Projekt-Generator, Code-Generatoren und eine einzige `manage`-Kommandozeile |

Alles außer dem ORM ist ein Cargo-Feature, sodass eine reine JSON-API ganz ohne Admin und Templates kompiliert.

## Der Vergleich

| | Rustango | Django | Rails | Laravel | Loco | axum + sqlx |
|---|---|---|---|---|---|---|
| Sprache | Rust | Python | Ruby | PHP | Rust | Rust |
| ORM | Eingebaut | Eingebaut | Eingebaut | Eingebaut | SeaORM | Abfragen von Hand |
| Migrationen aus Modellen | Ja, per Vergleich | Ja, per Vergleich | Mit Generatoren geschrieben | Von Hand geschrieben | Mit Generatoren geschrieben | Von Hand |
| Admin | Eingebaut | Eingebaut | Gems | Pakete (Nova, Filament) | Nein | Nein |
| REST-API-Schicht | Eingebaut, mit OpenAPI | Paket (DRF) | Eingebaut (API-Modus) | Eingebaut | Eingebaut | Von Hand |
| Mandanten | Eingebaut | Pakete | Gems | Pakete | Nein | Von Hand |
| Hintergrund-Jobs | Eingebaut | Tasks-API; Worker über ein Paket | Eingebaut | Eingebaut | Eingebaut | Von Hand |
| Fehler in Modellen und Abfragen | Beim Kompilieren erkannt | Zur Laufzeit | Zur Laufzeit | Zur Laufzeit | Beim Kompilieren erkannt | Beim Kompilieren erkannt |
| Auslieferung | Ein Binary | App + Python-Laufzeit | App + Ruby-Laufzeit | App + PHP-Laufzeit | Ein Binary | Ein Binary |
| Ökosystem | Klein und neu | Riesig | Riesig | Riesig | Wachsend | Groß (Rust-Crates) |

Ehrlich gelesen: Bei den Funktionen spielt Rustango in derselben Klasse wie Django und Rails, nicht darüber. Es gewinnt bei Geschwindigkeit, Speicher, Sicherheit beim Kompilieren und Auslieferung, und gegenüber den anderen Rust-Optionen bei allem, was mitgeliefert wird.

## Ergonomie im direkten Vergleich

Viele Teams kennen Laravel am besten. Deshalb stellt dieser Abschnitt Code aus Laravel 13 neben Rustango-Code für dieselben Alltagsaufgaben. Der Laravel-Code stammt aus der [Laravel-13-Dokumentation](https://laravel.com/docs/13.x). Jedes Paar ist bewusst kurz; die verlinkten Anleitungen erzählen den Rest. Von Laravel kommst du? [Von Laravel kommend](coming-from-laravel.md) ordnet jede Laravel-Idee der passenden Rustango-Idee zu.

### Ein Modell und seine Migration

**Laravel.** Modell und Migration sind zwei Dateien. Sie halten beide von Hand gleich, und jede spätere Änderung ist eine neue Migration, die Sie schreiben.

```bash
php artisan make:model Post --migration
```

```php
// app/Models/Post.php
#[Fillable(['title', 'body', 'status', 'author_id'])]
class Post extends Model
{
    public function author(): BelongsTo
    {
        return $this->belongsTo(Author::class);
    }
}

// database/migrations/xxxx_create_posts_table.php
Schema::create('posts', function (Blueprint $table) {
    $table->id();
    $table->string('title');
    $table->text('body');
    $table->string('status')->default('draft');
    $table->foreignId('author_id')->constrained();
    $table->timestamps();
});
```

**Rustango.** Die Struct ist das Schema. Die Migration wird erzeugt: Rustango vergleicht die Modelle mit dem letzten Snapshot und schreibt den Unterschied.

```rust
use chrono::{DateTime, Utc};
use rustango::sql::ForeignKey;
use rustango::{Auto, Model};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(list_display = "id, title, status", search_fields = "title, body")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,
    pub author: ForeignKey<Author>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

```bash
cargo run -- dbmigrate make    # writes the migration from the models
cargo run -- dbmigrate apply
```

Fügen Sie später ein Feld hinzu und führen Sie `dbmigrate make` erneut aus: Die Änderung wird die nächste Migration. Dieselbe Struct steuert auch den Admin (die Zeile `admin(...)`), die Serializer und die API weiter unten. Siehe [Modelle](models.md) und [Migrationen](migrations.md).

### Abfragen, Relationen und Eager Loading

**Laravel.**

```php
$posts = Post::with('author')
    ->where('status', 'published')
    ->orderBy('created_at', 'desc')
    ->limit(10)
    ->get();

foreach ($posts as $post) {
    echo $post->author->name;
}
```

**Rustango.**

```rust
use rustango::prelude::*;

let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;

for post in &posts {
    // Loaded by the join above: no extra query per row.
    let author = post.author.value().unwrap();
    println!("{} by {}", post.title, author.name);
}
```

Beide lesen sich fast gleich. Der Unterschied ist, wann Fehler auftauchen:

- `Post::status` ist eine typisierte Spalte. Ein Tippfehler, ein Wert vom falschen Typ oder eine Spalte eines anderen Modells kompiliert nicht. In Laravel scheitert `'stauts'` erst, wenn die Abfrage läuft, als Datenbankfehler.
- Ohne `with('author')` lädt Laravel jeden Autor bei der ersten Nutzung: eine zusätzliche Abfrage pro Zeile. Mit `Model::preventLazyLoading()` wird daraus ein Fehler. In Rustango lädt sich ein Fremdschlüssel nie von selbst: `value()` ist `None`, bis Sie ihn mit `select_related` laden oder `.get(&pool)` aufrufen. So ist jede Abfrage im Code sichtbar.

Siehe die [ORM-Anleitung](orm.md).

### Request-Bodies und Validierung

**Laravel.** Ein Form Request enthält die Regeln als Strings:

```php
// php artisan make:request StorePostRequest
public function rules(): array
{
    return [
        'title' => ['required', 'unique:posts', 'max:255'],
        'body' => ['required'],
    ];
}
```

**Rustango.** Ein Serializer ist eine typisierte Struct über dem Modell:

```rust
use rustango::Serializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
    pub author: ForeignKey<Author>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("at least 3 characters".into())
        } else {
            Ok(())
        }
    }
}
```

- Ein Body, der sich nicht in die Struct einlesen lässt, etwa wegen eines Werts vom falschen Typ, wird abgelehnt, bevor Ihr Code läuft.
- Grenzen kommen aus dem Modell. `max_length = 200` an `Post::title` wird bei der Eingabe geprüft, ohne zusätzliche Zeile.
- Die Felder des Serializers sind die ganze Schreibfläche. Ein Schlüssel, den er nicht nennt, wird nie geschrieben, und mit `strict_bodies(true)` (nächster Abschnitt) ist er ein Fehler.

Beide Frameworks antworten auf eine fehlgeschlagene Prüfung mit `422`. Laravel sendet `{"message": …, "errors": {field: [messages]}}`; Rustango sendet:

```text
422 {"error":"validation_failed","message":"invalid input","status":422,
     "details":{"title":["at least 3 characters"]}}
```

Siehe [Serializer](serializers.md).

### Eine REST-Ressource

**Laravel.** Eine Route, ein Resource-Controller mit einer Methode pro Aktion, die Sie ausfüllen, und eine API-Resource für die Ausgabe:

```php
// php artisan make:controller PostController --model=Post --resource --requests
Route::apiResource('posts', PostController::class);

class PostResource extends JsonResource
{
    public function toArray(Request $request): array
    {
        return [
            'id' => $this->id,
            'title' => $this->title,
            'body' => $this->body,
        ];
    }
}
```

**Rustango.** Ein ViewSet liefert die sechs REST-Endpunkte (list, retrieve, create, update, partial update, delete) mit Filtern, Suche und Paginierung:

```rust
use rustango::api::viewset::ViewSet;
use rustango::prelude::*;

let posts_api = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "author"])
    .serializer::<PostSerializer>()
    .filter_fields(&["status", "author"])
    .search_fields(&["title", "body"])
    .permissions_for_model::<Post>()
    .strict_bodies(true)
    .tenant_router("/api/posts");
```

Mit `strict_bodies(true)` ist ein Schlüssel, den die API nicht schreibt, ein `400` und wird nicht still verworfen:

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"]}}
```

Jeder Fehler, den das Framework selbst beantwortet, hat diese eine Form: 404, 405, 415, 422, 429, CSRF und die Auth-Gates. Mit `[errors] format = "problem"` bekommen Sie stattdessen RFC-7807-Problem-Details. Ein ViewSet nimmt nur JSON-Bodies an; jeder andere `Content-Type` ist ein `415`. `#[derive(ViewSet)]` setzt die üblichen Optionen als Attribute. Siehe [ViewSets](viewsets.md) und [API-Konventionen](api-conventions.md#ein-fehlerformat).

### Wer was darf

**Laravel.** Eine Policy-Klasse pro Modell und eine Prüfung an der Route:

```php
// php artisan make:policy PostPolicy --model=Post
class PostPolicy
{
    public function update(User $user, Post $post): bool
    {
        return $user->id === $post->author_id;
    }
}

Route::put('/post/{post}', function (Post $post) {
    // ...
})->can('update', 'post');
```

**Rustango.** Berechtigungen sind Daten. `permissions_for_model::<Post>()` im ViewSet oben verlangt `posts.view` zum Lesen und `posts.add`, `posts.change` und `posts.delete` zum Schreiben. Codenamen gehören zu Rollen, und Rollen geben Sie Benutzern im Admin oder mit `grant_role_perm` und `assign_role`. Ein ViewSet, dessen Schreibaktionen keinen Codenamen nennen, lässt sich nicht einhängen, außer Sie markieren es mit `read_only` oder `allow_anonymous`.

Wo Laravel besser ist: Eine Policy ist einfacher Code neben dem Modell, leicht zu lesen und zu testen, und eine Regel pro Zeile wie „nur der Autor darf bearbeiten" ist eine Zeile. In Rustango braucht das einen Objekt-Berechtigungs-Hook, und Codenamen brauchen das Feature `tenancy`.

### Ein Job in der Warteschlange und der Scheduler

**Laravel.** Eine Job-Klasse, ein Worker-Prozess, den Supervisor am Leben hält, und ein Cron-Eintrag für den Scheduler:

```php
// php artisan make:job ProcessPodcast
class ProcessPodcast implements ShouldQueue
{
    use Queueable;

    public function __construct(public Podcast $podcast) {}

    public function handle(AudioProcessor $processor): void
    {
        // Process uploaded podcast...
    }
}

ProcessPodcast::dispatch($podcast);

// routes/console.php
Schedule::job(new Heartbeat)->everyFiveMinutes();
```

```bash
php artisan queue:work
* * * * * cd /path-to-your-project && php artisan schedule:run >> /dev/null 2>&1
```

**Rustango.** Ein Job ist eine Struct, und Warteschlange und Scheduler leben in derselben Binary:

```rust
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry};
use rustango::scheduler::Scheduler;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "sending the welcome email");
        Ok(())
    }
}
```

```rust
rustango::manage::Cli::new()
    .jobs(|init| async move {
        let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
        queue.register::<WelcomeEmail>().await;
        Ok(queue)
    })
    .scheduler(|_init| {
        let s = Scheduler::new();
        s.every("cleanup", Duration::from_secs(3600), || async { /* ... */ });
        s
    })
    .run()
    .await
```

Ein Handler stellt den Job mit einem Aufruf ein:

```rust
let to = "ada@example.com".to_owned();
queue.dispatch(&WelcomeEmail { to }).await?;
```

`cargo run` bedient HTTP und führt Worker und Scheduler in einem Prozess aus. `cargo run -- run-workers` führt nur Worker und Scheduler aus, für einen eigenen Worker-Pod. Es gibt keinen Cron-Eintrag, und ein Prozess kann HTTP bedienen und die Jobs ausführen. Die Job-Tabelle funktioniert auf PostgreSQL, MySQL und SQLite. Unter Multi-Tenancy führt `Cli::tenant_jobs` stattdessen Worker für jeden Mandanten aus.

Wo Laravel besser ist: Sein Scheduler kennt Cron-Ausdrücke und Helfer wie `->daily()`; der von Rustango nur `every(period)`. Laravel kann einem Job auch ein Modell übergeben und es beim Ausführen neu laden; die Nutzlast eines Rustango-Jobs ist das einfache JSON, das Sie hineinlegen. Siehe [Hintergrund-Jobs](jobs.md).

### Der Admin

**Laravel.** Kein Admin im Framework. Sie fügen ein Paket hinzu: [Nova](https://nova.laravel.com) (vom Laravel-Team, kostenpflichtig, ab 99 $ für ein Projekt) oder [Filament](https://filamentphp.com) (Open Source).

**Rustango.** Der Admin ist eingebaut und standardmäßig an. Die Zeile `admin(...)` an `Post` oben setzt die Listenspalten und die Suche; der Admin hat auch Filter, ein Audit-Log und Berechtigungen. Er ist ein Cargo-Feature, also lässt eine reine JSON-API ihn weg. Nova und Filament sind ältere Produkte mit mehr Widgets und Themes. Siehe [Admin](admin.md).

### Multi-Tenancy

**Laravel.** Die Framework-Dokumentation hat kein Kapitel zu Mandanten. Teams fügen ein Paket hinzu, etwa [Tenancy for Laravel](https://tenancyforlaravel.com), das eine gemeinsame Datenbank oder eine Datenbank pro Mandant unterstützt.

**Rustango.** Mandantenfähigkeit ist Teil des Frameworks:

```bash
cargo rustango new shop --template tenant
cargo run -- create-tenant acme                                  # schema mode, on a Postgres registry
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

Modelle sind Mandantentabellen, außer sie sagen `scope = "registry"`. Migrationen laufen für jeden Mandanten, `tenant_router` bedient den Mandanten der Anfrage, und Sessions, Tokens und Caches sind an den Mandanten gebunden. Der Schema-Modus braucht PostgreSQL; der Datenbank-Modus funktioniert auf allen drei Datenbanken. Siehe [Multi-Tenancy](tenancy.md).

### Auslieferung

**Laravel.** Ein Server mit PHP 8.3 oder neuer und seinen Erweiterungen, ein Webserver wie Nginx vor PHP-FPM, `php artisan optimize` beim Deploy, Queue-Worker unter Supervisor und der Cron-Eintrag des Schedulers. Oder eine verwaltete Plattform wie Laravel Cloud.

**Rustango.** Eine Binary:

```bash
cargo build --release
./target/release/myapp dbmigrate apply
./target/release/myapp            # HTTP, workers and scheduler
```

Es gibt keine PHP-Laufzeit, keinen Webserver und keinen Prozessmanager für Worker einzurichten. Liefern Sie die Binary mit ihrem Ordner `migrations/` und den Einstellungen aus. Siehe [Erste Schritte: Deploy](getting-started.md#schritt-18-in-die-produktion-deployen) und [Deployment auf Kubernetes](deploying-kubernetes.md).

### Wo Laravel vorne liegt

- **Ökosystem.** Für Laravel gibt es für fast alles ein Paket. Mit Rustango schreiben Sie es öfter selbst oder nutzen ein allgemeines Rust-Crate.
- **Kein Kompilierschritt.** Ändern Sie eine PHP-Datei und laden Sie die Seite neu. Rust baut die Binary neu: beim ersten Mal Minuten, für eine Änderung Sekunden. Rustango hat kein eingebautes automatisches Neuladen.
- **Dokumentation und Lernmaterial.** Die Laravel-Dokumentation ist größer und älter, und es gibt viel mehr Bücher, Kurse und Antworten im Netz.
- **Frontend-Starter-Kits.** Laravel hat Starter-Kits für React, Vue und Svelte mit Inertia sowie eines für Livewire. Rustango rendert HTML mit Templates und liefert kein JavaScript-Frontend mit.

## Warum wir es so bauen

Das sind die Regeln hinter dem Design. Jede ist eine Funktion, die Sie heute nutzen können.

1. **Ein Modell ist die einzige Quelle der Wahrheit.** Die Struct legt die Tabelle, die Migration, den Admin, die Grenzen des Serializers und die Felder der API fest. Sie ändern eine Stelle, und der Rest folgt beim nächsten Build und `dbmigrate make`.
2. **Fehler beim Kompilieren.** Typisierte Spalten, typisierte Fremdschlüssel und die Derives machen aus einem Tippfehler in einem Feld, einem falschen Werttyp oder einer Spalte eines anderen Modells einen Build-Fehler, keinen Fehler in Produktion.
3. **Sicher und strikt als Standard.** Im Zweifel ablehnen. Ein ViewSet mit offenen Schreibaktionen lässt sich nicht einhängen, Bodies sind nur JSON, `strict_bodies` lehnt unbekannte Schlüssel ab, und ein `5xx` zeigt dem Client seine Ursache nicht, außer Sie schalten das ein.
4. **Batterien dabei, jede ein Cargo-Feature.** Admin, Jobs, Scheduler, Mandanten, OAuth2, S3 und der Rest sind dabei, aber jedes ist ein Feature. Sie kompilieren nur, was Sie nutzen.
5. **Ein Weg für jede Aufgabe.** Ein `Pool` für jede Datenbank, ein Fehlerformat, eine `manage`-Kommandozeile. Wo es zwei Wege gibt (strikte und lockere Abfragen), sagt die Anleitung, wann welcher passt.
6. **Multi-Tenancy ist erstrangig.** Mandanten sind Sache des ORM, der Migrationen, des Admins, der Jobs und der Caches, kein Paket obendrauf. Ein Modell sagt, ob es geteilt oder pro Mandant ist.
7. **Jedes Backend über eine Abstraktion.** PostgreSQL, MySQL und SQLite laufen über denselben `sql::Pool` und dieselben ORM-Aufrufe. Ihr Code ändert sich nicht, wenn die Datenbank wechselt; nur Schema pro Mandant braucht PostgreSQL.
8. **Tempo ohne handgeschriebenes SQL.** Seiten auf dem ORM werden gegen handgeschriebenes sqlx und gegen Laravel for Rust gemessen, und sie halten mit: siehe die Benchmarks unten.

## Benchmarks

### 0.97.0 gegen Laravel for Rust 0.4.0
<!-- measured-version -->

[Laravel for Rust](https://github.com/laravel/rust) ist ein Rust-Web-Framework, das die Laravel-Organisation veröffentlicht; es ist nicht PHP-Laravel. Am 16. und 17. Dezember 2026 haben wir Rustango 0.97.0 gegen Laravel for Rust 0.4.0 auf kleinen JSON-Endpunkten gemessen, auf PostgreSQL 16, mit 64 Verbindungen, 4 Worker-Threads und einem Pool von 16 pro App (Anfragen pro Sekunde, mehr ist besser):

| Endpunkt | Rustango 0.97.0 | Laravel for Rust 0.4.0 |
|---|--:|--:|
| plaintext | 196 230 | 190 296 |
| json | 193 430 | 194 002 |
| db | 21 311 | 21 343 |
| queries | 1 158 | 1 113 |
| list | 17 200 | 17 492 |
| create | 16 273 | 16 173 |
| session | 7 210 | 6 713 |

Speicher unter Last: 19–25 MiB für Rustango 0.97.0, 23–32 MiB für Laravel for Rust. Auf den meisten Endpunkten liegen beide innerhalb des Rauschens von ±3 % gleichauf; bei `session` liegt Rustango vorne. Methode, Endpunkte und die Zahlen für MySQL und SQLite stehen im [Benchmark-Bericht](benchmarks.md#0970-im-vergleich-mit-laravel-for-rust-040).

### Der Blog-Benchmark (0.60.x)

Jede App lieferte denselben Blog aus: 1 000 Beiträge, 10 000 Kommentare, dasselbe HTML Byte für Byte geprüft, 4 CPUs, 16 Datenbankverbindungen, 50 gleichzeitige Verbindungen. Die vollständige Methode, die Grenzen und die Profile stehen im [Benchmark-Bericht](benchmarks.md). Die Runden wurden getrennt gemessen, deshalb bleibt jede Tabelle innerhalb einer Runde.

**Runde 2: kompilierte Apps** (Anfragen pro Sekunde, höher ist besser):

| App | Index | Detail | Tag | Index, gecacht | Speicher unter Last |
|---|--:|--:|--:|--:|--:|
| Rustango · actix | **17 401** | **27 292** | 7 056 | **231 975** | **6.3 MiB** |
| Rustango · axum | 14 686 | 25 788 | **7 090** | 174 501 | 6.9 MiB |
| axum + sqlx | 14 140 | 22 842 | 6 467 | 198 669 | 7.6 MiB |
| actix + sqlx | 14 408 | 21 630 | 6 628 | 226 887 | 7.2 MiB |
| Rocket | 13 316 | 24 561 | 6 836 | 138 224 | 8.7 MiB |
| Loco | 10 290 | 15 635 | 5 604 | 153 243 | 12.0 MiB |
| Go (net/http + pgx) | 8 741 | 22 607 | 6 386 | 91 839 | 22.8 MiB |

Rustango ist mit seinem ORM auf ungecachten Seiten der schnellste der acht, vor den von Hand geschriebenen Abfragen auf reinem sqlx.

**Runde 1: interpretierte Laufzeiten**, mit Rustango aus demselben Lauf (Stand 0.60.6, vor den Korrekturen aus Runde 2):

| App | Index ungecacht, req/s | Index gecacht, req/s | Speicher unter Last |
|---|--:|--:|--:|
| Rustango · actix | 6 341 | 200 167 | ~7 MiB |
| Laravel · Octane | 1 098 | 5 884 | 241 MiB |
| Python · gunicorn | 697 | 11 012 | 224 MiB |
| WordPress | 599 | 21 285 | 142 MiB |
| Laravel · php-fpm | 518 | 3 326 | 89 MiB |

## Die ehrlichen Einschränkungen

- **Go ist bei reiner Rechenarbeit schneller**, um 8–17 % im Rechentest, und reines axum mit sqlx liefert den gecachten Index schneller aus als Rustango auf axum (198 669 gegenüber 174 501 req/s).
- **Es ist jung.** Version 0.x, mit einer großen Oberfläche, die sich noch setzt. Die letzten Versionen haben eher ergänzt als entfernt, aber lies beim Aktualisieren das Changelog.
- **Das Ökosystem ist klein.** Django, Rails und Laravel haben für fast alles ein Paket; mit Rustango schreibst du es öfter selbst oder greifst zu einem allgemeinen Rust-Crate.
- **Rust hat eine Lernkurve**, und die Kompilierzeiten sind real: Minuten für den ersten Build, Sekunden für eine Änderung.
- **Ein Schema pro Mandant braucht PostgreSQL.** Auf MySQL und SQLite bekommt jeder Mandant eine eigene Datenbank.
- **Die Benchmarks haben Grenzen.** Ein Laptop, eine Docker-VM, eine leselastige, serverseitig gerenderte Last. Keine Schreibzugriffe, keine Anmeldeabläufe, keine schwere Geschäftslogik. Deine Zahlen werden anders sein.

## Für wen es passt

- Teams, die die Arbeitsweise von Django oder Rails mögen, aber die Geschwindigkeit, Sicherheit und Sparsamkeit von Rust wollen.
- Rust-Teams, die es leid sind, Anmeldung, Admin, Migrationen und API in jedem Projekt neu zusammenzubauen.
- Mandantenfähige SaaS-Produkte, die die Mandanten im Framework haben wollen statt nachträglich angeflanscht.

## Ausprobieren

```bash
cargo install cargo-rustango
cargo rustango new myapp
cd myapp && cargo run
```

Die [Einführung](getting-started.md) baut Schritt für Schritt einen Blog mit Admin, JSON-API und Anmeldung. Für Content-Websites baut [Rustango-CMS](https://cms.rustango.com) darauf auf.
