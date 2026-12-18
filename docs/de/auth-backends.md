# Auth-Backends

Ein **Auth-Backend** beantwortet eine einzige Frage: *wer ist der Benutzer bei
einer eingehenden Anfrage?* **Rustango** lässt Sie mehrere davon stapeln — HTTP
Basic, API-Schlüssel, JWT — zu einer Kette, die die Auth-Middleware der Reihe
nach durchprobiert, sodass eine Anwendung Menschen und Maschinen auf denselben
Routen akzeptieren kann. Die Kette ist eine reine Konfigurationsliste, an axum
verdrahtet. Kombinieren Sie es mit `require_auth` / `require_perm`, um Routen
abzusichern, und dem `CurrentUser`-Extraktor, um das Ergebnis zu lesen.

[![Auth-Backends in Rustango: eine Anfrage durchläuft eine Kette von Backends (ModelBackend, ApiKeyBackend, JwtBackend); das erste, das den Anmeldenachweis erkennt, gewinnt und injiziert CurrentUser, dann prüft require_perm einen Codename](../img/auth-backends.png)](../img/auth-backends.png)

> **Ein Begriff hier neu?** *Backend*, *Middleware*, *Extraktor*,
> *Berechtigungs-Codename* — siehe das [Glossar](glossary.md).

> **Quelle:** `rustango::tenancy::auth_backends` (`AuthBackend`, `ModelBackend`,
> `ApiKeyBackend`, `JwtBackend`, `AuthError`) und
> `rustango::tenancy::RouterAuthExt`, `rustango::auth::{AuthenticatedUser, CurrentUser}` — hinter dem Feature
> `tenancy`.
>
> **Ausführbare Version:** jeder Ausschnitt ist aus
> [`auth_backends_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_backends_doc.rs)
> kopiert (`cargo test -p rustango --features sqlite,tenancy --test auth_backends_doc`).

## Inhaltsverzeichnis

- [Die Kette](#die-kette) · [Die eingebauten Backends](#die-eingebauten-backends)
- [Routen absichern: require_auth](#routen-absichern-require_auth)
- [Den Benutzer lesen: CurrentUser](#den-benutzer-lesen-currentuser)
- [Berechtigungen: require_perm](#berechtigungen-require_perm)
- [Siehe auch](#siehe-auch)

---

## Die Kette

Sie übergeben `require_auth` einen `Vec<Arc<dyn AuthBackend>>`. Bei jeder Anfrage
probiert die Middleware sie **der Reihe nach** durch:

- das **erste** Backend, das den Anmeldenachweis erkennt, gewinnt (gibt den
  Benutzer zurück);
- ein Backend, das ihn nicht erkennt, gibt „keiner" zurück, und das nächste wird
  probiert;
- wenn ein Backend hart fehlschlägt, stoppt die Kette mit diesem Fehler: ein
  inaktives Konto mit *gültigem* Credential ist `403`, eine Sperre `429` (oder
  `503`, wenn das Passwort-Hashing ausgelastet ist), ein ungültiges Token `401`;
- wenn keines passt, erhält die Anfrage `401` (mit `require_auth`) oder fährt
  anonym fort (mit `optional_auth`).

```rust
use std::sync::Arc;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),    // HTTP Basic  → humans
    Arc::new(ApiKeyBackend),   // Bearer key  → machines
];
```

---

## Die eingebauten Backends

| Backend | Anmeldenachweis, den es liest | Identifiziert einen Benutzer über |
|---|---|---|
| `ModelBackend` | `Authorization: Basic <base64(user:pass)>` | Benutzername + argon2id-Passwortprüfung gegen `rustango_users` |
| `ApiKeyBackend` | `Authorization: Bearer <prefix.secret>` | die Tabelle `rustango_api_keys` (siehe [API-Schlüssel](auth-api-keys.md)) |
| `JwtBackend` | `Authorization: Bearer <jwt>` | ein signiertes HS256-Token (siehe [JWT](auth-jwt.md)) |

`ApiKeyBackend` und `JwtBackend` lesen beide `Bearer` und unterscheiden anhand der
Form (das erste Punkt-Segment eines API-Schlüssels ist genau 8 Zeichen lang).
Ein `Bearer`-Wert in JWT-Form, der die Prüfung nicht besteht, ist ein hartes
`401` und geht nicht an das nächste Backend. `ModelBackend` zählt falsche
Passwörter pro Mandant, IP und Benutzername; wiederholtes Raten bekommt `429`.
Konstruieren Sie `JwtBackend` mit einem Geheimnis von **mindestens 32 Byte**
(es nimmt ein `SessionSecret`; `SessionSecret::try_from(bytes)` lehnt einen kürzeren Schlüssel ab):

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::auth_backends::JwtBackend;

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),
    Arc::new(JwtBackend::new(SessionSecret::try_from(jwt_key_bytes)?)),
];
```

Auf einer Tenant-Route müssen die Claims `tenant` und `org_id` des Tokens zum aufgelösten Tenant passen,
und MCP-Agent-Token (`kind`-Claim) werden abgewiesen. Prägen Sie mit dem `JwtAuth`-Login
oder `JwtBackend::issue_for_tenant`; `issue`-Token gelten nur ohne aufgelösten Tenant.
Direkt nach einem Logout-all prägen Sie mit `issue_for_user` / `issue_for_tenant_user`:
ein `issue`-Token aus dieser Sekunde wird abgewiesen.

`JwtBackend` akzeptiert die Access-Token, die `JwtLifecycle` ausstellt, und
weist dessen Refresh-Token zurück — beide sind bis auf `typ` auf der Leitung
identisch, ein als Bearer vorgelegter Refresh-Token wäre also ein
Zugangsnachweis mit Tagen statt Minuten Lebensdauer. Seine Token tragen `iat` und
enden darum auch mit Logout-all und Passwortwechsel; für eine Tenant-Route prägen Sie
sie mit `issue_pair_for_tenant`. Direkt nach einem Logout-all prägen Sie mit
`issue_pair_for_user` / `issue_pair_for_tenant_user`. Ein Token ohne `iat` wird abgewiesen.

**Widerruf ist standardmäßig an.** Wie ein standardmäßiges `JwtLifecycle` prüft
`JwtBackend` die Registry des Tenant-Kontexts der Anfrage (ein indiziertes `EXISTS`
pro Token mit `jti`), ein von `/api/auth/logout` widerrufener Token wird also sofort
abgelehnt. Außerhalb einer Tenant-Anfrage wird jeder Token mit `jti` abgelehnt, bis
Sie einen Speicher übergeben, und zwar denselben wie der Lifecycle:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let lifecycle = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let backend = JwtBackend::new(secret).with_jti_store(Arc::clone(&shared));
```

Es muss *derselbe* Speicher sein. Zwei Instanzen zu verdrahten sieht
konfiguriert aus und erzwingt nichts: Logout schreibt in den einen, die
Verifikation liest den anderen. Siehe
[Widerruf und der JTI-Speicher](auth-jwt-api.md#widerruf-und-der-jti-speicher).

Schreiben Sie ein eigenes Backend, indem Sie den Trait implementieren (eine
einzige async-Methode, die die `Parts` der Anfrage inspiziert und
`Option<AuthenticatedUser>` zurückgibt):

```rust
use async_trait::async_trait;   // add `async-trait` to your Cargo.toml
use axum::http::request::Parts;
use rustango::sql::Pool;
use rustango::auth::AuthenticatedUser;
use rustango::tenancy::auth_backends::{AuthBackend, AuthError};

struct HeaderBackend;

#[async_trait]
impl AuthBackend for HeaderBackend {
    async fn authenticate(&self, parts: &Parts, _pool: &Pool)
        -> Result<Option<AuthenticatedUser>, AuthError>
    {
        // ...inspect parts.headers, return Some(AuthenticatedUser::new(id, username)) or Ok(None)
        Ok(None)
    }
}
```

---

## Routen absichern: require_auth

`RouterAuthExt` fügt die Middleware hinzu. `require_auth` weist anonyme Anfragen
mit `401` ab; `optional_auth` lässt sie durch (sodass ein Handler auf angemeldet
vs. nicht verzweigen kann):

```rust
use rustango::tenancy::RouterAuthExt;

let app = Router::new()
    .route("/profile", get(profile))
    .require_auth(backends);           // 401 if no backend matches
```

Der Datenbank-Pool kommt aus dem Tenant, der für **jede Anfrage** aufgelöst wird, sodass die Anmeldeinformation eines Tenants nie bei einem anderen authentifiziert. Hängen Sie den Tenancy-Layer außerhalb davon ein. Ohne Tenant-Kontext in den Request-Extensions schlagen sie geschlossen mit `500` fehl, statt eine Datenbank zu raten.

Verifiziertes Verhalten:

```rust
// no credentials               → 401
// Basic alice:<correct>        → 200
// Basic alice:<wrong>          → 401   (no backend accepted; no enumeration)
// Bearer <valid api key>       → 200
```

---

## Den Benutzer lesen: CurrentUser

Handler lesen den authentifizierten Benutzer mit dem `CurrentUser`-Extraktor. Er
ist unfehlbar — `Some(user)`, wenn ein Backend einen aufgelöst hat, sonst `None`:

```rust
use rustango::auth::CurrentUser;

async fn profile(CurrentUser(user): CurrentUser) -> Response {
    match user {
        Some(u) => format!("hello {}", u.username()).into_response(),
        None    => StatusCode::UNAUTHORIZED.into_response(),
    }
}
```

> **Fallstrick:** weil `CurrentUser` unfehlbar ist, führt das Vergessen von
> `require_auth` nicht zu einem Kompilierfehler — jede Anfrage sieht einfach
> `None`. Hinter `require_auth` erhalten anonyme Anfragen bereits `401`, sodass
> `user` dort stets `Some` ist.

---

## Berechtigungen: require_perm

`require_perm` sichert eine Route über einen Berechtigungs-**Codename** ab
(`{table}.{action}`, z. B. `post.add`). Wenden Sie es auf den inneren Sub-Router
an und `require_auth` auf den äußeren, sodass der Benutzer aufgelöst wird,
*bevor* die Berechtigung geprüft wird:

```rust
let admin = Router::new()
    .route("/admin", get(admin_only))
    .require_perm("post.add");     // inner: needs the codename

let app = Router::new()
    .route("/profile", get(profile))
    .merge(admin)
    .require_auth(backends);       // outer: resolves the user first
```

```rust
// alice (granted post.add)   → /admin 200
// bob   (authed, no grant)   → /admin 403
// anonymous                  → /admin 401   (auth runs first)
```

Auflösung: ein (aktiver) **Superuser** passiert alles; ein **deaktivierter**
Benutzer wird selbst mit Erteilungen abgelehnt; eine explizite Überschreibung pro
Benutzer gewinnt über Rollen-Erteilungen; andernfalls passiert jede Rolle, die
der Benutzer hält und die den Codename erteilt. Erteilen Sie mit
`set_user_perm` / Rollen über `create_role` + `assign_role`, alle in
`rustango::auth::permissions` (die Berechtigungstabellen werden von
`ensure_tables` erstellt). Sie nehmen eine typisierte `UserId` / `RoleId`, kein `i64`:

```rust
use rustango::auth::permissions::{assign_role, create_role, set_user_perm, Grantor, RoleId, UserId};

let editor: RoleId = create_role("editor", "", &pool).await?;
assign_role(Grantor::System, user.user_id()?, editor, &pool).await?;
set_user_perm(Grantor::System, UserId::new(42), "post.add", true, &pool).await?;
```

### Wer vergibt

Das erste Argument jedes Grant-Helfers ist ein `Grantor`:
`grant_role_perm`, `revoke_role_perm`, `assign_role`, `remove_role`,
`set_user_perm`, `clear_user_perm`, ihre `_for_model`-Formen sowie
`assign_role_tx` / `remove_role_tx` (diese beiden nehmen zuerst `tx`, dann den
Grantor).

- `Grantor::System` ist App-Code, ein Seed oder ein Job. Er ist vertrauenswürdig und wird nicht geprüft.
- `Grantor::User(id)` ist ein angemeldeter Benutzer, der über deinen Code handelt. Ein Superuser darf alles. Jeder andere vergibt oder entzieht nur Codenamen, die er selbst hält, weist nur Rollen zu, deren Codenamen er alle hält, und ändert nie seine eigenen Rollen oder Rechte.

Eine abgelehnte Änderung liefert `TenancyError::GrantRefused(GrantRefusal)`. Die
Varianten von `GrantRefusal` sind `NotHeld { codename }`, `OwnGrants`,
`Unidentified`, `Managed { name }`, `Unmanaged { name }`, `ManagedElsewhere`
(eine App-Quelle ersetzt die Framework-Tabellen) und `UnknownCodename { codename }`
(kein Model und keine View des Admins hat ihn). Der Admin wendet
dieselbe Regel an und antwortet mit 403 (`AdminError::GrantRefused`).

```rust
use rustango::auth::permissions::{assign_role, Grantor};
use rustango::tenancy::TenancyError;

match assign_role(Grantor::User(acting_user), target, role, &pool).await {
    Err(TenancyError::GrantRefused(why)) => eprintln!("refused: {why}"),
    other => other?,
}
```

`assign_role_tx` und `remove_role_tx` liefern `TenancyError`, wie die anderen
Berechtigungsfunktionen. Nutze sie, um eine Rolle in deiner eigenen Transaktion zu ändern.

Jede Änderung an Rollen, Rollenrechten, Benutzerrollen und Benutzerrechten
schreibt eine Audit-Zeile in derselben Transaktion. Die Zeile nennt den
Grantor. `ensure_tables` legt auch die Audit-Tabelle an.

### Verwaltete Rollen

Eine Rolle hat ein Flag `managed`. `create_role`, `get_or_create_role` und das
Verb `create-role` erzeugen verwaltete Rollen. `get_or_create_role` und
SSO-Rollenzuordnungen nutzen eine Rolle nur dann per Namen, wenn sie verwaltet
ist. Eine nicht verwaltete Rolle mit diesem Namen wird mit
`GrantRefusal::Unmanaged` abgelehnt, weil jeder Admin-Benutzer sie angelegt
haben kann. Nur ein Superuser darf im Admin eine verwaltete Rolle anlegen,
umbenennen, löschen oder ändern.

Rollen aus der Zeit vor 0.95.0 sind nicht verwaltet. Übernimm jede Rolle, die
deine Seeds oder SSO-Zuordnungen nennen, einmal nach `migrate`:

```rust
use rustango::auth::permissions::adopt_role;

let editor: RoleId = adopt_role("editor", &pool).await?;
```

`adopt_role` liefert `TenancyError::Validation`, wenn keine Rolle so heißt. Die
CLI-Form ist `manage adopt-role <tenant> <name>`; siehe [manage](manage.md).

### Berechtigungen aus eigenen Tabellen

Eine App mit eigenen Rollentabellen kann die Engine diese lesen lassen, ohne
Kopie. Implementieren Sie `PermissionSource` und übergeben Sie es an
`Cli::with_grant_source`, oder rufen Sie `set_grant_source` auf, bevor etwas
eine Berechtigung liest:

```rust
use rustango::auth::permissions::{GrantQuery, GrantSource, PermissionSource};
use rustango::tenancy::TenancyError;

struct AppGrants;

#[async_trait::async_trait]
impl PermissionSource for AppGrants {
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        let rows = AppGrant::objects()
            .filter("user_id", q.user().get())
            .fetch(q.pool())
            .await?;
        Ok(rows.into_iter().map(|g| g.codename).collect())
    }
}

Cli::new().with_grant_source(GrantSource::replace(AppGrants)).run().await?;
```

- `GrantSource::replace`: nur die Quelle zählt. Die Grant-Helfer, die
  Grant-Tabellen im Admin und die Rollen-Befehle lehnen mit
  `GrantRefusal::ManagedElsewhere` ab. SSO-Rolleneinstellungen
  (`default_roles`, `role_map`, `role_claims`, `allowed_roles`) und
  Landing-Regeln nach Rolle werden beim Speichern abgelehnt; `check --deploy` meldet
  alte. Es nennt auch jeden Tenant, dessen Framework-Grant-Tabellen
  noch Zeilen haben; `clear-builtin-grants <tenant>` (auf einer einzelnen Datenbank ohne Tenant) leert sie.
- `GrantSource::alongside`: die Framework-Tabellen und die Quelle zählen
  beide. Eine Framework-Verweigerung pro Benutzer gewinnt weiterhin. Ein
  Benutzer darf vergeben, was die Quelle ihm gewährt; `assign_role_tx` /
  `remove_role_tx` zählen nur die Framework-Tabellen.

In beiden Modi:

- Nur aus `q.pool()` lesen, dem Pool des Tenants. Die App-Grant-Tabelle liegt
  in jedem Tenant, nie in einer geteilten Alias-Tabelle: eine `UserId` gilt nur
  in ihrem Tenant.
- Ein inaktiver Benutzer hat nichts, und die Quelle wird nicht gefragt.
  Superuser kommt aus `rustango_users.is_superuser`, nie aus der Quelle.
- Ein Fehler der Quelle erlaubt nie: Gates antworten mit 503.
- Einmal setzen, vor dem ersten Lesen einer Berechtigung. Spätere Aufrufe
  liefern `GrantSourceError::AfterFirstRead` oder `AlreadySet`.
- Admin-Mitarbeiter (`admin-staff`) nutzen immer ihre eigenen Tabellen.
- `TwoTenants::assert_source_is_tenant_scoped` prüft, dass eine Quelle den übergebenen Pool liest.
- Eine langsame Quelle hält ihre Anfrage auf; hänge `middleware::request_timeout` als Grenze ein.

**Fehler.** Ein SQL-Fehler wird mit `?` zu `TenancyError`. Wickle jeden anderen
Fehler (ein Cache, LDAP, HTTP) als
`TenancyError::PermissionSource(PermissionSourceError::new(e))` ein. So oder so
schlägt die Prüfung geschlossen fehl.

**Tenancy.** Im Datenbank-Modus ist `q.pool()` die eigene Datenbank des Tenants.
Im Schema-Modus ist es der Pool des Tenants, dessen Login-Rolle keine
Registry-Tabellen lesen kann; eine Quelle, die eine liest, schlägt also geschlossen
fehl. Auf einer einzelnen Datenbank (ohne Tenancy) ist es der Pool der App.

**Backends.** Die Quelle läuft auf PostgreSQL, MySQL und SQLite gleich. Ihre
Codenamen werden exakt verglichen, egal welche Kollation die Spalte hat.

### Mehrere Codenamen prüfen

`has_perm` prüft einen Codenamen. `has_any_perm(uid, &["a", "b"], &pool)` und
`has_all_perms(uid, &[..], &pool)` prüfen mehrere; eine leere Liste ergibt
`false`. Alle teilen sich einen Lesevorgang der Codenamen des Benutzers pro
Anfrage. Codenamen werden auf jedem Backend exakt verglichen, auch auf MySQL;
schreibe jeden also immer gleich.

`ViewSet` und die Template-Views lesen für ihre Codenamen-Prüfung denselben
Benutzer, aber nur an `tenant_router`. An einem `.router(..)` mit festem Pool
lehnen sie einen von diesen Backends aufgelösten Benutzer ab (`403`): Dieser Pool enthält keine Benutzer eines Tenants.

---

## Siehe auch

- [API-Schlüssel](auth-api-keys.md) und [JWT](auth-jwt.md) — die
  Anmeldenachweise, die `ApiKeyBackend` / `JwtBackend` konsumieren.
- [Passwörter](auth-passwords.md) — das Hashing, gegen das `ModelBackend`
  verifiziert.
- [Zugriffs-Dekoratoren](auth-decorators.md) — Absicherung pro Handler mit
  `login_required` / `permission_required`, die dekorator-artige Alternative zu
  `require_auth`/`require_perm`.
- [Sessions](auth-sessions.md) — cookie-basierte Authentifizierung für Browser.
