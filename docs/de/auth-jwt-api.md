# JWT-Auth-API

Das Modul [eigenständiges JWT](auth-jwt.md) signiert und verifiziert einen
einzelnen Token. Eine echte API braucht den ganzen **Lebenszyklus**: einen
kurzlebigen *Access*-Token, einen langlebigen *Refresh*-Token, Rotation beim
Refresh und **Widerruf** für das Abmelden. **Rustango** liefert das als
`JwtLifecycle` — und einen schlüsselfertigen Router, der `POST /api/auth/login`,
`/refresh`, `/logout` und `GET /me` für Sie einhängt.

[![JWT-Auth-API: login stellt ein Access+Refresh-Paar aus, refresh rotiert und setzt den alten Token auf die Sperrliste, logout widerruft über einen JTI-Speicher](../img/auth-jwt-api.png)](../img/auth-jwt-api.png)

> **Quelle:** `rustango::tenancy::jwt_lifecycle` (`JwtLifecycle`, `JwtTokenPair`,
> `JwtClaims`) und `rustango::tenancy::auth_routes` (`JwtAuth`, `Config`) +
> `rustango::auth::jti_store` (`JtiStore`, `CacheJtiStore`, `InMemoryJtiStore`) — hinter `jwt` +
> `tenancy`.
>
> **Lauffähige Version:** Die Token-Engine wird durch den getesteten
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt_api.rs)
> abgedeckt — `cargo test -p auth_demo --test auth_jwt_api`. Die HTTP-Endpunkte
> sind tenant-bezogen und werden durchgängig durch das eigene
> `crates/rustango/tests/tenant_auth_live.rs` des Frameworks geprüft.

> **Ein Begriff hier neu für Sie?** *Access-/Refresh-Token*, *Rotation*,
> *Widerruf* — siehe das [Glossar](glossary.md).

> Vertiefende Ergänzung zum Abschnitt „JWTs ausstellen und erneuern“ des
> [Sicherheitsleitfadens](security.md). Für einen einzelnen, manuell verwalteten
> Token siehe stattdessen [JWT (eigenständig)](auth-jwt.md).

---

## Inhaltsverzeichnis
- [Der eingebaute Router](#der-eingebaute-router) · [Die Verdrahtung](#die-verdrahtung)
- [Die Token-Engine](#die-token-engine-jwtlifecycle) · [Refresh & Rotation](#refresh-und-rotation)
- [Widerruf & der JTI-Speicher](#widerruf-und-der-jti-speicher) · [Benutzerdefinierte Claims](#benutzerdefinierte-claims)
- [Hinweise und Grenzen](#hinweise-und-grenzen)

---

## Der eingebaute Router

`JwtAuth::router()` hängt die vier Standard-Endpunkte gegen die tenant-spezifische
Tabelle `rustango_users` ein — die ~50 Zeilen Login-Boilerplate, die jedes
Projekt sonst neu schreibt:

| Methode | Pfad | Body / Auth | Liefert |
|---|---|---|---|
| POST | `/api/auth/login` | `{username, password}` | `{access, refresh, user}` |
| POST | `/api/auth/refresh` | `{refresh}` | `{access, refresh}` |
| POST | `/api/auth/logout` | `Authorization: Bearer <access>` + optional `{refresh}` | `204` (widerruft beide JTIs) |
| GET | `/api/auth/me` | `Authorization: Bearer <access>` | `{user_id, username, is_superuser}` |

Login verifiziert das Passwort mit [argon2id](auth-passwords.md) und stellt dann
ein Paar aus. Ein falsches Passwort, ein unbekannter Benutzer und ein inaktives
Konto bekommen alle dasselbe `401 invalid credentials`, sodass der Endpunkt
keine Konten verrät. Logins teilen die Rate-Limits und die Kontosperre des
Tenant-Admin-Logins: Über dem Limit lautet die Antwort `429`, und `503`, wenn
das Passwort-Hashing ausgelastet ist. `/me` antwortet für ein inaktives Konto
mit `403`. Ein Refresh oder Logout, den der JTI-Store nicht speichern konnte,
antwortet mit `503` und `Retry-After`. Pfade, TTLs und der Signierschlüssel sind über `Config`
konfigurierbar.

## Die Verdrahtung

```rust
use axum::middleware::from_fn_with_state;
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};

let auth = JwtAuth::new(Config::default());
rustango::manage::Cli::new()
    .tenancy()
    .api(my_app::urls::api()
        .layer(from_fn_with_state(auth.clone(), require_bearer)) // Ihre Routen
        .merge(auth.router()))                                   // /api/auth/*
    .run()
    .await
```

Mit `server::Builder::atomic_requests` übergeben Sie `auth.router()` an
`.auth_routes(..)`, statt ihn in `.api()` zu mergen: Die Auth-Routen des
Frameworks bleiben außerhalb der Transaktion der Anfrage.

Mit `Cli::with_csrf()` braucht ein JSON- oder Bearer-Aufruf ohne Cookie an das
Standardpräfix `/api/auth` kein CSRF-Token; Regel und andere Präfixe unter
[CSRF-Schutz](security.md).

Bauen Sie **ein** `JwtAuth` und reichen Sie überall Klone davon weiter. Jede
Instanz hat ihre eigene In-Memory-Sperrliste. Bei zwei Instanzen sieht
`require_bearer` ein Logout am Router nicht, und das Token gilt weiter, bis es
abläuft. Ein gemeinsamer `jti_store` (Redis, Datenbank) beseitigt diese
Trennung ebenfalls.

`require_bearer` und `/me` akzeptieren nur Tokens, die `/login` oder `/refresh`
ausgestellt haben, und lehnen sie ab, sobald sich der Benutzer irgendwo abmeldet
oder sein Passwort ändert.

`Config::default()` signiert mit `RUSTANGO_SESSION_SECRET` (demselben Schlüssel
wie das Admin-Session-Cookie, base64-dekodiert) und verwendet TTLs von 15 Min.
Access / 7 Tage Refresh. `JwtAuth::new` bricht mit einem Panic ab, wenn der
Schlüssel kürzer als 32 Bytes ist, sodass ein falsch konfigurierter Server
nicht startet. `Config` ist `#[non_exhaustive]`: Gehen Sie von
`Config::default()` aus und verketten Sie pro Feld einen `with_<field>`-Setter,
zum Beispiel `Config::default().with_access_ttl_secs(600)`. Die `Config`-Felder:

| Feld | Standard | Bedeutung |
|---|---|---|
| `prefix` | `/api/auth` | URL-Präfix der vier Endpunkte |
| `access_ttl_secs` | `900` | Lebensdauer des Access-Tokens |
| `refresh_ttl_secs` | 7 Tage | Lebensdauer des Refresh-Tokens |
| `refresh_absolute_ttl_secs` | 30 Tage | längste Dauer eines Logins über Refreshes hinweg; muss > 0 sein |
| `refresh_reuse_grace_secs` | `10` | Fenster für Wiederholungen nach einer Rotation; `0` wertet jede Wiederverwendung als Diebstahl |
| `refresh_per_minute` | `30` | Refreshes pro Benutzer und Minute in diesem Prozess; darüber ein 429; `0` schaltet das ab |
| `session_secret` | `None` | expliziter Signierschlüssel statt `RUSTANGO_SESSION_SECRET` |
| `jti_store` | `None` | Sperr-Store; `None` ist ein `DbJtiStore` auf der Registry der Anfrage |
| `issuer` | `None` | `iss`, in jeden Token geschrieben und beim Prüfen verlangt |
| `audience` | `None` | `aud`, in jeden Token geschrieben und beim Prüfen verlangt |
| `extra_claims` | `None` | Hook, der beim Login und bei jedem Refresh Claims in beide Tokens schreibt |

`extra_claims` bekommt einen `ClaimsContext` (`user_id`, `username`,
`is_superuser`, `tenant_slug`). Liefert er einen reservierten Namen (`sub`,
`exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `kind`), scheitert der Login mit `500`; `tenant`,
`org_id`, `pwf`, `sat` und `fam` gehören dem Router. Mit dem Feature `config` liest
`Config::with_jwt_settings(&settings.auth.jwt)` die Werte `access_ttl_secs`,
`refresh_ttl_secs`, `issuer` und `audience` aus `[auth.jwt]`. Mehr Schlüssel hat
dieser Abschnitt nicht. Ein selbst gebautes `JwtBackend` nimmt auch
`with_issuer` / `with_audience`.

Die Endpunkte laufen im Tenant-Kontext, hängen Sie sie also in einer
Tenancy-App ein. Für einen anderen Tenant-Datenbanktyp als den Standard nutzen
Sie `router_for::<DB>()` und `require_bearer_for::<DB>`. `auth.lifecycle()`
liefert den `JwtLifecycle` dahinter, und `auth.verify_for_tenant(bearer,
&tenant)` führt dieselben Prüfungen wie `require_bearer` aus und liefert die
Benutzer-ID.

```sh
# Login → access + refresh
curl -sX POST localhost:8080/api/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"alice","password":"hunter2hunter"}'

# Einen geschützten Endpunkt aufrufen
curl localhost:8080/api/auth/me -H "Authorization: Bearer $ACCESS"
```

---

## Die Token-Engine (`JwtLifecycle`)

Unter dem Router sitzt `JwtLifecycle` — direkt nutzbar, wenn Sie den
Lebenszyklus ohne die eingebaute HTTP-Form wollen:

```rust
use rustango::auth::jti_store::InMemoryJtiStore;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use std::sync::Arc;

// Außerhalb von `JwtAuth` braucht ein Lifecycle einen Store, sonst lehnt er jedes Token ab.
// InMemoryJtiStore gilt für einen Prozess; siehe den Abschnitt zum JTI-Store unten.
let jwt = JwtLifecycle::new(SessionSecret::try_from(key_bytes)?)
    .with_jti_store(Arc::new(InMemoryJtiStore::new()));

// Login: das Paar ausstellen.
let pair = jwt.issue_pair(user_id);
// → pair.access  (kurze TTL, im Authorization-Header senden)
// → pair.refresh (lange TTL, in einem HttpOnly-Cookie / sicheren Speicher ablegen)

// Authentifizierte Anfrage: den Access-Token verifizieren.
match jwt.verify_access(&access).await {
    Some(claims) => { /* claims.user_id_in(scope)? ist die UserId */ }
    None => { /* 401: ungültig, abgelaufen, widerrufen oder falscher Typ */ }
}
```

`JwtLifecycle::new` nimmt ein `SessionSecret`; `SessionSecret::try_from(bytes)`
lehnt einen Schlüssel unter 32 Bytes ab, bevor er den Lifecycle erreicht. Die TTLs sind standardmäßig 15 Min.
/ 7 Tage; ändern Sie sie mit `.with_access_ttl(secs)` und
`.with_refresh_ttl(secs)`. `issue_access_with(user_id, custom)` stellt einen
einzelnen Access-Token ohne Refresh-Hälfte aus, und `blacklist_size()` meldet
grob, wie viele JTIs gesperrt sind (`0` bei einem Store, der nicht zählen
kann).

Claims tragen ihre Art in `typ`, einem `TokenType` (`jwt_lifecycle::TokenType::Access`
oder `Refresh`), nicht als String: Vergleiche mit diesen Varianten. `user_id_in(scope)`
liefert `Result<UserId, ClaimsError>`, und `agent_id_in(scope)` die `AgentId`
eines Agent-Tokens. Ein Token ohne `iat` wird überall abgelehnt. Ein Paar aus
`refresh` behält das `iat` der Anmeldung, daher beenden Logout-all und eine
Passwortänderung auch eine erneuerte Kette. Eigene Claims namens `iat`, `tenant`,
`org_id`, `kind`, `pwf`, `sat` oder `fam` werden abgelehnt; stelle ein
Tenant-gebundenes Token mit `issue_pair_for_tenant` / `issue_access_for_tenant`
aus. Um direkt nach einem Logout-all ein Paar auszustellen, nutze
`issue_pair_for_user` / `issue_pair_for_tenant_user`.

Access- und Refresh-Tokens sind **nicht austauschbar** — `verify_access` lehnt
einen Refresh-Token ab und umgekehrt, sodass ein gestohlener kurzlebiger
Access-Token nicht zum Erzeugen neuer Tokens verwendet werden kann:

```rust
let pair = jwt.issue_pair(UserId::new(42));
assert!(jwt.verify_refresh(&pair.access).await.is_none());
assert!(jwt.verify_access(&pair.refresh).await.is_none());
```

---

## Refresh und Rotation

`refresh` tauscht einen gültigen Refresh-Token gegen ein **neues Paar** und setzt
die JTI des alten Refresh-Tokens auf die Sperrliste — gleitender Ablauf mit
Refresh-Tokens für den einmaligen Gebrauch (das Wiedereinspielen des alten wird
abgelehnt):

```rust
let pair = jwt.issue_pair(UserId::new(7));
let rotated = jwt.refresh(&pair.refresh).await.expect("refresh ok");
assert_ne!(pair.access, rotated.access);
assert!(jwt.refresh(&pair.refresh).await.is_none());   // der alte Refresh ist jetzt tot
```

Standardmäßig **bewahrt** `refresh` die benutzerdefinierten Claims des Tokens.
Wenn sich Berechtigungen geändert haben könnten (Rolle widerrufen, Scope
herabgestuft), verwenden Sie `refresh_with(token, new_claims)`, um ein frisches
Payload einzusetzen, während die alte Refresh-JTI dennoch auf die Sperrliste
gesetzt wird. Die Claims des Frameworks (Tenant-Bindung, Sitzung) bleiben erhalten.

`POST /api/auth/refresh` prüft zusätzlich: Eine Passwortänderung seit dem Login beendet
die Kette, keine Kette überlebt `Config::refresh_absolute_ttl_secs` (30 Tage) ab dem
Login, und das erneute Senden eines bereits rotierten Tokens widerruft die ganze Kette.
Eine Wiederholung innerhalb von etwa `Config::refresh_reuse_grace_secs` (10–20 s) nach
der Rotation bekommt nur eine 401, damit ein ehrlicher Client mit zwei Refreshes
angemeldet bleibt; der Preis: Ein Dieb in diesem Fenster löst keinen Widerruf aus. Der
Widerruf ist nur so stark wie der JTI-Store (ein In-Memory-Store vergisst beim Neustart).

---

## Widerruf und der JTI-Speicher

Jeder Token trägt eine eindeutige `jti`. `revoke` fügt sie einer Sperrliste
hinzu, sodass nachfolgende `verify_*`-Aufrufe fehlschlagen, bis der Token ohnehin
abgelaufen wäre — genau das ruft `POST /api/auth/logout` auf. Es prüft nur die
Signatur, nimmt also auch einen abgelaufenen Token an, und liefert `false` für
einen Token, den es nicht verifizieren kann:

```rust
let pair = jwt.issue_pair(UserId::new(1));
assert!(jwt.revoke(&pair.access).await);
assert!(jwt.verify_access(&pair.access).await.is_none());
```

### Den Refresh-Token an `/logout` senden

Nur den Bearer zu widerrufen beendet einen Token, der ohnehin in Minuten
abgelaufen wäre. Der Refresh-Token ist derjenige mit tagelanger Lebensdauer und
kann während seiner gesamten TTL neue Access-Token ausstellen — ein Logout, das
ihn am Leben lässt, beendet die Sitzung also nicht, es verschiebt sie nur:

```jsonc
POST /api/auth/logout
Authorization: Bearer <access>
{ "refresh": "<refresh>" }        // widerruft auch die langlebige Hälfte
```

Der Body ist optional, sodass Clients, die gegen den älteren Endpunkt
geschrieben wurden, unverändert weiterlaufen — sie widerrufen einfach weniger.
Senden Sie ihn. Beide Hälften sind an den aufrufenden Mandanten gebunden, sodass
eine Subdomain den Token einer anderen nicht widerrufen kann.

Die Sperrliste liegt in einem austauschbaren `JtiStore`. Der Standard ist ein `DbJtiStore` (die Tabelle
`rustango_used_jti` in der Registry-Datenbank), sodass ein Logout auf einer Replica von allen respektiert wird und einen
Neustart überlebt. `JwtAuth` und der MCP-Router binden ihn an die Registry des Tenant-Kontexts, den sie bedienen; bis
eine Anfrage das tut, verweigert der Lifecycle jeden Token. Ein `JwtLifecycle`, der anderswo verwendet wird, braucht
einen eigenen Speicher:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;
use std::sync::Arc;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let a = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let b = JwtLifecycle::new(secret).with_jti_store(Arc::clone(&shared));

let pair = a.issue_pair(UserId::new(5));
a.revoke(&pair.access).await;
assert!(b.verify_access(&pair.access).await.is_none());   // B sieht As Widerruf
```

> `InMemoryJtiStore` ist die Wahl für einen einzelnen Prozess: Er vergisst Widerrufe beim Neustart, und ein dort
> widerrufener Token wird auf einer anderen Replica weiter akzeptiert.

`DbJtiStore::new(pool).with_spent_cache(capacity)` hält bis zu `capacity` als verbraucht gelesene IDs im Speicher,
sodass ein widerrufener Token, der erneut vorgelegt wird, keine Abfrage kostet. Eine ID bleibt nur so lange im Cache,
wie ihre Zeile noch existieren kann (`exp` plus 5 Minuten), und eine Antwort „nicht verbraucht“ wird nie
zwischengespeichert. Der Cache gilt pro Prozess.

`CacheJtiStore` hält verbrauchte IDs in einem Cache, den alle Repliken teilen,
etwa Redis: ein atomares `add` pro ID, gehalten bis zum `exp` des Tokens (plus
5 Minuten für Uhrabweichung). Nimm ihn, wenn die Repliken Redis teilen und ein
Schreibzugriff auf die Registry bei jedem Refresh zu viel ist. Ein Cache kann
Schlüssel verlieren (Verdrängung, Neustart ohne Persistenz), und eine verlorene
ID ist ein widerrufenes Token, das wieder gilt: bleib bei `DbJtiStore`, wenn das
nicht hinnehmbar ist. `CacheJtiStore::new(cache)` speichert IDs global;
`CacheJtiStore::in_scope(&CacheScope::for_tenant(cache, &tenant))` unter dem Mandanten, sodass
dessen `purge()` sie löscht.

`new` und `in_scope` geben `UnfitJtiCache` für einen prozesslokalen Cache
zurück: `InMemoryCache` verdrängt Einträge, und eine verdrängte ID ist ein
Token, das wieder gilt. Gib Redis `maxmemory-policy noeviction` (oder eine
`volatile-*`-Policy mit Platz). Globale IDs liegen unter `~jti:<id>`, einem
Schlüssel, den kein App-Schlüssel bilden kann.

```rust
use rustango::auth::jti_store::CacheJtiStore;

// Der mit `rustango::cache::configure_shared` installierte Cache; `None` ohne ihn.
let store = CacheJtiStore::shared().expect("a shared cache");
let jwt = JwtLifecycle::new(secret).with_jti_store(Arc::new(store));
```

### Einen dauerhaften Speicher schreiben

`JtiStore` ist asynchron (seit v0.52), eine dauerhafte Implementierung ist
also eine einzige Abfrage — kein Hintergrund-Flusher, kein Konvergenzfenster, in
dem ein widerrufener `jti` woanders noch akzeptiert wird. Beide Methoden geben
`JtiFuture<'_, T>` zurück (ein geboxtes Future — der Trait wird als
`Arc<dyn JtiStore>` verwendet, und natives `async fn` in Traits ist nicht
dyn-kompatibel):

```rust
use rustango::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};

impl JtiStore for PgJtiStore {
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move { self.lookup(jti).await.map_err(JtiStoreError::new) })
    }

    fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            // Ein bedingter Schreibvorgang — atomar und sofort für jede Replica sichtbar.
            // `INSERT … ON CONFLICT DO NOTHING` (oder Redis `SET NX`); niemals Lesen, dann Schreiben.
            self.insert_if_absent(jti, exp_unix).await.map_err(JtiStoreError::new)
        })
    }
}
```

`mark_used` MUSS atomar sein: Bei gleichzeitigen Aufrufen für denselben `jti`
darf genau einer `true` sehen — ein einziger bedingter Schreibvorgang
(`INSERT … ON CONFLICT DO NOTHING`, Redis `SET NX`), niemals Lesen-dann-Schreiben.
Sonst ist die Einmalverwendungs-Garantie für Refresh-Tokens verloren.
Geben Sie `Err` zurück, wenn das Backend ausfällt: Das Framework verweigert dann den Token, sodass ein Ausfall
nie als „nicht widerrufen“ gilt.
Drei weitere Methoden haben Standardwerte: `any_used` (ein Aufruf für mehrere IDs;
der Standard fragt `is_used` je ID ab, ein Datenbank-Store sollte es mit einer
Abfrage überschreiben), `approx_size` (`None`, genutzt von
`blacklist_size`) und `is_process_local` (`false`; liefern Sie `true` nur für
einen Store, der Sperren nicht teilt — dann loggt `JwtAuth::new` eine
Warnung).

Da die Verifizierung den Speicher konsultiert, sind `verify_access`,
`verify_refresh`, `refresh`, `revoke` und die MCP-/Tenant-Token-Helfer
(`mcp::verify_agent_token`, `tenancy::auth_routes::JwtAuth::verify_for_tenant`) alle
`async`. Der **Ablauf wird vor** dem Speicherzugriff geprüft, ein abgelaufener
Token kostet also keinen Roundtrip.

---

## Benutzerdefinierte Claims

Betten Sie `roles` / `scope` direkt in den Token ein, sodass die
Verifizierung keine DB-Abfrage benötigt. Die Namen, die das Framework schreibt
und denen es vertraut (`sub`, `exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `tenant`, `org_id`,
`kind`, `pwf`, `sat`, `fam`), werden mit `JwtIssueError::ReservedClaim`
abgelehnt. An einen Tenant binden Sie einen Token mit
`issue_pair_for_tenant(user_id, &tenant, custom)` oder `issue_access_for_tenant`:

```rust
let custom = serde_json::json!({ "roles": ["admin"], "plan": "pro" })
    .as_object().unwrap().clone();
let pair = jwt.issue_pair_with(UserId::new(99), custom)?;

let claims = jwt.verify_access(&pair.access).await.unwrap();
let roles: Vec<String> = claims.get_custom("roles").unwrap();   // ["admin"]
```

Benutzerdefinierte Claims überleben `refresh` (werden auf das neue Paar
übertragen), es sei denn, Sie verwenden `refresh_with`.

---

## Hinweise und Grenzen

- **Sessions vs. JWT vs. dies:** Ein einfaches [JWT](auth-jwt.md) kann nicht
  widerrufen werden; eine [Session](auth-sessions.md) ist widerrufbar, braucht
  aber eine Speicherabfrage pro Anfrage; `JwtLifecycle` ist der Mittelweg —
  zustandslose Verifizierung, plus eine JTI-Sperrliste für die Widerrufe, die Sie
  tatsächlich brauchen (Logout, Rotation).
- **HTTP-Endpunkte sind tenant-bezogen.** `JwtAuth::router()` löst Benutzer über den
  Tenant-Kontext + `rustango_users` auf; hängen Sie ihn in einer
  `.tenancy()`-App ein. Die Token-Engine (`JwtLifecycle`) selbst hat diese
  Anforderung nicht.
- **Kombinieren Sie dies** mit dem `JwtBackend` der
  [Auth-Backend-Kette](auth-backends.md), um beliebige Routen aus dem
  `Authorization: Bearer`-Header zu authentifizieren.
- **HS256-Signierung**, 32-Byte-Schlüssel-Untergrenze — derselbe Algorithmus und
  dieselben Einschränkungen wie beim [eigenständigen JWT](auth-jwt.md#sicherheitsmodell).
- **Die Tokens sind gewöhnliche JWTs**, also kann alles, was ein JWT prüft, auch
  diese prüfen: `jwt.io`, die Standardbibliothek deiner Plattform, ein
  API-Gateway, ein anderer Dienst, dem du ein Token gibst. Drei Segmente, ein
  JOSE-Header `{"alg":"HS256","typ":"JWT"}`, signiert über `header.payload`.

  Ein zweiteiliges Token (die Form vor 0.62, ohne Header) wird abgewiesen, von
  `JwtLifecycle` wie `JwtBackend`.


---

## Siehe auch

- [JWT (eigenständig)](auth-jwt.md)
- [Auth-Backends](auth-backends.md)
- [Sessions](auth-sessions.md)
- [Sicherheitsleitfaden](security.md)
