# Serializer

Ein Serializer verwandelt eine Modellinstanz in eine typisierte, JSON-fertige
Form — und auf dem Rückweg wieder zurück. Er ist die Schicht zwischen deinen
Modellen und der JSON-Oberfläche deiner API:
Deklariere ein Struct, annotiere seine Felder, und du bekommst kontrollierte
Ausgabe (umbenennen, verbergen, berechnen, verschachteln), Validierung auf Feld-
und Objektebene sowie eine saubere Anbindung an ViewSets.

Eine Sache solltest du dir gleich zu Beginn einprägen: ein Rustango-Serializer
**formt Daten, er persistiert sie nicht**.
Es gibt kein `serializer.save()`, das in die Datenbank schreibt — das erledigt
das ORM. Der Serializer bildet ein Modell auf JSON ab (`from_model` →
`to_value`), deklariert, welche Felder schreibbar sind, und validiert. Du
kombinierst ihn mit dem ORM und den ViewSets, statt Schreibvorgänge *durch* ihn
zu leiten.

> **Neu bei einem Begriff hier?** — *Serializer*, *Modell*, *ORM*? Das
> [Glossar](glossary.md) erklärt jeden Begriff in klarer Sprache.

[![Ein Rustango-Serializer: read_only, source-Umbenennung, ein berechnetes Methodenfeld, ein verschachtelter FK und ein write_only-Feld — deklariert auf einem einzigen Struct](../img/serializers.png)](../img/serializers.png)

> **Quelle:** `rustango::api::serializer` (`ModelSerializer`, `#[derive(Serializer)]`,
> die `#[serializer(...)]`-Feldattribute) — hinter dem `serializer`-Feature
> (standardmäßig aktiv).
>
> **Lauffähige Versionen:** der minimale Serializer ist Teil des getesteten
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)-Beispiels,
> und das vollständige Verhalten des Derive wird durch die eigenen Unit-Tests des
> Frameworks abgedeckt — `crates/rustango/tests/serializer_derive.rs` und
> `serializer_cross_validate.rs`. Wenn ein Snippet seltsam aussieht, vergleiche
> es damit.

---

## Inhaltsverzeichnis
- [Schnellstart](#schnellstart) · [Der `ModelSerializer`-Trait](#der-modelserializer-trait)
- [Feldattribute](#feldattribute) — die vollständige Referenz
- [Berechnete Felder](#berechnete-felder) · [Verschachtelte Serializer](#verschachtelte-serializer) · [Sammlungen](#sammlungen-many) · [Slug-Felder](#slug-related-felder)
- [Validierung](#validierung) · [Enum-Felder](#enum-felder) · [Unique-together-Validierung](#unique-together-validierung)
- [Hyperlink-Ausgabe](#hyperlink-ausgabe) · [Listen serialisieren](#listen-serialisieren)
- [Einen Serializer mit einem ViewSet verwenden](#einen-serializer-mit-einem-viewset-verwenden) · [Validierung in einem eigenen Handler](#validierung-in-einem-eigenen-handler)
- [OpenAPI](#openapi-schemata) · [Scaffolding](#scaffolding) · [Schlüssel umbenennen](#schlüssel-mit-serde-umbenennen-und-verstecken) · [Feinheiten & Grenzen](#feinheiten-und-aktuelle-grenzen)

---

## Schnellstart

Ein Serializer ist ein einfaches Struct mit `#[derive(Serializer)]` und einem
`#[serializer(model = …)]`, das auf das Modell zeigt, von dem es abbildet. Es
benötigt zwei begleitende Derives: `serde::Deserialize` (damit es auch
eingehendes JSON parsen kann) und `Default` (damit ausgeschlossene/optionale
Felder initialisiert werden können).

```rust
use rustango::Serializer;
use rustango::api::serializer::ModelSerializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,

    #[serializer(source = "body")]      // JSON key `content`, read from model.body
    pub content: String,

    #[serializer(read_only)]            // in output, never accepted on write
    pub published_at: Auto<DateTime<Utc>>,
}
```

Verwende ihn:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");

let one  = PostSerializer::from_model(&post).to_value();   // a JSON object
let many = PostSerializer::many_to_value(&posts);          // a JSON array
```

`from_model` klont die Felder des Modells in das Struct (unter Beachtung der
Attribute weiter unten); `to_value` serialisiert es (überspringt
`write_only`-Felder). Das ist die gesamte Kernschleife.

---

## Der `ModelSerializer`-Trait

`#[derive(Serializer)]` implementiert `ModelSerializer` (plus ein
`serde::Serialize`, das `write_only` respektiert, und eine `OpenApiSchema`-Impl
unter dem `openapi`-Feature). Die Trait-Oberfläche:

| Methode | Signatur | Anmerkungen |
|---|---|---|
| `from_model` | `fn(model: &Self::Model) -> Self` | Bildet ein Modell → Serializer ab. Generiert; nicht überschreibbar. |
| `to_value` | `fn(&self) -> serde_json::Value` | Serialisiert zu JSON (überspringt `write_only`). Überschreibbar. |
| `many` | `fn(&[Self::Model]) -> Vec<Self>` | Batch-`from_model`. Überschreibbar. |
| `many_to_value` | `fn(&[Self::Model]) -> serde_json::Value` | Batch → JSON-Array. Überschreibbar. |
| `readable_source_fields` | `fn() -> &'static [&'static str]` | Die **Modellspalten**, die die Ausgabe direkt aus dem Modell kopiert (`source`-aufgelöst; ohne `write_only`, `skip`, berechnete und Beziehungsfelder). `?ordering=` eines ViewSet fällt auf diese zurück. Generiert. |
| `writable_fields` | `fn() -> &'static [&'static str]` | Serializer-Feldnamen, die beim Schreiben akzeptiert werden (schließt `read_only`, `skip`, `method`, `nested`, `many`, `slug` aus). |
| `writable_source_fields` | `fn() -> &'static [&'static str]` | Die **Modellspalten** der schreibbaren Felder (`source`-aufgelöst). Der Schreibpfad des ViewSet persistiert nur diese. Generiert. |
| `from_writable_json` | `fn(&Value) -> Result<Self, FormErrors>` | Baut eine Instanz aus einem Request-Body und nutzt dabei nur die schreibbaren Felder (der Rest bekommt Default-Werte); Parse-Fehler pro Feld → `FormErrors`. Generiert. |
| `validate_patch` | `fn(&Self::Model, &Value) -> Result<(), FormErrors>` | Validiert ein Teil-Update: Feldregeln laufen nur auf den Schlüsseln, die der Body sendet; der feldübergreifende Hook läuft auf der gespeicherten Zeile mit diesen Schlüsseln darübergelegt. Generiert. |
| `validate` | `fn(&self) -> Result<(), FormErrors>` | Führt die deklarativen Constraints aus, dann die Validatoren pro Feld, dann den feldübergreifenden. No-op, wenn nichts zu prüfen ist. Generiert, wenn es etwas gibt. |

„Überschreibbar“ gilt für ein von Hand geschriebenes `impl ModelSerializer`. Das
Derive schreibt seinen eigenen Impl-Block, also sind diese Methoden bei einem
abgeleiteten Serializer fest; eine inhärente Methode gleichen Namens ändert nur
direkte Aufrufe, nicht das, was ein ViewSet ausführt.

Es gibt bewusst **kein** `create` / `update` / `save` auf dem Trait —
Schreibvorgänge laufen über das ORM (`model.save(&pool)`). Wenn ein Serializer
in ein [ViewSet](viewsets.md) eingebunden ist, nutzt der Create-/Update-Pfad
`from_writable_json()` + `validate()` + `writable_source_fields()`, um den
Request zu validieren und zu filtern, bevor gespeichert wird.

---

## Feldattribute

Alles wird über `#[serializer(...)]` an jedem Feld gesteuert. Der vollständige
Satz:

| Attribut | `from_model` tut | In JSON-Ausgabe? | Schreibbar? |
|---|---|---|---|
| *(keins)* | bildet vom Modell ab | ja | ja |
| `read_only` | bildet vom Modell ab | ja | **nein** |
| `write_only` | `Default::default()` | **nein** | ja |
| `source = "x"` | bildet von `model.x` ab (benennt um) | ja | ja |
| `skip` | `Default::default()` — setze es selbst | ja | nein |
| `method = "fn"` | ruft `Self::fn(&model)` auf | ja | nein |
| `nested` | folgt einem FK → `Child::from_model(parent)` | ja | nein |
| `nested(strict)` | dasselbe, aber `from_model` panickt, wenn der FK nicht geladen wurde (ein ViewSet rendert stattdessen `null`) | ja | nein |
| `requires_perm = "codename"` | Ausgabe und Eingabe nur für einen Aufrufer mit dem Codenamen; siehe [ViewSets](viewsets.md) | je Aufrufer | je Aufrufer |
| `method = "fn", context` | die Methode erhält auch den Aufrufer: `fn(&Model, &SerializerContext)` | ja | nein |
| `many = ChildSer` | initialisiert `Vec::new()`; füllt via `set_<field>(&[Child])` | ja | nein |
| `slug = "name"` | klont `model.<source>.value()?.name` | ja | nein |
| `validate = "fn"` | Validator pro Feld, ausgeführt von `validate(&self)` | n. v. | n. v. |
| `validate_in = "fn"` an der Struct | async-Prüfung des ganzen Bodys in der Transaktion des Schreibens; siehe [Validierung](#validierung) | n. v. | n. v. |

**Gegenseitig ausschließend** (Compile-Fehler bei Kombination): `read_only` +
`write_only`; `method` + `source`; `slug` + eines von `method` / `nested` /
`many`.

**Deklarative Validatoren.** `max_length = N`, `min_length = N`, `min = N` und
`max = N` fügen einem Feld Schreibzeit-Validierung hinzu, ohne dessen
Ausgabeform zu ändern (und ein Feld ohne diese erbt die Grenzen des Modells).
Siehe [Validierung](#validierung).

`write_only` ist für rein eingehende Daten (ein Passwort, ein Einmal-Token):
vorhanden in `writable_fields()`, fehlt in der Ausgabe. `skip` ist das
gegenteilige Schlupfloch — das Feld wird nicht aus dem Modell gelesen und ist
nicht schreibbar, du befüllst es also nach `from_model` von Hand (z. B. eine
Liste von Tag-IDs, die du separat holst).

> **`write_only` transformiert den Wert nicht.** Ein `write_only`-Feld wird beim
> Schreiben akzeptiert und **wortwörtlich** persistiert — der Serializer hasht
> oder verschlüsselt es nie. Bei einem Passwort hashe es selbst (siehe
> [Passwörter](auth-passwords.md)) vor `save()`; `read_only`-Felder werden
> umgekehrt beim Schreiben stillschweigend ignoriert statt abgelehnt.

---

## Berechnete Felder

Mit `method = "fn"` wird ein Feld berechnet statt aus einer Spalte gelesen.
Deklariere das Feld und
schreibe dann eine zugehörige Funktion `fn(&Model) -> FieldType`; sie wird
während `from_model` aufgerufen:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub title: String,
    #[serializer(method = "excerpt")]
    pub excerpt: String,
}

impl PostSerializer {
    fn excerpt(model: &Post) -> String {
        model.body.chars().take(80).collect::<String>() + "…"
    }
}
```

Berechnete Felder sind ausgabeseitig (ausgeschlossen aus `writable_fields()`).

---

## Enum-Felder

Ein Enum ist eine feste Liste von Möglichkeiten, wie die Größen S, M und L. Ein
Modellfeld, das als [`TextEnum`](models.md) gespeichert wird, kommt unverändert in den
Serializer:

```rust
#[derive(rustango::TextEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Status { #[default] Draft, OnAir }

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub title: String,
    pub status: Status, // "draft" / "on_air"
}
```

```text
POST /api/posts {"title": "Hi", "status": "burnt"}
422 { "error": "validation_failed", "details": { "status": ["…"] }, … }
```

Im JSON steht der gespeicherte Name. Ein Name, der nicht in der Liste ist, gibt einen
`422`, der das Feld nennt, und das [OpenAPI](openapi.md)-Dokument listet die erlaubten
Namen. Willst du das Enum selbst beschreiben, implementiere `OpenApiSchema`; dann gilt
deine Beschreibung.

---

## Verschachtelte Serializer

`nested` bettet einen weiteren Serializer ein, indem es einem geladenen
Fremdschlüssel folgt. Der Typ des Feldes ist der Kind-Serializer:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Comment)]
pub struct CommentSerializer {
    pub id: Auto<i64>,
    pub body: String,
    #[serializer(nested)]               // reads the loaded `author` FK
    pub author: AuthorBrief,
}
```

Der FK muss bereits geladen sein (via `select_related` / ein Eager-Fetch). Ein
nullbarer `Option<ForeignKey<T>>` landet in einem `Option<Child>`-Feld, und ein
NULL wird als `null` ausgegeben. Wenn
er **nicht** geladen wurde, fällt das Feld auf `Default::default()` zurück,
statt zu panicken — die Produktion degradiert bei einem fehlenden Prefetch
elegant. In Tests nutze `#[serializer(nested(strict))]`, um diesen Fallback in
ein Panic zu verwandeln, damit ein weggelassener Prefetch erkannt wird. Zeige mit
`source` auf einen anders benannten FK:

```rust
#[serializer(nested, source = "owner")]
pub author: AuthorBrief,
```

Verschachtelte Felder sind in der Ausgabeform **schreibgeschützt** —
schreibbare verschachtelte Objekte werden noch nicht unterstützt (siehe
[Grenzen](#feinheiten-und-aktuelle-grenzen)).

---

## Sammlungen (`many`)

Für 1:n- oder M2M-Kinder deklariert `many = ChildSerializer` ein `Vec<…>`-Feld.
Da der M2M-/Related-Accessor asynchron ist, kann das Makro ihn nicht automatisch
laden; es initialisiert den Vec leer und emittiert einen
`set_<field>(&[ChildModel])`-Helfer, den du nach dem Laden der Kinder aufrufst:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostWithTags {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(many = TagBrief)]
    pub tags: Vec<TagBrief>,
}

// usage
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;   // ids, not rows
let tags = Tag::find_many(tag_ids, &pool).await?;
let mut s = PostWithTags::from_model(&post);
s.set_tags(&tags);                       // generated setter, named set_<field>
let json = s.to_value();
```

---

## Slug-Related-Felder

`slug = "name"` gibt eine Beziehung über ein lesbares Feld aus: statt einer FK-ID oder eines
vollständigen verschachtelten Objekts wird ein einzelnes benanntes Feld
ausgegeben, das aus dem geladenen Elternobjekt gezogen wird.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(slug = "name", source = "author")]   // author.name as a flat field
    pub author_name: String,
}
```

Wie nested liest es von einem geladenen FK und fällt auf den Default zurück, wenn
nicht geladen; ein NULL-`Option<ForeignKey<T>>` wird in einem `Option`-Feld als
`null` ausgegeben. Es dient nur der Anzeige (nicht schreibbar).

---

## Validierung

Drei Schichten, die alle als `rustango::forms::FormErrors` erscheinen (und bei
einem ViewSet-Schreibvorgang als `422` mit den feldbasierten Meldungen in `details`). Sie laufen in dieser
Reihenfolge: deklarative Constraints, dann Validatoren pro Feld, dann der
feldübergreifende Hook.

**Deklarative Constraints (automatisch vom Modell geerbt).**
`max_length`, `min_length`, `min` und `max` sind Feldattribute — und wenn du sie
weglässt, **erbt ein Feld die** `max_length` / `min` / `max` / `choices` **des
Modells**. So wird eine `#[rustango(max_length = 200)]`-Spalte längengeprüft ganz
ohne Serializer-Attribut. Sie werden bei
jedem schreibbaren Feld geprüft und verwandeln potenzielle
Datenbank-Constraint-`500`s in freundliche `422`s:

```rust
#[serializer(model = Widget)]
struct WidgetSerializer {
    pub code: String,               // inherits the model's max_length
    #[serializer(max_length = 4)]   // overrides the model's bound
    pub note: String,
    pub priority: i64,              // inherits the model's min / max
    pub status: String,             // inherits the model's choices
}
```

Die Meldungen lauten: `"Ensure this value has at most N
characters."`, `"Ensure this value has at least N characters."`, `"Ensure this
value is ≥ N."` / `"≤ N"` und `"Select a valid choice."` für einen nicht leeren Wert
außerhalb von `choices`. Ein leerer String auf einem Choice-Feld, das nicht `blank` ist,
scheitert stattdessen an der Prüfung des Models: ``"`` is not one of: draft, published"``. (`min_length` gibt es
nur im Serializer; `choices` wird vom Modell geerbt — es gibt kein
`choices`-Attribut.)

**Pro Feld** (benutzerdefiniert) — deklariere `validate = "fn"` und schreibe
`fn(value: &FieldType) -> Result<(), String>`:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 { Err("title must be at least 3 chars".into()) } else { Ok(()) }
    }
}
```

Das Derive generiert ein `validate(&self)`, das jeden Validator pro Feld
ausführt und Fehlschläge in einer nach Feldnamen indizierten `FormErrors`
sammelt.

**Feldübergreifend** — füge `#[serializer(validate = "cross_validate")]` am
Struct hinzu und schreibe `fn cross_validate(&self) -> Result<(), FormErrors>`.
Er läuft zuletzt, und seine Fehler verschmelzen mit den Feldfehlern. Nutze
diesen Hook, kein selbst geschriebenes inhärentes `fn validate(&self)`: ein
ViewSet ruft das `validate` des Traits auf und sieht ein inhärentes nie.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate = "cross_validate")]
pub struct PostSerializer {
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn cross_validate(&self) -> Result<(), rustango::forms::FormErrors> {
        let mut errors = rustango::forms::FormErrors::default();
        if self.title.is_empty() {
            errors.add("title", "title cannot be empty");          // field error
        }
        if self.body.starts_with(&self.title) {
            errors.add_non_field("body must not repeat the title"); // object-level error
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
```

`FormErrors` trennt **Feld**-Fehler (`add(field, msg)`, eine
`HashMap<String, Vec<String>>`) von **Nicht-Feld**-Fehlern
(`add_non_field(msg)`). Untersuche sie mit `.fields()`, `.non_field()`,
`.get(field)`, `.is_empty()` und kombiniere mit `.merge(other)`. Jenseits der
deklarativen Constraints oben (`max_length` / `min_length` / `min` / `max` /
geerbte `choices`) sind benutzerdefinierte Regeln einfache Funktionen — es gibt
keine `email`-/Regex-Magie, was die benutzerdefinierte Validierung explizit und
testbar hält. Außerhalb eines ViewSet rendert das Framework die Feld-Map nicht
für dich. `?` in einen `RustangoError` antwortet mit `422`, aber mit den Fehlern
als eine Textmeldung. Für die Form `{field: [msgs]}`, die ein ViewSet liefert,
baue den `422`-Body selbst aus `.fields()` und `.non_field()`.

Bei einem Teil-Update (`PATCH`) ruft ein ViewSet stattdessen `validate_patch`
auf: Feldregeln laufen nur auf den Schlüsseln, die der Body sendet, und der
feldübergreifende Hook sieht die gespeicherte Zeile mit diesen Schlüsseln
darübergelegt.

**Eine Prüfung, die die Datenbank fragt** — `validate` kann keine Abfrage ausführen.
`validate_in` kann es: eine `async fn`, die in der Transaktion des Schreibens läuft, nachdem
die einfachen Prüfungen bestanden sind.

```rust
use rustango::api::serializer::ValidateCtx;
use rustango::http::api_errors::ApiError;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate_in = "title_is_free")]
pub struct PostIn { pub title: String }

impl PostIn {
    async fn title_is_free(&self, ctx: &mut ValidateCtx<'_>) -> Result<(), ApiError> {
        let mut same = Post::objects().where_(Post::title.eq(self.title.clone()));
        if let Some(SqlValue::I64(id)) = ctx.key() {
            same = same.where_(Post::id.ne(*id)); // die Zeile selbst zählt nicht
        }
        let found = same.count_on(ctx.tx()).await;
        match found.map_err(|e| ApiError::internal(e.to_string()))? {
            0 => Ok(()),
            _ => Err(ApiError::validation("invalid input")
                .with_details(serde_json::json!({ "title": ["is already taken"] }))),
        }
    }
}
```

```text
POST /api/posts {"title": "Hello"}
422 { "error": "validation_failed", "details": { "title": ["is already taken"] }, … }
```

- Sie läuft bei Create, Bulk-Create, PUT und PATCH eines ViewSets. Bei einem PATCH ist `self`
  die gespeicherte Zeile mit den gesendeten Änderungen.
- `ctx.tx()` ist die Transaktion, `ctx.key()` der Schlüssel der geänderten Zeile (`None` beim
  Anlegen), und `ctx.parts()`, `ctx.user_id()` und `ctx.is_superuser()` sagen, wer fragt.
- Behalte auch den Unique-Constraint in der Datenbank: Zwei Anfragen können im selben Moment
  prüfen, und nur die Datenbank sieht beide.

---

## Unique-together-Validierung

Um vor dem Speichern zu prüfen, dass eine Kandidatenzeile nicht mit einem
Unique-Index über mehrere Spalten kollidiert, rufe
`check_unique_together` auf (es nimmt zuletzt einen `&Pool` oder eine
offene `&mut PoolTx`, um in der Transaktion zu prüfen, und funktioniert auf jedem Backend):

```rust
use std::collections::HashMap;
use rustango::core::SqlValue;
use rustango::api::serializer::check_unique_together;

let mut values: HashMap<&'static str, SqlValue> = HashMap::new();
values.insert("org_id",  SqlValue::I64(self.org_id));
values.insert("user_id", SqlValue::I64(self.user_id));

// None on insert; Some(&pk) on update so the row doesn't clash with itself.
check_unique_together(Membership::SCHEMA, &values, None, &pool).await?;
```

Es durchläuft die deklarierten Unique-Indexe des Modells über mehrere Spalten
und gibt `Err(FormErrors)` mit einem Nicht-Feld-Fehler pro Kollision zurück
(`"The fields a, b must be unique together."`). Einspaltiges `unique` wird der
Konfliktbehandlung des Inserts überlassen; partielle
(`unique_when`)-Indexe werden übersprungen. Ein Constraint, dessen Spalte in
`values` fehlt oder auf `SqlValue::Null` steht, wird ebenfalls übersprungen,
da ein NULL nie kollidiert. Eine fehlgeschlagene Abfrage liefert `Err` statt
„keine Kollision“.

---

## Hyperlink-Ausgabe

Für eine verlinkte Form (Ressourcen-URLs statt
nackter IDs) nachbearbeiten zwei Helfer das JSON:

```rust
use rustango::api::serializer::{hyperlink_url, hyperlinked_to_value};
use std::collections::HashMap;

let base = PostSerializer::from_model(&post).to_value();

let mut fk_templates = HashMap::new();
fk_templates.insert("author_id", "/api/users/{pk}");

let out = hyperlinked_to_value(base, "/api/posts/{pk}", "id", &fk_templates);
// → { "url": "/api/posts/42", "author_id_url": "/api/users/7", "id": 42, ... }
```

`hyperlink_url(template, &pk)` ersetzt jedes `{pk}`, kodiert als ein Pfadsegment;
`hyperlinked_to_value` fügt ein `url` auf oberster Ebene plus ein `<fk>_url` pro
Template hinzu (Null-FK → Null-URL). Die ursprünglichen `id`/`<fk>_id`-Schlüssel
bleiben erhalten (entferne sie danach, wenn du sie loswerden willst).

---

## Listen serialisieren

`many_to_value(&models)` gibt ein JSON-Array serialisierter Objekte zurück.
ViewSets verpacken eine Seite davon in den Standard-Umschlag:

```json
{ "count": 100, "page": 1, "page_size": 20, "last_page": 5, "results": [ { … }, { … } ] }
```

(Das ist der Standard-Umschlag mit Seitennummern; siehe
[Pagination](viewsets.md#paginierung) für die Cursor- und
Limit/Offset-Formen.)

---

## Einen Serializer mit einem ViewSet verwenden

Binde einen Serializer in ein [ViewSet](viewsets.md) ein, und er steuert die
gesamte REST-Ressource — **Ausgabe und Eingabe**, auf jedem Backend
(PostgreSQL, MySQL, SQLite):

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, title, body", serializer = crate::PostSerializer, ordering = "-published_at")]
pub struct PostViewSet;
// or, on the builder: ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).serializer::<PostSerializer>()…
```

- **Ausgabe** — `list` / `retrieve` / `create` / `update`-Antworten rendern
  über `from_model`, sodass `source` / `method` / `read_only` / `write_only`
  das JSON formen.
- **Eingabe** — `create` / `update` führen das `validate()` des Serializers aus
  (ein Fehlschlag ist ein `422` mit `details` = `{field: [msgs]}`), und nur
  schreibbare Felder werden geschrieben — `read_only`-/berechnete Felder, die
  ein Client postet, werden ignoriert, `source`-aufgelöst auf die Modellspalte.

Das ViewSet steuert dies über drei `ModelSerializer`-Methoden, die das Derive
generiert: `validate()`, `writable_source_fields()` und `from_writable_json()`.
Siehe den [ViewSets-Leitfaden](viewsets.md#die-serializer-ehe-eingabe--ausgabe)
für das vollständige Verhalten und ein durchgearbeitetes Beispiel.

Du kannst einen Serializer auch **eigenständig** verwenden — bilde eine Zeile ab
und gib ihr JSON aus jedem beliebigen Handler aus:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");
let body = PostSerializer::from_model(&post).to_value();   // shaped JSON
```

---

## Validierung in einem eigenen Handler

Außerhalb eines ViewSet leitet der Serializer `serde::Deserialize` ab, sodass du
einen Request-Body in ihn parsen, `.validate()` ausführen und — bei Erfolg — die
Daten auf ein Modell abbilden und `save(&pool)` kannst. `from_writable_json()`
baut eine Instanz nur aus den schreibbaren Schlüsseln (schreibgeschützte /
berechnete Felder bekommen Default-Werte), und `writable_fields()` /
`writable_source_fields()` sagen dir, welche Schlüssel akzeptiert werden — dieselbe
Maschinerie, die das ViewSet intern nutzt.

---

## OpenAPI-Schemata

Mit aktivem `openapi`-Feature emittiert das Derive zusätzlich eine
`OpenApiSchema`-Impl: Feldtypen bilden auf JSON-Schema-Typen ab, `Option<T>` wird
nullable-und-nicht-erforderlich, und `write_only`-Felder werden aus dem
Antwortschema ausgeschlossen. Das speist die generierten API-Docs — kein
separates Schema zu pflegen.

> **Vertiefung:** [OpenAPI](openapi.md) — verwandle dieses Schema (plus die
> CRUD-Pfade deines ViewSet) in eine vollständige OpenAPI-3.1-Spec, die mit
> Swagger UI / Redoc ausgeliefert wird.

---

## Scaffolding

Generiere ein Serializer-Gerüst mit der manage-CLI:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Es schreibt ein Startmodul, das du ausfüllst:

```rust
//! Auto-scaffolded by `manage make:serializer PostSerializer`.

use rustango::sql::Auto;
use rustango::Serializer;

use crate::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    // A serializer field must match its model field's type exactly.
    // ...
    #[serializer(read_only)]
    pub id: Auto<i64>,
    // pub title: String,
    // #[serializer(source = "body")]   // publish under a different name
    // pub content: String,
}
```

Die Datei landet in `src/post_serializer.rs`; `--model` ist standardmäßig `Post`,
und eine vorhandene Datei wird nie überschrieben. Registriere dann das Modul:
`pub mod post_serializer;` in `src/lib.rs` (oder `mod post_serializer;` in
`src/main.rs`, wenn das Projekt keine `lib.rs` hat). Der Befehl gibt die
einzufügende Zeile aus.

---

## Berechtigungen, Kontext und Prefetch

Zwei Dinge brauchen das Feature `tenancy`. `#[serializer(requires_perm = "codename")]` lässt das Feld aus der Ausgabe weg, außer der angemeldete Nutzer hält den Codenamen, und ein Schreibzugriff, der es sendet, ist ein `403`. `#[serializer(method = "fn", context)]` erhält einen `SerializerContext` mit dem Nutzer und seinen Codenamen. Beide lesen den Nutzer, den ein ViewSet aus dem Request nimmt; ohne `tenancy` gibt es ihn nicht, daher ist ein `requires_perm`-Feld immer verborgen und ein Schreibzugriff, der es sendet, immer `403`, auch für einen Superuser. `context` sieht ebenfalls keinen Nutzer. Nutze sie mit einem ViewSet auf `tenant_router` (siehe [ViewSets](viewsets.md)).

Ein `nested`- oder `many`-Feld liest Relationen, die die Abfrage schon geladen hat: Füge `select_related` / `prefetch_related` am ViewSet hinzu (siehe [ViewSets](viewsets.md)); eine nicht geladene Relation wird als `null` oder leere Liste ausgegeben.

Der Kontext liest auch die Anfrage: `ctx.header("accept-language")`, `ctx.query("expand")` und `ctx.extension::<T>()` (siehe [ViewSets](viewsets.md#für-den-aufrufer-rendern)).

---

## Schlüssel mit `#[serde(...)]` umbenennen und verstecken

Der JSON-Schlüssel ist der Name des Felds. Für einen anderen, zum Beispiel `type`,
ein reserviertes Wort in Rust, setze `#[serde(rename = "…")]` auf das Feld:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Ticket)]
pub struct TicketSerializer {
    #[serde(rename = "type")] // im JSON steht "type", die Modellspalte bleibt `kind`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")] // kein Schlüssel "note", wenn es leer ist
    pub note: Option<String>,
}
```

`{ "type": "bug" }` ist dann die Ausgabe, und auch das, was ein ViewSet vom Client
liest. Das Derive versteht `rename`, `skip`, `skip_serializing`,
`skip_deserializing` und `skip_serializing_if` auf einem Feld und `rename_all =
"camelCase"` auf dem Struct. Sie wirken gleich in `to_value()`, in einem ViewSet
und in deinem eigenen `Json(out)`. `source` ist die andere Richtung: Das Feld hat
seinen eigenen Namen, und `source` sagt, welche Modellspalte es füllt.

---

## Feinheiten und aktuelle Grenzen

Ein paar scharfe Kanten und Schlupflöcher, die man kennen sollte:

- **Bedingte Felder.** Es gibt keine Feldauswahl zur Laufzeit (Felder sind zur
  Compile-Zeit fixiert). Ein leeres `Option<T>`-Feld wird als `null` ausgegeben;
  mit `#[serde(skip_serializing_if = "Option::is_none")]` fehlt es stattdessen.
- **Benutzerdefinierte Ausgabeform.** Für ein vollständig maßgeschneidertes
  JSON-Objekt bearbeite das Ergebnis von `to_value()` nach, oder schreibe
  `impl ModelSerializer` von Hand (mit eigenem `serde::Serialize`) statt es
  abzuleiten.
- **Schreibbare verschachtelte Objekte** werden nicht unterstützt — `nested` /
  `many` / `slug`-Felder sind ausgabeseitig. Nimm Schreibvorgänge als skalare
  IDs entgegen und löse sie selbst auf.
- **Eingebaute Validatoren sind nur Länge/Bereich/Auswahl** — `max_length` /
  `min_length` / `min` / `max` (und geerbte `choices`) sind deklarativ; andere
  Regeln (`email`, Regex, …) sind Funktionen, die du schreibst (siehe
  [Validierung](#validierung)).
- **Ein Validator pro Feld je Feld.** Für mehrere Regeln an einem Feld
  kombiniere sie in der Funktion dieses Feldes, oder füge einen
  Container-Hook `validate = "fn"` hinzu.
- **Der Serializer persistiert nicht.** Abbilden → validieren → die Daten an das
  ORM übergeben; es gibt kein `serializer.save()`.

---

## Probier es aus

Der minimale Serializer ist Teil des
[`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)-Beispiels
(Schritt 13 des Getting-Started-Leitfadens). Das vollständige Verhalten des
Derive — die Feldattribute, berechnete/verschachtelte/many-Felder und beide
Validierungsschichten — wird durch die eigenen Unit-Tests des Frameworks
abgedeckt (keine Datenbank nötig):

```bash
cd crates/rustango
cargo test --test serializer_derive          # field attrs, method, nested, many, slug, OpenAPI
cargo test --test serializer_cross_validate  # per-field + cross-field validation aggregation
```

---

## Siehe auch

- [ViewSets](viewsets.md) — binde einen Serializer in eine JSON-CRUD-API ein.
- [HTML-Views](html-views.md) — die serverseitig gerenderte Alternative zu einer JSON-API.
- [OpenAPI](openapi.md) — die Felder eines Serializers werden zu einem Component-Schema.
- [ORM-Kochbuch](orm.md) — die Modelle, von denen Serializer abbilden.
