# HTML-Views — serverseitig gerenderte Seiten

Ein HTML-View verwandelt ein Modell in **serverseitig gerenderte Webseiten** — eine
Listenseite, eine Detailseite sowie Erstellungs-/Bearbeitungs-/Löschformulare — aus einer
einzigen Deklaration. Es ist das **Gegenstück zu [ViewSets](viewsets.md)**: Während ein ViewSet
JSON für API-Clients ausgibt, gibt ein HTML-View eine gerenderte Seite für einen Browser aus. Beide
werden aus demselben `#[derive(Model)]` gebaut, und du kannst ein Modell *beides* zugleich
ausliefern.

Die einzelnen View-Typen (`ListView`, `DetailView`, `CreateView`, `UpdateView`,
`DeleteView`) decken je einen Standardfall ab und rendern über
[Tera](https://keats.github.io/tera/)-Templates.

[![HTML-Views in Rustango: Ein Modell speist ListView, DetailView und CreateView/UpdateView/DeleteView, die jeweils ein Tera-Template zu einer serverseitig gerenderten Seite rendern](../img/html-views.png)](../img/html-views.png)

> **Neu bei einem Begriff hier?** Falls *Modell*, *Template*, *Router* oder *serverseitig gerendert*
> unbekannt sind, erklärt das [Glossar](glossary.md) jeden in einfacher Sprache.

> **Quelle:** `rustango::templates::views` (`ListView`, `DetailView`, `CreateView`,
> `UpdateView`, `DeleteView`, `TemplateView`, `RedirectView`) — hinter dem
> `template_views`-Feature (standardmäßig aktiviert).
>
> **Lauffähige Version:** Das API-vs-HTML-Beispiel unten ist durch den
> Framework-Test
> [`html_and_api_contrast_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
> festgeschrieben (`cargo test -p rustango --features sqlite --test html_and_api_contrast_sqlite_live`).
> Die einzelnen Views werden von `template_view.rs` und
> `template_views_context_object_name_sqlite_live.rs` abgedeckt.

## Inhaltsverzeichnis

- [API-Views vs HTML-Views — welche willst du?](#api-views-vs-html-views--welche-willst-du)
- [Die fünf Modell-Views](#die-fünf-modell-views)
- [ListView](#listview) · [DetailView](#detailview)
- [CreateView, UpdateView, DeleteView](#createview-updateview-deleteview)
- [Links zwischen Seiten: benannte URLs](#links-zwischen-seiten-benannte-urls)
- [Der Tera-Kontext](#der-tera-kontext) · [Filter und Template-Prüfungen](#filter-und-template-prüfungen)
- [TemplateView und RedirectView](#templateview-und-redirectview)
- [Single-Tenant vs Multi-Tenant](#single-tenant-vs-multi-tenant)
- [Ein Modell auf beide Arten ausliefern](#ein-modell-auf-beide-arten-ausliefern)
- [Fehlerseiten](#fehlerseiten)
- [Seiten-Helfer: Flash-Meldungen, CSV und SEO-Dateien](#seiten-helfer-flash-meldungen-csv-und-seo-dateien)
- [Siehe auch](#siehe-auch)

---

## API-Views vs HTML-Views — welche willst du?

Das ist die erste Entscheidung. Beide verwandeln ein Modell in Endpunkte; sie unterscheiden sich
darin, *was herauskommt* und *wer aufruft*.

| | **API-View** — [ViewSet](viewsets.md) | **HTML-View** — dieser Leitfaden |
|---|---|---|
| Modul | `rustango::api::viewset` | `rustango::templates::views` |
| Gibt zurück | **JSON-Daten** | eine **serverseitig gerenderte HTML-Seite** |
| Gebaut für | SPAs, Mobile-Apps, andere Services | Browser, serverseitig gerenderte Sites, CRUD im Admin-Stil |
| Ein „Erstellen" | `POST` JSON → `201` + das neue Objekt | `POST` eines Formulars → `303`-Redirect zu einer Erfolgsseite |
| Bei fehlerhafter Eingabe | `422` + eine feldbasierte JSON-Fehlerkarte | rendert das Formular mit den angezeigten Fehlern neu |
| Liest eine Liste als | eine paginierte JSON-Hülle | eine `<table>`/Schleife in deinem Template |
| Üblicherweise authentifiziert per | Tokens / JWT / API-Keys | Session-Cookies |

Du musst nicht global wählen — wähle pro Ressource, und du kannst **beide auf demselben Modell**
einhängen (siehe [unten](#ein-modell-auf-beide-arten-ausliefern)). Faustregeln:

- Du baust ein **JSON-Backend** für ein Frontend-Framework oder eine Mobile-App → ViewSet.
- Du baust eine **serverseitig gerenderte Site** (der Server gibt HTML-Seiten zurück) → HTML-Views.
- Du brauchst beides (eine öffentliche API *und* interne CRUD-Seiten) → hänge beide ein.

> Suchst du die JSON-Seite? Sie hat ihre eigene Vertiefung: [ViewSets — CRUD-REST-APIs](viewsets.md).

---

## Die fünf Modell-Views

Jeder View ist `for_model(SCHEMA)` plus ein `.router(prefix, tera, pool)`. Sie am selben
`prefix` (sagen wir `/posts`) einzuhängen, ergibt den klassischen CRUD-URL-Satz:

| View | Rendert | Eingehängte Routen | Standard-Template |
|---|---|---|---|
| [`ListView`](#listview) | eine paginierte Liste | `GET <prefix>` | `<table>_list.html` |
| [`DetailView`](#detailview) | eine Zeile | `GET <prefix>/{pk}` | `<table>_detail.html` |
| [`CreateView`](#createview-updateview-deleteview) | ein Formular für einen neuen Datensatz | `GET`/`POST <prefix>/new` | `<table>_form.html` |
| [`UpdateView`](#createview-updateview-deleteview) | ein vorausgefülltes Bearbeitungsformular | `GET`/`POST <prefix>/{pk}/edit` | `<table>_form.html` |
| [`DeleteView`](#createview-updateview-deleteview) | eine Bestätigungsseite | `GET`/`POST <prefix>/{pk}/delete` | `<table>_confirm_delete.html` |

`<table>` ist der Tabellenname des Modells, ein `Post` (Tabelle `posts`) sucht also nach
`posts_list.html`, `posts_detail.html` und so weiter. Überschreibe jedes davon mit
`.template("my_name.html")`.

### Wer einen View nutzen darf

Ein Modell-View lässt sich erst einhängen, wenn du sagst, wer ihn nutzen darf; so
geht keine Seite versehentlich offen live. Rufe auf jedem View eines davon auf:

| Aufruf | Wer hineinkommt |
|---|---|
| `.allow_anonymous()` | jeder, der den Router erreicht; setze bei Bedarf deine eigene Auth-Schicht davor ([Beispiel](getting-started.md#schritt-14-registrierung-login-und-jwt-authentifizierung)) |
| `.login_required()` | jeder angemeldete Benutzer; andere bekommen `401` |
| `.permissions(&["posts.change"])` | ein angemeldeter Benutzer mit jedem Codenamen; Superuser kommen durch |
| `.permissions_for_model()` | der Codename des Modells: `view` für List und Detail, `add`, `change`, `delete` für die Schreib-Views |

Die letzten drei brauchen die `tenancy`-Feature und gehören an
`.tenant_router(..)`: dort kommt der Benutzer aus `require_auth` /
`optional_auth` oder dem Session-Cookie und muss zu diesem Tenant gehören. An
einem `.router(prefix, tera, pool)` mit festem Pool zählt nur ein Benutzer aus
deiner eigenen Single-Database-Auth-Schicht; der Benutzer eines Tenants bekommt `403`. Mit
`permissions_for_model()` braucht ein `ListView` mit `.bulk_actions(true)` für
seinen POST `view`, `change` und `delete`. Um anonyme Besucher statt mit `401` auf
eine Login-Seite zu schicken, lege `auth::decorators::login_required("/login")` um den Router.

Die Views wenden dieselben Zeilenregeln wie ein ViewSet an:
`register_queryset_scope!`-Scopes schränken jedes Lesen und Schreiben ein, und
der `view`-Hook verbirgt Zeilen (`404` auf Detail-, Bearbeiten- und
Löschen-Seiten; sie fehlen in Listen, Sammelaktionen und FK-Anzeigenamen). Die
Hooks `add`, `change` und `delete` lehnen mit `403` ab, geprüft an der in der
Schreib-Transaktion gesperrten Zeile, und ein Create oder Edit, dessen Zeile die
Scopes oder den `view`-Hook verließe, ist ein `403` ohne Schreiben. Ein `delete_selected` mit
einer abgelehnten Zeile ist als Ganzes ein `403`. Ein Formular darf einen FK
nicht auf eine Zeile setzen, die Scopes oder `view`-Hook des Ziels verbergen
(Formularfehler). Eine Liste prüft höchstens `view_hook_scan_cap` Zeilen
(Standard 2 000) mit dem `view`-Hook; darüber ist die Seite ein `400`.

---

## ListView

Eine paginierte Listenseite. Du stellst ein Template bereit, das über `object_list` iteriert;
der View übernimmt Paginierung, Sortierung, Filterung und Suche aus den Query-Parametern.

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

// Escapes every template, not only `.html` ones.
let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)                       // rows per page (?page=N to navigate)
    .order_by("published_at", true)      // default sort, true = DESC
    .filter_fields(&["status", "author_id"])  // ?status=published
    .filter_json_paths(&[("meta__lang", JsonAs::String)])  // ?meta__lang=en, nur exakt
    .search_fields(&["title", "body"])        // ?search=rust
    .allow_anonymous()                        // a public page
    .router("/posts", Arc::new(tera), pool);
```

Ein passendes `posts_list.html` — beachte `object_list` und die Paginierungsvariablen,
die der View für dich einstempelt:

```html
<h1>Posts ({{ total }})</h1>
{% for post in object_list %}
  <article>
    <h2><a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a></h2>
    <p>{{ post.body }}</p>
  </article>
{% endfor %}

{% if prev_page_url %}<a href="{{ prev_page_url }}">← prev</a>{% endif %}
page {{ page }} / {{ total_pages }}
{% if next_page_url %}<a href="{{ next_page_url }}">next →</a>{% endif %}
```

`prev_page_url` und `next_page_url` sind Query-Strings wie `?page=2&search=rust`. Sie behalten die Suche, die Filter, `?ordering=` und `?page_size=` bei und sind nicht gesetzt, wenn es die Seite nicht gibt. Nutze sie, statt `?page=` selbst zu schreiben: Ein handgeschriebener Link verliert die Filter, sobald der Leser umblättert.

`post-detail` ist ein Routenname; siehe [Links zwischen Seiten](#links-zwischen-seiten-benannte-urls).

`?page=`, `?status=` und `?search=` funktionieren genauso wie bei einer
ViewSet-Liste — der Unterschied liegt allein darin, dass das Ergebnis eine gerenderte Seite statt
einer JSON-Hülle ist. Verwende `.context_object_name("posts")`, falls du lieber über `posts` als
über `object_list` im Template iterierst.

Die Seitengröße ist standardmäßig 20. Ein Client kann `?page_size=N` anfragen,
begrenzt durch `.max_page_size(n)` (Standard 100); eine Seite hinter Zeile `.max_offset(n)` (Standard 10 000, `0` hebt die Grenze auf) antwortet mit 400. `.bulk_actions(true)` lässt die
Liste einen POST mit einem `action`-Feld und den gewählten PKs annehmen:
`delete_selected` ist eingebaut, `.action(...)` fügt eigene hinzu, und
`.with_delete_confirmation(true)` zeigt vorher eine Bestätigungsseite.
`.with_fk_display(true)` fügt jedem Fremdschlüssel einen Wert `<column>_display`
hinzu, mit einer zusätzlichen Abfrage pro FK-Spalte und Seite.

**`?ordering=` ist die Ausnahme.** Die Allowlist eines `ListView` startet *leer*, also
wird der Parameter ignoriert, bis du die sortierbaren Spalten selbst nennst:

```rust
fn post_list() -> ListView {
    ListView::for_model(Post::SCHEMA)
        .allow_anonymous()
        .ordering_fields(&["title", "published_at"])
}
```

Ohne diesen Aufruf fällt die Liste auf das eigene `.order_by(...)` des Builders zurück,
oder auf PK-ASC, damit die Paginierung deterministisch bleibt. Nur eine Spalte wird
akzeptiert, mit führendem `-` für absteigend.

---

## DetailView

Eine Zeile, anhand der URL nachgeschlagen. Standardmäßig passt sie zum Primärschlüssel
(`/posts/42`); richte sie mit `.lookup_field("slug")` auf eine andere Spalte aus, um schöne URLs zu
erhalten (`/posts/my-first-post`). Eine fehlende Zeile ist ein `404`.

```rust
use rustango::templates::views::DetailView;

let app = DetailView::for_model(Post::SCHEMA)
    .lookup_field("slug")          // GET /posts/{slug} instead of /posts/{id}
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

Das Template erhält die Zeile als `object`:

```html
<h1>{{ object.title }}</h1>
<p>{{ object.body }}</p>
<small>by author #{{ object.author_id }}</small>
```

---

## CreateView, UpdateView, DeleteView

Die Schreibseite. Jeder verarbeitet ein `GET` (ein Formular / eine Bestätigungsseite rendern) und
ein `POST` (die Arbeit erledigen, dann **weiterleiten**). Die Weiterleitung-nach-POST ist das
Standardmuster **Post/Redirect/Get** — es verhindert, dass ein Browser-Refresh erneut absendet.

**CreateView** — `GET /posts/new` rendert ein leeres Formular; `POST /posts/new`
fügt die Zeile ein und `303`t zu `success_url`:

```rust
use rustango::templates::views::CreateView;

let app = CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("/posts")         // where to send the browser after a save
    .permissions_for_model()       // `posts.add`
    .tenant_router("/posts", Arc::new(tera));
```

Die Feldliste ist Pflicht. Sie ist die Schreib-Allowlist: Das Formular zeigt nur
diese Felder, jeder andere gesendete Schlüssel (etwa `id=1`) wird ignoriert.
Bei UpdateView behält ein gelistetes, aber nicht gesendetes Feld seinen Wert; nur
ein `bool` wird `false`, weil eine nicht angehakte Checkbox nichts sendet. Bei
CreateView bekommt ein gelistetes, nicht gesendetes Feld mit Spalten-Default diesen Default.

**Jedes gelistete Feld ist Nutzereingabe.** Hier sendet der Browser `author_id`,
also kann jeder Nutzer als jemand anderes posten. CreateView kann noch kein Feld
auf dem Server setzen: für ein Feld, das der Server bestimmt (der angemeldete
Autor), schreib einen eigenen Handler. Das [Beispiel mit einer Datenbank](#seiten-in-einer-app-mit-einer-datenbank) unten zeigt eines.

Das Formular-Template (`posts_form.html`) wird mit UpdateView geteilt. `is_update`
unterscheidet die beiden, und **`form`** trägt sowohl die Felder als auch etwaige
Validierungsmeldungen:

```html
<form method="post">
  {{ csrf_input | safe }}
  {% if form.errors.__all__ %}<p class="error">{{ form.errors.__all__ }}</p>{% endif %}
  {% for field in form.fields %}
    <label for="{{ field.name }}">{{ field.name }}</label>
    <input id="{{ field.name }}" name="{{ field.name }}" value="{{ field.value }}"
           {% if field.required %}required{% endif %}
           {% if field.max_length %}maxlength="{{ field.max_length }}"{% endif %}>
    {% if form.errors[field.name] %}
      <p class="error">{{ form.errors[field.name] }}</p>
    {% endif %}
  {% endfor %}
  <button>{% if is_update %}Save{% else %}Create{% endif %}</button>
</form>
```

Ein Schreibvorgang, den die Datenbank ablehnt (eine NOT-NULL-Spalte, die das Formular auslässt, ein CHECK), ist ein formularweiter Fehler unter `form.errors.__all__`, nicht unter einem Feld; zeigen Sie ihn an, sonst kommt die Seite ohne Meldung zurück.

Zwei Dinge sind hier leicht falsch zu machen. `form.errors` bildet einen Feldnamen auf
**einen String** ab, nicht auf eine Liste — `join` darauf ist ein Fehler. Und es gibt keine
`errors`-Variable auf oberster Ebene; über eine solche zu iterieren ist ein Tera-Render-Fehler,
sodass die Seite 500 zurückgibt, statt die Meldung anzuzeigen.

`{{ csrf_input | safe }}` braucht den Filter: Tera escapt `.html` automatisch, ohne ihn wird
das Token als Text gerendert und jedes POST abgelehnt.

Ein Formular, das eine Datei hochlädt, ist `multipart/form-data`, und `{{ csrf_input | safe }}` allein wird dort mit `403` abgelehnt: `_csrf` wird nur aus urlencoded-Bodies gelesen. Sende den Token stattdessen im Header `X-CSRF-Token` (`fetch`, oder `hx-headers` mit HTMX); siehe [Sicherheit](security.md#schutz-vor-csrf).

**Validierung.** Schema-Regeln (Typ, `max_length`, NOT NULL…) werden automatisch
erzwungen. Füge mit einem Closure-Validator eigene hinzu — bei `Err` wird das Formular
mit den Meldungen und einem `422`-Status neu gerendert statt gespeichert:

```rust
use rustango::forms::FormErrors;

CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .validator(|data| {
        let mut errs = FormErrors::default();
        if data.get("title").map_or(true, |t| t.len() < 5) {
            errs.add("title", "must be at least 5 characters");
        }
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    })
    .success_url("/posts")
    .permissions_for_model()
    .tenant_router("/posts", Arc::new(tera));
```

Du kannst auch die Validatoren einer `#[derive(Form)]`-Struktur mit `.form::<F>()` wiederverwenden
(vorerst nur Validierung — siehe die API-Dokumentation).

**UpdateView** — `GET /posts/{pk}/edit` rendert dasselbe Formular, vorausgefüllt aus der
Zeile (`object` ist befüllt, `is_update` ist `true`); `POST` aktualisiert und `303`t.

```rust
use rustango::templates::views::UpdateView;

UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("/posts")
    .permissions_for_model()       // `posts.change`
    .tenant_router("/posts", Arc::new(tera));
```

**DeleteView** — `GET /posts/{pk}/delete` rendert eine Bestätigungsseite
(`posts_confirm_delete.html`, mit `object`); `POST` löscht und `303`t.

```rust
use rustango::templates::views::DeleteView;

DeleteView::for_model(Post::SCHEMA)
    .success_url("/posts")
    .permissions_for_model()       // `posts.delete`
    .tenant_router("/posts", Arc::new(tera));
```

Hänge alle fünf am selben Präfix ein und du hast vollständiges HTML-CRUD:

```rust
let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "body"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model().success_url("/posts").tenant_router("/posts", tera));
```

### Seiten in einer App mit einer Datenbank

Die Beispiele oben für Create, Update und Delete nutzen `.permissions_for_model()` und `.tenant_router(..)`, die das Feature `tenancy` brauchen. Eine App mit einer Datenbank hängt dieselben Views mit `.router(prefix, tera, pool)` ein. In einer `Cli`-App kommen die beiden Argumente von hier:

- **Der Pool.** `Cli::nest_with` und `Cli::try_nest_with` rufen deine Funktion mit dem Pool auf, den der Server geöffnet hat. Verben wie `dbmigrate make` laufen so weiter ohne Datenbank.
- **Das Tera.** Baue es einmal mit `html_tera_from_glob`. Das Glob gilt relativ zu dem Ordner, in dem die App läuft; leg `templates/` also in die Projektwurzel, neben `Cargo.toml`. Das generierte Dockerfile kopiert `migrations/` und `config/`, aber nicht `templates/`: Füge `COPY templates /app/templates` hinzu.

Das ist eine Listenseite, eine Detailseite und ein Formular „Neuer Beitrag“ mit eigenem Handler, in `src/urls.rs`. Die Listen- und die Detail-View sind öffentlich. Vor der Formular-Route steht der Wächter aus Schritt 14, sodass der Handler den angemeldeten Benutzer lesen kann; der Autor kommt von diesem Benutzer:

```rust
use std::sync::Arc;

use axum::extract::{Extension, Form, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::templates::tera::{Context, Tera, TeraResult};
use rustango::templates::views::{DetailView, ListView};
use serde::Deserialize;

use crate::blog::auth::{require_user_for_writes, CurrentUser};
use crate::blog::models::Post;

#[derive(Clone)]
struct Pages {
    pool: Pool,
    tera: Arc<Tera>,
}

#[derive(Deserialize)]
struct NewPost {
    title: String,
    body: String,
}

/// The pages: a list, a detail page and a "new post" form.
pub fn pages(pool: Pool) -> TeraResult<Router> {
    let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*")?);
    let state = Pages { pool: pool.clone(), tera: tera.clone() };

    let new_post = Router::new()
        .route("/posts/new", get(new_post_form).post(create_post))
        .layer(from_fn_with_state(pool.clone(), require_user_for_writes))
        .with_state(state);

    Ok(new_post
        .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
        .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool)))
}

/// `GET /blog/posts/new`: the form, with a CSRF token in the page.
async fn new_post_form(State(pages): State<Pages>, headers: HeaderMap) -> Response {
    let mut ctx = Context::new();
    let set_cookie = rustango::forms::csrf::stamp_into_context(&headers, &mut ctx);
    let Ok(html) = pages.tera.render("posts_new.html", &ctx) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Html(html).into_response();
    if let Some(cookie) = set_cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// `POST /blog/posts/new`: the author is the signed-in user, never a form field.
async fn create_post(
    State(pages): State<Pages>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<NewPost>,
) -> Response {
    let mut post = Post {
        id: Auto::default(),
        title: form.title,
        body: form.body,
        status: "draft".to_owned(),
        author_id: user.id,
        published_at: Auto::default(),
        deleted_at: None,
    };
    match post.save(&pages.pool).await {
        Ok(_) => Redirect::to("/blog/posts").into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
```

Das Formular, `templates/posts_new.html`:

```html
<form method="post">
  {{ csrf_input | safe }}
  <input name="title" required maxlength="200">
  <textarea name="body" required></textarea>
  <button>Create</button>
</form>
```

Füge der `Cli`-Kette in `src/main.rs` eine Zeile hinzu. Die Seiten antworten unter `/blog/posts`; `posts_list.html` und `posts_detail.html` liegen neben dem Formular in `templates/`:

```rust
.try_nest_with("/blog", urls::pages)
```

- Ein handgeschriebener Handler hat kein `csrf_input`, bis er `stamp_into_context` aufruft, und er muss das Cookie zurücksenden, das dieser Aufruf liefert. Den POST selbst prüft die CSRF-Schicht (`Cli::with_csrf()`, Feature `csrf`).
- `require_user_for_writes` ist der Bearer-Token-Wächter aus Schritt 14 und passt daher zu einem Client, der einen Header setzen kann (`fetch`, HTMX). Ein einfaches Browser-Formular sendet kein Token: Setze dafür deinen Session-Login vor die Route ([Sessions](auth-sessions.md)) und lies den Benutzer genauso aus der Anfrage.

---

## Links zwischen Seiten: benannte URLs

Die Seiten eines Modells verlinken aufeinander: die Liste auf jede Zeile, eine
Zeile auf ihre Bearbeiten- und Löschen-Seite, ein gespeichertes Formular auf die
neue Zeile. Gib jeder Seite einmal mit `register_url!` einen Namen, direkt neben
den Views, und baue jeden Link aus dem Namen. Änderst du ein Präfix, folgen alle
Links. [URL-Namen & Reverse](urls.md) beschreibt die ganze API.

```rust
use rustango::register_url;

register_url!("post-list", "/posts");
register_url!("post-create", "/posts/new");
register_url!("post-detail", "/posts/{id}");
register_url!("post-update", "/posts/{id}/edit");
register_url!("post-delete", "/posts/{id}/delete");
```

`register_url!` benennt nur ein Muster; es mountet keine Route. Halte die
Muster gleich dem Präfix, das du an `.router(...)` gibst.

**In Templates** baut `url(name=..., <param>=...)` den Link. `html_tera()` hat
die Funktion schon. Die Listenseite:

```html
<a href="{{ url(name='post-create') }}">New post</a>
{% for post in object_list %}
  <a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a>
{% endfor %}
```

Die Detailseite und die Löschbestätigung:

```html
<a href="{{ url(name='post-update', id=object.id) }}">Edit</a>
<a href="{{ url(name='post-delete', id=object.id) }}">Delete</a>
<a href="{{ url(name='post-list') }}">All posts</a>
```

```html
<form method="post">
  {{ csrf_input | safe }}
  <p>Delete "{{ object.title }}"?</p>
  <button>Delete</button>
  <a href="{{ url(name='post-detail', id=object.id) }}">Cancel</a>
</form>
```

**Nach dem Speichern** nimmt auch `success_url` einen Namen. Ein Create kann den
Browser auf die Seite der neuen Zeile schicken:

```rust
CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("post-detail")    // /posts/<the new id>
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("post-detail")    // back to the edited post
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
DeleteView::for_model(Post::SCHEMA)
    .success_url("post-list")
    .permissions_for_model()
    .tenant_router("/posts", tera);
```

So wird `success_url` gelesen:

- Ein Pfad auf derselben Site (`/posts`, `/posts/{pk}`) gilt wie bisher als Pfad.
  Alles andere ist ein Routenname.
- Die Parameter des Namens werden aus der Zeile gefüllt. `{pk}` ist der
  Primärschlüssel, ebenso `{id}` (oder das Feld `id`, wenn das Modell eines hat).
  Jedes andere `{feld}` nimmt den Wert dieses Felds aus der gespeicherten Zeile,
  nur bei einem Create: nach einem Update oder Delete ist nur der Primärschlüssel
  bekannt.
- Werte werden prozentkodiert, ein `/` in einem Wert bleibt also in seinem Segment.
- Unter `tenant_router` ergibt ein Name sein registriertes Muster unverändert:
  Es wird kein Tenant-Präfix ergänzt. Das passt zu Host- und Subdomain-Tenancy.
  Bei Pfadpräfix-Tenancy nimm stattdessen einen relativen Pfad wie `./{pk}`.

Fehler schlagen geschlossen fehl. Der Browser bekommt nie einen rohen Namen als
`Location`:

| Problem | Erkannt | Ergebnis |
|---|---|---|
| Der Name ist nicht registriert (ein Tippfehler oder eine fremde URL wie `https://…`) | beim Bauen des Routers | Panic mit View und Name |
| Ein Parameter passt zu keinem Feld (`{slug}` bei einem Modell ohne `slug`) | beim Bauen des Routers | Panic |
| Ein anderer Parameter als `{pk}` / `{id}` bei `UpdateView` oder `DeleteView` | beim Bauen des Routers | Panic |
| Ein Parameter ist in der gespeicherten Zeile leer (NULL) | nach dem Insert | geloggter 500, keine `Location`; die Zeile ist gespeichert |
| Die gefüllte URL verlässt die Site (ein `{*rest}`-Wert, der mit `/` beginnt) | nach dem Schreiben | geloggter 500, keine `Location` |
| Ein Name mit Parametern bei einem Modell mit zusammengesetztem Primärschlüssel | beim Bauen des Routers | Panic |
| Ein fehlerhafter `url(...)`-Aufruf im Template (unbekannter Name, fehlender Parameter) | beim Rendern | geloggter 500 |

---

## Der Tera-Kontext

Jeder View stempelt einen konsistenten Kontext ein, damit Templates sauber zwischen ihnen portieren:

| View | Im Template verfügbare Variablen |
|---|---|
| `ListView` | `object_list` (die Zeilen der Seite), `page`, `page_size`, `total`, `total_pages`, `has_next`, `has_prev`, `page_marks`, `prev_page_url` / `next_page_url`, `ordering`, `filters`, `search` (and `bulk_actions` when on) |
| `DetailView` | `object` (die Zeile) |
| `CreateView` | `form` (`.fields`, `.errors`), `is_create` (true), `is_update` (false) — **kein `object`** |
| `UpdateView` | `form` (`.fields`, `.errors`), `object` (die gelisteten Felder, der Primärschlüssel und `.context_fields()`), `pk`, `is_create` (false), `is_update` (true) |
| `DeleteView` | `object` (die zu bestätigende Zeile) |

Zeilen werden als schlichte, nach Spaltennamen indizierte Maps bereitgestellt (`{{ post.title }}`),
wobei SQL-`NULL` als `null` erscheint, das als leerer Text gerendert wird. Verwende `.context_object_name("posts" / "post")`, um
neben `object_list` / `object` einen freundlicheren Alias hinzuzufügen.

Jeder Eintrag in `form.fields` trägt `name`, `column`, `ty`, `required`, `nullable`, `max_length` und
`value`. `form.errors` ist nach Feldnamen indiziert und enthält eine Meldung pro Feld, keine
Liste. Jeder View stempelt zusätzlich `csrf_token` und `csrf_input` ein, und jeder
View-Router weist einen POST ohne passendes Token ab.

Eine Checkbox und ein `blank`-String sind nie `required`, ebenso wenig ein Feld mit
`default` in einem Anlegeformular: leer gesendet, nimmt es den Spalten-Default.

`CreateView` stempelt kein `object` ein, daher ist `{{ object.title }}` in einem
Erstellformular undefiniert statt leer — verwende `{{ field.value }}` aus `form.fields`, das
in beiden Fällen befüllt ist.

### Filter und Template-Prüfungen

Templates werden mit Tera 2 gerendert (`rustango::templates::tera` re-exportiert es).
`html_tera()` escaped jedes Template und enthält bereits die Filter und Funktionen von
rustango (`url`, `querystring`, `localtime`, `json_encode`, `filesizeformat`,
`striptags`, `pluralize`, …) sowie jeden Filter, den Sie mit
`register_template_filter!` registrieren. `html_tera_from_glob(glob)` ist dasselbe plus Ihre Dateien.

Tera prüft beim Laden eines Templates jeden Filter-, Funktions- und Testnamen. Ein
Filter muss also vor den Templates existieren. Registrieren Sie App-weite Filter mit dem
Makro:

```rust
use std::collections::HashMap;
use serde_json::Value;

fn shout(value: &Value, _args: &HashMap<String, Value>) -> rustango::templates::extensions::Result<Value> {
    Ok(Value::String(value.as_str().unwrap_or("").to_uppercase()))
}
rustango::register_template_filter!("shout", shout);
```

Ein Filter, der Laufzeitzustand braucht (den Übersetzer, ein Asset-Manifest), kommt
zuerst auf den `html_tera()`-Wert; rufen Sie danach
`rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")` auf.

`rustango::templates::default_filters::FILTERS` listet jeden eingebauten Filter nach Template-Namen; `register_filters` installiert sie alle.

Tera 2 hat einige Tera-1-Built-ins gestrichen (`date`, `slice`, `urlencode`, `slugify`,
`json_encode`, …), andere umbenannt (`linebreaksbr` heißt `newlines_to_br`) und
nimmt benannte Argumente (`default(value="")`, `truncate(length=20)`).
[UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) listet jede Änderung. Das `json_encode`
von rustango escaped `<`, `>` und `&`, sodass `{{ data | json_encode | safe }}` in einem
`<script>` es nicht schließen kann.

`cargo run -- check --templates` lädt Ihre Templates ohne Datenbank und
gibt jeden Syntaxfehler und unbekannten Namen mit Datei und Zeile aus
([manage check](manage.md#check---deploy)).

---

## TemplateView und RedirectView

Zwei modellfreie Helfer für die Seiten, die jede Site hat:

**TemplateView** — rendert ein statisches Template mit einem festen Kontext (eine „Über uns"-Seite,
eine Landingpage). Kein Modell, keine Datenbank:

```rust
use rustango::templates::views::TemplateView;

let app = TemplateView::new("about.html")
    .context_value("title", "About us")
    .router("/about", Arc::new(tera));
```

**RedirectView** — eine permanente oder temporäre Weiterleitung an einer URL (für verschobene Seiten):

```rust
use rustango::templates::views::RedirectView;

let app = RedirectView::to("/posts").router("/old-posts");
```

Sie antwortet mit `302 Found`; `.permanent()` macht daraus `301`.

**FormView** — ein Formular ohne Modell. `FormView::<ContactForm>::for_form(handler)`
rendert bei GET ein `#[derive(Form)]`-Formular (Template standardmäßig `form.html`).
Bei POST validiert es und ruft Ihren async Handler auf; `Ok(())` leitet mit `303`
weiter, `Err(msg)` rendert das Formular neu. Ungültige Eingaben rendern es mit
`422` neu. Sein Kontext ist `errors` (eine Liste pro Feld; formularweite Fehler
unter `__all__`) und `values`. Wie bei jeder View hier ist `.success_url` standardmäßig `/`.

---

## Single-Tenant vs Multi-Tenant

Jeder Modell-View bringt zwei Router-Konstruktoren mit — derselbe Builder, wähle den, der dazu
passt, wie deine App Datenbankverbindungen verwaltet:

- **`.router(prefix, tera, pool)`** — Single-Tenant; erfasst zur Einhängezeit einen Pool.
  Die Beispiele oben für Create, Update und Delete nutzen `.tenant_router`; für eine Datenbank siehe [Seiten in einer App mit einer Datenbank](#seiten-in-einer-app-mit-einer-datenbank).
- **`.tenant_router(prefix, tera)`** — Multi-Tenant; löst eine Verbindung pro Request aus dem
  [`Tenant`](tenancy.md#wie-eine-anfrage-ihren-tenant-findet)-Extractor auf. Verfügbar mit den Features
  `template_views` + `tenancy`. Templates portieren unverändert zwischen beiden.

Das spiegelt die ViewSet-Aufteilung (`router` vs `tenant_router`).

---

## Ein Modell auf beide Arten ausliefern

Du bist nicht auf eine Eingangstür beschränkt. Hänge eine JSON-API *und* HTML-Seiten über dasselbe
Modell und denselben Pool ein — eine öffentliche API für Clients, serverseitig gerenderte Seiten
für Menschen:

```rust
use rustango::api::viewset::ViewSet;
use rustango::templates::views::{ListView, DetailView};

let app = axum::Router::new()
    // JSON for API clients:
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).read_only().router("/api/posts", pool.clone()))
    // HTML pages for browsers:
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool));
```

Jetzt gibt `GET /api/posts` die paginierte JSON-Hülle zurück und `GET /posts`
gibt eine gerenderte HTML-Liste zurück — dieselben Zeilen, derselbe Pool, zwei Formen. Genau dieses
Setup ist es, was der [zugrunde liegende Test](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
behauptet.

---

## Fehlerseiten

Ein Layer macht aus jedem 4xx/5xx deiner App eine Seite für Menschen und lässt
API-Clients in Ruhe. Er ist **standardmäßig aus**; nichts ändert sich, bis du
ihn einschaltest. Braucht das Feature `template_views`.

### Einschalten

Auf dem Multi-Tenant-Server umschließt der Layer alles: deine API, den
Tenant-Login, den Tenant-Admin, die Operator-Konsole und die eigenen Layer des
Frameworks.

```rust
use std::sync::Arc;
use rustango::http::error_pages::ErrorPagesLayer;

let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*.html")?);
let app = rustango::server::Builder::from_env().await?
    .api(my_app::urls::api())
    .error_pages(ErrorPagesLayer::new().templates(tera));
```

`AppBuilder::error_pages` macht dasselbe für eine Single-Pool-App. Auf einem
eigenen Router hängst du ihn mit `ErrorPagesRouterExt` an und ergänzt den
404-Fallback:

```rust
use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};

let app = Router::new()
    .route("/projects", get(projects))
    .fallback(rustango::http::error_pages::not_found)
    .error_pages(ErrorPagesLayer::new().templates(tera.clone()));
```

Mit `Cli` und einer Config-Datei nimmst du stattdessen den Abschnitt `[errors]`:

```toml
[errors]
enabled = true            # default false
templates = "templates"   # template root holding errors/404.html etc.; default "templates"
htmx_target = "#flash"    # HX-Retarget for htmx errors; default "#flash", "" sends none
```

Ein fehlendes `templates`-Verzeichnis wird still übersprungen; eines, das nicht
parst, wird mit einer Warnung geloggt. In beiden Fällen gelten die eingebauten Seiten.

`cargo rustango new` schreibt `[errors] enabled = true` in
`config/default.toml`, also hat ein neues Projekt die Seiten eingeschaltet.
Ältere Projekte bleiben aus, bis sie den Abschnitt ergänzen.

### Was jeder Client bekommt

| Anfrage | Antwort |
|---|---|
| Browser-Navigation (`Accept: text/html`, kein `HX-Request`) | Vollständige HTML-Seite |
| htmx (`HX-Request`) | HTML-Fragment, plus `HX-Retarget: <htmx_target>` und `HX-Reswap: innerHTML show:window:top` |
| Jeder andere Client (`fetch`, curl) | Body unverändert; ein leerer Body bekommt die Meldung als Klartext |
| JSON / problem+json | Unverändert, außer es trägt eine `Message` und ein Browser oder htmx fragt |
| `HEAD` | Unverändert |
| Eine mit `rustango::http::error_pages::KeepBody` markierte Antwort | Unverändert |

**Auch ein `text/html`-Fehler-Body wird ersetzt**, außer die Antwort ist mit
`KeepBody` markiert: markiere jede HTML-Fehlerseite, die du selbst baust.

Ersetzt werden nur Text-Bodies (`text/plain`, `text/html`, keiner) und JSON mit
Meldung; Bilder und andere Typen gehen durch. Eine ersetzte Antwort behält
Status und Header (auch `Retry-After`) und bekommt `Vary: Accept, HX-Request`.

### Templates

Das erste Template, das in deinem Tera existiert, gewinnt:

1. `errors/<code>.html`, z. B. `errors/404.html`
2. `errors/4xx.html` oder `errors/5xx.html`
3. `errors/default.html`
4. die eingebaute Seite

htmx-Fragmente nutzen `errors/partial.html`, dann das eingebaute Fragment. Ein
Template, das beim Rendern scheitert, wird geloggt und die eingebaute Seite
verwendet; eine Fehlerseite kommt nie leer zurück.

`templates/errors/404.html`:

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ code }} · {{ title }}</h1>
  <p>{{ message }}</p>
  <p>Nothing at <code>{{ path }}</code>.</p>
  {% if user %}<p>Signed in as {{ user.username }}.</p>{% endif %}
  <a href="/">Back to the start</a>
</section>
{% endblock content %}
```

`templates/errors/5xx.html`:

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ title }}</h1>
  <p>{{ message }}</p>
  <form method="post" action="/feedback">{{ csrf_input | safe }}
    <button>Tell us what you were doing</button>
  </form>
</section>
{% endblock content %}
```

Kontext:

| Schlüssel | Wert |
|---|---|
| `code` | Der Status, z. B. `404` |
| `title` | Ein kurzer Titel pro Status („Not found") |
| `message` | Was schiefging, für den Nutzer (siehe unten) |
| `path` | Der Request-Pfad |
| `user` | `{ username, is_superuser }` des angemeldeten Tenant-Nutzers, oder null |
| `username`, `is_superuser` | Dasselbe, flach |
| `csrf_token`, `csrf_input` | Ein CSRF-Token und sein Hidden-Input, unter dem Cookie-Namen deines CSRF-Layers. Das Cookie wird nur gesetzt, wenn das Template sie nutzt |
| `csp_nonce` | Der CSP-Nonce dieser Anfrage, oder `""` |
| `brand_name`, `brand_logo_url`, `brand_css`, `theme_mode` | Aus `[brand]` |

`user` braucht das Feature `tenancy` und einen Tenant-Host; sonst ist es null.
Templates gelten pro App: jeder Tenant bekommt dieselben.

### Die eingebaute Seite

Eigenständiges HTML: kein CDN, kein Script, Inline-CSS mit dem CSP-Nonce der
Anfrage, die Theme-Tokens des Admins (hell und dunkel). Mit `[errors]` in den
Settings zeigt sie `[brand] name` und `logo_url`; `primary_color` und
`theme_mode` setzen die Farben (sie brauchen das Feature `tenancy`, dessen
Brand-Code wiederverwendet wird). `ErrorPagesLayer::brand(&settings.brand)`
macht dasselbe im Code.

### Die Meldung

Ein Handler gibt der Seite Worte mit `rustango::http::error_pages::Message`, einer
Response-Extension, oder mit `PageError`, das eine trägt:

```rust
use rustango::http::error_pages::{Message, PageError};

async fn project(Path(slug): Path<String>) -> Result<Html<String>, PageError> {
    let project = find_project(&slug)
        .await
        .map_err(PageError::server)?            // logged; the page says something generic
        .ok_or_else(|| PageError::not_found("No project with that name."))?;
    Ok(Html(render_project(&project)))
}

async fn archived() -> impl IntoResponse {
    (StatusCode::GONE, Message::new("This project was archived."))
}
```

Ohne `Message` ist ein 4xx-`text/plain`-Body bis 2 KiB die Meldung (axums
Rejections, der CSRF-Check), sonst der Standardtext des Status. Der erste
Buchstabe wird großgeschrieben.

Ein 5xx zeigt nie seine Ursache: Die Seite nutzt den generischen Text, und
`PageError::server(e)` loggt `e` und sendet denselben undurchsichtigen Body wie
jedes andere 5xx. Nur wenn `RUSTANGO_DISCLOSE_ERRORS` gesetzt ist, zeigt eine
5xx-Seite ihre Meldung oder ihren Body — dieselbe Regel wie für jeden 5xx-Body
im Framework.

`PageError::forbidden(msg)` und `PageError::new(status, msg)` decken andere
Status ab. `ErrorPagesLayer::htmx_swap(..)` ändert den `HX-Reswap`-Wert.

### Was abgedeckt ist

Über `Builder::error_pages` (oder `[errors]`) eingehängt, sitzt der Layer
innerhalb der Security-Header und außerhalb von allem anderen, er ersetzt also:

- unbekannte Pfade und unbekannte Hosts (404) sowie 405;
- das 500 des Panic-Guards;
- das 403 des CSRF-Layers, mit seinem Grund;
- die Gates `login_required_or_401` / `*_or_403` (401, 403);
- Body-Limit (413), Request-Timeout (504), Rate-Limit und Login-Throttle (429);
- axums Rejections (400, 415, 422);
- die Ablehnungen und 404 des Tenant-Admins sowie unbekannte Pfade der Operator-Konsole.

Seiten mit eigenen Bedienelementen behalten ihr Aussehen: jede HTML-Fehlerseite
des Admins, des Tenant-Admins, der Operator-Konsole und der generischen Views,
etwa ein mit seinem Fehler erneut gezeigtes Formular, die Seite „admin access
required" (sie hat ein Abmelde-Formular) und die Seite „table not migrated". Markiere eigene Antworten mit `KeepBody`, um dasselbe zu tun.

### Umstieg von einer selbst geschriebenen Fehler-Middleware

Eine App mit eigener `error_pages`-Middleware kann löschen:

- die Middleware (`from_fn(error_pages)`) und ihr `.fallback(not_found)`;
- ihre Titel/Meldungs-Tabelle: `rustango::http::error_pages::error_words` ist dieselbe Tabelle;
- ihre private Meldungs-Extension: gib `PageError` oder `Message` zurück;
- das Klonen von Headern/Extensions, um CSRF zu stempeln und den Nutzer zu finden.

Behalte `templates/error.html` als `templates/errors/default.html` und den
htmx-Alert als `templates/errors/partial.html`; die Kontext-Schlüssel sind dieselben.

---

## Seiten-Helfer: Flash-Meldungen, CSV und SEO-Dateien

Kleine Bausteine, die die meisten Seiten früher oder später brauchen. Jeder ist eine einfache Funktion oder ein Layer, den du selbst einbindest; nichts wird für dich eingehängt.

### Flash-Meldungen

Eine Flash-Meldung ist eine Notiz, die nur einmal erscheint, etwa „Gespeichert.“ Der Handler legt sie in einem signierten Cookie ab und leitet weiter; die nächste Seite liest und löscht sie. Dank der Signatur kann ein Besucher keine eigene schreiben.

```rust
use rustango::http::messages;

const SECRET: &[u8] = b"load this from your secret store";

// After a save: stage the message and redirect, in one call.
async fn save(headers: axum::http::HeaderMap) -> axum::response::Response {
    messages::redirect_with_success(SECRET, &headers, "Saved.", "/items")
}
```

`redirect_with_info`, `redirect_with_warning` und `redirect_with_error` tun dasselbe auf anderen Stufen. Auf der Seite, die sie zeigt, legt `stamp_into_context(SECRET, &headers, &mut ctx)` eine Liste `messages` in den Tera-Kontext und gibt das Cookie zurück, das sie löscht. Schick dieses Cookie mit zurück, sonst erscheinen die Notizen zweimal:

```html
{% for msg in messages %}
  <div class="message message--{{ msg.level }}">{{ msg.body }}</div>
{% endfor %}
```

Das Cookie ist `HttpOnly` und `SameSite=Lax`, aber nicht `Secure`. Halte Geheimnisse aus dem Meldungstext heraus und beende TLS vor der App.

### CSV-Downloads

`CsvResponse` lässt den Browser ein „Speichern unter“-Fenster zeigen. Baue den Inhalt mit `csv_from_json_rows`: Es setzt Felder in Anführungszeichen und entschärft Zellen, die mit `=`, `+`, `-` oder `@` beginnen, damit eine Tabellenkalkulation sie nicht als Formeln ausführt.

```rust
use rustango::http::csv_response::CsvResponse;
use rustango::text::csv::csv_from_json_rows;
use serde_json::json;

async fn export() -> CsvResponse {
    let rows = vec![json!({"id": 1, "name": "Alice"}), json!({"id": 2, "name": "Bob, Jr."})];
    CsvResponse::new(csv_from_json_rows(&["id", "name"], &rows)).filename("users.csv")
}
```

`.inline()` zeigt die Datei stattdessen im Browser. `CsvResponse` braucht das Feature `admin`; `CsvWriter` (`headers`, `row`) ist immer da.

### Sitemaps und Feeds

Diese beiden bauen nur den XML-Text. Die Route und den `Content-Type` setzt du selbst (`application/xml` für eine Sitemap, `application/rss+xml` oder `application/atom+xml` für einen Feed).

```rust
use rustango::templates::sitemaps::{render_sitemap, ChangeFreq, SitemapEntry};
use rustango::templates::syndication::{render_rss, Feed, FeedItem};

let sitemap = render_sitemap(&vec![
    SitemapEntry::new("https://example.com/articles/hello")
        .with_changefreq(ChangeFreq::Weekly)
        .with_priority(0.8),
]);

let feed = Feed {
    title: "Example blog".into(),
    link: "https://example.com/".into(),
    description: "Latest articles.".into(),
    language: Some("en".into()),
    last_build_date: None,
    items: vec![FeedItem::new("Hello", "https://example.com/articles/hello")],
};
let rss = render_rss(&feed); // render_atom(&feed) for Atom
```

Eine Seite mit vielen Seiten teilt die Sitemap auf: `render_sitemap_index` schreibt die Index-Datei, die auf die Teile zeigt. Nimm volle URLs; Crawler lehnen relative ab.

### Flat Pages und Weiterleitungen

Für „Über uns“- und „Datenschutz“-Seiten, die sich nie ändern, füllst du eine `FlatPageMap` und hängst `flatpages_middleware` ein. Für ausgediente URLs füllst du eine `RedirectMap` und hängst `redirects_middleware` ein. Beide prüfen den genauen Pfad und lassen jede andere Anfrage durch.

```rust
use axum::{middleware::from_fn_with_state, Router};
use rustango::http::redirects::{redirects_middleware, RedirectMap};
use rustango::templates::flatpages::{flatpages_middleware, FlatPage, FlatPageMap};
use std::sync::Arc;

let pages = Arc::new(FlatPageMap::new().add("/about", FlatPage::new("About", "<h1>About us</h1>")));
let moved = Arc::new(RedirectMap::new().add_permanent("/old-blog", "/blog"));

let app: Router = Router::new()
    .layer(from_fn_with_state(pages, flatpages_middleware))
    .layer(from_fn_with_state(moved, redirects_middleware));
```

`add_permanent` sendet ein `301`, `add` ein `302`. Eine Anfrage außer GET oder HEAD bekommt `308` oder `307`, sodass ihr Body erhalten bleibt. Der Query-String bleibt erhalten. Der Body einer Flat Page wird unverändert gesendet, setze also nie ungeprüften Nutzertext hinein, und baue die Redirect-Map nur aus Werten, die du kontrollierst: Ein Ziel, das von einem Besucher kommt, ist ein offener Redirect.

---

## Siehe auch

- [ViewSets — CRUD-REST-APIs](viewsets.md) — das JSON/API-Gegenstück, ausführlich.
- [Admin](admin.md) — der automatisch generierte Admin baut auf denselben Views auf.
- [URLs & Routing](urls.md) — wie du diese Router zu deiner App zusammensetzt.
- [Serializer](serializers.md) — forme das JSON, wenn du den API-Weg gehst.
