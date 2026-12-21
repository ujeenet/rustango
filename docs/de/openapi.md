# OpenAPI

**Rustango** generiert eine **OpenAPI-3.1**-Spec für deine API und liefert sie
mit Swagger UI / Redoc aus — keine von Hand zu pflegenden Annotationen. Richte
den Generator auf die Serializer und ViewSets, die du bereits geschrieben hast:
die Feldschemata kommen aus `#[derive(Serializer)]`, die CRUD-Pfade kommen aus
deinem ViewSet, und ein einzeiliger Router hängt `/openapi.json` + eine
interaktive Docs-Seite ein. Wenn du volle Kontrolle brauchst, lassen dich
dieselben Typen jede beliebige Spec von Hand bauen.

[![Rustango OpenAPI: Serializer-Felder werden zu einem Component-Schema, das ViewSet wird zu CRUD-Pfaden, und openapi_router liefert /openapi.json + Swagger UI aus](../img/openapi.png)](../img/openapi.png)

> **Quelle:** `rustango::api::openapi` (`OpenApiSpec`, `Schema`, `OpenApiSchema`,
> `PathItem`, `Operation`, `SecurityScheme`, `router::openapi_router`) und
> `ViewSet::openapi_paths` — hinter dem `openapi`-Feature (in `batteries`, nicht im Standardsatz;
> es bringt axum mit, der Viewer-Router braucht kein `admin`).
>
> **Lauffähige Version:** jedes Snippet unten ist aus dem getesteten
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/tests/openapi.rs)-Beispiel
> kopiert — `cargo test -p getting_started_blog --test openapi`. Die Builder-,
> Schema- und Router-Typen werden zusätzlich durch die eigenen Unit-Tests des
> Frameworks abgedeckt (`crates/rustango/src/api/openapi/`).

> **Neu bei einem Begriff hier?** *OpenAPI*, *schema*, *serializer*, *ViewSet* —
> siehe das [Glossar](glossary.md).

---

## Inhaltsverzeichnis
- [Schnellstart](#schnellstart) — generieren + ausliefern auf einem Bildschirm
- [Schemata aus Serializern](#schemata-aus-serializern) · [Pfade aus ViewSets](#pfade-aus-viewsets)
- [Ausliefern](#die-spec-ausliefern-swagger-ui--redoc) · [Eine Spec von Hand bauen](#eine-spec-von-hand-bauen)
- [Security-Schemata](#security-schemata) · [Der `Schema`-Builder](#der-schema-builder)
- [Anmerkungen & Grenzen](#anmerkungen-und-grenzen)

---

## Schnellstart

Generiere ein Component-Schema aus einem Serializer, CRUD-Pfade aus einem
ViewSet und hänge dann den Viewer ein:

```rust
use rustango::core::Model;                  // brings `Post::SCHEMA` into scope
use rustango::api::openapi::{OpenApiSpec, OpenApiSchema, SecurityScheme};
use rustango::api::openapi::router::openapi_router;
use rustango::api::viewset::ViewSet;

let mut spec = OpenApiSpec::new("Blog API", "1.0.0")
    .description("Demo of rustango's OpenAPI generation")
    .server("https://api.example.com", "Production")
    .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
    .require_security("bearerAuth", [])                  // global default
    .add_schema("Post", PostSerializer::openapi_schema()); // from #[derive(Serializer)]

// CRUD path items straight off the ViewSet:
for (path, item) in ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).openapi_paths("/api/posts", "Post") {
    spec = spec.add_path(path, item);
}

// Mount /openapi.json + /docs (Swagger UI) + /redoc:
let app = axum::Router::new().merge(openapi_router(spec));
```

Rufe `/docs` für Swagger UI auf, `/redoc` für Redoc, oder hole das rohe
`/openapi.json` für die Codegenerierung (`openapi-generator`, `oapi-codegen`
usw.).

---

## Schemata aus Serializern

Mit aktivem `openapi`-Feature emittiert `#[derive(Serializer)]` zusätzlich eine
[`OpenApiSchema`]-Impl, sodass jeder Serializer zu einem Component-Schema wird:

```rust
use rustango::api::openapi::OpenApiSchema;

let schema = PostSerializer::openapi_schema();   // -> rustango::api::openapi::Schema
spec = spec.add_schema("Post", schema);
```

Das Schema spiegelt die **API-Form** wider, nicht die rohe Tabelle: umbenannte
Felder (`#[serializer(source = "body")]` → `content`), `read_only`- /
`write_only`-Sichtbarkeit, berechnete Methodenfelder und verschachtelte
Serializer tragen sich alle durch. Feldtypen bilden automatisch ab:

| Rust-Feld | OpenAPI |
|---|---|
| `i32` / `i64` | `integer` (`int32` / `int64`) |
| `f32` / `f64` | `number` (`float` / `double`) |
| `String`, `&str` | `string` |
| `bool` | `boolean` |
| `Vec<T>` / `[T; N]` | `array` von `T` |
| `Option<T>` | `T`, als `nullable` markiert |
| `chrono::DateTime<Utc>` | `string` / `date-time` |
| `chrono::NaiveDate` | `string` / `date` |
| `uuid::Uuid` | `string` / `uuid` |
| `Auto<T>` | wie `T` (serverseitig zugewiesen) |
| `HashMap<String, V>` | `object` mit `additionalProperties` |
| `serde_json::Value` | frei geformt (beliebig) |

Für einen **benutzerdefinierten Feldtyp** implementiere `OpenApiSchema` einmal,
und es funktioniert überall dort, wo dieser Typ auftaucht:

```rust
struct Money { cents: i64 }

impl rustango::api::openapi::OpenApiSchema for Money {
    fn openapi_schema() -> rustango::api::openapi::Schema {
        rustango::api::openapi::Schema::integer().description("amount in cents")
    }
}
```

> Siehe den [Serializer-Leitfaden](serializers.md#openapi-schemata) für die
> Feldattribute, die die Ausgabe formen.

---

## Pfade aus ViewSets

`ViewSet::openapi_paths(prefix, schema_ref)` gibt die `(path, PathItem)`-Paare
für die sechs standardmäßigen CRUD-Operationen zurück — list, create, retrieve,
update, partial update, delete — verdrahtet, um auf ein registriertes
Component-Schema zu verweisen:

```rust
for (path, item) in ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .filter_fields(&["author_id", "status"])
    .search_fields(&["title", "body"])
    .openapi_paths("/api/posts", "Post")
{
    spec = spec.add_path(path, item);
}
```

Es erzeugt `/api/posts` (GET list, POST create) und `/api/posts/{pk}` (GET, PUT,
PATCH, DELETE), und es bleibt mit der Konfiguration des ViewSet synchron:

- **Pagination** → die passenden Query-Parameter + der Umschlag der
  Listenantwort für den konfigurierten Stil (`page`/`page_size`, `cursor` oder
  `limit`/`offset`).
- **Filtering / Suche / Sortierung** → ein `?field=`-Query-Parameter pro
  `filter_fields` (mit den verfügbaren `__gt`/`__in`/…-Lookups beschrieben) plus
  `?search=`, wenn konfiguriert, und `?ordering=` (unten).
- **`read_only()`** → die Schreiboperationen (POST/PUT/PATCH/DELETE) werden
  weggelassen.
- **Auswahlwerte** → ein `choices`- oder `text_enum`-Feld trägt ein `enum` seiner
  gespeicherten Namen (die Aliase eines Enums stehen nicht darin).
- **Bodies und Fehler** → Create, PUT und PATCH nehmen JSON-Bodies an (mit
  `accept_forms()` auch urlencoded) und dokumentieren `422 validation_failed`,
  `400` für einen fehlerhaften Body, `413` für einen zu großen und `415` für einen
  anderen Typ. Die Create-Operation
  beschreibt die Bulk-Array-Form in ihrem Text (die Schemas bleiben eine Zeile).
  List dokumentiert ein `400`, wenn seine Filter einen Wert ablehnen können;
  Retrieve und DELETE dokumentieren `400` für einen fehlerhaften pk.
- **Gates** → `403` (und `401` mit `tenancy`) bei einer Aktion mit
  Berechtigungs-Codenames und `429` mit `Retry-After` bei einer Aktion mit
  Throttle.
- **Ein Serializer pro Aktion** → Listenzeilen verweisen auf `<Name>List`, wenn die
  Liste einen eigenen Serializer hat, alles andere auf `<Name>`.
  `vs.openapi_schemas("Post")` liefert die Namen mit ihren Schemas; gib jedes an
  `add_schema`.
- **Envelope** → `.envelope(..)` steht in jeder Erfolgsantwort: der Body unter
  seinem Schlüssel, jede Konstante als `enum` mit einem Wert.
- **List-Parameter** → `.page_size_param(name)` erscheint unter dem neuen Namen;
  `page_size` nennt die echte `max_page_size`-Obergrenze.
  `?ordering=` wird bei jedem ViewSet aufgeführt außer bei cursor-paginierten,
  die immer nach der Cursor-Spalte sortieren. Binärfelder sind `format: hex`, so
  wie der Server sie liest und schreibt.
- **Pfadparameter** → `{pk}`, typisiert aus dem Primärschlüssel des Modells;
  `.pk_param(name)` benennt ihn um.
- **`operationId`** → `list_post`, `create_post`, `retrieve_post`, `update_post`,
  `partial_update_post`, `destroy_post` (Aktion + Schemaname in snake_case).

> Das ViewSet selbst wird im [ViewSets-Leitfaden](viewsets.md) dokumentiert.

---

## Die Spec ausliefern (Swagger UI / Redoc)

`openapi_router(spec)` hängt drei Routen ein:

| Route | Liefert |
|---|---|
| `GET /openapi.json` | die Spec als JSON (`application/json`) |
| `GET /docs` | Swagger UI (interaktives „try-it-out“) |
| `GET /redoc` | Redoc (saubere Drei-Panel-Referenz) |

```rust
let app = axum::Router::new()
    .merge(PostViewSet::router("/api/posts", pool.clone()))
    .merge(openapi_router(spec));        // adds /openapi.json, /docs, /redoc
```

Die Viewer-Seiten sind winzige HTML-Hüllen, die Swagger UI / Redoc von einem CDN
laden (`unpkg` / `jsdelivr`), jeweils auf eine exakte Version mit
Subresource-Integrity-Hash festgelegt — es wird kein JS in **Rustango** gebündelt.
Sie laden die Spec relativ zu sich selbst, also kann der Router unter jedem Präfix
liegen. Für
ein Air-Gapped-Deployment schreibe `spec.to_json()` beim Start in eine Datei und
hoste die Viewer-Assets aus deinem eigenen Static-Verzeichnis selbst.

---

## Eine Spec von Hand bauen

Wenn deine API nicht ViewSet-förmig ist, baue die Spec direkt — dieselben Typen,
volle OpenAPI-3.1-Treue:

```rust
use rustango::api::openapi::{OpenApiSpec, PathItem, Operation, Response, Parameter, Schema};

let spec = OpenApiSpec::new("My API", "1.0.0")
    .description("Customer-facing public API")
    .add_schema("Post", Schema::object()
        .property("id", Schema::integer())
        .property("title", Schema::string())
        .required(["id", "title"]))
    .add_path("/posts/{id}", PathItem::new()
        .parameter(Parameter::path("id", Schema::integer()))
        .get(Operation::new()
            .summary("Get a post")
            .operation_id("get_post")
            .tag("posts")
            .response("200", Response::new("OK")
                .json_content(Schema::ref_("Post")))
            .response("404", Response::new("not found"))));

let json = spec.to_json();   // pretty-printed OpenAPI 3.1
```

`OpenApiSpec` nimmt außerdem `.contact(...)`, `.license(...)`, `.add_tag(...)`
und mehrere `.server(...)`-Einträge entgegen. `Operation` bietet `.description`,
`.parameter`, `.request_body(RequestBody::json(..) / ::form(..))` und
`.deprecated()`; `Parameter` hat die Konstruktoren `path` / `query` / `header`;
`Response` bietet `.header(name, schema)`.

---

## Security-Schemata

Deklariere, wie sich die API authentifiziert, und fordere dann ein Schema global
(Overrides pro Operation gewinnen):

```rust
use rustango::api::openapi::SecurityScheme;

let spec = OpenApiSpec::new("API", "1.0")
    .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
    // Framework API keys arrive as `Authorization: Bearer <prefix>.<secret>`.
    .add_security_scheme("apiKey", SecurityScheme::bearer("ApiKey"))
    .require_security("bearerAuth", []);     // default for every operation
```

Helfer: `SecurityScheme::bearer(fmt)`, `basic()`, `api_key_header(name)`,
`api_key_query(name)`, `oauth2_authorization_code(auth_url, token_url, scopes)`.
An einer `Operation` markiert `.no_security()` einen öffentlichen Endpunkt und
`.require_security(scheme, scopes)` überschreibt den globalen Default. Diese
passen zu **Rustango**s eigener Auth (siehe den
[Security-Leitfaden](security.md#benutzer-authentifizieren)): JWT → `bearer`,
API-Keys → `bearer` (gesendet als `Authorization: Bearer`, nicht `X-API-Key`),
OAuth2 → `oauth2`.

---

## Der `Schema`-Builder

`Schema` ist ein flüssiger JSON-Schema-Builder (OpenAPI-3.1-Teilmenge):

```rust
Schema::object()
    .property("id", Schema::integer())                       // int64
    .property("email", Schema::email())                      // string/email
    .property("status", Schema::string().enum_(["draft", "published"]))
    .property("tags", Schema::array_of(Schema::string()))
    .property("created", Schema::datetime().nullable())
    .required(["id", "email"]);
```

Typkonstruktoren: `string` · `integer` / `int32` · `number` · `boolean` ·
`object` · `array_of(..)` · `any_object` · `datetime` / `date` / `time` · `uuid`
· `decimal` · `binary` · `email` · `uri` · `ref_("Name")`. Modifikatoren:
`.property`, `.required`, `.nullable`, `.enum_`, `.format`, `.description`,
`.example`, `.default_value`, `.min_length` / `.max_length`, `.minimum` /
`.maximum`.

---

## Anmerkungen und Grenzen

- **Es ist OpenAPI 3.1** (`"openapi": "3.1.0"`), was sich an JSON Schema 2020-12
  ausrichtet — die meisten modernen Werkzeuge konsumieren es direkt. **Eine
  QUERY-Operation hebt die Spec auf `3.2.0`**, weil das die Version ist, die die
  Methode definiert: `PathItem::query` setzt sie für das ganze Dokument. Liest
  dein Tooling nur 3.1, ist das die eine Sache, die ihm die Version unter den
  Füßen ändert — siehe [query-method](query-method.md).

  Ein ViewSet hängt eine QUERY-Route ein, **beschreibt sie aber standardmäßig
  nicht**, sodass das generierte Dokument bei 3.1.0 bleibt. Schalte es ein, wenn
  deine Toolchain 3.2 liest:

  ```rust,ignore
  ViewSet::for_model(Post::SCHEMA, &["id", "title"]).openapi_query(true)
  ```

  Die Route wird in jedem Fall bedient; das Flag entscheidet nur, ob das
  Dokument sie erwähnt und welche Version es deshalb angeben muss.
- **Der Viewer-Router braucht nur `openapi`** (bringt axum mit), nicht `admin`:
  `axum::Router::new().merge(openapi_router(spec))` liefert `/openapi.json`,
  `/docs` und `/redoc` für handgeschriebene Routen.
- **Viewer laden von einem CDN** — in Ordnung für interne/Dev-Docs; hoste die
  Assets selbst für Offline- oder CSP-gesperrte Deployments.
- **`openapi_paths` deckt die Standard-CRUD-Form ab.** Benutzerdefinierte
  Aktionen oder von Hand gebaute Endpunkte fügst du mit `add_path` hinzu (Abschnitt
  „Von Hand bauen“ oben).
- Regeneriere Client-SDKs aus `/openapi.json` in der CI, damit sie nie vom Server
  abdriften.
