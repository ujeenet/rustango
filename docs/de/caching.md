# Caching

Caching speichert das Ergebnis teurer Arbeit — eine schwere Query, ein
gerendertes Fragment, einen Drittanbieter-API-Aufruf — sodass der nächste
Request es sofort erhält, statt es neu zu berechnen. **Rustango** gibt dir einen
`Cache`-Trait mit austauschbaren Backends (In-Memory, Redis, Datenbank), einen
Compute-on-Miss-Helfer (`get_or_set`) und typisierte JSON-Helfer. Tausche das
Backend, ohne eine einzige Aufrufstelle anzufassen: die Aufrufe bleiben gleich,
nur die Konfiguration ändert sich.

[![Caching in Rustango: get_or_set checks the cache, runs the factory only on a miss, stores the result with a TTL, and serves hits instantly; the same Cache trait backs InMemory, Redis, and DB](../img/caching.png)](../img/caching.png)

> **Ein Begriff hier neu für dich?** *Cache*, *TTL*, *Key*, *Backend* — siehe
> das [Glossar](glossary.md).

> **Quelle:** `rustango::cache` (`Cache`, `InMemoryCache`, `NullCache`,
> `get_or_set`, `get_json`, `set_json`, `BoxedCache`, `from_settings`) — hinter
> der `cache`-Feature (standardmäßig aktiv). `RedisCache` benötigt die
> `cache-redis`-Feature (standardmäßig aus).
>
> **Ausführbare Version:** jeder Codeausschnitt ist aus
> [`cache_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_doc.rs) kopiert
> (`cargo test -p rustango --test cache_doc`); das Datenbank-Backend wird per
> Dogfooding auf SQLite durch
> [`cache_db_backend_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_db_backend_sqlite_live.rs)
> erprobt.

## Inhaltsverzeichnis

- [Schritt 1 — Ein Backend wählen](#schritt-1--ein-backend-wählen)
- [Schritt 2 — get / set / delete](#schritt-2--get--set--delete)
- [Schritt 3 — get_or_set (Cache-Aside)](#schritt-3--get_or_set-cache-aside)
- [Typisierte JSON-Werte](#typisierte-json-werte)
- [TTL und Ablauf](#ttl-und-ablauf)
- [Backends tauschen](#backends-tauschen)
- [Feature-Flags](#feature-flags)
- [Caching unter Multi-Tenancy](#caching-unter-multi-tenancy)
- [Arbeit zwischen Pods teilen](#arbeit-zwischen-pods-teilen)
- [Ganze Seiten cachen](#ganze-seiten-cachen)
- [Referenz](#referenz)
- [Siehe auch](#siehe-auch)

---

## Schritt 1 — Ein Backend wählen

Jedes Backend implementiert denselben `Cache`-Trait, dein Code ist also
identisch, welches du auch wählst. Der App-Code hält einen **`BoxedCache`**
(`Arc<dyn Cache>`) und nennt nie den konkreten Typ:

```rust
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

let cache: BoxedCache = Arc::new(InMemoryCache::new());
```

| Backend | Feature | `[cache] backend` | Verwenden für |
|---|---|---|---|
| `InMemoryCache` | `cache` | `memory` *(Standard)* | Dev, Tests, Einzelprozess (HashMap pro Prozess + TTL) |
| `RedisCache` | `cache-redis` | `redis` | Produktion; über Replicas geteilt |
| `DatabaseCache` | `cache` | `db` / `database` | Produktion ohne Redis; eine `rustango_cache`-Tabelle |
| `FileCache` | `cache` | `file` | eine Datei pro Key unter `file_cache_dir`; nur geteilt, wenn das Verzeichnis es ist |
| `NullCache` | `cache` | `null` / `none` | Caching deaktivieren (jeder Read verfehlt) — praktisch in Tests |

Einen Wert `postgres` gibt es nicht — das DB-Backend ist `db` oder `database`.
Ein Doc-Kommentar von `CacheSettings` behauptete früher etwas anderes, und ein
unbekannter Wert liefert einen In-Memory-Cache mit einer Warnung.

Es gibt keinen Wert `postgres` — das DB-Backend heißt `db` oder `database`. Werte
sind kleingeschrieben. Ein unbekannter oder falsch geschriebener Wert (`Redis`,
ein Tippfehler) oder `file` ohne `file_cache_dir` wird abgelehnt: `from_settings`
panict beim Start, `from_settings_async` gibt den Fehler zurück. Ein Ersatz pro
Prozess würde brechen, was ein geteilter Cache garantiert.

`FileCache` räumt alle 16 Schreibvorgänge ein Sechzehntel seines Verzeichnisses
von abgelaufenen Einträgen. Rufe `FileCache::purge_expired()` regelmäßig auf, um
alles zu räumen. Neue Verzeichnisse werden unter Unix mit 0700 angelegt, Einträge
mit 0600.

---

## Schritt 2 — get / set / delete

Der Kern des Traits sind vier async-Methoden. `set` nimmt ein optionales TTL
(`None` = kein Ablauf); `get` gibt `Option<String>` zurück (`None` bei einem
Miss):

```rust
use rustango::cache::{Cache, InMemoryCache};

let cache = InMemoryCache::new();

assert_eq!(cache.get("greeting").await?, None);     // miss
cache.set("greeting", "hello", None).await?;        // store, no expiry
assert_eq!(cache.get("greeting").await?.as_deref(), Some("hello"));
assert!(cache.exists("greeting").await?);

cache.delete("greeting").await?;                    // gone
```

Es gibt auch Batch-Varianten — `get_many` / `set_many` / `delete_many`.

---

## Schritt 3 — get_or_set (Cache-Aside)

Das ist die, zu der du am häufigsten greifst. `get_or_set` gibt den gecachten
Wert zurück, oder — bei einem Miss — führt deine Factory aus, speichert das
Ergebnis mit einem TTL und gibt es zurück. Die Factory **läuft nur bei einem
Miss**:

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

Der zugrunde liegende Test ruft `get_or_set` zweimal für denselben Key auf und
stellt sicher, dass die Factory **genau einmal** lief — der zweite Aufruf wird
aus dem Cache bedient.

> **Bei Schreibvorgängen invalidieren.** Cache-Aside bedeutet veraltete Daten,
> bis das TTL abläuft. Für Daten, die sich ändern, mache auch `delete(key)`, wenn
> du sie schreibst — z. B. aus einem [`post_save`-Signal](orm.md), das du nach dem Speichern
> sendest (das Speichern selbst sendet es nicht) — damit der
> nächste Read neu berechnet.

---

## Typisierte JSON-Werte

`get_json` / `set_json` serialisieren jeden `Serialize`/`Deserialize`-Typ nach
JSON, sodass du Structs und Listen cachst, nicht nur Strings:

```rust
use rustango::cache::{get_json, set_json};

#[derive(serde::Serialize, serde::Deserialize)]
struct Profile { id: i64, name: String }

set_json(&*cache, "profile:7", &profile, None).await?;
let back: Option<Profile> = get_json(&*cache, "profile:7").await?;   // None on a miss
```

(`get_or_set` verwendet diese unter der Haube, weshalb sein Werttyp
`Serialize + Deserialize` sein muss.)

---

## TTL und Ablauf

Übergib eine `Duration` an `set` (oder `get_or_set`) und der Eintrag verschwindet
danach. Verifiziert: ein 50-ms-Eintrag ist sofort lesbar und nach 80 ms weg.

```rust
cache.set("flash", "x", Some(Duration::from_millis(50))).await?;
// ...50ms later...
assert_eq!(cache.get("flash").await?, None);   // expired
```

`InMemoryCache::with_default_ttl(d)` setzt ein Standard-TTL, das angewendet wird,
wenn du `None` übergibst.

### Ein TTL ist eine Obergrenze, keine Garantie

`InMemoryCache` ist standardmäßig **größenbegrenzt** — 256 MiB oder 100 000
Einträge, je nachdem, was zuerst erreicht wird — mit annähernder LRU-Verdrängung.
Eine Flut eindeutiger Schlüssel kann den Prozess so nicht unbegrenzt wachsen
lassen, bedeutet aber auch: **ein Eintrag kann vor Ablauf seines TTL
verschwinden**, wenn er beim Erreichen des Budgets der am längsten unbenutzte
ist. Die Verdrängung entfernt zuerst bereits abgelaufene Einträge, dann die am
längsten unbenutzten, bis beide Budgets um 10 % unterschritten sind. Mit
`set_forever` geschriebene Einträge (Feature-Flags) liegen außerhalb der Budgets
und werden nie verdrängt, solange sie in ihren eigenen Grenzen bleiben — 16 MiB
oder 10 000 Einträge (`.with_max_pinned_bytes(..)` / `.with_max_pinned_entries(..)`).
Darüber werden neue `set_forever`-Einträge als normale, verdrängbare Einträge
gespeichert, und einmal wird eine Warnung geloggt.

Behandle einen Cache-Read also auch innerhalb des TTL als „kann fehlen". Das gilt
für jedes Cache-Backend, hier hat es aber eine Ursache, über die du nachdenken
und an der du drehen kannst:

```rust
InMemoryCache::new()
    .with_max_bytes(512 * 1024 * 1024)   // Budget anheben
    .with_max_entries(0)                 // 0 = unbegrenzt (Verhalten vor der Begrenzung)
```

Das TTL selbst wird faul beim Lesen durchgesetzt — es gibt keinen
Hintergrund-Thread zur Verdrängung, ein abgelaufener Eintrag belegt seinen Platz
also weiter, bis etwas ihn abfragt oder die Verdrängung ihn erreicht.

---

## Backends tauschen

Weil alles der `Cache`-Trait ist, ist der Wechsel von In-Memory zu Redis eine
einzeilige Änderung beim Start — meist von der Konfiguration gesteuert, sodass sie
sich pro Umgebung unterscheidet:

```rust
// Build the cache from `[cache]` settings. `from_settings_async` is the one
// to reach for — it can build the backends that need to connect.
let cache: BoxedCache = rustango::cache::from_settings_async(&settings.cache).await?;
```

| `backend` | `from_settings` (sync) | `from_settings_async` |
|---|---|---|
| `memory`, `null`, `file` | ✓ | ✓ |
| `redis` | **panik** — synchron nicht baubar | ✓ |
| `db` | **panik** — braucht einen `&Pool` zur Laufzeit | Fehler; dort bauen, wo der Pool ist |

Der synchrone Resolver bricht ab, statt einen anderen Backend unterzuschieben. Früher warnte er und
lieferte einen In-Memory-Cache — das ist kein abgeschwächter geteilter Cache,
sondern ein anderer. Ein prozesslokaler Cache multipliziert das Limit von
`CacheRateLimitLayer` mit der Anzahl der Replicas und lässt `verify_single_use`
nicht mehr fail-closed laufen, sodass derselbe Reset-Link einmal pro Replica
funktioniert. Beides ist dokumentiert als funktionierend, *weil* der Cache
geteilt ist, und eine Warnung beim Start erreicht niemanden, der das eine Woche
später debuggt.

`db` lässt sich überhaupt nicht aus `[cache]` bauen, weil `DatabaseCache` einen
Pool braucht, den die Settings nicht tragen:

```rust
let cache = DatabaseCache::new(pool.clone(), "rustango_cache");
cache.ensure_table().await?;
let boxed: BoxedCache = std::sync::Arc::new(cache);
```

Unter Mandantenfähigkeit baust du es auf dem Registry-Pool (`pools.registry_pool()`), nicht
auf dem Pool eines Mandanten, und gibst jedem Mandanten eine Sicht mit `CacheScope::for_tenant`
(siehe unten). Die Login-Rolle eines Schema-Mandanten legt nichts an: `ensure_table` auf ihrem
Pool schlägt fehl, und eine Migration kann keine `rustango_*`-Tabelle anlegen (`MV2-E034`).
Der Registry-Login legt die Tabelle einmal an, auf jedem Backend und in jedem Speichermodus.

In der Produktion richtest du es auf Redis (über alle deine Replicas geteilt):

```rust
use rustango::cache::RedisCache;   // needs the `cache-redis` feature
let cache: BoxedCache = std::sync::Arc::new(RedisCache::new("redis://localhost").await?);
```

Dieselben `get` / `set` / `get_or_set`-Aufrufe — nur der Konstruktor hat sich
geändert.

---

Die Sicherheits-Stores (Login-Limits, Kontosperre, der Rate Limiter und der HMAC-Nonce-Store) zählen im gemeinsamen Cache, sonst pro Prozess. Jeder eingebaute Serve-Pfad ruft beim Binden `cache::warn_weak_stores()` auf; es loggt einmal, unter dem Target `rustango::security_stores`, jeden Store, der pro Prozess zählt oder nichts speichert. Wenn du die App anders auslieferst, rufe es nach dem Bauen der App selbst auf.

### Redis-Timeouts

Ein Redis, das nicht mehr antwortet, soll deine App nicht einfrieren. Zwei Schlüssel setzen dem Redis-Backend ein Zeitlimit (in Millisekunden):

```toml
[cache]
backend = "redis"
redis_url = "redis://localhost"
redis_connect_timeout_ms = 5000   # one connect attempt
redis_command_timeout_ms = 2000   # one command, from send to reply
```

Lässt du einen Schlüssel weg, gilt der oben gezeigte Wert. Ein Cache-Aufruf, der die Zeit überschreitet, gibt einen Cache-Fehler zurück, sodass der Aufrufer auf die Datenbank ausweichen kann.

---

## Feature-Flags

Ein Feature-Flag ist ein An/Aus-Schalter, den du zur Laufzeit ohne Deploy umlegst. So lieferst du Code ausgeschaltet aus, schaltest ihn für wenige Leute ein und dann für alle. `FeatureFlags` hält die Schalter in einem beliebigen `Cache`; nimm Redis, wenn jedes Replikat denselben Stand sehen muss.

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

Für einen Nutzer gewinnt die erste Regel, die zutrifft: sein eigener Override, dann das globale `enable` oder `disable`, dann der Prozentsatz. Der Prozentsatz hasht die Nutzer-ID, sodass eine Person auf derselben Seite bleibt und nicht flackert. `is_enabled(name)` liest nur den globalen Schalter. Flags laufen nie ab, außer du rufst `.ttl(duration)` auf. Unter Tenancy hält `FeatureFlags::for_tenant(&slug)` die Overrides pro Nutzer für jeden Tenant getrennt.

---

## Caching unter Multi-Tenancy

`Cache` ist ein flacher, `&str`-indizierter Store — und das macht unter
Multi-Tenancy den naheliegenden Key zum undichten Key: ein Handler (oder
schlimmer ein Background-Task, der gar keinen ambienten Tenant hat) schreibt
`"stats:monthly"` für einen Tenant, und jeder andere Tenant liest es zurück.

Nimm die Sicht des Tenants mit **`CacheScope::for_tenant(..).app()`** (intern
ein `ScopedCache`), damit der Namespace für dich angewendet wird und die
Aufrufstelle es nicht vergessen kann:

```rust
use rustango::cache::CacheScope;

// From the Org the resolver already produced:
let tenant = TenantSlug::of(&t.org).expect("a registry org");
let cache = CacheScope::for_tenant(shared.clone(), &tenant).app();

cache.set("stats:monthly", &json, ttl).await?;   // stored as tenant:#org:7:acme:app:stats:monthly
cache.get("stats:monthly").await?;               // reads only acme's entry
cache.clear().await?;                            // drops ONLY acme's entries
```

Die Sicht ist selbst ein `Cache` und passt damit überall hinein, wo ein
`BoxedCache` erwartet wird — `cache_page`, `cache_fragment`, die Rate-Limiter,
`DistributedLock`. Sie leitet mit gemappten Keys an das innere Backend weiter,
statt etwas neu zu implementieren, sodass native Primitive (Redis `INCRBY`,
`SET NX`) ihre Atomarität behalten. `get_many` / `set_many` / `delete_many` werden
auch weitergeleitet, aber kein mitgeliefertes Backend bündelt sie bisher: jeder
Key ist ein eigener Roundtrip.

**Atomare Zähler und Sperren.** `Cache::incr` steckt hinter
[Rate-Limiting](middleware.md) und Konto-Sperren; `Cache::add` (set-if-absent)
steckt hinter `DistributedLock`. `Cache::add` ist bei allen dreien atomar — `RedisCache`
(`SET NX`), `InMemoryCache` (das seine Sperre über das Read-Modify-Write hält)
und `DatabaseCache`, das das Test-and-Set unter Zeilensperren ausführt, sodass
ein Wettlauf genau einen Gewinner hat. `Cache::incr` ist ebenfalls auf allen
dreien atomar: `DatabaseCache` erledigt es in einem Upsert. `FileCache` macht
beides unter einer Sperre pro Eintrag, die nur auf einem Host gilt. Ein
`DistributedLock` oder ein exakter Zähler funktioniert über Replikate hinweg also
mit Redis oder der Datenbank. Jedes Backend zählt über den ganzen `i64`-Bereich;
ein Überlauf ist ein Fehler und lässt den Zähler unverändert.
Ein gespeicherter Wert zählt nur in der exakten Form, die `incr` schreibt
(`"7"`, `"-3"`); `"+7"`, `"007"`, `" 5"` oder `"abc"` zählen überall als 0. Ein
Textwert mit NUL-Zeichen wird von jedem Backend abgelehnt; solche Daten mit
`set_bytes` speichern.

**Nur handeln, wenn der Wert noch deiner ist.** Ein *Pod* ist eine laufende Kopie
deiner App. `delete_if(key, expected)` löscht einen Schlüssel nur, solange er noch
den erwarteten Wert hat. `touch_if(key, expected, ttl)` gibt ihm nach derselben
Regel eine neue Lebensdauer. Beide antworten `true`, wenn sie gehandelt haben.

```rust
// Write our own mark, for one minute.
cache.set("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Still ours? Then keep it one more minute.
let kept = cache.touch_if("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Done: remove our mark, but never the mark of another pod.
let removed = cache.delete_if("export:owner", "pod-7").await?;
```

Denk an eine Garderobe: Den Mantel gibt es nur mit der richtigen Marke.
Prüfung und Aktion sind in jedem eingebauten Backend ein Schritt, also kann kein
anderer Pod dazwischen schreiben. So wird auch ein `DistributedLock` freigegeben:
Ein langsamer Pod gibt nie die Sperre des nächsten frei. Wenn du einen eigenen
`Cache` schreibst, implementiere beide: Der Standard liest zuerst und handelt
danach, was bei einem Wettlauf nicht sicher ist.

In einem `atomic`-Block auf der Datenbank des Caches geben beide
`CacheError::Refused` zurück, weil die Antwort sofort gebraucht wird. Eine dort
freigegebene Sperre wird frei, wenn der Block endet.

Zwei Dinge, die man wissen sollte:

| | |
|---|---|
| **Ein Namespace, keine Sicherheitsgrenze** | Alles liegt weiter in einem Backend, und Code mit dem *ungescopeten* Cache kann jeden Key lesen. Der Punkt ist, dass der ergonomische Pfad der korrekte ist. |
| **`clear()` braucht Key-Enumeration** | Es läuft über `Cache::delete_prefix`, und jedes eingebaute Backend implementiert das: `InMemoryCache` filtert seine Map, `DatabaseCache` schickt ein `DELETE … LIKE 'prefix%'` mit escaptem `%`, `_` und Escape-Zeichen, `RedisCache` nutzt `SCAN`+`MATCH` mit escapten Glob-Metazeichen, und `FileCache` scannt sein Verzeichnis und vergleicht den in jedem Eintrag gespeicherten Key. Ein Backend, das es nicht implementiert, liefert jetzt einen **Fehler** statt eines Fallbacks. `DatabaseCache` speichert Keys über 255 Bytes gehasht und vergleicht ein Präfix über 190 Bytes nur auf seinen ersten 190 Bytes; es löscht also eventuell mehr Keys, nie weniger. |

Das ungescopete `Cache::clear()` ist weiterhin prozessweit — greife also zur
gescopeten Sicht, wann immer die Änderung eines einzelnen Tenants die
Invalidierung ausgelöst hat.

**Wo die Tabelle liegt.** `migrate` legt die Tabelle `rustango_cache` bei jedem
Tenant an seinem eigenen Ort an: in seiner Datenbank oder in seinem Schema. Nie in
der *Registry*, der Datenbank mit der Liste deiner Tenants. Ein `DatabaseCache`
für einen Tenant braucht also keine Vorbereitung:

```rust
// `pool` ist der Pool des Tenants, zum Beispiel `ctx.pool()` in einem Tenant-Job.
let cache = Arc::new(DatabaseCache::new(pool.clone(), "rustango_cache"));
let locks = CacheScope::for_tenant(cache, &tenant).locks();
```

Worker nutzen nur die Datenbanken der Tenants. Liegt die Tabelle des gemeinsamen
Caches (`configure_shared`) in der Datenbank der Registry, hält `run-workers` beim
Start an und sagt es dir. Gib ihm Redis oder eine eigene Datenbank.

Tenant-Keys sind `tenant:#org:<id>:<slug>:<area>:<rest>`, mit je einem
Bereich für App-Keys, Locks, Permits, Stempel, Idempotency, Seiten, `KeyBy::Tenant`-Rate-Limits,
Sessions und Flag-Overrides. Login-Throttle, Account-Lockout und der
MCP-Key-Cache behalten ihr eigenes Layout und ihren eigenen Purge. Ein `clear()` des Tenant-App-Caches löscht nur den Bereich
`app` und gibt also nie den Lock eines laufenden Jobs frei.

Der Slug eines gelöschten Tenants kann von einem neuen Tenant wiederverwendet
werden. Damit `purge-tenant` die Keys des alten Tenants löscht, rufe beim Start
`rustango::tenancy::decommission::clear_on_purge(cache)` für jeden Cache auf,
der sie hält. Der Purge löscht dort jeden Bereich
(`CacheScope::for_tenant(cache, &tenant).purge()` tut dasselbe von Hand).

---

## Arbeit zwischen Pods teilen

Ein *Pod* ist eine laufende Kopie deiner App. Mit diesen Werkzeugen arbeiten
mehrere Pods zusammen. Nutze dafür Redis oder `DatabaseCache`: Einen Cache im
Speicher sieht nur ein Pod.

### Auf ein Lock warten

Ein *Lock* (eine Sperre) lässt immer nur einen Pod eine Aufgabe machen.
`try_acquire` fragt einmal und gibt dann auf. `acquire(name, ttl, wait)` fragt
immer wieder, so lange du es erlaubst:

```rust
use rustango::cache::distributed_lock::{AcquireError, DistributedLock};

let lock = DistributedLock::new(cache.clone());
// Das Lock lebt eine Minute; wir warten höchstens zehn Sekunden darauf.
match lock.acquire("import", Duration::from_secs(60), Duration::from_secs(10)).await {
    Ok(guard) => {
        run_import().await;
        guard.release().await;
    }
    Err(AcquireError::TimedOut) => println!("ein anderer Pod importiert noch"),
    Err(e) => return Err(e.into()),
}
```

Die Pause zwischen zwei Versuchen wächst von etwa 50 ms auf eine Sekunde und ist
ein wenig zufällig. So klopfen wartende Pods nicht alle im selben Moment an.

| Fehler | Was er bedeutet |
|---|---|
| `TimedOut` | Jemand anderes hatte das Lock die ganze Zeit. |
| `Refused` | Du hast in einem `atomic`-Block gefragt. Warten würde dort die Datenbank-Transaktion offen halten. Nimm zuerst das Lock und öffne dann den Block. |
| `Cache` | Der Cache hat nicht geantwortet, also weiß niemand, wer das Lock hat. |

Das Lock wird während der Arbeit nicht verlängert. Wähle `ttl` länger als die
Aufgabe.

### Nur wenige hineinlassen: `Semaphore`

Ein *Semaphor* ist ein Lock mit mehreren Plätzen. Denk an einen Parkplatz mit
fünf Plätzen: Das sechste Auto wartet, bis eines wegfährt. Nutze ihn, wenn eine
Partner-API nur fünf Aufrufe gleichzeitig erlaubt, über alle deine Pods zusammen.

```rust
use std::num::NonZeroU32;

let five = NonZeroU32::new(5).expect("not zero");
// Jeder Tenant hat eigene fünf Plätze. `Semaphore::new(cache, ..)` hat einen Satz für alle.
let calls = CacheScope::for_tenant(cache.clone(), &tenant)
    .semaphore("partner-api", five, Duration::from_secs(30))?;

let permit = calls.acquire(Duration::from_secs(10)).await?;
tokio::select! {
    answer = call_partner() => save(answer?).await?,
    () = permit.lost() => return Err("we lost our place".into()),
}
permit.release().await;
```

Der Platz, den du hältst, heißt *Permit* (Erlaubnis).

- **Du verlängerst ihn nicht selbst.** Ein Permit wird nach jedem Drittel von
  `ttl` erneuert.
- **Ein abgestürzter Pod blockiert niemanden lange.** Seine Permits enden nach `ttl`.
- **`permit.lost()`** kehrt zurück, wenn die Erneuerung zu lange scheitert, zum
  Beispiel bei einem Cache-Ausfall. Beende dann die Arbeit: Bald kann ein anderer
  Pod den Platz nehmen.
- **Ein fallen gelassenes Permit wird frei**, im Hintergrund. In einem
  Scheduler-Job wartet das Herunterfahren darauf.

| Option | Regel |
|---|---|
| `permits` | 1 bis 256. Mehr ist der Fehler `TooManyPermits`. Nimm in jedem Pod dieselbe Zahl. |
| `ttl` | Mindestens 30 Sekunden, sonst `TtlTooShort`. |
| `try_acquire()` / `acquire(wait)` | Einmal fragen, oder so lange wie `wait` versuchen. |

`Full` heißt: Alle Plätze sind belegt. `Cache` heißt: Der Cache hat nicht
geantwortet. `Refused` heißt: Du hast in einem `atomic`-Block gefragt.

**Halte die Uhren gleich.** Bei `DatabaseCache` entscheidet jeder Pod mit seiner
eigenen Uhr, was abgelaufen ist. Die Uhren dürfen höchstens um ein Sechstel von
`ttl` abweichen: 5 Sekunden bei einem `ttl` von 30 Sekunden. Redis nutzt nur
seine eigene Uhr.

### Fertige Werte im Speicher halten: `StampedCache`

Manche Werte sind langsam zu bauen: ein entschlüsselter Schlüssel, ein
kompiliertes Template. Du willst sie im Speicher halten, aber dann muss jeder Pod
erfahren, wenn sich einer ändert.

`StampedCache` löst das mit einem *Stempel*: einem kleinen Zufallswort im
gemeinsamen Cache. Der Wert bleibt im Speicher deines Pods. Bei jedem Lesen schaut
der Pod auf den Stempel. Gleicher Stempel: Wert aus dem Speicher. Neuer Stempel:
neu bauen. Wie das Datum auf der Milchpackung: Du liest das Datum, du probierst
nicht die Milch.

```rust
use rustango::cache::StampedCache;

// Höchstens 500 Werte pro Tenant, und keiner älter als zehn Minuten.
let keys: StampedCache<Arc<ApiKey>> = CacheScope::for_tenant(cache.clone(), &tenant)
    .stamped("api-keys", 500, Duration::from_secs(600));

// Ruft `decrypt_key` nur auf, wenn es keinen aktuellen Wert gibt.
let key = keys.get_or_load("stripe", || decrypt_key(&pool, "stripe")).await?;

// Der Schlüssel ist neu: Sag es allen Pods, nach dem Commit.
rustango::sql::atomic(&pool, move |_tx| Box::pin(async move {
    save_new_key(&tx_pool).await?;
    keys.invalidate(&tx_pool, "stripe").await?;
    Ok::<_, AppError>(())
})).await?;
```

- **`capacity`** (hier 500) zählt Werte pro Tenant. Der am längsten unbenutzte
  geht zuerst.
- **`max_age`** ist Pflicht. Stirbt ein Pod zwischen Commit und neuem Stempel,
  lebt der alte Wert höchstens so lange.
- **`invalidate`** in einem `atomic`-Block wartet auf den Commit. Nach einem
  Rollback ändert sich nichts. Rufe es im selben Block wie das Schreiben auf.
- **In einem `atomic`-Block** lädt `get_or_load` immer und behält nichts. So
  bleiben Daten ohne Commit nie im Speicher.
- **Gemeinsamer Cache ausgefallen?** Es lädt jedes Mal und behält nichts.

**Wann lohnt es sich?** Jedes Lesen fragt den gemeinsamen Cache einmal. Bei
`DatabaseCache` ist das eine Abfrage. Nutze es also nur, wenn das Bauen mehr
kostet als eine Abfrage. Für eine einfache Zeile lies einfach die Zeile.

`StampedCache::new(cache, name, capacity, max_age)` ist dasselbe für die ganze
Plattform, ohne Tenant. Ein neuer Aufruf mit gleichem Cache, Namen und Typ gibt
dieselben Werte, du kannst das Objekt also in jedem Request bauen.

„Gleicher Cache“ heißt bei `DatabaseCache`: gleicher Pool und gleiche Tabelle,
auch wenn du jedes Mal einen neuen `DatabaseCache` baust. Jeden anderen Cache,
etwa Redis, baust du einmal und klonst seinen `Arc`: Ein neuer beginnt ohne Werte.

---

## Ganze Seiten cachen

`CachePageLayer::new(cache)` (in `rustango::cache::page`) speichert GET-Antworten
in einem beliebigen `BoxedCache`; `.timeout(dur)` legt fest, wie lange (Standard
60 s). Es ist standardmäßig sicher:

- Ein Request mit `Authorization`, `Cookie` oder `X-Api-Key` wird weder aus dem
  Cache bedient noch darin gespeichert. Weitere Credential-Header (etwa einen
  eigenen Token-Header) nennst du mit `.credential_headers(["x-my-token"])`.
  `.cache_authenticated(true)` schaltet das ab, nur für eine Route, deren Seite
  für jeden Aufrufer gleich ist.
- Eine Antwort mit `Set-Cookie` oder `Cache-Control: private`, `no-cache` oder
  `no-store` wird nie gecacht.
- `.vary_on([...])` nimmt Request-Header in den Key auf.
- Standardmäßig steht der rohe Query-String im Key: jede andere Query legt einen
  eigenen Eintrag an, und `?x=<zufällig>` kann den Cache füllen.
  `.query_keys(["page", "q"])` nimmt nur diese Parameter, sortiert;
  `.ignore_query()` lässt die Query weg.
- `.key_prefix(..)` gibt jedem Layer einen eigenen Schlüsselraum (Standard
  `rustango.cache_page`). `.cache_query(true)` cacht auch `QUERY`-Anfragen, mit
  einem Digest des Bodys (bis 1 MiB) im Key. `.tenant_agnostic(true)` cacht ohne
  aufgelösten Mandanten, nur für eine Seite, die für jeden Mandanten gleich ist.

Um eine Seite nach einem Schreibvorgang zu verwerfen, rufe
`layer.invalidate(&[PageKey::new(path, host)]).await?` auf einem Klon des Layers
auf (unter Tenancy hänge `.tenant(&slug)` an den Key, den `TenantSlug` der
Anfrage, z. B. aus `RequestTenant::tenant()`). Das löscht jede gecachte
Variante dieses Pfads: jeden Query-String, jeden `vary_on`-Wert, GET und `QUERY`
gleichermaßen. Es arbeitet mit einem Generationszähler pro Pfad, daher liest
jeder gecachte GET einen weiteren kleinen Cache-Key.

Unter Tenancy hängst du den Layer innerhalb des Tenancy-Layers ein; siehe
[Middleware](middleware.md).

---

## Referenz

**`Cache`-Trait:** `get` · `set(key, value, ttl)` · `set_forever` · `delete` ·
`exists` / `has_key` · `clear` · `delete_prefix` · `incr` / `decr` · `add`
(setzen, falls fehlend) · `touch` (neuer TTL) · `delete_if` / `touch_if` (nur wenn der Wert passt) · `get_bytes` / `set_bytes` ·
`get_many` / `set_many` / `delete_many` · `get_or(key, default)`.

**Freie Helfer:** `get_or_set(cache, key, factory, ttl)` ·
`get_json` / `set_json` · `from_settings(&CacheSettings)` ·
`from_settings_async(&CacheSettings)`.

**Aufräumen:** `DatabaseCache::purge_expired()` und
`FileCache::purge_expired()` löschen abgelaufene Einträge; rufe sie zeitgesteuert auf.
`DatabaseCache` löscht zudem alle 256 Schreibvorgänge einen Schub abgelaufener Zeilen
(`.purge_every(n)`, `0` schaltet das ab). `FileCache` behält höchstens 100 000 Einträge
und 1 GiB (`.max_entries(n)`, `.max_bytes(n)` oder `file_cache_max_entries` /
`file_cache_max_bytes` in `[cache]`; `0` hebt eine Grenze auf) und löscht die ältesten zuerst.

**Was auf dem Cache aufbaut:** serverseitige [Sessions](auth-sessions.md),
verteiltes [Rate Limiting](middleware.md) (`CacheRateLimitLayer`),
Idempotenz-Schlüssel und Feature-Flags nehmen alle einen `BoxedCache` — sodass
eine einzige Redis-Instanz sie alle stützt.

---

## Siehe auch

- [Hintergrund-Jobs](jobs.md) — die andere Hälfte, um Requests schnell zu halten
  (Arbeit aufschieben, statt ihr Ergebnis zu cachen).
- [Sessions](auth-sessions.md) — ein serverseitiger Store, der auf `Cache`
  aufbaut.
- [Middleware](middleware.md) — `CacheRateLimitLayer` teilt einen Zähler über
  Replicas hinweg via Cache.
- [ORM-Cookbook](orm.md) — gecachte Reads aus einem `post_save`-Signal
  invalidieren.
