# Middleware

Un middleware est du code qui s'exécute **autour** de chaque requête — avant que
votre handler ne la voie et après qu'il a produit une réponse. C'est là que
vivent les préoccupations transversales : journalisation, limitation de débit,
en-têtes de sécurité, CSRF, résolution de la locale et du fuseau horaire.
**Rustango** fournit un catalogue riche de middlewares prêts à l'emploi et rend
l'écriture des vôtres possible en quelques lignes. Chacun est une couche rattachée à
votre routeur.

[![Middleware in Rustango: a request flows down through a stack of tower layers (request-id, locale, security headers, CSRF) into the handler and back up through the response side of each layer](../img/middleware.png)](../img/middleware.png)

> **Source :** le middleware est bâti sur [`tower::Layer`](https://docs.rs/tower) +
> `axum::middleware::from_fn`. Les composants intégrés se répartissent dans
> `rustango::{middleware::access_log, middleware::rate_limit, middleware::cors, middleware::security_headers, middleware::request_id, …}`,
> plus `rustango::forms::csrf` (la feature `csrf`) et `rustango::i18n`
> (`middleware::LocaleMiddleware`, `timezone`). La plupart viennent avec
> `batteries`.
>
> **Version exécutable :** chaque extrait ci-dessous est copié depuis l'exemple
> testé situé dans
> `crates/rustango/examples/getting_started_blog/tests/middleware.rs`
> (locale, fuseau horaire, en-têtes de sécurité, CSRF — tous sans base de
> données). Lancez-le avec
> `cargo test -p getting_started_blog --test middleware`.

> **Un terme vous est inconnu ?** *Middleware*, *layer*, *CSRF*, *locale* — le
> [glossaire](glossary.md) les explique en langage clair.

## Table des matières

- [Comment fonctionne le middleware dans Rustango](#comment-fonctionne-le-middleware-dans-rustango)
- [L'ordre compte](#lordre-compte)
- [Le catalogue intégré](#le-catalogue-intégré)
- [Middleware sensible à la locale](#middleware-sensible-à-la-locale)
- [Middleware sensible au fuseau horaire](#middleware-sensible-au-fuseau-horaire)
- [En-têtes de sécurité](#en-têtes-de-sécurité)
- [Protection CSRF](#protection-csrf)
- [Écrire votre propre middleware](#écrire-votre-propre-middleware)
- [Voir aussi](#voir-aussi)

---

## Comment fonctionne le middleware dans Rustango

Il existe deux formes, et vous utiliserez les deux :

1. **Une structure de configuration plus un one-liner `…RouterExt`** — la forme
   de la plupart des composants intégrés. Le type `…Layer` est une structure de
   configuration, *pas* un `tower::Layer` : il est installé par son trait
   d'extension, qui l'enveloppe dans `axum::middleware::from_fn` en interne.
   `SecurityHeadersLayer`, `RateLimitLayer`, `RequestIdLayer`, `CorsLayer`,
   `EtagLayer`, `CompressionLayer`, `BodyLimitLayer`, `IdempotencyLayer` et
   `AccessLogLayer` ont tous cette forme, donc `.layer(…)` sur eux ne compile
   pas :

   ```rust
   use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt};

   // La méthode RouterExt est la seule forme — le nom finit par `Layer`, mais
   // le type n'implémente pas `tower::Layer`.
   let app = router.security_headers(SecurityHeadersLayer::strict());
   ```

   Seuls ceux-ci sont un vrai `tower::Layer`, donc seuls ceux-ci acceptent `.layer(…)` :

   | Layer | Ce qu'il fait | En savoir plus |
   | --- | --- | --- |
   | `forms::csrf::CsrfLayer` | Bloque les envois de formulaire falsifiés | [Protection CSRF](#protection-csrf) |
   | `i18n::middleware::LocaleMiddleware` | Choisit la langue de chaque requête | [Middleware sensible à la locale](#middleware-sensible-à-la-locale) |
   | `auth::hmac_auth::HmacAuthLayer` | Vérifie les requêtes signées | [Signature de requêtes HMAC](auth-hmac.md) |
   | `auth::session_store::SessionLayer` | Charge et enregistre la session côté serveur | [Sessions](auth-sessions.md) |
   | `cache::page::CachePageLayer` | Met en cache des réponses GET entières | [Mettre en cache des pages entières](caching.md#mettre-en-cache-des-pages-entières) |
   | `middleware::tracing_layer::TracingLayer` | Enveloppe chaque requête dans un span `tracing` | [Spans de requête](logging.md#spans-de-requête-et-opentelemetry) |
   | `orm::signals::request::RequestSignalsLayer` | Déclenche `request_started` / `request_finished` | [Cycle de vie de la requête](orm.md#cycle-de-vie-de-la-requête) |
   | `middleware::method_override::MethodOverrideLayer` | Permet à un formulaire HTML d'envoyer PUT / PATCH / DELETE | [Le catalogue intégré](#le-catalogue-intégré) |
   | `api::api_version::VersionStrategy::as_layer()` | Place sur la requête la version d'API demandée | — |
   | `auth::decorators::login_required(…)` et les autres gardes | Ne laisse passer la requête que pour le bon utilisateur | [Décorateurs d'accès](auth-decorators.md) |

   Chaque module intégré exporte un trait `…RouterExt` (`SecurityHeadersRouterExt`,
   `RateLimitRouterExt`, …). Amenez-le dans la portée et vous obtenez une méthode
   `.security_headers()` / `.rate_limit()` / `.cors()` directement sur `Router`.
   C'est la manière idiomatique de câbler une pile :

   ```rust
   let app = router
       .request_id(RequestIdLayer::default())
       .access_log(AccessLogLayer::default())
       .rate_limit(RateLimitLayer::per_ip(60, Duration::from_secs(60)))
       .cors(CorsLayer::new().allow_origins(vec!["https://app.example.com"]))
       .security_headers(SecurityHeadersLayer::strict());
   ```

   `Cli` et `server::Builder` montent `RequestIdLayer` pour vous : n'y mettez donc
   pas `.request_id(...)` (réglez-le avec `Cli::request_id`) ; un simple
   `Router` doit l'ajouter lui-même. Une seconde couche est sans danger : l'ID le plus
   externe est celui que portent le handler, les journaux et l'en-tête `X-Request-Id`.

2. **Une fonction via `axum::middleware::from_fn`** — le moyen le plus rapide
   d'en écrire un ponctuel. Vous recevez la `Request` et un `Next` ; vous
   appelez `next.run(req)` pour continuer, et vous pouvez faire du travail de
   part et d'autre de cet appel. L'[exemple de fuseau
   horaire](#middleware-sensible-au-fuseau-horaire) ci-dessous est exactement cela.

Les deux se composent librement — un middleware `from_fn` *est* un layer, donc
il s'empile avec les composants intégrés dans la même chaîne `.layer(...)`.

---

## L'ordre compte

Un layer enveloppe tout ce qui a été ajouté **avant** lui, donc le **dernier**
layer que vous attachez est le **plus externe** — il s'exécute en premier à
l'aller et en dernier au retour. Imaginez la pile comme un oignon ; la requête
descend jusqu'au handler et la réponse remonte :

```text
            ┌──────────────────────────────────────┐
request  →  │ security_headers   (added last = top) │  → response
            │   ┌────────────────────────────────┐  │
            │   │ rate_limit                     │  │
            │   │   ┌──────────────────────────┐ │  │
            │   │   │ request_id (added first) │ │  │
            │   │   │      → handler →         │ │  │
            │   │   └──────────────────────────┘ │  │
            │   └────────────────────────────────┘  │
            └──────────────────────────────────────┘
```

Conséquences pratiques :

- **Placez `request_id` / `access_log` près du bas** (ajoutés en premier) afin
  que l'identifiant de corrélation et le span de journalisation couvrent tout
  ce qui s'exécute après eux.
- **Placez les gardes à rejet peu coûteux près du haut** (ajoutés en dernier) —
  `allowed_hosts`, `rate_limit`, `body_limit` — afin qu'une requête bloquée
  soit écartée avant d'atteindre les layers internes coûteux.
- **`security_headers` le plus à l'extérieur** afin que les en-têtes soient
  apposés sur *chaque* réponse, y compris celles court-circuitées par un layer
  interne (un 429, un 403).
- **`Cli`, `AppBuilder` et le `Builder` de tenancy rendent les erreurs du framework tout à l'extérieur**,
  juste à l'intérieur de l'id de requête : un 404, 405, 413, 429, 403, 504 ou un
  500 de panic venant de n'importe quel layer est envoyé dans le
  [format d'erreur](api-conventions.md#un-seul-format-derreur) de l'app. Les réponses de vos
  propres layers passent telles quelles, sauf si elles retournent `ApiError`.

---

## Le catalogue intégré

La plupart des entrées sont des structs de configuration installées par leur
one-liner `…RouterExt`, pas des `tower::Layer` — les rares qui acceptent
`.layer(…)` sont listées plus haut. Amenez le trait `…RouterExt` du module dans la
portée pour obtenir la méthode.

| Préoccupation | Layer | Câblez-le avec |
| --- | --- | --- |
| **Sécurité & accès** | | |
| En-têtes de sécurité (HSTS, XFO, CSP…) | `SecurityHeadersLayer` | `.security_headers(..)` |
| CSRF (cookie double-submit) | `CsrfLayer` | `.layer(csrf::layer())` |
| CORS | `CorsLayer` | `.cors(..)` |
| Liste blanche d'hôtes | `AllowedHostsLayer` | `.allowed_hosts(..)` |
| Autorisation/blocage d'IP | `IpFilterLayer` | `.ip_filter(..)` |
| Forcer HTTPS | `SslRedirectLayer` | `.ssl_redirect(..)` |
| Nonce CSP par requête | `CspNonceLayer` | `.csp_nonce(..)` |
| Signature de requête HMAC | `HmacAuthLayer` | `.layer(..)` |
| **Trafic & résilience** | | |
| Limitation de débit (par IP/globale) | `RateLimitLayer` | `.rate_limit(..)` |
| Limitation de débit distribuée (adossée au cache) | `CacheRateLimitLayer` | `.cache_rate_limit(..)` |
| Timeout de requête | `RequestTimeoutLayer` | `.request_timeout(..)` |
| Taille de corps maximale | `BodyLimitLayer` | `.body_limit(..)` |
| Mode maintenance (503) | `MaintenanceLayer` | `.maintenance(..)` |
| Clés d'idempotence | `IdempotencyLayer` | `.idempotency(..)` |
| Restreindre les méthodes HTTP | `MethodRestrictLayer` | `.require_get()` / `.require_post()` / `.require_safe()` / `.require_methods([..])` |
| Surcharge de méthode (champ `_method` / `X-HTTP-Method-Override`) | `MethodOverrideLayer` | `.layer(..)` |
| Pages d'erreur personnalisées | `ErrorPagesLayer` | `.error_pages(..)` |
| **Observabilité** | | |
| Identifiant de requête (`X-Request-Id`) | `RequestIdLayer` | `.request_id(..)` |
| [Journal d'accès](logging.md#le-journal-daccès) (PII expurgées) | `AccessLogLayer` | `.access_log(..)` |
| Spans `tracing` | `TracingLayer` | `.layer(..)` |
| En-tête `Server-Timing` | `ServerTimingLayer` | `.server_timing(..)` |
| IP client réelle (derrière des proxys) | `RealIpLayer` | `.real_ip(..)` ; lisez-la avec l'extracteur `ClientAddr` |
| Signaux de requête (`request_started` / `request_finished`) | `RequestSignalsLayer` | `.layer(..)` |
| **Contenu & réponse** | | |
| Compression gzip/deflate | `CompressionLayer` | `.compression(..)` |
| ETag / GET conditionnel | `EtagLayer` | `.etag(..)` |
| Redirection de slash final | `TrailingSlashLayer` | `.trailing_slash(..)` |
| Mise en cache de page | `CachePageLayer` | `.layer(..)` |
| **Localisation** | | |
| Négociation de locale | `LocaleMiddleware` | `.layer(..)` (+ extracteur `ActiveLocale`) |
| Fuseau horaire actif | *(à composer avec `from_fn`)* | voir [ci-dessous](#middleware-sensible-au-fuseau-horaire) |
| **Développement** | | |
| Rechargement à chaud | `LiveReloadLayer` | `.livereload(..)` |
| Panneau de débogage | `DebugPanelLayer` | `.debug_panel()` / `.debug_panel_with(..)` |

Avec `tenancy`, montez `CachePageLayer` dans la couche tenancy : sur un router
passé au builder du serveur. Il met le tenant résolu dans la clé ; hors de la
couche tenancy il ne voit pas le tenant et ne met rien en cache. Un CDN devant
doit aussi varier selon l'en-tête du tenant (`X-Org`), sinon il mélangera
lui-même les tenants.

**Version d'API.** `VersionStrategy` dit d'où vient la version : `Header("X-API-Version")`, `Query("version")` (décodée du pourcentage), `UrlPrefix` (`/v1/users` donne `v1`) ou `Fixed("v1")`. Montez-la avec `.layer(strategy.as_layer())` et lisez-la avec l'extracteur `ApiVersion`. `strategy.or_default("v1")` donne cette version à une requête qui n'en envoie pas ; sans lui, `ApiVersion::as_str()` vaut `None` pour une telle requête.

Les sections suivantes détaillent celles que la requête a demandées.

### Clés de limitation et corps du 429

`KeyBy` choisit qui partage un bucket : `Ip`, `Header`, `Global`, `Tenant`,
ainsi que `User` (l'utilisateur authentifié, par tenant), `ApiKey` (l'id de la
clé, jamais son secret : une clé d'API `require_auth` ou le `keyId` HMAC),
`UserRoute` (un utilisateur sur un motif de route) et `KeyBy::custom(name, |parts| ..)`
pour votre propre clé. `User`, `ApiKey` et `UserRoute` demandent le limiteur
**à l'intérieur** de la couche d'authentification (`.rate_limit(..)` avant
`.require_auth()`) et reviennent à l'IP du client sans utilisateur ni clé, tout
comme une closure qui renvoie `None`. Sans `tenancy`, il n'y a pas d'utilisateur
intégré : `User` vaut `Ip`. Donnez à chaque closure son `name` : les limiteurs
d'un cache partagé s'en servent pour se distinguer. Avec `tenancy`, `Header`,
les closures et les buckets d'utilisateur et de clé comptent par tenant : celui
auquel l'identifiant est lié, sinon celui de la requête. Une requête avec tenancy
montée mais sans tenant résolu compte dans ses propres buckets.
`.on_limited(|info, req| ..)` sur `RateLimitLayer` et `CacheRateLimitLayer`
façonne le corps du `429` ; `Retry-After` et les en-têtes `x-ratelimit-*` sont
ajoutés si vous les omettez. Sans hook, le corps est une erreur du framework,
envoyée dans le [format d'erreur](api-conventions.md#un-seul-format-derreur) de
l'app ; un corps `on_limited` est envoyé tel que vous l'avez construit.

```rust
use rustango::middleware::rate_limit::{KeyBy, RateLimitLayer, RateLimitRouterExt};
use std::time::Duration;

let minute = Duration::from_secs(60);
let app = Router::new()
    // 10 requests a minute per signed-in user.
    .route("/reports", get(reports))
    .rate_limit(RateLimitLayer::per_user(10, minute))
    // Any key you like; `None` falls back to the client IP.
    .rate_limit(RateLimitLayer::keyed(
        KeyBy::custom("plan", |parts| {
            parts.headers.get("x-plan")?.to_str().ok().map(str::to_owned)
        }),
        100,
        minute,
    ))
    // Your own 429 body; `Retry-After` is still set.
    .rate_limit(RateLimitLayer::global(1000, minute).on_limited(|info, _req| {
        (StatusCode::TOO_MANY_REQUESTS, format!("retry in {}s", info.retry_after)).into_response()
    }));
```

---

## Middleware sensible à la locale

`LocaleMiddleware` résout une locale par requête et l'injecte dans la requête
afin que n'importe quel handler puisse la lire. L'ordre de sélection est le
suivant : **cookie → `Accept-Language` → valeur par défaut**. La première
locale que vous listez est la valeur par défaut, sauf si vous la surchargez.

```rust
use rustango::i18n::middleware::{ActiveLocale, LocaleMiddleware};

// First entry is the default; `.default("en")` is explicit here. `ar`
// (Arabic) is included so we can prove the RTL convenience too.
let layer = LocaleMiddleware::new(&["en", "fr", "ar"]).default("en");

let app = Router::new()
    .route(
        "/",
        // The extractor pulls the locale the layer chose for THIS request.
        get(|loc: ActiveLocale| async move { format!("{} {}", loc.0, loc.direction()) }),
    )
    .layer(layer);
```

Les handlers lisent le résultat avec l'extracteur `ActiveLocale`. Il est
`Infallible` — si aucun middleware ne s'est exécuté, il retombe sur `"en"` — et
il porte des helpers RTL afin que les templates puissent brancher selon la
bidirectionnalité :

```rust
loc.0            // the picked locale, e.g. "fr"
loc.direction()  // "ltr" / "rtl" — feed straight into <html dir="…">
loc.is_rtl()     // true for ar, he, fa, …
```

Le nom du cookie est par défaut `django_language` — un nom historique conservé
pour des raisons de compatibilité ; changez-le avec `.cookie_name("my_locale".to_string())` — le paramètre est
`impl Into<Option<String>>`, ce que `&str` ne satisfait pas, donc un littéral nu
est une erreur de borne de trait — ou passez `None` pour désactiver
entièrement la recherche par cookie. L'ordre de résolution, vérifié de bout en
bout :

```rust
// Cookie says fr, Accept-Language says ar → the cookie wins.
//   Cookie: django_language=fr ; Accept-Language: ar   → "fr ltr"
//
// No cookie → negotiate Accept-Language (ar is RTL).
//   Accept-Language: ar,en;q=0.5                        → "ar rtl"
//
// Neither cookie nor a supported language → the default locale.
//   (no headers)                                        → "en ltr"
```

Pour des locales en préfixe d'URL (`/en/about`, `/fr/about`) au lieu de la
négociation par en-tête, montez un sous-routeur par locale avec
`Router::nest("/fr", …)` et injectez-y la locale.

---

## Middleware sensible au fuseau horaire

Il n'y a délibérément **aucun layer de fuseau horaire**. À la place, le
framework vous donne un décalage actif task-local (`rustango::i18n::timezone`)
et un décodeur d'en-tête/cookie, et vous composez un middleware d'une ligne qui
l'active — l'exemple canonique du « écrivez le vôtre ». Le principe est le
suivant : stockez en UTC, affichez selon l'horloge locale de
l'utilisateur.

```rust
use axum::middleware::{from_fn, Next};
use rustango::i18n::timezone::{current_offset, from_request_headers, with_offset};

/// Per-request middleware: decode the client's UTC offset from the
/// `tz_offset` cookie (or a `Time-Zone:` header), then run the rest of the
/// stack with that offset active so `current_offset()` / the `localtime`
/// Tera filter see it. Falls back to UTC when nothing parseable is sent.
async fn timezone_mw(req: Request<Body>, next: Next) -> Response {
    match from_request_headers(req.headers(), "tz_offset") {
        Some(offset) => with_offset(offset, next.run(req)).await,
        None => next.run(req).await,
    }
}

let app = Router::new()
    .route(
        "/now",
        // The handler runs inside the activated scope, so the task-local
        // offset is visible here (and inside any `.await` it makes).
        get(|| async { current_offset().local_minus_utc().to_string() }),
    )
    .layer(from_fn(timezone_mw));
```

`with_offset` installe le décalage dans un **`tokio::task_local`**, de sorte
qu'il survit aux points `.await` et aux sauts de thread au sein de la requête —
contrairement à un thread-local, il ne disparaît pas quand tokio replanifie la
tâche. À l'intérieur de la portée :

- `current_offset()` retourne le `FixedOffset` actif (UTC en dehors de toute
  portée),
- `localtime(utc_dt)` convertit un `DateTime` UTC stocké vers celui-ci,
- le filtre Tera `{{ ts | localtime }}` (enregistré avec
  `timezone::register_filters`) l'affiche automatiquement,
- les filtres `dateformat`, `timeformat` et `naturalday` l'utilisent aussi, si
  bien que « today » est le jour de l'utilisateur.

`from_request_headers` accepte d'abord le cookie `tz_offset`, puis un en-tête
`Time-Zone:` (ou `X-Timezone:`). Les formats acceptés sont flexibles —
`"+05:30"`, `"+0530"`, `"Z"`/`"UTC"`, ou des **minutes entières signées**
(`"330"`, `"-300"`), la forme que produit `Date.getTimezoneOffset()` de JS. Le
cookie est généralement posé par un minuscule extrait au chargement de la page :

```html
<script>
  // getTimezoneOffset() is positive west-of-UTC, so flip the sign.
  const minutes = -new Date().getTimezoneOffset();
  document.cookie = `tz_offset=${minutes};path=/;max-age=31536000`;
</script>
```

Comportement, vérifié :

```rust
// Cookie: tz_offset=330  (UTC+05:30)   → current_offset() = +19800s
// Header: Time-Zone: -300 (UTC-05:00)  → current_offset() = -18000s
// nothing sent                          → current_offset() = 0 (UTC)
```

> **Note — `FixedOffset`, pas IANA.** Cela modélise le fuseau horaire actif
> comme un décalage fixe, ce qui est tout ce dont un *instant unique* a besoin
> et évite la base `chrono-tz` d'environ 3 Mo. Cela ne gère **pas** les
> transitions d'heure d'été. Pour un support IANA complet, parsez le `Tz` de
> l'utilisateur avec `chrono-tz` au moment de la requête et passez
> `tz.offset_from_utc_datetime(...)` à `with_offset` — la forme du middleware
> ci-dessus est inchangée.

---

## En-têtes de sécurité

`SecurityHeadersLayer` appose les en-têtes standard de durcissement du
navigateur — HSTS, `X-Frame-Options`, `X-Content-Type-Options`,
Referrer-Policy, et une Content-Security-Policy optionnelle — sur chaque
réponse, en une ligne.

```rust
use rustango::middleware::security_headers::{CspBuilder, SecurityHeadersLayer, SecurityHeadersRouterExt};

let app = Router::new()
    .route("/", get(|| async { "ok" }))
    .security_headers(SecurityHeadersLayer::strict().csp(CspBuilder::strict_starter().build()));
```

Cela durcit chaque réponse :

```rust
// strict-transport-security: max-age=31536000; includeSubDomains; preload
// x-content-type-options:     nosniff
// x-frame-options:            DENY
// content-security-policy:    <built from CspBuilder::strict_starter()>
```

Trois presets couvrent les cas courants :

| Preset | À utiliser pour | HSTS | `X-Frame-Options` |
| --- | --- | --- | --- |
| `strict()` | production | 1 an + preload | `DENY` |
| `relaxed()` | pages intégrables | 1 an | `SAMEORIGIN` |
| `dev()` | dev local | *(omis)* | — |

`empty()` n'envoie aucun en-tête. `from_preset("strict" | "relaxed" | "dev" | "none")`
choisit par nom ; un nom inconnu donne `strict()`, une faute de frappe ne retire
donc jamais les en-têtes.

Utilisez `dev()` en local — HSTS épinglerait autrement votre navigateur sur
HTTPS pendant un an sur `localhost`. Construisez une CSP de manière fluide avec
`CspBuilder` (`.default_src(..)`, `.script_src(..)`, …, `.build()`), et
déployez-la en toute sécurité avec `.csp_report_only(true)` +
`.csp_report_uri("/csp-report")` avant de l'appliquer.

### CSP pour une application WebAssembly

`CspBuilder::strict_wasm_app()` est une politique stricte pour une application WASM de même origine : `default-src 'none'`, `script-src 'self' 'wasm-unsafe-eval'` (le WASM se compile, le `eval` JS non), aucun script ou style en ligne, images et médias `blob:`, et `require-trusted-types-for 'script'`. Élargissez-la seulement là où c'est nécessaire :

```rust
use rustango::middleware::security_headers::CspBuilder;

let csp = CspBuilder::strict_wasm_app()
    // A storage bucket the client uploads to.
    .add_source("connect-src", "https://bucket.example.com")
    // Workers from `blob:` URLs, minted only by the `app-boot` Trusted Types policy.
    .blob_workers("app-boot")
    .build();
```

N'utilisez `blob_workers` que si le script du worker est récupéré avec SRI et que la politique admet ce seul blob. Une page avec une import map en ligne a besoin de son hash : construisez la CSP par réponse avec `.script_hash(&import_map)`, en passant le texte de la map que votre code intègre (jamais un texte relu depuis le HTML, que du balisage injecté pourrait choisir), et posez-la sur cette réponse. La couche conserve un en-tête CSP déjà posé par le handler, donc la politique statique couvre toujours toutes les autres réponses.

---

## Protection CSRF

Le CSRF (cross-site request forgery) survient quand un autre site trompe le
navigateur d'un utilisateur connecté pour lui faire soumettre une requête à
votre application. **Rustango** se défend avec le pattern **double-submit
cookie**, dans `rustango::forms::csrf` (derrière la feature `csrf`, activée
automatiquement par `admin`).

```rust
use rustango::forms::csrf;

let app = Router::new()
    .route("/form", get(|| async { "render form" }))
    .route("/submit", post(|| async { "accepted" }))
    .layer(csrf::layer());
```

Une méthode sûre (GET/HEAD/OPTIONS/TRACE, et `QUERY` tant que
`require_csrf_on_query` n'est pas activé) émet un cookie `rustango_csrf`. Une méthode
non sûre (POST/PUT/PATCH/DELETE) doit renvoyer la valeur de ce cookie, soit dans
l'en-tête `X-CSRF-Token` soit dans le champ de formulaire `_csrf` ; une
non-concordance donne un `403 Forbidden` :

```rust
// GET /form                            → 200 + Set-Cookie: rustango_csrf=…
//
// POST /submit  (no token)             → 403 Forbidden
//
// POST /submit  with both:
//   Cookie:        rustango_csrf=<t>
//   X-CSRF-Token:  <t>                 → 200 OK   (double-submit matches)
```

Dans les templates Tera, `{{ csrf_token }}` donne le jeton brut et
`{{ csrf_input | safe }}` un `<input name="_csrf">` caché prêt à l'emploi — déposez-en
un dans chaque formulaire. Le `| safe` est obligatoire : Tera échappe `.html`
automatiquement, sans quoi le formulaire ne porte aucun champ `_csrf` et chaque
POST renvoie 403. Le formulaire de connexion de l'admin fait exactement cela —
voir `crates/rustango/src/admin/templates/login.html`. Surchargez les noms de cookie/en-tête ou le flag
`Secure` avec `csrf::with_config(CsrfConfig)`. Le simple `csrf::layer()` prend le
flag `Secure` de la politique de session ; avec `with_config` c'est
`CsrfConfig::secure` (par défaut `true` ; `.allow_insecure_for_dev()` le coupe pour
le dev en HTTP). La vérification de l'en-tête Origin s'exécute toujours et
accepte le Host de la requête ; une SPA servie depuis une autre origine s'ajoute
avec `.trust_origin(..)` ou `.with_trusted_origins([...])`. Pour des endpoints
collecteurs append-only atteints via `navigator.sendBeacon` (p. ex. analytics)
qui ne peuvent pas envoyer d'en-tête de jeton, `CsrfConfig::exempt_prefix("/path")`
saute l'application pour un préfixe de chemin étroit. L'auto-admin active le CSRF
sur chaque mutation, sans possibilité d'opt-out.

---

## Écrire votre propre middleware

Vous avez déjà vu la forme rapide — le [middleware de fuseau
horaire](#middleware-sensible-au-fuseau-horaire) est un exemple `from_fn` complet. Utilisez
`from_fn` chaque fois que la logique est spécifique à l'application et que vous
n'avez pas besoin de la configurer :

```rust
use axum::middleware::{from_fn, Next};

async fn add_app_version(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;          // run the rest of the stack
    resp.headers_mut()
        .insert("X-App-Version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    resp                                          // …then touch the response
}

let app = router.layer(from_fn(add_app_version));
```

Optez pour un **`tower::Layer`** complet lorsque le middleware est réutilisable
et configurable — quand vous le distribueriez comme partie d'une bibliothèque.
Le pattern est une petite structure `Layer` qui construit un `Service`, plus
(par convention) un trait d'extension `…RouterExt` pour le one-liner.
`rustango::middleware::request_id` est la plus petite référence complète à copier :

- `RequestIdLayer` — le layer configurable (`::default()`, `::always_generate()`, `.with_always_generate(bool)`),
- `RequestId` — un extracteur `FromRequestParts` pour que les handlers puissent
  lire l'identifiant,
- `RequestIdRouterExt` — fournit `Router::request_id(layer)`.

`LocaleMiddleware` (à lire dans `crates/rustango/src/i18n/middleware.rs`) est un
second exemple travaillé — les mêmes quatre pièces, plus une méthode pure
`.pick(&req)` testable unitairement sans démarrer de serveur. Modélisez vos
nouveaux layers sur l'un ou l'autre.

---

## Voir aussi

- [Guide de sécurité](security.md) — la pile complète de défense en profondeur
  et une checklist au moment du déploiement (`manage check --deploy`).
- [Authentification](auth-backends.md) — les backends d'auth et le middleware
  `CurrentUser` s'appuient sur le même mécanisme de layer.
- [URLs & routage](urls.md) — où les layers s'attachent aux routeurs et
  sous-routeurs.
