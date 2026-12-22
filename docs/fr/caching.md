# Mise en cache

La mise en cache stocke le résultat d'un travail coûteux — une requête lourde,
un fragment rendu, un appel d'API tierce — afin que la requête suivante l'obtienne
instantanément au lieu de le recalculer. **Rustango** vous donne un unique trait
`Cache` avec des backends interchangeables (in-memory, Redis, base de données),
un helper de calcul-au-miss (`get_or_set`), et des helpers JSON typés. Changez de
backend sans toucher à un seul site d'appel : les appels restent identiques,
seule la configuration change.

[![Caching in Rustango: get_or_set checks the cache, runs the factory only on a miss, stores the result with a TTL, and serves hits instantly; the same Cache trait backs InMemory, Redis, and DB](../img/caching.png)](../img/caching.png)

> **Un terme vous est inconnu ?** *cache*, *TTL*, *clé*, *backend* — voir le
> [glossaire](glossary.md).

> **Source :** `rustango::cache` (`Cache`, `InMemoryCache`, `NullCache`,
> `get_or_set`, `get_json`, `set_json`, `BoxedCache`, `from_settings`) — derrière
> la feature `cache` (activée par défaut). `RedisCache` requiert la feature
> `cache-redis` (désactivée par défaut).
>
> **Version exécutable :** chaque extrait est copié depuis
> [`cache_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_doc.rs)
> (`cargo test -p rustango --test cache_doc`) ; le backend base de données est
> éprouvé en dogfooding sur SQLite par
> [`cache_db_backend_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_db_backend_sqlite_live.rs).

## Table des matières

- [Étape 1 — Choisir un backend](#étape-1--choisir-un-backend)
- [Étape 2 — get / set / delete](#étape-2--get--set--delete)
- [Étape 3 — get_or_set (cache-aside)](#étape-3--get_or_set-cache-aside)
- [Valeurs JSON typées](#valeurs-json-typées)
- [TTL et expiration](#ttl-et-expiration)
- [Changer de backend](#changer-de-backend)
- [Feature flags](#feature-flags)
- [La mise en cache en multi-tenancy](#la-mise-en-cache-en-multi-tenancy)
- [Partager le travail entre pods](#partager-le-travail-entre-pods)
- [Mettre en cache des pages entières](#mettre-en-cache-des-pages-entières)
- [Référence](#référence)
- [Voir aussi](#voir-aussi)

---

## Étape 1 — Choisir un backend

Chaque backend implémente le même trait `Cache`, donc votre code est identique
quel que soit celui que vous choisissez. Le code applicatif détient un
**`BoxedCache`** (`Arc<dyn Cache>`) et ne nomme jamais le type concret :

```rust
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

let cache: BoxedCache = Arc::new(InMemoryCache::new());
```

| Backend | Feature | `[cache] backend` | À utiliser pour |
|---|---|---|---|
| `InMemoryCache` | `cache` | `memory` *(défaut)* | dev, tests, processus unique (HashMap par processus + TTL) |
| `RedisCache` | `cache-redis` | `redis` | production ; partagé entre réplicas |
| `DatabaseCache` | `cache` | `db` / `database` | production sans Redis ; une table `rustango_cache` |
| `FileCache` | `cache` | `file` | un fichier par clé sous `file_cache_dir` ; partagé seulement si le répertoire l'est |
| `NullCache` | `cache` | `null` / `none` | désactiver la mise en cache (chaque lecture rate) — pratique en tests |

Il n'y a pas de valeur `postgres` — le backend base de données est `db` ou
`database`. Un commentaire de doc de `CacheSettings` affirmait le contraire
autrefois, et une valeur non reconnue vous donne un cache en mémoire avec un
avertissement.

Il n'y a pas de valeur `postgres` : le backend base de données est `db` ou
`database`. Les valeurs sont en minuscules. Une valeur inconnue ou mal casée
(`Redis`, une faute de frappe), ou `file` sans `file_cache_dir`, est refusée :
`from_settings` panique au démarrage et `from_settings_async` renvoie l'erreur.
Un substitut par processus casserait ce que garantit un cache partagé.

`FileCache` balaie un seizième de son répertoire à la recherche d'entrées
expirées toutes les 16 écritures. Appelez `FileCache::purge_expired()` de façon
planifiée pour tout balayer. Sous Unix, les nouveaux répertoires sont créés en
0700 et les entrées en 0600.

---

## Étape 2 — get / set / delete

Le cœur du trait est quatre méthodes async. `set` prend un TTL optionnel
(`None` = pas d'expiration) ; `get` retourne `Option<String>` (`None` sur un
miss) :

```rust
use rustango::cache::{Cache, InMemoryCache};

let cache = InMemoryCache::new();

assert_eq!(cache.get("greeting").await?, None);     // miss
cache.set("greeting", "hello", None).await?;        // store, no expiry
assert_eq!(cache.get("greeting").await?.as_deref(), Some("hello"));
assert!(cache.exists("greeting").await?);

cache.delete("greeting").await?;                    // gone
```

Il existe aussi des variantes par lots — `get_many` / `set_many` /
`delete_many`.

---

## Étape 3 — get_or_set (cache-aside)

C'est celle que vous utiliserez le plus. `get_or_set` retourne la valeur en
cache, ou — sur un miss — exécute votre factory, stocke le résultat avec un TTL,
et le retourne. La factory **ne s'exécute que sur un miss** :

```rust
use rustango::cache::get_or_set;
use std::time::Duration;

let stats: HomeStats = get_or_set(
    &*cache,                       // &dyn Cache
    "home:stats",
    || async { compute_home_stats(&pool).await },   // runs only on a miss
    Some(Duration::from_secs(60)),                   // cache for 60s
).await?;
```

Le test sous-jacent appelle `get_or_set` deux fois pour la même clé et affirme
que la factory s'est exécutée **exactement une fois** — le second appel est
servi depuis le cache.

> **Invalidez à l'écriture.** Le cache-aside signifie des données périmées
> jusqu'à ce que le TTL expire. Pour des données qui changent, faites aussi
> `delete(key)` quand vous les écrivez — p. ex. depuis un [signal
> `post_save`](orm.md) que vous envoyez après l'enregistrement (l'enregistrement
> ne l'envoie pas) — pour que la lecture suivante recalcule.

---

## Valeurs JSON typées

`get_json` / `set_json` sérialisent n'importe quel type
`Serialize`/`Deserialize` en JSON, de sorte que vous mettez en cache des
structs et des listes, pas seulement des chaînes :

```rust
use rustango::cache::{get_json, set_json};

#[derive(serde::Serialize, serde::Deserialize)]
struct Profile { id: i64, name: String }

set_json(&*cache, "profile:7", &profile, None).await?;
let back: Option<Profile> = get_json(&*cache, "profile:7").await?;   // None on a miss
```

(`get_or_set` les utilise en interne, c'est pourquoi son type de valeur doit
être `Serialize + Deserialize`.)

---

## TTL et expiration

Passez une `Duration` à `set` (ou `get_or_set`) et l'entrée disparaît après
elle. Vérifié : une entrée de 50 ms est lisible immédiatement et disparue après
80 ms.

```rust
cache.set("flash", "x", Some(Duration::from_millis(50))).await?;
// ...50ms later...
assert_eq!(cache.get("flash").await?, None);   // expired
```

`InMemoryCache::with_default_ttl(d)` définit un TTL par défaut appliqué lorsque
vous passez `None`.

### Un TTL est une borne supérieure, pas une garantie

`InMemoryCache` est **borné en taille par défaut** — 256 Mio ou 100 000 entrées,
selon ce qui est atteint en premier — avec une éviction LRU approximative. Un
afflux de clés uniques ne peut donc pas faire croître le processus sans limite,
mais cela signifie aussi qu'**une entrée peut disparaître avant l'expiration de
son TTL** si elle est la moins récemment utilisée au moment où le budget est
atteint. L'éviction supprime d'abord les entrées déjà expirées, puis les moins
récemment utilisées, jusqu'à passer 10 % sous les deux budgets. Les entrées
écrites avec `set_forever` (feature flags) sont hors budget et jamais évincées
tant qu'elles restent dans leurs propres plafonds — 16 Mio ou 10 000 entrées
(`.with_max_pinned_bytes(..)` / `.with_max_pinned_entries(..)`). Au-delà, les
nouvelles entrées `set_forever` sont stockées comme des entrées ordinaires,
évinçables, et un avertissement est journalisé une fois.

Traitez donc une lecture de cache comme « peut être absente » même à l'intérieur
du TTL. C'est vrai de tout backend de cache, mais ici la cause est
compréhensible et réglable :

```rust
InMemoryCache::new()
    .with_max_bytes(512 * 1024 * 1024)   // relever le budget
    .with_max_entries(0)                 // 0 = illimité (comportement d'avant le bornage)
```

Le TTL lui-même est appliqué paresseusement, à la lecture — il n'y a pas de
thread d'éviction en arrière-plan, donc une entrée expirée occupe encore sa place
jusqu'à ce que quelque chose la demande ou que l'éviction l'atteigne.

---

## Changer de backend

Parce que tout repose sur le trait `Cache`, passer de l'in-memory à Redis est un
changement d'une ligne au démarrage — habituellement piloté par la config afin
qu'il diffère selon l'environnement :

```rust
// Build the cache from `[cache]` settings. `from_settings_async` is the one
// to reach for — it can build the backends that need to connect.
let cache: BoxedCache = rustango::cache::from_settings_async(&settings.cache).await?;
```

| `backend` | `from_settings` (synchrone) | `from_settings_async` |
|---|---|---|
| `memory`, `null`, `file` | ✓ | ✓ |
| `redis` | **panique** — non constructible de façon synchrone | ✓ |
| `db` | **panique** — exige un `&Pool` à l'exécution | erreur ; construisez-le là où est le pool |

Le résolveur synchrone panique plutôt que de substituer un backend. Il avertissait
auparavant et renvoyait un cache en mémoire, qui n'est pas un cache partagé
dégradé : c'est un autre cache. Un cache par processus multiplie la limite de
`CacheRateLimitLayer` par le nombre de réplicas et empêche `verify_single_use`
d'échouer en fermeture, si bien que le même lien de réinitialisation fonctionne
une fois par réplica. Les deux sont documentés comme fonctionnant *parce que* le
cache est partagé, et un avertissement au démarrage n'atteint pas la personne qui
débogue cela une semaine plus tard.

`db` ne peut pas venir de `[cache]` du tout, car `DatabaseCache` a besoin d'un
pool que les réglages ne transportent pas :

```rust
let cache = DatabaseCache::new(pool.clone(), "rustango_cache");
cache.ensure_table().await?;
let boxed: BoxedCache = std::sync::Arc::new(cache);
```

En multi-tenant, construisez-le sur le pool du registre (`pools.registry_pool()`), pas sur
le pool d'un tenant, et donnez à chaque tenant une vue avec `CacheScope::for_tenant` (voir
plus bas). Le rôle de connexion d'un tenant en mode schéma ne crée rien : `ensure_table` sur
son pool échoue, et une migration ne peut pas créer une table `rustango_*` (`MV2-E034`).
La connexion du registre crée la table une fois, sur chaque backend et chaque mode de stockage.

En production, pointez-le vers Redis (partagé entre tous vos réplicas) :

```rust
use rustango::cache::RedisCache;   // needs the `cache-redis` feature
let cache: BoxedCache = std::sync::Arc::new(RedisCache::new("redis://localhost").await?);
```

Les mêmes appels `get` / `set` / `get_or_set` — seul le constructeur a changé.

---

Les stores de sécurité (limites de connexion, verrouillage de compte, limiteur de débit et store de nonces HMAC) comptent dans le cache partagé, sinon par processus. Chaque chemin de service intégré appelle `cache::warn_weak_stores()` au moment du bind ; il journalise une fois, sous la cible `rustango::security_stores`, chaque store qui compte par processus ou ne stocke rien. Si vous servez l'application autrement, appelez-le vous-même après avoir construit l'application.

### Délais d'attente Redis

Un Redis qui ne répond plus ne doit pas figer votre app. Deux clés posent une limite de temps (en millisecondes) au backend Redis :

```toml
[cache]
backend = "redis"
redis_url = "redis://localhost"
redis_connect_timeout_ms = 5000   # one connect attempt
redis_command_timeout_ms = 2000   # one command, from send to reply
```

Si vous omettez une clé, la valeur indiquée ci-dessus s'applique. Un appel de cache qui dépasse le délai renvoie une erreur de cache, et l'appelant peut se rabattre sur la base de données.

---

## Feature flags

Un feature flag est un interrupteur marche/arrêt que vous basculez à l'exécution, sans déploiement. Servez-vous-en pour livrer du code éteint, l'allumer pour quelques personnes, puis pour tout le monde. `FeatureFlags` garde les interrupteurs dans n'importe quel `Cache` ; prenez Redis quand chaque réplique doit voir le même état.

```rust
use rustango::cache::feature_flags::FeatureFlags;
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

let cache: BoxedCache = Arc::new(InMemoryCache::new());
let flags = FeatureFlags::new(cache);

flags.enable_for_user("new_checkout", "u-42").await?; // one person
flags.set_percentage("new_checkout", 25).await?;      // a quarter of everyone

if flags.is_enabled_for("new_checkout", "u-7").await {
    // new path
}
```

Pour un utilisateur, la première règle qui s'applique gagne : son propre override, puis le `enable` ou `disable` global, puis le pourcentage. Le pourcentage hache l'identifiant de l'utilisateur, si bien qu'une personne reste du même côté et ne clignote pas. `is_enabled(name)` lit seulement l'interrupteur global. Les flags n'expirent jamais, sauf si vous appelez `.ttl(duration)`. Avec la tenancy, `FeatureFlags::for_tenant(&slug)` garde séparés les overrides par utilisateur de chaque tenant.

---

## La mise en cache en multi-tenancy

`Cache` est un magasin plat indexé par `&str`, ce qui en multi-tenancy fait de
la clé naturelle la clé qui fuit : un handler — ou pire une tâche d'arrière-plan,
qui n'a aucun tenant ambiant où puiser — écrit `"stats:monthly"` pour un tenant
et tous les autres le relisent.

Prenez la vue du tenant avec **`CacheScope::for_tenant(..).app()`** (un
`ScopedCache` en interne) pour que l'espace de noms soit appliqué à votre place
et que le site d'appel ne puisse pas l'oublier :

```rust
use rustango::cache::CacheScope;

// From the Org the resolver already produced:
let tenant = TenantSlug::of(&t.org).expect("a registry org");
let cache = CacheScope::for_tenant(shared.clone(), &tenant).app();

cache.set("stats:monthly", &json, ttl).await?;   // stored as tenant:#org:7:acme:app:stats:monthly
cache.get("stats:monthly").await?;               // reads only acme's entry
cache.clear().await?;                            // drops ONLY acme's entries
```

La vue est elle-même un `Cache`, elle se glisse donc partout où un
`BoxedCache` est attendu — `cache_page`, `cache_fragment`, les rate limiters,
`DistributedLock`. Elle transmet au backend interne avec les clés remappées plutôt
que de réimplémenter quoi que ce soit, si bien que les primitives natives (Redis
`INCRBY`, `SET NX`) gardent leur atomicité. `get_many` / `set_many` / `delete_many`
sont aussi transmis, mais aucun backend fourni ne les regroupe encore : chaque clé
coûte un aller-retour.

**Compteurs atomiques et verrous.** `Cache::incr` est derrière le
[rate limiting](middleware.md) et le verrouillage par compte ; `Cache::add`
(set-if-absent) est derrière `DistributedLock`. `Cache::add` est atomique sur les trois —
`RedisCache` (`SET NX`), `InMemoryCache` (qui garde son verrou pendant le
read-modify-write) et `DatabaseCache`, qui effectue le test-and-set sous des
verrous de ligne, de sorte qu'une course se résout en exactement un gagnant.
`Cache::incr` est atomique sur les trois aussi : `DatabaseCache` le fait en un
seul upsert. `FileCache` fait les deux sous un verrou par entrée, valable sur un
seul hôte. Un `DistributedLock` ou un compteur exact entre réplicas fonctionne
donc avec Redis ou la base de données. Chaque backend compte sur toute la plage
`i64` ; un dépassement est une erreur et laisse le compteur inchangé.
Une valeur stockée ne compte que sous la forme exacte écrite par `incr`
(`"7"`, `"-3"`) ; `"+7"`, `"007"`, `" 5"` ou `"abc"` valent 0 partout. Une
valeur texte contenant un caractère NUL est refusée par tous les backends ;
stockez ces données avec `set_bytes`.

**Agir seulement si la valeur est encore la vôtre.** Un *pod* est une copie de
votre application qui tourne. `delete_if(key, expected)` supprime une clé
seulement si elle contient encore la valeur attendue.
`touch_if(key, expected, ttl)` lui donne une nouvelle durée de vie, avec la même
règle. Les deux répondent `true` quand l'action a eu lieu.

```rust
// Write our own mark, for one minute.
cache.set("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Still ours? Then keep it one more minute.
let kept = cache.touch_if("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Done: remove our mark, but never the mark of another pod.
let removed = cache.delete_if("export:owner", "pod-7").await?;
```

Pensez à un vestiaire : on ne vous rend un manteau qu'avec le bon ticket. Le
contrôle et l'action sont une seule étape dans chaque backend intégré : aucun
autre pod ne peut écrire entre les deux. Un `DistributedLock` est libéré ainsi :
un pod lent ne libère jamais le verrou du suivant. Si vous écrivez votre propre
`Cache`, implémentez les deux : la version par défaut lit d'abord et agit
ensuite, ce qui n'est pas sûr en cas de course.

Dans un bloc `atomic` sur la base du cache, les deux renvoient
`CacheError::Refused`, car la réponse est nécessaire tout de suite. Un verrou
libéré à cet endroit devient libre à la fin du bloc.

Deux choses à savoir :

| | |
|---|---|
| **C'est un espace de noms, pas une frontière** | Tout vit encore dans un seul backend, et du code détenant le cache *non cadré* peut lire n'importe quelle clé. L'idée est que le chemin ergonomique soit le chemin correct. |
| **`clear()` a besoin d'énumérer les clés** | Il passe par `Cache::delete_prefix`, et tous les backends intégrés l'implémentent : `InMemoryCache` filtre sa map, `DatabaseCache` émet `DELETE … LIKE 'prefix%'` avec `%`, `_` et le caractère d'échappement eux-mêmes échappés, `RedisCache` utilise `SCAN`+`MATCH` avec les métacaractères glob échappés, et `FileCache` parcourt son répertoire et compare la clé stockée dans chaque entrée. Un backend qui ne l'implémente pas renvoie désormais une **erreur** plutôt qu'un repli. `DatabaseCache` stocke les clés de plus de 255 octets hachées et compare un préfixe de plus de 190 octets sur ses 190 premiers octets seulement : il peut supprimer des clés en trop, jamais en moins. |

Le `Cache::clear()` non cadré reste global au processus : utilisez la vue cadrée
dès que c'est le changement d'un seul tenant qui a déclenché l'invalidation.

**Où se trouve la table.** `migrate` crée la table `rustango_cache` chez chaque
tenant : dans sa base, ou dans son schéma. Jamais dans le *registre*, la base qui
liste vos tenants. Un `DatabaseCache` pour un tenant ne demande donc aucune
préparation :

```rust
// `pool` est le pool du tenant, par exemple `ctx.pool()` dans un job de tenant.
let cache = Arc::new(DatabaseCache::new(pool.clone(), "rustango_cache"));
let locks = CacheScope::for_tenant(cache, &tenant).locks();
```

Les workers n'utilisent que les bases des tenants. Si le cache partagé
(`configure_shared`) garde sa table dans la base du registre, `run-workers`
s'arrête au démarrage et le dit. Donnez-lui Redis, ou sa propre base.

Les clés de tenant sont `tenant:#org:<id>:<slug>:<area>:<rest>`, avec une zone
pour les clés de l'app, les verrous, les permis, les tampons, l'idempotence, les pages, les limites de
débit `KeyBy::Tenant`, les sessions et les overrides de flags. Le throttle de
login, le verrouillage de compte et le cache de clés MCP gardent leur propre
format et leur propre purge. Un `clear()` du cache d'app du
tenant ne supprime que la zone `app` : il ne libère donc jamais le verrou d'un
job en cours.

Le slug d'un tenant purgé peut être réutilisé par un nouveau tenant. Pour que
`purge-tenant` supprime les clés de l'ancien tenant, appelez
`rustango::tenancy::decommission::clear_on_purge(cache)` au démarrage pour
chaque cache qui les contient. La purge y supprime toutes les zones
(`CacheScope::for_tenant(cache, &tenant).purge()` fait de même à la main).

---

## Partager le travail entre pods

Un *pod* est une copie de votre app en cours d'exécution. Ces outils font
travailler plusieurs pods ensemble. Utilisez Redis ou `DatabaseCache` : un cache
en mémoire n'est vu que par un seul pod.

### Attendre un verrou

Un *verrou* (lock) laisse un seul pod à la fois faire une tâche. `try_acquire`
demande une fois, puis abandonne. `acquire(name, ttl, wait)` redemande, aussi
longtemps que vous le permettez :

```rust
use rustango::cache::distributed_lock::{AcquireError, DistributedLock};

let lock = DistributedLock::new(cache.clone());
// Le verrou vit une minute ; on l'attend dix secondes au plus.
match lock.acquire("import", Duration::from_secs(60), Duration::from_secs(10)).await {
    Ok(guard) => {
        run_import().await;
        guard.release().await;
    }
    Err(AcquireError::TimedOut) => println!("un autre pod importe encore"),
    Err(e) => return Err(e.into()),
}
```

La pause entre deux essais passe d'environ 50 ms à une seconde, avec un peu de
hasard. Ainsi, les pods qui attendent ne frappent pas tous au même moment.

| Erreur | Ce qu'elle veut dire |
|---|---|
| `TimedOut` | Quelqu'un d'autre a gardé le verrou tout ce temps. |
| `Refused` | Vous avez demandé dans un bloc `atomic`. Attendre là garderait la transaction ouverte. Prenez d'abord le verrou, puis ouvrez le bloc. |
| `Cache` | Le cache n'a pas répondu : personne ne sait qui a le verrou. |

Le verrou n'est pas prolongé pendant le travail. Choisissez un `ttl` plus long
que la tâche.

### N'en laisser entrer que quelques-uns : `Semaphore`

Un *sémaphore* est un verrou à plusieurs places. Pensez à un parking de cinq
places : la sixième voiture attend qu'une autre parte. Utilisez-le quand l'API
d'un partenaire n'accepte que cinq appels à la fois, tous vos pods compris.

```rust
use std::num::NonZeroU32;

let five = NonZeroU32::new(5).expect("not zero");
// Chaque tenant a ses cinq places. `Semaphore::new(cache, ..)` en a une série pour tous.
let calls = CacheScope::for_tenant(cache.clone(), &tenant)
    .semaphore("partner-api", five, Duration::from_secs(30))?;

let permit = calls.acquire(Duration::from_secs(10)).await?;
tokio::select! {
    answer = call_partner() => save(answer?).await?,
    () = permit.lost() => return Err("we lost our place".into()),
}
permit.release().await;
```

La place que vous tenez s'appelle un *permis* (permit).

- **Vous ne le prolongez pas vous-même.** Un permis est renouvelé à chaque tiers
  de `ttl`.
- **Un pod planté ne bloque personne longtemps.** Ses permis finissent après `ttl`.
- **`permit.lost()`** se termine quand les renouvellements échouent trop
  longtemps, par exemple si le cache est en panne. Arrêtez alors le travail :
  bientôt un autre pod peut prendre la place.
- **Un permis abandonné (drop) se libère** en arrière-plan. Dans un job du
  planificateur, l'arrêt attend cette libération.

| Option | Règle |
|---|---|
| `permits` | De 1 à 256. Au-delà, c'est l'erreur `TooManyPermits`. Mettez le même nombre dans chaque pod. |
| `ttl` | Au moins 30 secondes, sinon `TtlTooShort`. |
| `try_acquire()` / `acquire(wait)` | Demander une fois, ou essayer pendant `wait`. |

`Full` : toutes les places sont prises. `Cache` : le cache n'a pas répondu.
`Refused` : vous avez demandé dans un bloc `atomic`.

**Gardez les horloges à l'heure.** Avec `DatabaseCache`, chaque pod décide avec
sa propre horloge de ce qui a expiré. L'écart permis est d'un sixième de `ttl` :
5 secondes pour un `ttl` de 30 secondes. Redis n'utilise que sa propre horloge.

### Garder en mémoire des valeurs toutes prêtes : `StampedCache`

Certaines valeurs sont lentes à construire : une clé déchiffrée, un template
compilé. Vous voulez les garder en mémoire, mais chaque pod doit alors savoir
quand l'une d'elles change.

`StampedCache` règle cela avec un *tampon* (stamp) : un petit mot aléatoire dans
le cache partagé. La valeur reste dans la mémoire de votre pod. À chaque lecture,
le pod regarde le tampon. Même tampon : la valeur en mémoire est bonne. Nouveau
tampon : on la reconstruit. C'est comme la date sur une brique de lait : on lit la
date, on ne goûte pas le lait.

```rust
use rustango::cache::StampedCache;

// Au plus 500 valeurs par tenant, et aucune de plus de dix minutes.
let keys: StampedCache<Arc<ApiKey>> = CacheScope::for_tenant(cache.clone(), &tenant)
    .stamped("api-keys", 500, Duration::from_secs(600));

// N'appelle `decrypt_key` que s'il n'y a pas de valeur à jour.
let key = keys.get_or_load("stripe", || decrypt_key(&pool, "stripe")).await?;

// La clé a changé : prévenez tous les pods, après le commit.
rustango::sql::atomic(&pool, move |_tx| Box::pin(async move {
    save_new_key(&tx_pool).await?;
    keys.invalidate(&tx_pool, "stripe").await?;
    Ok::<_, AppError>(())
})).await?;
```

- **`capacity`** (ici 500) compte les valeurs par tenant. La plus longtemps
  inutilisée part en premier.
- **`max_age`** est obligatoire. Si un pod meurt entre le commit et le nouveau
  tampon, l'ancienne valeur ne vit pas plus longtemps que cela.
- **`invalidate`** dans un bloc `atomic` attend le commit. Après un rollback, rien
  ne change. Appelez-le dans le même bloc que l'écriture.
- **Dans un bloc `atomic`**, `get_or_load` charge toujours et ne garde rien : des
  données sans commit ne restent jamais en mémoire.
- **Cache partagé en panne ?** Il charge à chaque fois et ne garde rien.

**Quand est-ce rentable ?** Chaque lecture interroge une fois le cache partagé.
Avec `DatabaseCache`, c'est une requête : utilisez-le seulement si construire la
valeur coûte plus qu'une requête. Pour une simple ligne, lisez la ligne.

`StampedCache::new(cache, name, capacity, max_age)` est la même chose pour toute
la plateforme, sans tenant. Un nouvel appel avec le même cache, nom et type donne
les mêmes valeurs : vous pouvez créer l'objet dans chaque requête.

« Le même cache » veut dire, pour un `DatabaseCache`, le même pool et la même
table, même si vous créez un nouveau `DatabaseCache` à chaque fois. Tout autre
cache, comme Redis, se crée une seule fois ; clonez ensuite son `Arc` : un
nouveau cache commence sans valeurs.

---

## Mettre en cache des pages entières

`CachePageLayer::new(cache)` (dans `rustango::cache::page`) stocke les réponses
GET dans n'importe quel `BoxedCache` ; `.timeout(dur)` fixe leur durée (60 s
par défaut). Il est sûr par défaut :

- Une requête avec `Authorization`, `Cookie` ou `X-Api-Key` n'est ni servie
  depuis le cache ni stockée dedans. Nommez d'autres en-têtes d'identifiants
  (un en-tête de jeton personnalisé) avec `.credential_headers(["x-my-token"])`.
  `.cache_authenticated(true)` désactive cela, seulement pour une route dont la
  page est la même pour chaque appelant.
- Une réponse avec `Set-Cookie`, ou `Cache-Control: private`, `no-cache` ou
  `no-store`, n'est jamais mise en cache.
- `.vary_on([...])` met des en-têtes de requête dans la clé.
- Par défaut la query brute est dans la clé : chaque query distincte crée son
  entrée, et `?x=<aléatoire>` peut remplir le cache. `.query_keys(["page", "q"])`
  ne garde que ces paramètres, triés ; `.ignore_query()` retire la query.
- `.key_prefix(..)` donne à chaque couche son propre espace de clés (par défaut
  `rustango.cache_page`). `.cache_query(true)` met aussi en cache les requêtes
  `QUERY`, avec un condensé du corps (jusqu'à 1 Mio) dans la clé.
  `.tenant_agnostic(true)` met en cache sans locataire résolu, seulement pour une
  page identique pour tous les locataires.

Pour retirer une page après une écriture, appelez
`layer.invalidate(&[PageKey::new(path, host)]).await?` sur un clone de la
couche (en multi-tenancy ajoutez `.tenant(&slug)` à la clé, le `TenantSlug` de la
requête, par exemple via `RequestTenant::tenant()`). Cela purge chaque
variante en cache de ce chemin : toute chaîne de requête, toute valeur
`vary_on`, GET et `QUERY` confondus. Cela passe par un compteur de génération
par chemin, donc chaque GET en cache lit une petite clé de cache de plus.

En multi-tenancy, montez la couche à l'intérieur de la couche tenancy ; voir
[Middleware](middleware.md).

---

## Référence

**Trait `Cache` :** `get` · `set(key, value, ttl)` · `set_forever` · `delete` ·
`exists` / `has_key` · `clear` · `delete_prefix` · `incr` / `decr` ·
`add` (si absent) · `touch` (nouveau TTL) · `delete_if` / `touch_if` (seulement si la valeur correspond) · `get_bytes` / `set_bytes` ·
`get_many` / `set_many` / `delete_many` · `get_or(key, default)`.

**Helpers libres :** `get_or_set(cache, key, factory, ttl)` ·
`get_json` / `set_json` · `from_settings(&CacheSettings)` ·
`from_settings_async(&CacheSettings)`.

**Entretien :** `DatabaseCache::purge_expired()` et
`FileCache::purge_expired()` suppriment les entrées expirées ; appelez-les à intervalle régulier.
`DatabaseCache` supprime aussi un lot de lignes expirées toutes les 256 écritures
(`.purge_every(n)`, `0` le désactive). `FileCache` garde au plus 100 000 entrées
et 1 Gio (`.max_entries(n)`, `.max_bytes(n)`, ou `file_cache_max_entries` /
`file_cache_max_bytes` dans `[cache]` ; `0` lève une limite) et retire les plus anciennes d'abord.

**Ce qui est bâti sur le cache :** les [sessions](auth-sessions.md) côté
serveur, la [limitation de débit](middleware.md) distribuée
(`CacheRateLimitLayer`), les clés d'idempotence, et les feature flags prennent
tous un `BoxedCache` — de sorte qu'une seule instance Redis les adosse tous.

---

## Voir aussi

- [Tâches d'arrière-plan](jobs.md) — l'autre moitié pour garder les requêtes
  rapides (différer le travail au lieu de mettre en cache son résultat).
- [Sessions](auth-sessions.md) — un stockage côté serveur bâti sur `Cache`.
- [Middleware](middleware.md) — `CacheRateLimitLayer` partage un compteur entre
  réplicas via le cache.
- [Cookbook de l'ORM](orm.md) — invalider les lectures en cache depuis un signal
  `post_save`.
