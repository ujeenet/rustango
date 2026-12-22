# Sessions

Eine Session hält einen Benutzer über Anfragen hinweg angemeldet, indem sie dem
Browser eine **opake ID** in einem Cookie übergibt und alles andere serverseitig
behält. Der `SessionStore` von **Rustango** legt diesen Zustand in einen Cache
(Redis in Produktion, im Speicher für Tests), sodass das Cookie keine Geheimnisse
trägt und eine Session **sofort widerrufen** werden kann — löschen Sie den
Eintrag, und jede Replik sieht das Abmelden bei der nächsten Anfrage.

[![Sessions in Rustango: das Cookie enthält nur eine opake ID, der SessionStore hält die Daten in Redis, und destroy() widerruft sie überall](../img/auth-sessions.png)](../img/auth-sessions.png)

> **Quelle:** `rustango::auth::session_store` (`Session`, `SessionStore`) +
> `rustango::cache` (`BoxedCache`, `InMemoryCache`) — hinter dem Feature
> `sessions` (in `batteries`, nicht im Standardsatz; zieht `cache` nach). Für einen
> Redis-gestützten Speicher in Produktion fügen Sie das Feature `cache-redis`
> hinzu (standardmäßig deaktiviert), um `RedisCache` zu erhalten.
>
> **Ausführbare Version:** die Ausschnitte unten sind aus dem getesteten Beispiel
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_sessions.rs)
> kopiert — `cargo test -p auth_demo --test auth_sessions`.

> **Ein Begriff hier neu?** *Session*, *opake ID*, *Cookie*, *Cache* — siehe das
> [Glossar](glossary.md).

> Vertiefungsbegleiter zum [Sicherheitsleitfaden](security.md). Die
> [Auth-Dekoratoren](auth-decorators.md) lesen diese Sessions **nicht**: Sie
> lesen das Tenancy-Login-Cookie. Um Routen über eine `SessionStore`-Session
> abzusichern, schreiben Sie eine kleine Middleware, die die Session lädt und
> `redirect_to_login` aufruft — siehe
> [Apps mit einer Datenbank](auth-decorators.md#apps-mit-einer-datenbank). Für
> zustandslose API-Tokens stattdessen siehe [JWT](auth-jwt.md).

---

## Inhaltsverzeichnis
- [Schnellstart](#schnellstart) · [Sessions vs. JWT](#sessions-vs-jwt)
- [Die Session-Schicht](#die-session-schicht) · [Sessions eines Benutzers auflisten und widerrufen](#sessions-eines-benutzers-auflisten-und-widerrufen)
- [Die Session-Tasche](#die-session-tasche) · [Das Cookie](#das-cookie)
- [Ein Backend wählen](#ein-backend-wählen) · [Ablauf und gleitende Erneuerung](#ablauf-und-gleitende-erneuerung)
- [An Ort und Stelle aktualisieren](#eine-session-an-ort-und-stelle-aktualisieren) · [Hinweise und Grenzen](#hinweise-und-grenzen)

---

## Schnellstart

```rust
use rustango::auth::session_store::{Session, SessionStore};
use rustango::cache::{BoxedCache, RedisCache};
use std::sync::Arc;

let store = SessionStore::new(Arc::new(RedisCache::new("redis://localhost/0").await?) as BoxedCache);

// After the password check (see auth-passwords.md): stash who the user is,
// log in → an opaque id bound to the user; set it as the cookie.
let mut session = Session::new();
session.set("user_id", user.id);
let sid = store.login(user.user_id()?, &session).await?;
// Set-Cookie: rustango_session={sid}; HttpOnly; SameSite=Lax; Secure; Path=/

// On later requests: read the id from the cookie, load the session back.
let session = store.load(&sid).await?.unwrap_or_default();
let user_id: Option<i64> = session.get("user_id");

// Logout: drop the server-side entry — the cookie is now meaningless.
store.destroy(&sid).await?;
```

Die ID besteht aus 192 Bit OS-CSPRNG-Zufälligkeit, base64url-kodiert auf 32
Zeichen — weit über der 128-Bit-Untergrenze für Session-Tokens und nicht
erratbar.

Unter Tenancy den Store pro Request mit
`store.for_tenant(&TenantSlug::of(&t.org)?)` scopen: die ID trägt keinen Tenant,
und mit Apex- und Pfad-Präfix-Routing erreicht ein `Path=/`-Cookie jeden Tenant.

---

## Die Session-Schicht

`SessionLayer` übernimmt die Cookie-Arbeit für dich: Sie lädt die Session, die
das Cookie benennt, reicht sie als `CurrentSession` an Handler weiter und
speichert sie, nachdem der Handler zurückkehrt. Das Cookie ist immer
`HttpOnly` und standardmäßig `Secure` + `SameSite=Lax`; es lebt so lange wie
die TTL des Stores.

```rust
use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};

let app = Router::new()
    .route("/login", post(login))
    .route("/me", get(me))
    .layer(SessionLayer::new(SessionStore::new(cache)));

async fn login(session: CurrentSession /* , form … */) -> Result<&'static str, ApiError> {
    // After the password check: a new id, bound to the user.
    session.login(user.user_id()?).await.map_err(ApiError::internal)?;
    session.set("theme", "dark");
    Ok("ok")
}

async fn me(session: CurrentSession) -> String {
    session.user().map(|o| o.to_string()).unwrap_or_default()
}
```

- `login(user)` verschiebt die Session auf eine **neue ID**, sodass eine vor dem
  Login untergeschobene ID wertlos ist. `cycle_id()` tut dasselbe nach einer
  Rechteänderung.
- `logout()` löscht die Session und lässt das Cookie ablaufen.
- Optionen: `cookie_name`, `cookie_path`, `cookie_domain`, `same_site`,
  `allow_insecure_for_dev()` (nur für Plain-HTTP-Entwicklung) und `rolling()`
  (TTL und Cookie bei jedem Request erneuern).
- Unter Tenancy scopt die Schicht den Store auf den Tenant des Requests. Ein
  Request ohne Tenant-Kontext bekommt ein 503; `allow_global()` bedient ihn
  stattdessen aus dem plattformweiten Bereich.
- Ein Request schreibt eine Session, die während seines Laufs endete (widerrufen
  oder anderswo ausgeloggt), nie zurück: Stattdessen wird das Cookie entfernt.
- Für ein CSRF-Token in der Session nutze `SessionLayer::with_csrf` — siehe
  [CSRF](security.md#schutz-vor-csrf).

---

## Sessions eines Benutzers auflisten und widerrufen

Sessions, die `login` erzeugt, sind an den Benutzer gebunden. So kannst du
„wo du eingeloggt bist" anzeigen und die Sessions beenden:

```rust
let store = session.store(); // the request's store, scoped to its tenant
for s in store.sessions_of(user_id).await? {
    println!("{} since {}", s.key, s.created_at);
}
store.revoke(user_id, &key).await?;                 // one device
store.revoke_all(user_id, session.id().as_deref()).await?; // all but this one
```

Der Eigentümer ist ein `SessionOwner`: eine `UserId` oder ein beliebiger Schlüssel Ihrer App, etwa `"op:1"` für einen Operator (`SessionOwner::from("op:1")`). Er wird als Text gespeichert, daher teilen sich `UserId::new(1)` und `"op:1"` nie Sitzungen; `session.user()?.user_id()` liest einen Nutzer zurück.

Der Besitzer ist eine `UserId` oder ein beliebiger Schlüssel der App, etwa
`"op:1"` für einen Operator. Er wird als Text gespeichert, daher teilen sich
`UserId::new(1)` und `"op:1"` nie Sessions; `session.user()?.user_id()` liest
einen Benutzer zurück.

`key` benennt eine Session in Auflistungen; es ist nicht die Session-ID, daher
verrät eine Auflistung nie ein nutzbares Cookie. `revoke_all` beendet auch
Sessions, die die Auflistung verpasst hat (zwei Logins desselben Benutzers im
selben Moment können einen Eintrag verlieren), denn es erhöht die
Widerrufs-Generation des Benutzers, und ältere Sessions werden nicht mehr
geladen. Die behaltene Session bleibt über das Speichern des eigenen Requests
hinweg gültig, `cycle_id()` eingeschlossen.

Ein Benutzer behält höchstens `MAX_SESSIONS_PER_USER` (100) Sessions; ein Login
darüber hinaus beendet die älteste.

---

## Sessions vs. JWT

Beide beantworten „wer ist diese Anfrage?", mit gegensätzlichen Kompromissen:

| | Session | [JWT](auth-jwt.md) |
|---|---|---|
| Zustand | serverseitig (Cache-Abfrage pro Anfrage) | zustandslos (selbstenthaltenes Token) |
| Widerruf | **sofort** — den Eintrag `destroy()` | schwierig — gültig bis zum Ablauf (benötigt eine Sperrliste) |
| Am besten für | Browser-Anwendungen, „diesen Benutzer JETZT abmelden" | APIs, Service-zu-Service, kein gemeinsamer Speicher |

Greifen Sie zu Sessions, wenn Sie jemanden zwangsweise abmelden müssen
(Passwortänderung, „von allen Geräten abmelden", ein gesperrtes Konto). Greifen
Sie zu JWT, wenn Sie null Abfragen pro Anfrage wünschen und keinen gemeinsamen
Cache haben.

---

## Die Session-Tasche

`Session` ist eine typisierte Schlüssel→Wert-Tasche mit einem Dirty-Bit (sodass
der Speicher einen Schreibvorgang überspringen kann, wenn sich nichts geändert
hat):

```rust
let mut s = Session::new();
s.set("user_id", 42_i64);            // serialize any Serialize value
s.set("role", "editor");
let uid: Option<i64> = s.get("user_id");   // None if absent or wrong type
s.remove("role");
s.clear();                            // wipe everything (e.g. on logout)
```

`get` ist **fehlertolerant**: ein fehlender Schlüssel *oder* ein Wert, der sich
nicht in den angeforderten Typ deserialisieren lässt, gibt `None` zurück, statt
zu paniken — sodass eine Schemaänderung nie eine Anfrage mit 500 quittiert.

---

## Das Cookie

Das Cookie enthält nur `sid`. Setzen Sie es mit den Sicherheitsattributen, die
ein Session-Cookie benötigt:

- **`HttpOnly`** — JavaScript kann es nicht lesen (stumpft Token-Diebstahl per
  XSS ab).
- **`SameSite=Lax`** — wird bei seitenübergreifenden Unteranfragen nicht gesendet
  (CSRF-Abwehr; kombinieren Sie es mit [CSRF-Tokens](security.md#schutz-vor-csrf)
  für Formular-Posts).
- **`Secure`** — nur HTTPS (nur für lokale HTTP-Entwicklung weglassen).
- **`Path=/`** — für die gesamte Anwendung sichtbar.

Nichts Sensibles steckt im Cookie, sodass ein durchgesickertes Cookie genau so
mächtig ist wie die Session, auf die es verweist — und Sie können diese jederzeit
serverseitig widerrufen.

---

## Ein Backend wählen

`SessionStore::new` nimmt jeden `BoxedCache`:

- **`RedisCache`** — Produktion. Über Repliken hinweg geteilt, sodass eine
  Anmeldung auf einer Instanz und eine Abmeldung auf einer anderen beide überall
  sichtbar sind.
- **`InMemoryCache`** — Einzelprozess / Tests. Schnell, keine Abhängigkeiten,
  aber Sessions überleben keinen Neustart und werden nicht zwischen Repliken
  geteilt.

```rust
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

// Tests / single-process:
let store = SessionStore::new(Arc::new(InMemoryCache::new()) as BoxedCache);
```

---

## Ablauf und gleitende Erneuerung

Sessions haben standardmäßig eine TTL von **2 Wochen**. Überschreiben Sie sie pro
Speicher und rufen Sie bei jeder authentifizierten Anfrage `touch` auf, um eine
gleitende Ablaufzeit zu erhalten (aktive Benutzer bleiben angemeldet, untätige
laufen aus):

```rust
use std::time::Duration;

let store = SessionStore::new(cache).ttl(Duration::from_secs(60 * 60)); // 1 hour

// On each request, after a successful load — extend without rewriting:
store.touch(&sid).await?;   // Ok(false) if the session is already gone
```

---

## Eine Session an Ort und Stelle aktualisieren

`save` prägt stets eine frische ID (verwenden Sie es bei der Anmeldung). Um eine
bestehende Session während einer Anfrage zu ändern, laden → mutieren →
`save_with_id` unter derselben ID:

```rust
let mut s = store.load(&sid).await?.unwrap_or_default();
s.set("last_seen", chrono::Utc::now().to_rfc3339());
store.save_with_id(&sid, &s).await?;
```

---

## Hinweise und Grenzen

- **Der Widerruf ist das Hauptmerkmal** — `destroy()` (Abmeldung) und der
  TTL-Ablauf treten beide bei der nächsten Anfrage in Kraft, auf jeder Replik,
  die sich den Cache teilt.
- **Beschädigte oder unbekannte IDs laden als `None`** (*fail-open*): eine
  Cache-Schemaänderung oder ein manipuliertes Cookie ergibt eine leere Session,
  keinen Fehler — die Anfrage ist einfach nicht authentifiziert.
- **Der Speicher setzt das Cookie nicht für Sie** — er verwaltet den
  serverseitigen Zustand; Sie hängen das `sid`-Cookie in Ihrem Handler an bzw.
  lesen es (oder über einen Layer). Das macht ihn aus jeder Framework-Verdrahtung
  heraus nutzbar.
- **Prägen Sie bei einer Rechteänderung eine frische Session-ID** (z. B. direkt
  nach der Anmeldung), um Session-Fixierung zu vermeiden — `save` tut dies
  bereits, da es stets eine neue ID erzeugt.


---

## Siehe auch

- [Auth-Dekoratoren](auth-decorators.md)
- [JWT](auth-jwt.md)
- [Auth-Backends](auth-backends.md)
- [Sicherheitsleitfaden](security.md)
