# ViewSets — CRUD-REST-APIs

> **Demo-Video:** [Eine REST-API in 9 Minuten](https://www.youtube.com/watch?v=hYv0H3bJNDs) (Englisch): ein Model, ein Serializer und ein ViewSet, Massenanlage, Filter, Suche, Sortierung und Seiten, Teil-Updates, JSON-Fehler und Schreibzugriffe hinter einem signierten Token.

Ein ViewSet verwandelt ein Model in eine vollständige REST-Ressource — Endpunkte zum **Auflisten,
Erstellen, Lesen, Aktualisieren und Löschen** von Datensätzen — aus einer einzigen Deklaration. Du
beschreibst das Model und den gewünschten Kontrakt; das Routing, die Paginierung und die
Serialisierung liefert das Framework.

> **Neu bei REST-APIs?** Diese Anleitung setzt voraus, dass du weißt, was ein *Endpunkt*, ein *HTTP-
> Verb* (GET / POST / …) und eine *JSON-Anfrage und -Antwort* sind. Falls dir davon etwas
> unklar ist, ist das [Glossar](glossary.md#glossar) eine Fünf-Minuten-Einführung —
> lies es zuerst und komm dann hierher zurück.

Kombiniere ein ViewSet mit einem [Serializer](serializers.md) — dem Baustein, der dein
JSON formt — und es schützt **beide Richtungen** auf einmal: Der Serializer formatiert jede
**Antwort** (Felder umbenennen, verbergen, berechnen oder verschachteln) *und* regelt jede
**Anfrage** (er validiert eingehende Daten und ignoriert stillschweigend Felder, die ein Client
nicht setzen dürfen sollte). Abgelehnte Eingaben kommen in einer gut lesbaren
Form zurück — ein JSON-Objekt mit dem Feldnamen als Schlüssel. Das funktioniert überall gleich auf PostgreSQL,
MySQL und SQLite.

Diese Anleitung ist tutorial-orientiert: Wir **bauen eine vollständige REST-Blog-API** von Anfang bis Ende —
Gerüst, Models, ein Serializer, das ViewSet, alle sechs CRUD-Endpunkte, Eingabe-
validierung, Filterung/Suche/Paginierung und Tests — und der Rest der Seite
ist eine Referenz für jede Stellschraube.

[![Ein Rustango-ViewSet, verdrahtet mit einem Serializer: Ein einziger #[viewset(serializer = …)]-Block liefert typisierte JSON-Ausgabe und validierte Eingabe über die sechs CRUD-Routen hinweg](../img/viewsets.png)](../img/viewsets.png)

> **Quelle:** `rustango::api::viewset` (`ViewSet`, `#[derive(ViewSet)]`, die
> `#[viewset(...)]`-Optionen + der `for_model`-Builder) — hinter `admin` **oder** `tenancy` gated. Darin braucht `.serializer::<S>()` das Feature `serializer`, `tenant_router()` / `OwnedBy` brauchen `tenancy`, und die QUERY-Aktion braucht `admin`.
>
> **Lauffähige Version:** Der hier gebaute Blog spiegelt das getestete, kompilierbare
> [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)-
> Beispiel (dessen `Post` / `PostSerializer` / `PostViewSet`), und jedes Verhalten ist
> durch die eigenen Live-Tests des Frameworks abgesichert — `crates/rustango/tests/viewset_*.rs`
> (insbesondere `viewset_serializer_render_sqlite_live` und
> `viewset_serializer_input_sqlite_live`).

---

## Inhaltsverzeichnis
- [API-Views vs. HTML-Views](#api-views-vs-html-views) — JSON für Clients oder HTML-Seiten?
- [Eine REST-Blog-API bauen](#eine-rest-blog-api-bauen) — die vollständige Anleitung
- [Die Serializer-Ehe: Eingabe + Ausgabe](#die-serializer-ehe-eingabe--ausgabe)
- [Die zwei Wege, ein ViewSet zu definieren](#die-zwei-wege-ein-viewset-zu-definieren)
- [Die CRUD-Endpunkte](#die-crud-endpunkte) · [Auswahl, welche exponiert werden](#auswahl-welche-operationen-exponiert-werden)
- [`#[viewset(...)]`-Referenz](#viewset-attributreferenz) · [Builder-Referenz](#builder-referenz)
- [Filterung, Suche & Sortierung](#filterung-suche-und-sortierung) · [Paginierung](#paginierung)
- [Validierung](#validierung) · [Berechtigungen & Drosselung](#berechtigungen-und-drosselung) · [Eigene Aktionen](#eigene-aktionen-jenseits-von-crud)
- [Einbinden](#einbinden) · [Backends](#backend-unterstützung)

---

## API-Views vs. HTML-Views

Vor dem Tutorial noch eine Weggabelung. **Rustango** hat zwei Wege, ein
Model in Endpunkte zu verwandeln, und ein ViewSet ist einer davon:

- Ein **ViewSet** (diese Anleitung) ist ein **API-View** — es spricht **JSON**, für
  Frontend-Frameworks, mobile Apps und andere Dienste.
- Ein **Template-View** ([HTML-Views](html-views.md)) ist ein **HTML-View** — es
  rendert **serverseitige Seiten** über Tera, für Browser und servergerenderte
  Websites.

Darunter dasselbe Model; was sich unterscheidet, ist, was herauskommt und wer aufruft.

| | **API-View** — ViewSet (hier) | **HTML-View** — [Template-Views](html-views.md) |
|---|---|---|
| Modul | `rustango::api::viewset` | `rustango::templates::views` |
| Sendet zurück | **JSON-Daten** | eine **servergerenderte HTML-Seite** |
| Gebaut für | SPAs, Mobile, andere Dienste | Browser, servergerenderte Websites, admin-artiges CRUD |
| Ein „Erstellen" | `POST` JSON → `201` + das Objekt | `POST` eines Formulars → `303`-Weiterleitung (Post/Redirect/Get) |
| Bei ungültiger Eingabe | `400` [`ApiError`](#formen-der-fehlerantwort); Serializer-Fehler `422`, Felder in `details` | das Formular mit angezeigten Fehlern neu rendern |
| Eine „Liste" ist | ein paginierter JSON-Umschlag | eine Schleife über Zeilen in deinem Template |
| Üblicherweise authentifiziert per | Tokens / JWT / API-Keys | Session-Cookies |

Wähle pro Ressource — und du kannst **beide auf demselben Model** einbinden (eine öffentliche JSON-
API *und* interne CRUD-Seiten). Der Rest dieser Anleitung ist die JSON-/API-Seite; für
die HTML-Seite siehe [HTML-Views — servergerenderte Seiten](html-views.md).

---

## Eine REST-Blog-API bauen

Wir bauen einen Blog mit zwei Models — `Author` und `Post` — und exponieren `Post` als
REST-Ressource unter `/api/posts`, deren JSON-Form und Validierung von einem
Serializer gesteuert werden. Am Ende kannst du jedes CRUD-Verb per `curl` aufrufen und beobachten, wie der Serializer
die Ausgabe formt und ungültige Eingaben ablehnt.

Diese Anleitung setzt ein mit `cargo rustango new myblog` erstelltes Projekt voraus
(siehe [Erste Schritte](getting-started.md) für Projekteinrichtung und Datenbank).
Jeder Schritt ist ein echter Befehl oder eine echte Datei.

### Schritt 1 — Die Blog-App erstellen

Apps sind eigenständige Feature-Module:

```bash
cargo run -- startapp blog
```

Das schreibt `src/blog/{mod,models,views,urls,tests}.rs` und bindet das Modul
in `src/lib.rs` + den `urls::api()`-Aggregator ein.

### Schritt 2 — Die Models definieren

`src/blog/models.rs` — ein `Author` und ein `Post` (ein Fremdschlüssel verknüpft sie):

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 120)]
    pub name: String,
    #[rustango(max_length = 200)]
    pub email: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title", index("status, published_at"))]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,                       // draft | published | archived

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub published_at: Auto<DateTime<Utc>>,
}
```

### Schritt 3 — Migrieren

Migration generieren und anwenden (Engine v2; ein MariaDB-Projekt auf Engine v1 führt `makemigrations` + `migrate` aus):

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

### Schritt 4 — Den Serializer gerüsten

Der Serializer definiert den Anfrage-/Antwort-Kontrakt der API.
Generiere das Grundgerüst:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Dann fülle es aus. Dieses hier nutzt die gesamte Eingabe-+-Ausgabe-Oberfläche — eine Umbenennung,
ein berechnetes schreibgeschütztes Feld, ein schreibgeschütztes Server-Feld und einen Feld-Validator:

```rust
// src/blog/post_serializer.rs
use rustango::{Auto, Serializer};
use chrono::{DateTime, Utc};
use crate::blog::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,

    #[serializer(validate = "title_min_3")]   // input: reject titles < 3 chars
    pub title: String,

    #[serializer(source = "body")]            // JSON key `content`, column `body`
    pub content: String,

    pub status: String,
    pub author_id: i64,

    #[serializer(method = "summary")]         // output: computed, never written
    pub summary: String,

    #[serializer(read_only)]                  // output: shown, ignored on write
    pub published_at: Auto<DateTime<Utc>>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("title must be at least 3 characters".into())
        } else {
            Ok(())
        }
    }
    fn summary(p: &Post) -> String {
        p.body.chars().take(80).collect::<String>()
    }
}
```

Der Generator schreibt `src/post_serializer.rs`: Verschiebe die Datei nach
`src/blog/post_serializer.rs` und füge `pub mod post_serializer;` zu `src/blog/mod.rs` hinzu.

Beachte, dass wir nur einen Validator geschrieben haben (`title_min_3`); die Felder **erben** zudem
automatisch **die Constraints des Models** — `title` wird gegen die Längenvorgabe des Models
`max_length = 200` geprüft, und eine `choices`/`min`/`max`-Spalte würde ebenfalls geprüft,
wobei alle beim Schreiben freundliche `422`er zurückgeben. Füge `max_length` / `min_length` /
`min` / `max` als Serializer-Attribute hinzu, um die Grenze eines Feldes zu überschreiben. (Siehe die
[Serializer-Anleitung](serializers.md#validierung) für die vollständige Validierungsgeschichte.)

### Schritt 5 — Das ViewSet gerüsten und den Serializer verdrahten

```bash
cargo run -- make:viewset PostViewSet --model Post
```

Bearbeite es, um die Ressource zu deklarieren und **den Serializer mit dem `serializer`-
Attribut zu verdrahten** — diese eine Zeile schaltet serializer-gesteuerte Ausgabe *und* Eingabe ein:

```rust
// src/blog/post_view_set.rs
use rustango::ViewSet;

use crate::blog::models::Post;

#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;
```

Der Generator schreibt `src/post_view_set.rs`, startet `read_only` und importiert
`Post` aus `crate::blog::models`. Verschiebe die Datei wie gezeigt
nach `src/blog/post_view_set.rs` und füge `pub mod post_view_set;` zu
`src/blog/mod.rs` hinzu.

> `fields` ist Pflicht: Es ist die Schreib-Allowlist, ein Body kann also keine
> andere Spalte setzen (etwa `author_id`). Ein Serializer schränkt sie weiter ein;
> er erweitert sie nie.

### Schritt 6 — Die Routen einbinden

`startapp` hat `blog::urls::api()` bereits in `urls::api()` gemergt. Lass diese
Funktion, wie sie ist: Sie nimmt keinen Pool. Erzeuge stattdessen mit
`cargo run -- make:api_routes blog` den Pool-nehmenden Composer der App und
fülle `src/blog/api_routes.rs` aus:

```rust
// src/blog/api_routes.rs
use axum::Router;
use rustango::sql::Pool;

pub fn api(pool: Pool) -> Router<()> {
    Router::new()
        .merge(crate::blog::post_view_set::PostViewSet::router("/posts", pool))
}
```

Füge `pub mod api_routes;` zu `src/blog/mod.rs` hinzu. Dann binde ihn in
`src/main.rs` nach `.api(urls::api())` ein, wo die `Cli` ihm den Pool des Servers
gibt: `.nest_with("/api", |pool| myblog::blog::api_routes::api(pool))`. Das
ViewSet antwortet jetzt unter `/api/posts`. Hänge das Präfix `/api` nur einmal
ein: Ein ViewSet-Pfad, der es wiederholt, würde `/api/api/posts` bedienen.

### Schritt 7 — Ausführen und jeden Endpunkt durchprobieren

Posts verweisen auf einen Autor (`author_id` ist ein Fremdschlüssel), also lade
zuerst einen. Speichere dies als `fixtures/authors.json`:

```json
[{"model": "Author", "pk": 1, "fields": {"name": "Ada", "email": "ada@example.com"}}]
```

```bash
cargo run -- loaddata fixtures/authors.json
cargo run            # listening on http://127.0.0.1:8080
```

**Erstellen** (`POST`). Der Serializer validiert zuerst und schreibt dann nur die
Felder, die er akzeptiert:

```bash
# happy path — note `content` (the renamed `body`) on the way in
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Hello Rustango","content":"First post body.","status":"published","author_id":1}'
```
```json
{
  "id": 1,
  "title": "Hello Rustango",
  "content": "First post body.",
  "status": "published",
  "author_id": 1,
  "summary": "First post body.",
  "published_at": "2026-01-02T12:00:00Z"
}
```
Die Antwort hat die Form des **Serializers**: `body` kam als `content` zurück, das
berechnete `summary` erschien, und `published_at` (schreibgeschützt, servergesetzt) ist
vorhanden.

**Die Validierung lehnt ungültige Eingaben** mit einem `422` ab — feldbasierte Arrays von
Meldungen unter `details`:

```bash
curl -i -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"hi","content":"x","author_id":1}'
# HTTP/1.1 422 Unprocessable Entity
# {"error":"validation_failed","message":"invalid input","status":422,
#  "details":{"title":["title must be at least 3 characters"]}}
```

**Schreibgeschützte / berechnete Felder, die ein Client postet, werden ignoriert** — sie können weder
`published_at` noch `summary` unterschieben:

```bash
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Sneaky","content":"x","author_id":1,"published_at":"1999-01-01T00:00:00Z","summary":"hax"}'
# → published_at is the server value, not 1999; summary is recomputed from body.
```

**Auflisten** (`GET`) — paginiert, jede Zeile in der Form des Serializers:

```bash
curl localhost:8080/api/posts
```
```json
{ "count": 1, "page": 1, "page_size": 20, "last_page": 1, "results": [ { "id": 1, "title": "Hello Rustango", … } ] }
```

**Abrufen / Aktualisieren / Teilaktualisieren / Löschen:**

```bash
curl localhost:8080/api/posts/1                       # retrieve  → 200
curl -X PUT   localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Edited","content":"new body","status":"published","author_id":1}'   # full update → 200
curl -X PATCH localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Just the title"}'                   # partial update → 200 (other fields untouched)
curl -X DELETE localhost:8080/api/posts/1              # destroy → 204
```

Die `PATCH`-Validierung läuft über das, was du sendest; schreibgeschützte Felder behalten ihren Server-
Wert, selbst wenn sie gepostet werden.

### Schritt 8 — Filtern, suchen, sortieren, paginieren

Alles am Listen-Endpunkt, ohne zusätzlichen Code (du hast die Felder in Schritt 5 deklariert):

```bash
curl 'localhost:8080/api/posts?status=published&author_id=1'      # filter
curl 'localhost:8080/api/posts?status__in=published,archived'     # lookup
curl 'localhost:8080/api/posts?search=rustango'                   # search title+body
curl 'localhost:8080/api/posts?ordering=title'                    # sort (asc)
curl 'localhost:8080/api/posts?page=2&page_size=10'               # paginate
```

### Schritt 9 — Testen

Das Framework liefert einen In-Process-Testclient — prüfe echte HTTP-Antworten
ab, ohne einen Server hochzufahren:

```rust
// tests/post_api.rs
use myblog::blog::models::Author;
use myblog::blog::post_view_set::PostViewSet;
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use rustango::Auto;
use serde_json::json;

/// The router, and a fresh author for the posts to point at (`author_id`
/// is a foreign key, so an id with no row fails the insert).
async fn app() -> (TestClient, i64) {
    // `cargo test` does not read `.env`; load it as main.rs does.
    let _ = dotenvy::dotenv();
    // `Pool::connect` picks the backend from the URL scheme, so the
    // same test runs against sqlite, Postgres or MySQL.
    let pool = Pool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    let mut author = Author {
        id: Auto::default(),
        name: "Test author".into(),
        email: "author@example.com".into(),
    };
    author.save(&pool).await.unwrap();
    let author_id = *author.id.get().unwrap();
    (TestClient::new(PostViewSet::router("/api/posts", pool)), author_id)
}

#[tokio::test]
async fn rejects_short_title() {
    let (client, author_id) = app().await;
    let res = client.post("/api/posts")
        .json(&json!({"title":"hi","content":"x","author_id":author_id}))
        .send().await;
    assert_eq!(res.status, 422);
    assert!(res.json_value()["details"]["title"].is_array());   // field-keyed error shape
}

#[tokio::test]
async fn create_then_list() {
    let (client, author_id) = app().await;
    let created = client.post("/api/posts")
        .json(&json!({"title":"Hello","content":"b","status":"published","author_id":author_id}))
        .send().await;
    assert_eq!(created.status, 201);
    let list = client.get("/api/posts").send().await;
    assert!(list.json_value()["results"].is_array());
}
```

```bash
cargo test --test post_api
```

Das ist eine vollständige, validierte REST-Ressource. Der Rest dieser Seite ist die
Referenz hinter jedem Schritt.

---

## Die Serializer-Ehe: Eingabe + Ausgabe

Das Verdrahten eines Serializers (über `serializer = …` an der Derive oder `.serializer::<S>()`
am Builder) verändert **beide** Richtungen. Es funktioniert auf PostgreSQL, MySQL und
SQLite gleichermaßen.

### Ausgabe — Antworten werden durch den Serializer gerendert

`list`-, `retrieve`-, `create`- und `update`-Antworten werden durch
`S::from_model(&row)` erzeugt, sodass die Overrides des Serializers das JSON formen:

| Serializer-Feld | Wirkung auf die Antwort |
|---|---|
| `#[serializer(source = "body")]` | Spalte `body` wird unter dem Namen des Feldes ausgegeben (z. B. `content`) |
| `#[serializer(method = "fn")]` | ein berechnetes Feld erscheint (aus `Self::fn(&model)`) |
| `#[serializer(read_only)]` | in der Ausgabe enthalten |
| `#[serializer(write_only)]` | **weggelassen** aus der Ausgabe |

### Verwandte Zeilen: `select_related` und `prefetch_related`

Ein `nested`- oder `slug`-Feld braucht seine FK-Zeile, ein `many`-Feld seine
Kindzeilen. Nenne sie am Builder, und die Antworten von list, retrieve und den
Schreibaktionen laden sie:

```rust
let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
    .serializer::<PostOut>()
    .select_related(&["author"])            // FK, in derselben Abfrage gejoint
    .prefetch_related(&["tags", "comments"]) // M2M / Reverse-FK, je eine Abfrage
    .router("/api/posts", pool);
```

Eine Seite kostet für 3 Zeilen dieselben Abfragen wie für 100: die Seite, ihr
`count` und eine pro vorab geladener Beziehung. Ein `many`-Feld füllt sich aus der
Beziehung, die sein Name (oder `source`) nennt; `prefetch_related_filtered("comments", qs)`
liest die Kinder über dein eigenes `QuerySet` (gefiltert, sortiert).

Verwandte Zeilen bleiben in den Scopes ihres eigenen Modells: Ein soft-gelöschter
Elterndatensatz oder eine Zeile, die ein Queryset-Scope verbirgt, wird nicht
geladen, sein Feld rendert also seinen Standardwert (eine leere Liste bei `many`).
Eine verwandte Tabelle mit `"view"`-Hook lässt das Einhängen paniken, außer mit
`skip_object_permissions()`. Nicht geladene Felder rendern ebenfalls ihren Standardwert; ein `nested(strict)`-Feld rendert `null`.

### Ein Serializer pro Aktion

Eine Liste braucht oft weniger als eine Detailseite: Die Speisekarte zeigt den Namen
eines Gerichts, das Rezept zeigt alles. Gib jeder Aktion ihren eigenen Serializer:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostRow { pub id: i64, pub title: String }            // die Speisekarte

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostFull { pub id: i64, pub title: String, pub body: String } // das Rezept

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostFull>()       // jede Aktion ohne eigenen
    .list_serializer::<PostRow>()   // nur die Liste
    .tenant_router("/api/posts");
```

```text
GET /api/posts      { "count": 1, …, "results": [ { "id": 1, "title": "Hi" } ] }
GET /api/posts/1    { "id": 1, "title": "Hi", "body": "Long text" }
```

- `list_serializer`, `retrieve_serializer`, `create_serializer` und
  `update_serializer` gelten für je eine Aktion; `update` ist PUT und PATCH.
  `serializer` gilt für alle Aktionen, die du nicht genannt hast. Bedient der Router
  eine Aktion ganz ohne Serializer, während eine andere einen hat, gibt es beim Start
  einen Panic.
- **Die Antwort auf ein Schreiben nutzt den `retrieve`-Serializer.** Ein Client sieht
  nach dem Speichern also dasselbe Objekt wie nach einem `GET`.
- `?ordering=` und Cursor nutzen den Serializer der Liste: Nur was die Liste zeigt,
  kann sie sortieren.
- Eine Liste lädt nur die Beziehungen, die ihr eigener Serializer zeigt. Mit einem
  `method`-Feld behält sie alle `select_related`-Joins, denn die Methode kann jeden
  davon lesen.
- Setzt ein Serializer `requires_perm` auf eine Spalte, braucht es jeder andere auch,
  der diese Spalte zeigt oder schreibt. Sonst gibt es beim Start einen Panic: Eine
  verschlossene Tür hilft nicht, wenn die andere offen steht.
- `#[derive(ViewSet)]` hat einen Serializer; für einen pro Aktion nimm den Builder.

### Für den Aufrufer rendern

Zeilen rendern über `from_model_in` / `to_value_in` mit einem
`SerializerContext`: dem angemeldeten Benutzer und seinen Codenamen.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub id: i64,
    #[serializer(source = "body", requires_perm = "posts.audit")]
    pub raw_body: String,                 // fehlt ohne den Codenamen
    #[serializer(method = "is_mine", context)]
    pub mine: bool,
}

impl PostOut {
    fn is_mine(p: &Post, ctx: &SerializerContext) -> bool {
        ctx.user_id().is_some_and(|u| u.get() == p.author_id)
    }
}
```

Ohne den Codenamen ist ein Create, Update oder Partial Update, das ein
`requires_perm`-Feld sendet, ein `403`. Codenamen werden nur gelesen, wenn ein
Serializer den Kontext nutzt.

`requires_perm` und `context` brauchen beide das Feature `tenancy`, wie die Codenamen oben: Ohne es ist der Aufrufer `None`, daher ist ein `requires_perm`-Feld immer verborgen und ein Schreibzugriff, der es sendet, immer `403`, auch für einen Superuser.

**Die Anfrage lesen.** Eine `context`-Methode kann auch die Anfrage lesen:

```rust
fn title(p: &Post, ctx: &SerializerContext) -> String {
    match ctx.header("accept-language") {
        Some("fr") => p.title_fr.clone(),
        _ => p.title.clone(),
    }
}
```

| Methode | Liefert |
|---|---|
| `ctx.header("accept-language")` | einen Header; immer `None` für `Authorization`, `Proxy-Authorization` und `Cookie`, denn dort stehen Geheimnisse |
| `ctx.query("expand")` | einen Wert aus `?expand=…`, dekodiert (bei `QUERY` aus dem Body) |
| `ctx.extension::<T>()` | einen Wert, den deine Middleware an die Anfrage gehängt hat |

Die Query ist Text von einem Client: Prüfe ihn, bevor du ihm vertraust. Mit `{:?}`
zeigt der Kontext nur die Benutzer-ID und das Superuser-Flag. In deinem eigenen
Handler oder einem Unit-Test fügt `SerializerContext::with_request(&parts)` die
Anfrage hinzu.

### Eingabe — Anfragen werden validiert und gefiltert

Bei `create` und `update`, wenn ein Serializer registriert ist:

1. **Die Validierung läuft.** Das `validate()` des Serializers — jedes einzelne
   `#[serializer(validate = "fn")]` pro Feld plus das feldübergreifende `validate` auf Container-
   Ebene — läuft gegen den JSON-Body. Bei Fehlschlag wird die Anfrage abgelehnt
   mit `422 Unprocessable Entity` (`validation_failed`) und der feldgeschlüsselten Fehlerform
   in `details`: ein JSON-Objekt mit dem Feldnamen als Schlüssel und Arrays von Meldungen, z. B. `{"title":["title must be at least 3 characters"]}`.
2. **Filterung schreibbarer Felder.** Nur die schreibbaren Felder des Serializers werden
   gespeichert; `read_only`- und `method`-/berechnete Felder, die ein Client postet, werden
   **ignoriert** (nicht geschrieben), und `source`-Umbenennungen werden auf die Model-
   Spalte aufgelöst. So kann ein Client kein servergesteuertes Feld setzen, indem er es in den
   Body einschließt.

> **Standardmäßig nur JSON-Bodies.** Jeder andere `Content-Type`, oder keiner,
> ergibt `415 unsupported_media_type`, damit ein fremdes HTML-Formular nicht
> schreiben kann. `accept_forms()` liest auch `application/x-www-form-urlencoded`;
> mit Cookie- oder HTTP-Basic-Anmeldung gehört dann ein CSRF-Layer dazu.
> Formular-Bodies überspringen `validate()` — es gibt keinen typisierten Wert zu
> validieren — bekommen aber trotzdem die Filterung schreibbarer Felder.

Unter der Haube sind dies die Methoden `validate()`, `writable_source_fields()`
und `from_writable_json()` des `ModelSerializer`-Traits, alle generiert von
`#[derive(Serializer)]`. Siehe die [Serializer-Anleitung](serializers.md) dazu, wie man
die Validatoren schreibt.

---

## Die zwei Wege, ein ViewSet zu definieren

Beide erzeugen einen `axum::Router` mit denselben CRUD-Routen.

**1. Das Derive-Makro** — deklarativ, Single-Tenant; verdrahte einen Serializer mit
`serializer = …`:

```rust
#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;

let router = PostViewSet::router("/api/posts", pool);
```

**2. Der Builder** — `ViewSet::for_model(...)`, programmatisch, tri-dialektfähig
(PostgreSQL / SQLite / MySQL) und mandantenfähig; verdrahte einen Serializer mit
`.serializer::<S>()`:

```rust
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;

let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostSerializer>()
    .filter_fields(&["author_id", "status"])
    .search_fields(&["title", "body"])
    .ordering(&[("published_at", true)])    // true = DESC
    .page_size(20)
    .router("/api/posts", pool);       // tri-dialect Pool
```

Greife zum Builder, wenn du SQLite/MySQL, Mandantenfähigkeit, eine zur Laufzeit erstellte
Konfiguration oder die Extras (Drosselung, eigene Filter-Backends, Cursor-Paginierung) brauchst.

---

## Die CRUD-Endpunkte

Das Einbinden unter `/api/posts` verdrahtet alle sechs REST-Operationen:

| Verb | Pfad | Aktion | Erfolg | Body |
|---|---|---|---|---|
| `GET` | `/api/posts` | **list** | 200 | paginierter Umschlag (siehe [Paginierung](#paginierung)) |
| `POST` | `/api/posts` | **create** | 201 | das erstellte Objekt — *oder ein Array bei Bulk-Create* |
| `GET` | `/api/posts/{pk}` | **retrieve** | 200 | das Objekt |
| `PUT` | `/api/posts/{pk}` | **update** (vollständig) | 200 | das aktualisierte Objekt |
| `PATCH` | `/api/posts/{pk}` | **partial update** | 200 | das aktualisierte Objekt (nur gelieferte Felder ändern sich) |
| `DELETE` | `/api/posts/{pk}` | **destroy** | 204 | leer |

Ein abschließender Schrägstrich am Mount-Präfix ist optional. Diese sechs Verben werden verdrahtet,
dazu eine `QUERY`-Collection-Action nach RFC 10008, sobald das Feature `admin`
aktiv ist. Die Routen werden mit `axum::routing::get` gebaut, also beantwortet
axum `HEAD` automatisch aus dem `GET`-Handler; `OPTIONS` ist nicht verdrahtet. **Bulk-Create** gibt es gratis: `POST` ein JSON-
*Array*, und jedes Element wird der Reihe nach eingefügt, **in einer Transaktion**. Ein
fehlerhaftes Element lehnt die ganze Charge ab und **hinterlässt nichts** — gleich ob
die Validierung oder die Datenbank es abfängt.

> Die zweite Hälfte stimmte in älteren Versionen
> nicht. Die Validierung war atomar; die Schreibvorgänge waren je ein `INSERT` ohne
> Transaktion, sodass ein Unique- oder Fremdschlüsselverstoß bei Element 5 die Elemente
> 0–4 committete, `400 bulk entry 5` zurückgab und keine der erzeugten Zeilen nannte.
> Genau diese Verstöße kann die Validierung vorab nicht entscheiden.

Eine Charge fasst höchstens 1000 Zeilen (`max_bulk_create(n)`; mehr ist ein `413`),
und jede Zeile verbraucht eine `create`-Throttle-Einheit.

Bei einem `#[rustango(soft_delete)]`-Modell stempelt `DELETE` die Spalte, statt zu
löschen, und jede Action behandelt eine soft-gelöschte Zeile als verschwunden.

---

## Auswahl, welche Operationen exponiert werden

Für eine **schreibgeschützte** Ressource (nur list + retrieve) füge `read_only` hinzu:

```rust
#[viewset(model = Post, fields = "id, title", read_only)]    // macro
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only() // builder
```

Um einzelne Schreibaktionen wegzulassen, rufe `.without(..)` am Builder auf. Das
weggelassene Verb wird nicht eingebunden (es antwortet mit `405`) und fehlt im
OpenAPI-Dokument. `Update` deckt PUT und PATCH ab.

```rust
use rustango::api::viewset::WriteAction;

// alles außer DELETE
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).without(WriteAction::Destroy)
```

---

## `#[viewset(...)]`-Attributreferenz

| Schlüssel | Beispiel | Standard | Was er tut |
|---|---|---|---|
| `model` | `model = Post` | **erforderlich** | Das Model, auf dem die Ressource aufbaut. |
| `serializer` | `serializer = path::To::S` | keiner | Einen Serializer für typisierte **Ausgabe + Eingabe** verdrahten (siehe [oben](#die-serializer-ehe-eingabe--ausgabe)). |
| `fields` | `"id, title, body"` | **Pflicht** | Die einzigen Felder, die Antworten zeigen und Bodies schreiben dürfen; andere Schlüssel werden ignoriert. Ein Serializer schränkt sie ein. |
| `filter_fields` | `"author_id, status"` | keiner | Über `?field=value` filterbare Felder (+ Lookups). |
| `search_fields` | `"title, body"` | keiner | Felder, die die `?search=`-Box durchsucht (Groß-/Kleinschreibung-unabhängiges ODER). |
| `ordering` | `"-published_at, id"` | keiner | Standardsortierung (`-` = DESC). |
| `page_size` | `20` | 20 | Zeilen pro Seite (Client-`?page_size=` gedeckelt bei 100). |
| `read_only` | *(Flag)* | aus | Nur GET (list + retrieve) exponieren. |
| `allow_anonymous` | *(Flag)* | aus | Erklärt, dass Schreibaktionen ohne Codenamen offen sein sollen; ohne es (oder `read_only`) verweigern sie das Einhängen. |
| `accept_forms` | *(Flag)* | aus | Liest auch urlencoded-Bodies; ohne es nur JSON, alles andere ist ein `415`. |
| `permissions(...)` | `permissions(create = "posts.add")` | keiner | Berechtigungs-Codenamen pro Aktion; braucht `tenancy`. |

---

## Builder-Referenz

`ViewSet::for_model(SCHEMA, &["id", "title"])` nimmt die Feldliste: die einzigen
Felder, die Antworten zeigen und Bodies schreiben dürfen. Jede weitere Methode gibt `Self` zurück:

| Methode | Zweck |
|---|---|
| `serializer::<S>()` | Einen Serializer für typisierte Ausgabe + Eingabe verdrahten (tri-dialektfähig). |
| `list_serializer::<S>()` / `retrieve_serializer` / `create_serializer` / `update_serializer` | Ein anderer Serializer für diese Aktion ([Beispiel](#ein-serializer-pro-aktion)). |
| `select_related(&["author"])` | FK-Zeilen für `nested`- / `slug`-Felder joinen. |
| `prefetch_related(&["tags"])` / `prefetch_related_filtered("tags", qs)` | `many`-Felder laden, eine Abfrage pro Beziehung. |
| `filter_fields(&["…"])` | `?field=value`-Filterung aktivieren. |
| `search_fields(&["…"])` | `?search=` aktivieren. |
| `ordering(&[("field", desc)])` | Standardsortierreihenfolge. |
| `ordering_fields(&["…"])` | Festlegen, welche Felder `?ordering=` verwenden darf. |
| `page_size(n)` | Standard-Seitengröße (≤ 100). |
| `max_page_size(n)` | Hebt oder senkt das Client-Limit selbst (Default 100). |
| `envelope(Envelope::new("data").field("status", "success"))` | Legt jeden Erfolgs-Body in ein äußeres Objekt ([Beispiel](#die-json-form-behalten-die-deine-clients-kennen)). |
| `page_size_param("per_page")` | Benennt den Query-Schlüssel `?page_size=` um. |
| `unpaged(max_rows)` | Sendet alle Zeilen auf einmal, höchstens `max_rows`; mehr ist ein `400` ([Beispiel](#eine-kurze-liste-ohne-seiten)). |
| `max_offset(n)` | Tiefste Zeile für `?offset=` / `?page=`; darüber ein 400 (Default 10 000, `0` hebt es auf). |
| `count(false)` | Lässt das `COUNT(*)` weg; `count` ist dann `null`. |
| `max_bulk_create(n)` | Höchstzahl an Zeilen, die ein Bulk-Create tragen darf (Default 1000). |
| `pk_param(name)` | Benennt den Pfadparameter der Detail-Routen um (`pk_param_name()` liest ihn zurück). |
| `openapi_query(bool)` | Beschreibt die `QUERY`-Route im erzeugten OpenAPI-Dokument (braucht OpenAPI-3.2-Tooling). Standardmäßig aus; die Route wird in jedem Fall eingehängt. |
| `related_filter(fk_field, backend)` | Begrenzt, welche Zielzeilen ein FK im Body nennen darf; jede andere ist ein `422`. |
| `write_hooks(MyHooks)` / `hook_timeout(limit)` | Führt deinen Code rund um jedes Schreiben aus, in dessen Transaktion ([Beispiel](#eigenen-code-beim-speichern-ausführen-write_hooks)). |
| `lookup_field("slug")` | Nennt Zeilen in der URL über dieses eindeutige Feld ([Beispiel](#lookup_field-eine-schöne-url-statt-einer-nummer)). |
| `upsert_on_put()` | `PUT` auf einen fehlenden Schlüssel legt die Zeile an ([Beispiel](#upsert_on_put-put-legt-eine-fehlende-zeile-an)). |
| `singleton()` | Eine Zeile pro Aufrufer unter dem Präfix, gewählt von den Filter-Backends ([Beispiel](#singleton-eine-zeile-pro-nutzer-unter-fester-url)). |
| `read_only()` | Nur GET. |
| `allow_anonymous()` | Schreibzugriffe ohne Codenamen sind gewollt; ohne es verweigern sie das Einhängen. |
| `accept_forms()` | Liest auch urlencoded-Bodies (Standard: nur JSON, sonst `415`). |
| `strict_bodies(true)` | Ein Schreib-Body (JSON oder Formular) mit unbekanntem oder schreibgeschütztem Schlüssel auf oberster Ebene ist ein `400`, der jeden Schlüssel nennt (Standard: ignoriert). Schlüssel in einem JSON-Feld werden nicht geprüft. |
| `permissions(ViewSetPerms::default().with_list(…))` / `permissions_for_model::<T>()` | Codename-Gates pro Aktion; beide brauchen `tenancy`. |
| `cursor_pagination("id")` / `cursor_pagination_desc("id")` | Keyset-Paginierung (überspringt `COUNT(*)`). Jede total geordnete NOT-NULL-Spalte: Integer, Timestamp, Datum, UUID oder String. |
| `limit_offset_pagination()` | `?limit=&offset=`-Fensterung. |
| `pagination(PaginationStyle::…)` | Den Stil explizit setzen. |
| `filter_backend(closure)` | Eigene `WHERE`-Prädikate über `filter_fields` hinaus hinzufügen. |
| `throttle(…)` / `throttle_all(max, secs)` | Rate-Limits pro Aktion mit festem Zeitfenster; `QUERY` verbraucht das Budget der Liste. |
| `skip_object_permissions()` | Überspringt die Objekt-Berechtigungs-Hooks und Queryset-Scopes der App, für eine API, die ihre Zeilen selbst schützt. Die Hooks des Frameworks laufen weiter. |
| `view_hook_scan_cap(n)` | Höchstens so viele Zeilen liest eine Liste für den `"view"`-Hook (Standard 2 000, im Admin 10 000; höchstens 100 000); darüber ist eine Seiten- oder Offset-Liste ein `400` (Cursor-Listen funktionieren weiter). Ein Serializer-Feld `nested` / `many` / `slug` auf eine Tabelle mit `view`-Hook lässt das Einhängen paniken, außer mit `skip_object_permissions()`; Queryset-Scopes gelten für die verwandten Zeilen. |
| `router(prefix, pool)` | Tri-dialektfähig einbinden (PG / SQLite / MySQL). |
| `tenant_router(prefix)` | *(Mandantenfähigkeit)* mit Mandantenauflösung pro Anfrage einbinden. |

Mit `strict_bodies(true)` antwortet ein `POST {"title": "Hi", "titel": "x", "id": 9}`
(`id` ist schreibgeschützt):

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"],"id":["unknown or read-only field"]}}
```

Jeder betroffene Schlüssel bekommt dieselbe Meldung, sodass eine Ablehnung nicht
verrät, welche Spalten es gibt. Ein Schlüssel, den ein Codename sperrt, antwortet
weiter mit `403`. Es arbeitet auf jedem Backend und in beiden Tenant-Modi gleich.

---

## Filterung, Suche und Sortierung

Alles gesteuert über Query-Parameter am **Listen**-Endpunkt.

**Filterung** — jeder `filter_fields`-Eintrag akzeptiert `?field=value` (exakt) plus
Lookups über ein `__suffix`:

```
?status=published
?author_id__in=1,2,3
?published_at__gte=2026-01-01
?title__icontains=rust
?body__isnull=false
```

Unterstützte Lookups: `iexact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`,
`range` (`lo,hi`), `contains`, `icontains`, `startswith`, `istartswith`,
`endswith`, `iendswith`, `isnull` und die Datumsteile `year`, `month`, `day`,
`hour`, `minute`, `second`, `quarter`, `week`, `week_day`, `date`, optional
gefolgt von einem Vergleich (`created_at__date__gte=2026-01-01`). Kein Suffix = exakt.
Ein reines Datum auf einem Datetime-`__gte` / `__lte` deckt den ganzen UTC-Tag ab.

Ein leerer Wert ist kein Filter. Ein unbekannter Lookup oder ein Wert, der sich nicht parsen lässt, ist ein `400`, das den Parameter nennt; ist ein `filter_backend` registriert, bleibt ein unbekannter Lookup dem Backend überlassen. Die LIKE-Lookups brauchen ein String-Feld. Felder, die nicht in `filter_fields` stehen, werden ignoriert.

**JSON-Schlüsselpfade** — `filter_fields(&["data"])` öffnet keinen Schlüssel in `data`.
Liste jeden Pfad mit dem JSON-Typ, in den sein Wert geparst wird:

```rust
.filter_json_paths(&[("data__status", JsonAs::String), ("data__count", JsonAs::Number)])
```

`?data__status=open`, `?data__count__gt=5` und `?data__count__in=1,2` filtern dann
wie die [Schlüsselpfad-Lookups](orm.md#lookups-auf-schlüsselpfaden) des ORM. Nur der
gelistete Pfad plus ein Lookup passt; ein tieferer Schlüssel ist kein Filter. Ein
Wert, der sich nicht in den deklarierten Typ parsen lässt, ist ein `400`.

**Suche** — `?search=term` durchsucht `search_fields` mit einem Groß-/Kleinschreibung-unabhängigen ODER.

**Sortierung** — `?ordering=field,-other` (`-` = DESC). Jedes Feld, das die Antwort
zeigt (mit Serializer: die Felder, die er rendert), ist sortierbar, sofern du es nicht mit `.ordering_fields([...])` einschränkst. Ohne Parameter gilt der
`ordering`-Standard, sonst das `default_order` des Models; der Primärschlüssel entscheidet immer Gleichstände. Alle lassen sich kombinieren.

---

## Paginierung

> **Fallstrick — paginiere über eine deterministische Reihenfolge.** Seitenzahl- und
> Limit/Offset-Paginierung setzen eine stabile Sortierung voraus; das Sortieren über eine nicht-eindeutige Spalte
> (oder gar keine) lässt Zeilen zwischen den Seiten verrutschen — dupliziert oder übersprungen. Füge immer
> einen eindeutigen Tiebreaker hinzu, z. B. `ordering = "-published_at, id"`. (Beide führen zudem
> `COUNT(*)` pro Aufruf aus; Cursor-Paginierung überspringt das bei großen Tabellen.)

Drei Stile; Seitenzahl ist der Standard. Der Listen-Umschlag unterscheidet sich je Stil:

**Seitenzahl** (Standard) — `?page=2&page_size=20`:

```json
{ "count": 137, "page": 2, "page_size": 20, "last_page": 7, "results": [ … ] }
```

**Cursor** — `.cursor_pagination("id")` (oder `_desc`); überspringt `COUNT(*)`, ideal
für sehr große Tabellen. `?cursor=<token>&page_size=20`:

```json
{ "page_size": 20, "next": "<opaque-cursor-or-null>", "results": [ … ] }
```

**Limit/Offset** — `.limit_offset_pagination()`. `?limit=20&offset=40`:

```json
{ "count": 137, "limit": 20, "offset": 40, "results": [ … ] }
```

`page_size` / `limit` werden auf `max_page_size` begrenzt (Default 100).

### Die JSON-Form behalten, die deine Clients kennen

Clients einer älteren API erwarten vielleicht jede Antwort im selben äußeren
Objekt, einem **Envelope** (Umschlag): Der Brief sind deine Daten, der Umschlag
ist die Hülle für den Transport. Vielleicht heißt bei ihnen auch die Seitengröße
anders. Beides ist eine Zeile:

```rust
use rustango::api::viewset::{Envelope, ViewSet};

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .envelope(Envelope::new("data").field("status", "success"))
    .page_size_param("per_page")
    .read_only()
    .router("/api/posts", pool.clone())
```

```text
GET /api/posts/1
{ "data": { "id": 1, "title": "Hi" }, "status": "success" }

GET /api/posts?page=2&per_page=10
{ "data": { "count": 137, "page": 2, "page_size": 10, "last_page": 14, "results": [ … ] }, "status": "success" }
```

- Der Umschlag liegt um jeden Erfolg: Liste, Detail, Anlegen (eins oder viele),
  Ändern und `QUERY`. Ein Fehler steckt nie darin (Fehler änderst du mit
  [`ErrorFormat`](api-conventions.md)), und ein Löschen antwortet weiter mit einem
  leeren `204`.
- `field(name, value)` fügt einen festen Wert hinzu, damit das
  [OpenAPI](openapi.md)-Dokument dasselbe Objekt beschreiben kann.
- `page_size_param` benennt nur den Query-Schlüssel um. Das alte `?page_size=`
  bewirkt dann nichts, und der Schlüssel `page_size` in der Antwort behält seinen
  Namen. `max_page_size` begrenzt weiterhin. `"limit"` geht auch.
- Ein Name, der schon etwas anderes bedeutet (`page`, `cursor`, `offset`,
  `ordering`, `search` oder einer deiner Filter), bricht beim Start mit einem
  Panic ab.

Baust du die Links zur nächsten und vorigen Seite selbst? Gib ihnen denselben Namen:

```rust
use rustango::api::pagination::page_number_links;

let links = page_number_links("/api/posts", 2, 10, 137).page_size_param("per_page");
// links.next == Some("/api/posts?page=3&per_page=10")
```

### Eine kurze Liste ohne Seiten

Manche Tabellen sind kurz und bleiben kurz: Länder, Währungen, Einstellungen. Ein
Client will sie auf einmal. `unpaged(max_rows)` sendet alle Zeilen:

```rust
ViewSet::for_model(Country::SCHEMA, &["id", "name"])
    .read_only()
    .unpaged(300)
    .router("/api/countries", pool.clone())
```

```text
GET /api/countries
{ "count": 249, "results": [ … ] }
```

- `max_rows` ist eine Sicherheitsgrenze von 1 bis 10 000. Passen mehr Zeilen, kommt ein
  `400`, der das sagt. Du bekommst nie ohne Warnung eine unvollständige Liste.
- Filter, `?search=` und `?ordering=` gehen; `?page=` und `?page_size=` tun nichts.
- `count` ist die Zahl der gesendeten Zeilen, also keine zusätzliche `COUNT(*)`-Abfrage.
- Mit Cursor- oder Limit/Offset-Paginierung gibt es beim Start einen Panic: Wähle eines.

### Seiten von Hand blättern

Ein handgeschriebener Endpunkt oder eine HTML-Liste kann dieselben Helfer nutzen wie das ViewSet. `Paginator` kennt nur Zahlen, nie Zeilen: Du gibst ihm die Zeilenzahl und die Seitengröße und führst die Abfrage selbst mit dem `limit` und `offset` aus, die er berechnet. Eine zu kleine oder zu große Seitenzahl wird begrenzt, ein schlechtes `?page=` gibt also nie einen Fehler.

```rust
use rustango::api::pagination::{LinkHeaderBuilder, PageInfo, Paginator};

let paginator = Paginator::new(137, 20);             // 137 rows, 20 per page: 7 pages
let page = paginator.get_page(2);
let (limit, offset) = (page.limit(), page.offset()); // 20 and 20

// A `Link` header with first, prev, next and last, ready for an API response.
let link = LinkHeaderBuilder::new("/api/posts")
    .with_page_info(PageInfo::new(2, 7))
    .build();
```

Für eine HTML-Seitenleiste liefert `paginator.get_elided_page_range(page.number, 3, 2)` die Marken für `1 2 … 11 12 13 … 49 50`. Für eine sehr große Tabelle blättert `CursorPaginator` nach einem Schlüssel statt nach einem Offset; das `WHERE` schreibst du selbst.

---

## Validierung

Mit einem **verdrahteten Serializer** führt der Create-/Update-Pfad die Validatoren des Serializers
aus und gibt feldgeschlüsselte `422`er zurück — der empfohlene Weg zu validieren (siehe
[die Ehe](#die-serializer-ehe-eingabe--ausgabe) und die
[Serializer-Anleitung](serializers.md#validierung)). Drei Schichten laufen:

- **Deklarative Constraints** — `max_length` / `min_length` / `min` / `max`, und
  standardmäßig **erbt** das Feld das `max_length` / `min` / `max` /
  `choices` **des Models**. So wird eine `#[rustango(max_length = 200)]`-Spalte an der
  API längengeprüft, ohne zusätzliche Konfiguration, wodurch
  potenzielle `500`er aus DB-Constraints in freundliche `422`er mit `details` verwandelt werden wie
  `{"title":["Ensure this value has at most 200 characters."]}`.
- **Pro-Feld-** `validate = "fn"` und ein **feldübergreifender** `validate`-Hook — deine
  eigenen Regeln (Formate, feldübergreifend, Geschäftslogik).

Unabhängig von einem Serializer erzwingt der Schreibpfad immer das **Schema**:

- **Typen werden konvertiert und geprüft** — ein ungültiger `i64`- / `DateTime`- / `Uuid`- / `bool`-
  Wert ergibt einen `400`, der das Feld nennt.
- **JSON-Typen müssen zum Feld passen** — eine JSON-Zahl, ein Bool, ein Array oder
  ein Objekt wird nie als Text gelesen: `true` oder `5` auf einem String-Feld oder `1`
  auf einem Bool ist ein `400`. Arrays und Objekte passen nur zu JSON-, Array-, Range-,
  hstore-, Vektor- und Geometrie-Feldern. JSON-Strings werden wie bisher gelesen
  (`"5"` füllt ein Integer-Feld).
- **Erforderlich / NOT NULL** — ein fehlendes nicht-nullbares Feld (oder ein leerer String für einen
  nicht-nullbaren `String`) ergibt einen `400`; nullbare Felder akzeptieren leer → `NULL`.
  In einem JSON-Body ist nur `null` gleich `NULL`: `""` auf einem nullbaren `String` bleibt `""`.
- **Zahlen** — NaN und Unendlich ergeben einen `400`; eine als JSON-Zahl gesendete
  Dezimalzahl behält alle Ziffern.
- **Datenbank-Constraints** — ein doppelter Schlüssel ist ein `409` (`conflict`); Fremdschlüssel
  und Check-Constraints tauchen als `400` beim INSERT/UPDATE auf.

Also bekommst du selbst ohne Serializer Typ- + Erforderlich- + DB-Constraint-Validierung;
verdrahte einen Serializer, um deklarative Längen-/Bereichs-/Auswahl-Prüfungen (automatisch geerbt)
plus deine eigenen Pro-Feld- und feldübergreifenden Regeln zu erhalten.

### Formen der Fehlerantwort

Jeder ViewSet-Fehler ist ein [`ApiError`](api-conventions.md)-Body, dieselbe Form,
die deine eigenen Handler senden:

```json
{"error": "<machine code>", "message": "<sentence>", "status": 400}
```

- `error` ist ein stabiler Code (`bad_request`, `unauthorized`, `not_found`,
  `validation_failed`, `rate_limited`, `internal_error`, …). Verzweige darüber.
- Serializer-Validierung ist ein `422` `validation_failed`, mit der Feld-Map in
  `details`:
  `{"title": ["Ensure this value has at most 200 characters."], "non_field_errors": [ … ]}`.
  Die oben genannten `400`er aus Typkonvertierung und Pflichtfeldern sind
  `bad_request` mit dem Grund in `message`; ein `400` aus einem
  Datenbank-Constraint hält den Treibertext zurück.
- Ein `5xx` trägt nie die Ursache, außer `RUSTANGO_DISCLOSE_ERRORS` ist gesetzt.
  Sie wird geloggt; `message` ist generisch.

**Eine andere Form für Fehler.** Alte Clients erwarten vielleicht ihren eigenen
Fehler-Body. Gib dem Router ein Fehlerformat, eine kleine Funktion, die den Body
schreibt:

```rust
use axum::response::{IntoResponse, Response};
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorContext, ErrorFormat, ErrorFormatRouterExt, ErrorRenderer};

struct OldShape;

impl ErrorRenderer for OldShape {
    fn render(&self, err: &ApiError, _: &ErrorContext<'_>) -> Response {
        axum::Json(serde_json::json!({
            "ok": false, "reason": err.message(), "fields": err.details(),
        }))
        .into_response()
    }
}

let app = posts.router("/api/posts", pool.clone()).error_format(ErrorFormat::custom(OldShape));
```

```text
POST /api/posts {"title": "ab"}
422 { "ok": false, "reason": "invalid input", "fields": { "title": ["…"] } }
```

Sie schreibt jede Ablehnung: einen falschen Body, eine fehlende Berechtigung, einen
`404`. Der Status und Header wie `Retry-After` bleiben. Siehe
[Fehlerformate](api-conventions.md).

---

## Berechtigungen und Drosselung

> **Lesen ist standardmäßig öffentlich, Schreiben nicht.** Ein ViewSet ohne
> Codenamen liefert List und Retrieve an jeden und verweigert das Einhängen,
> solange Create, Update oder Destroy keine haben, außer mit `read_only` oder `allow_anonymous`.

**Berechtigungen** sichern jede Aktion über Codenamen (ODER innerhalb einer Aktion):

```rust
use rustango::api::viewset::{ViewSet, ViewSetPerms};

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .permissions(ViewSetPerms::default()
        .with_list(vec!["posts.view".into()])
        .with_retrieve(vec!["posts.view".into()])
        .with_create(vec!["posts.add".into()])
        .with_update(vec!["posts.change".into()])
        .with_destroy(vec!["posts.delete".into()]))
    .tenant_router("/api/posts");
```

Jede Aktion nimmt auch eine Any-of-Liste, `with_list_any(…)` … `with_destroy_any(…)`:
der Benutzer braucht dann zusätzlich einen dieser Codenamen, etwa `posts.view` oder
`posts.change`. Eine Anfrage liest die Codenamen des Benutzers einmal, egal wie viele
Prüfungen sie ausführt.

Dieselben Regeln schützen eine normale Route: `.require_perm("posts.view")`,
`.require_any_perm(&["posts.view", "posts.change"])` oder
`.require_all_perm(&[…])`, innerhalb von `require_auth`. Ein Handler oder eine
eigene Aktion liest die Codenamen des Aufrufers mit dem Extraktor `CallerPerms`,
der den Lesevorgang der Anfrage wiederverwendet:

```rust
use rustango::auth::permissions::CallerPerms;

async fn export(perms: CallerPerms) -> StatusCode {
    if !perms.has_any(&["posts.view", "posts.export"]) {
        return StatusCode::FORBIDDEN;
    }
    StatusCode::OK
}
```

`require_perm` nimmt dieselben Regeln wie die Decorators: einen Codenamen,
einen `String`, ein Array (alle davon) oder eine `PermRule`. `CallerPerms` liest
den Benutzer der Auth-Schicht, sonst den der Mandanten-Session, und funktioniert
daher auch hinter den Decorator-Gates.

An `tenant_router` muss der Benutzer zum gerouteten Tenant gehören. An einem
`.router(prefix, pool)` mit festem Pool zählt nur ein Benutzer aus deiner eigenen
Single-Database-Auth-Schicht; der Benutzer eines Tenants (`require_auth`, eine
Session) bekommt `403`. Unter Tenancy hänge gesicherte ViewSets mit `tenant_router` ein.

Eine leere Aktionsliste = keine Prüfung. Die Durchsetzung liest einen authentifizierten Benutzer aus
der Anfrage (die `tenancy`-Auth-Integration); Superuser umgehen sie, ein fehlender Benutzer
wird abgelehnt. `.permissions_for_model::<Post>()` füllt automatisch die Standard-
Codenamen `<table>.view` / `.add` / `.change` / `.delete` (`posts.view`, … für die
Tabelle `posts`). Codenamen brauchen die `tenancy`-Feature: Ohne sie verweigert
ein ViewSet, das welche setzt, das Mounten mit einem Panic, der die Lösung nennt.
In einer Single-Database-App setze deine eigene Auth-Schicht davor und nutze
`allow_anonymous` oder `read_only`. [Erste Schritte, Schritt 14](getting-started.md#schritt-14-registrierung-login-und-jwt-authentifizierung) zeigt
eine solche Schicht vollständig: Lesen öffentlich, Schreiben mit Bearer-Token.

**Objekt-Berechtigungen.** Ein ViewSet führt dieselben Hooks wie der Admin aus
(`register_object_permission!`, `register_queryset_scope!`): `add` beim Create
(ein Bulk-Create ganz oder gar nicht, `403` mit `{"details": {"index": i}}`);
`view` bei Retrieve, Update und Delete (verborgen ist `404`), dann `change` bzw.
`delete` (`403`, auch beim Soft Delete); `view` in Listen (verborgene Zeilen
fehlen in Seite und `count`, ab `view_hook_scan_cap` ist eine Seiten- oder
Offset-Liste ein `400`: Queryset-Scope ergänzen oder Cursor-Paginierung nutzen). Queryset-Scopes schränken jedes Lesen und Schreiben ein; ein Schreiben, dessen Zeile sie verließe, ist ein `403`, ebenso ein Create oder Update, das der `view`-Hook verbergen würde. Hooks lesen die Zeile gesperrt in der Schreib-Transaktion; ein Credential eines anderen Mandanten ist ein `403`.
`change` prüft nur die gespeicherte Zeile. `auth::object_permissions::Actor::of(&parts)`
sagt einem Hook, wer fragt: ein Tenant-Benutzer (`TenantUser`: eine Tenant-Admin-Session
oder ein Benutzer-Token), eine Session des reinen Admins (`AdminUser`, ihre ID eine
Zeile von `rustango_admin_users`), ein Operator, ein Agent oder niemand. Ein Hook,
der auf `Actor` matcht, braucht einen `AdminUser`-Arm. Ein Agent-Token ist nie Superuser.
`rustango_api_keys`, `rustango_agents`, `rustango_agent_grants`, `rustango_operators`,
`rustango_admin_users`, die Rechte-Tabellen
(`rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`)
und die SSO-Tabellen lehnen
`ViewSet::for_model` und die fünf Template-Views ab.

**Drosselung** wendet Limits pro Client mit festem Zeitfenster an, pro Aktion:

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .throttle_all(60, 60)              // 60 requests / 60s per client, every action
    .router("/api/posts", pool);
```

Über dem Limit → `429 Too Many Requests` + `Retry-After`. Die Zähler sind pro Prozess;
der Client-Schlüssel ist die vertrauenswürdige Client-IP (`TrustedRealIp`, sonst der Socket; siehe [security.md](security.md)).

---

## Eigenen Code beim Speichern ausführen: `write_hooks`

Ein **Hook** ist eine Funktion von dir, die das Framework zu einem festen Zeitpunkt
aufruft. Denk an ein Paket: Du darfst hineinschauen, bevor es zugeht, und danach ein
Etikett aufkleben. Schreib nur die Zeitpunkte, die du brauchst; die anderen tun nichts.

```rust
use rustango::api::viewset::{HookError, ViewSet, WriteCtx, WriteHooks};
use rustango::core::Column as _;
use rustango::http::api_errors::ApiError;

struct PostHooks { mailer: Mailer }

impl WriteHooks for PostHooks {
    type Model = Post;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        if ctx.old().is_some_and(|post| post.locked) {
            return Err(ApiError::conflict("this post is locked").into());
        }
        if let Some(title) = ctx.get(Post::title)? {
            ctx.set(Post::slug, slugify(&title))?;
        }
        Ok(())
    }

    async fn after_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        Event { id: Auto::Unset, name: "saved".into() }.insert_tx(ctx.tx()).await?;
        let mailer = self.mailer.clone();
        ctx.after_commit(async move { mailer.send_news().await });
        Ok(())
    }
}

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .write_hooks(PostHooks { mailer })
    .tenant_router("/api/posts");
```

```text
PATCH /api/posts/1 {"title": "New"}
409 { "error": "conflict", "message": "this post is locked", "status": 409 }
```

| Methode | Wann |
|---|---|
| `before_save` | der Body hat alle Prüfungen bestanden, noch ist nichts geschrieben |
| `after_save` | die Zeile ist geschrieben, aber noch nicht committet |
| `before_delete` / `after_delete` | rund um ein Löschen oder Soft-Delete |

Alles läuft in einer **Transaktion**: Entweder wird alles gespeichert oder nichts. Gibt ein
Hook einen Fehler zurück, ist die Zeile wieder wie vorher.

| An `ctx` | Liefert |
|---|---|
| `old()` | die gespeicherte Zeile vor diesem Schreiben, gesperrt; `None` beim Anlegen |
| `get(Post::title)?` | den Wert, den dieses Schreiben speichert; `None`, wenn es die Spalte nicht anfasst |
| `set(Post::slug, "hi")?` | speichert einen anderen Wert, auch in einer Spalte, die die API verbirgt; nur in `before_save` |
| `tx()` | die Transaktion, für deine eigenen Abfragen |
| `key()` | den Primärschlüssel; beim Anlegen `None`, bis die Zeile geschrieben ist |
| `parts()`, `user_id()`, `is_superuser()` | die Anfrage und den angemeldeten Benutzer |
| `after_commit(work)` | Arbeit für danach, wenn die Zeile wirklich gespeichert ist, etwa eine Mail |

Gut zu wissen:

- **Was du setzt, wird noch einmal geprüft**: die Regeln des Feldes und ob der Aufrufer
  diesen Fremdschlüssel verknüpfen darf. Vor dem Commit muss die Zeile für den Aufrufer
  noch erreichbar sein, sonst ist die Antwort ein `403`.
- `set` verweigert eine Spalte, die ein Filter-Backend setzt, die ein Geheimnis enthält, die
  nur ein Superuser ändern darf, die Soft-Delete-Spalte, eine generierte Spalte und den
  Schlüssel einer gespeicherten Zeile. Das ist ein Fehler im Hook, also ein geloggter `500`.
- Ein `ApiError` wird so gesendet, wie er ist. Eine fehlgeschlagene Abfrage ist ein `500`.
  Stoppt die Datenbank zwei Schreibvorgänge, die aufeinander warten (ein **Deadlock**), läuft
  das ganze Schreiben noch einmal, samt Hooks; ein anderer verlorener Konflikt ist ein `503`.
- Ein Hook läuft auch, wenn ein `PATCH` nichts ändert. Ein Bulk-Create führt erst alle
  `before_save` aus, schreibt dann die Zeilen und führt dann alle `after_save` aus.
- `after_commit`-Arbeit entfällt, wenn das Schreiben scheitert. Die Antwort wartet auf sie,
  und ein Fehler darin wird nur geloggt. In einem offenen `atomic`-Block wartet sie auf ihn.
- **Nimm `ctx.tx()`, keinen Pool**, und mach im Hook keinen langsamen Netzwerkaufruf: Andere
  Anfragen warten auf die Zeile, die du hältst. Alle Hooks eines Schreibens haben zusammen
  10 Sekunden, dann ist die Antwort ein `503`. Ändere das mit
  `.hook_timeout(Duration::from_secs(3))`.
- Model-Signale (`post_save` und die anderen) feuern bei ViewSet-Schreibvorgängen nicht; nimm
  einen Hook.
- Mit Hooks eines anderen Models gibt es beim Start einen Panic.
- `#[derive(ViewSet)]` hat keine Hooks; nimm den Builder.

---

## Eine Zeile über ein anderes Feld finden, per PUT anlegen, eine Zeile pro Nutzer

### `lookup_field`: eine schöne URL statt einer Nummer

Normalerweise nennt die URL eine Zeile über ihren Primärschlüssel: `/api/pages/42`. Ein
**Lookup-Feld** ist eine andere Spalte, die die Zeile nennt, zum Beispiel ein Slug (ein
kurzer Name, der gut in eine URL passt):

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .tenant_router("/api/pages");
```

```text
GET /api/pages/hello-world      200 {"id": 42, "slug": "hello-world", "title": "Hello"}
GET /api/pages/Hello-World      404
POST /api/pages {"slug": "news", "title": "News"}
201  Location: /api/pages/news
```

- Das Feld muss eindeutig sein, nicht null, eine Ganzzahl, ein Text oder eine UUID, und
  in den Feldern stehen, die die Antworten zeigen. Sonst bricht der Router beim Start ab
  und sagt, warum.
- Der Vergleich ist auf jeder Datenbank genau: `Hello` findet `hello` nicht. (MySQL
  ignoriert sonst oft Groß- und Kleinschreibung; hier nicht.) Auf MySQL stoßen zwei Slugs,
  die sich nur darin unterscheiden, beim Speichern trotzdem zusammen: ein `409`.
- Nach dem Nachschlagen läuft die Anfrage mit dem Primärschlüssel weiter, also gelten
  alle anderen Regeln wie vorher.

### `upsert_on_put`: PUT legt eine fehlende Zeile an

Ein **Upsert** heißt „aktualisieren, oder einfügen, wenn sie fehlt“. Mit
`upsert_on_put()` legt ein `PUT` auf einen Schlüssel ohne Zeile sie an, unter diesem Schlüssel:

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .upsert_on_put()
    .tenant_router("/api/pages");
```

```text
PUT /api/pages/about {"title": "About us"}     201  Location: /api/pages/about
PUT /api/pages/about {"title": "About"}        200  (die Zeile gibt es jetzt: ersetzt)
```

- Zum Anlegen braucht der Aufrufer den **Create**-Codenamen, zum Ersetzen den
  **Update**-Codenamen. Wer nur einen hat, bekommt im anderen Fall `404` oder `403`.
- Das Anlegen folgt den Regeln von Create: seine schreibbaren Felder, die festen Werte
  der Filter-Backends, seine `add`-Hooks und seine Drosselung.
- Nennt der Body einen anderen Schlüssel als die URL, ist die Antwort `400`. Ein JSON-Body
  darf den Schlüssel weglassen: er kommt aus der URL.
- Den Schlüssel muss der Client wählen: ein Lookup-Feld, oder ein Primärschlüssel, den
  die Datenbank nicht durchnummeriert. Mit einem Auto-Schlüssel bricht der Router beim Start ab.
- Zwei `PUT`s für denselben neuen Schlüssel gleichzeitig: einer legt die Zeile an, der
  andere ersetzt sie. In deinem eigenen offenen `atomic`-Block kann der zweite `409` oder `503` bekommen.
- Wer anlegen darf, kann erfahren, dass ein Schlüssel vergeben ist, auch an eine Zeile,
  die er nicht sieht: er bekommt dort `404` statt einer neuen Zeile. Jedes eindeutige
  Feld verrät so viel.

### `singleton`: eine Zeile pro Nutzer, unter fester URL

Manche Daten haben eine Zeile pro Nutzer, etwa Einstellungen. Eine **Singleton**-Route
liefert diese Zeile direkt unter dem Präfix, ohne Schlüssel in der URL. Dein
Filter-Backend wählt die Zeile:

```rust
ViewSet::for_model(Settings::SCHEMA, &["theme", "language"])
    .filter_backend(OwnedBy::new("user_id"))
    .singleton()
    .upsert_on_put()
    .tenant_router("/api/me/settings");
```

```text
GET   /api/me/settings                      404   (noch nichts gespeichert)
PUT   /api/me/settings {"theme": "dark"}    201
PATCH /api/me/settings {"language": "fr"}  200
GET   /api/me/settings                      200 {"theme": "dark", "language": "fr"}
```

- Es gibt nur `GET`, `PUT` und `PATCH`: keine Liste, kein `POST`, kein `DELETE`.
- Es braucht mindestens ein Filter-Backend, sonst bricht der Router beim Start ab.
- Mit `upsert_on_put()` legt ein `PUT` die Zeile an. Ein Filter-Backend muss dann ein
  **eindeutiges** Feld fest setzen (hier `user_id`), damit zwei erste Anfragen keine zwei
  Zeilen anlegen. Ohne so einen Wert ist das Anlegen ein protokollierter `500`.
- Findet der Filter trotzdem zwei Zeilen, ist die Antwort ein protokollierter `500`:
  korrigiere das Backend.

`#[derive(ViewSet)]` kennt keins der drei; nimm den Builder. Sie verhalten sich auf
PostgreSQL, MySQL und SQLite gleich, mit `router` und `tenant_router`.

---

## Eigene Aktionen jenseits von CRUD

Es gibt kein Attribut, um weitere Routen an ein ViewSet zu hängen — es ist strikt auf die sechs CRUD-
Routen beschränkt. Für zusätzliche Endpunkte binde deine eigenen Handler neben dem ViewSet ein:

```rust
use axum::{Router, routing::{get, post}};

let api = Router::new()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).router("/api/posts", pool.clone()))
    .route("/api/posts/stats", get(post_stats))
    .route("/api/posts/bulk_archive", post(bulk_archive));
```

Für zusätzliche `WHERE`-Logik trägt `.filter_backend(…)` Prädikate ohne eine
separate Route bei.

### Zeilen auf den authentifizierten Principal beschränken

Ein Backend läuft bei **jeder** Aktion — `list`, `retrieve`, `update`, `destroy` —
es engt also das Basis-Queryset für alle Routen ein. Eine vom Backend ausgeschlossene Zeile ergibt einen
**404** auf den Item-Routen, keinen 403: Ein 403 würde bestätigen, dass die ID existiert.

Die Identität muss aus der Credential kommen, niemals aus dem Query-String. Ein
`?owner_id=`-Filter ist kein Scope — er ist ein Parameter, den der Aufrufer wählt.

Ein Scope schränkt nur das Lesen ein. Ein Backend, dem eine Spalte gehört, implementiert
auch `write_pins`: Create speichert den Besitzer, Update kann ihn nicht ändern, und
`WritePin::Deny` lehnt den Schreibzugriff mit 403 ab.

Auch die statischen globalen Scopes eines Modells begrenzen, was gelesen wird, nicht was
geschrieben wird: Create oder Update darf den Scope verlassen (201 nur mit dem Schlüssel oder 204).
Für eine Sicherheitsgrenze nimm ein Filter-Backend mit `write_pins`.

Ein Schreibvorgang gibt seine volle Zeile nur an einen Aufrufer mit der
Berechtigung `retrieve` zurück; andere bekommen nur `{"<pk>": …}` (eine pro
Bulk-Zeile). Ein einzelnes Create sendet außerdem einen `Location`-Header, der
auf die Detail-Route zeigt.

Ein FK, den ein Body setzt, muss eine Zeile nennen, die die globalen Scopes des
Ziels zeigen; ein Update darf den Wert erneut senden, den die Zeile bereits hat.
Um ihn weiter einzugrenzen, ergänze ein Backend für dieses Feld; es läuft gegen
das Zielmodell, und jede andere Zeile ist ein 422:

```rust
ViewSet::for_model(Comment::SCHEMA, &["id", "body", "post_id"])
    .related_filter("post_id", OwnedBy::column("author_id"))
```

#### `OwnedBy` — das mitgelieferte Backend

Die meisten besitzgebundenen Ressourcen brauchen genau eine Regel: *Zeilen, deren Besitzspalte der
Aufrufer ist*. Benenne die Spalte und binde es ein.

```rust
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
use rustango::api::viewset::{OwnedBy, ViewSet};

let auth = JwtAuth::new(Config::default()); // einer, der auch `auth.router()` bedient
ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnedBy::column("member_id"))
    .tenant_router("/api/notes")
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

Jede Spalte funktioniert — `owner_id`, `member_id`, `author_id` — weil das Backend
den Namen entgegennimmt, statt eine Konvention anzunehmen. Es scheitert geschlossen bei den beiden
Arten, wie es falsch sein kann: Eine unauthentifizierte Anfrage und eine Spalte, die das Model nicht
hat, treffen beide auf **nichts**, sodass ein Tippfehler beim Einbinden nicht zu „keine
Prädikate, gib die Tabelle zurück" werden kann.

`OwnedBy` pinnt seine Spalte beim Schreiben: Create speichert den Aufrufer, egal was im
Body steht, Update verschiebt die Zeile nie, und ein Schreibzugriff ohne Principal ist 403.

Superuser sind standardmäßig nicht besonders; `.superuser_sees_all()` schaltet das frei, denn
„Admins sehen alles" ist eine Produktentscheidung, keine des Frameworks.

#### Nach einem handelnden Subjekt eingrenzen

Manche Apps melden ein Konto an, das für eine andere Zeile handelt: Mitarbeiter am
Datensatz eines Kunden, ein Portal-Nutzer, der an eine Person gebunden ist.
`OwnedBy::subject(kind, column)` grenzt auf dieses Subjekt statt auf den Nutzer ein,
bei denselben Aktionen und mit demselben Schreib-Pin.

```rust
use rustango::auth::{ActingSubject, Principal, SubjectResolver};
use rustango::tenancy::middleware::RouterAuthExt as _;

struct PortalCustomer;

impl SubjectResolver for PortalCustomer {
    async fn resolve(&self, p: &Principal, parts: &mut Parts) -> Option<ActingSubject> {
        let id = customer_of(p.user_id(), parts).await?; // Ihre verifizierte Abfrage
        Some(ActingSubject::new("customer", id))
    }
}

ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id", "total"])
    .filter_backend(OwnedBy::subject("customer", "customer_id"))
    .tenant_router("/api/invoices")
    .resolve_subject(PortalCustomer) // innerhalb der Auth-Schicht
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

Das Subjekt kommt nur aus Ihrem `SubjectResolver`, eingebunden mit
`resolve_subject` innerhalb der Auth-Schicht. Er läuft einmal pro angemeldeter
Anfrage; ein Header, ein Body-Feld oder ein von anderem Code eingefügtes
`ActingSubject` wird nie gelesen. Kein Subjekt, oder eines anderer Art, scheitert
geschlossen wie ein fehlender Principal: eine leere Liste, 404 auf Einträgen und 403
beim Schreiben. Für einen `register_queryset_scope!`-Hook liefert
`ActingSubject::scope(parts, "customer", "customer_id")` denselben Filter.

#### Woher die Identität kommt

[`Principal`] ist der eine Identitätstyp, aufgelöst aus dem, was die Anfrage
verifiziert hat — ein expliziter `Principal`, ein von einer Session- oder Bearer-Middleware hinterlassener
`AuthenticatedUser` oder ein MCP-Agent-Token (der als der Benutzer agiert, der ihn ausgestellt hat).
Er authentifiziert selbst nichts; er liest nur, was eine verifizierende Middleware
bereits nachgewiesen hat, sodass niemand einen einfügen darf, ohne zuerst eine Credential zu prüfen.

`require_bearer` ist diese Middleware für eine JSON-API: Sie verifiziert das Access-Token
gegen den aufgelösten Mandanten, liest die Benutzerzeile erneut (ein deaktiviertes Konto hört
bei der nächsten Anfrage auf zu funktionieren, nicht erst wenn das Token abläuft), und fügt sowohl
`AuthenticatedUser` als auch `Principal` ein. Verwende sie überall als Extraktor:

```rust
use rustango::auth::{OptionalPrincipal, Principal};

async fn mine(principal: Principal) -> String {          // 401 when absent
    format!("user {}", principal.user_id())
}

async fn home(OptionalPrincipal(who): OptionalPrincipal) -> String {
    who.map_or("anonymous".into(), |p| format!("user {}", p.user_id()))
}
```

#### Ein eigenes Backend schreiben

Wenn Besitz keine einzelne Spalte ist — ein geteiltes Team, eine soft-gelöschte Zeile, ein
Zeitfenster von Daten — implementiere das Trait und überschreibe `filter_with`, das
die Anfrage-`Parts` erhält:

```rust
use std::collections::HashMap;

use axum::http::request::Parts;
use rustango::core::{Filter, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::auth::Principal;
use rustango::api::viewset::{match_nothing, ViewSetFilter};

struct OwnerFilter;

impl ViewSetFilter for OwnerFilter {
    // No principal in hand — fail closed. `vec![]` here would be *no filter*,
    // not a filter matching nothing, and would widen the query to every row.
    fn filter(&self, _p: &HashMap<String, String>, schema: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![match_nothing(schema)]
    }

    fn filter_with(
        &self,
        parts: &Parts,
        _p: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        let Some(principal) = Principal::from_parts(parts) else {
            return vec![match_nothing(schema)];
        };
        vec![WhereExpr::Predicate(Filter::new(
            schema.field("owner_id").expect("owner_id").column,
            Op::Eq,
            SqlValue::from(principal.user_id()),
        ))]
    }
}

ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnerFilter)
    .tenant_router("/api/notes")
```

`filter_with` fällt standardmäßig auf `filter` zurück, sodass ein Backend, das die Anfrage nicht braucht
— einschließlich der schlichten Closure-Form — nur `filter` wie zuvor implementiert.

`match_nothing` ist der Fail-closed-Zweig, und es lohnt sich, ihn zu verwenden
statt selbst zu bauen: er liefert `col IS NULL AND col IS NOT NULL`, einen
Widerspruch, der keine Parameter bindet und auf jedem Backend gleich lautet.
Exportiert ist er überhaupt deshalb, weil der naheliegende Ersatz ein leerer
`Vec` ist — und in einer Filter-API bedeutet `vec![]` *kein Filter*, also das
Gegenteil dessen, wofür der Zweig da ist.

---

## Einbinden

Setze den Router des ViewSets in deine App ein. Single-Tenant, statischer Pool:

```rust
let api = urls::api()
    .merge(PostViewSet::router("/api/posts", pool.clone()))                          // macro
    .merge(ViewSet::for_model(Author::SCHEMA, &["id", "name"]).router("/api/authors", pool.clone())); // builder
```

Multi-Tenant (kein Pool erfasst — jede Anfrage löst ihre Mandantenverbindung auf):

```rust
let api = urls::api()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).tenant_router("/api/posts"));
```

`make:api_routes <app>` generiert eine `api()` pro App, die diese
`.merge(...)`-Zeilen sammelt. Sie nimmt den Pool, also binde sie in `main.rs` mit
`.nest_with("/api", |pool| myapp::<app>::api_routes::api(pool))` ein; die
`--tenant`-Variante nimmt keinen und wird in `urls.rs` gemergt.

---

## Backend-Unterstützung

- **Builder + `router` / `tenant_router`** ist **tri-dialektfähig** — PostgreSQL,
  SQLite und MySQL — und ist der empfohlene Weg.
- **Das `router(prefix, pool)` des Derive-Makros** nimmt `impl Into<rustango::sql::Pool>` — einen `PgPool`, `MySqlPool`, `SqlitePool` oder das `Pool`-Enum. Es ist nicht Postgres-only.
- **Serializer-Eingabe + -Ausgabe** funktioniert auf **allen drei Backends** (das
  Rendern pro Zeile ist tri-dialektfähig).
- Filterung, Suche, Sortierung, die drei Paginierungsmodi, Berechtigungen,
  Drosselung und Bulk-Create funktionieren alle über die unterstützten Backends hinweg auf dem
  Builder-Pfad.

---

## Probier es aus

Der obige End-to-End-Ablauf spiegelt das kompilierbare `getting_started_blog`-Beispiel
(Schritte 12–13 der [Erste-Schritte-Anleitung](getting-started.md)). Die
eigenen Live-Tests des Frameworks unter `crates/rustango/tests/viewset_*.rs` sind die
vollständigste lauffähige Referenz — einschließlich der Serializer-Eingabe-/Ausgabe-Tests.
Sie laufen auf In-Memory-SQLite, brauchen aber die passenden Feature-Flags, z. B.:

```bash
cd crates/rustango
cargo test --features sqlite,tenancy --test viewset_serializer_render_sqlite_live
cargo test --features sqlite,tenancy --test viewset_serializer_input_sqlite_live
cargo test --features sqlite,tenancy --test viewset_sqlite_live
```

---

## Siehe auch

- [Serializer](serializers.md) — forme das JSON, das ein ViewSet sendet und validiert.
- [HTML-Views](html-views.md) — das servergerenderte Gegenstück zu dieser JSON-API.
- [OpenAPI](openapi.md) — generiere eine Spezifikation + Swagger-UI aus deinen ViewSets.
- [URLs & Routing](urls.md) — setze ViewSet-Router in deine App ein.
