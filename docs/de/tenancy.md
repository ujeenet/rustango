# Multi-Tenancy

Eine rustango-App kann viele Kunden bedienen. Jeder Kunde ist ein **Tenant**:
eine `Org`-Zeile in der **Registry**-Datenbank. Eine Anfrage wird ihrem
Tenant zugeordnet, und die Daten des Tenants liegen in einem eigenen Schema
oder einer eigenen Datenbank.

Diese Seite erklärt, wie die Teile zusammenpassen. Die einzelnen Schritte
findest du in [der Operator-Konsole](operator-console.md), [der `manage`-CLI](manage.md#tenancy-befehle)
und [Tenant-Datenbanken auf einem gespeicherten Server](tenant-databases.md).

[![Eine Anfrage läuft durch die Resolver-Kette (Host, weitere Hosts, Pfad-Präfix, optionaler Header) zu einer Org-Zeile in der Registry; die Org wählt den Tenant-Pool, der ein Postgres-Schema oder die eigene Datenbank des Tenants erreicht](../img/tenancy.png)](../img/tenancy.png)

## Inhaltsverzeichnis

- [Registry und Tenant](#registry-und-tenant)
- [Wie eine Anfrage ihren Tenant findet](#wie-eine-anfrage-ihren-tenant-findet)
- [Zwei Wege zu einem Tenant](#zwei-wege-zu-einem-tenant)
- [Speichermodi](#speichermodi)
- [Pools](#pools)
- [Migrationen](#migrationen)
- [Zugangsdaten und Caches hängen an der Org-ID](#zugangsdaten-und-caches-hängen-an-der-org-id)
- [Lebenszyklus](#lebenszyklus)

## Registry und Tenant

Die **Registry** ist die eine Datenbank, die die App beim Start kennt
(`DATABASE_URL`). Sie enthält, was die ganze Installation teilt:

- `rustango_orgs`: eine Zeile pro Tenant, mit Slug, Speichermodus,
  Datenbank-URL, Host, Pfad-Präfix, Port und Aktiv-Flag;
- `rustango_org_hosts`: weitere Hostnamen eines Tenants;
- `rustango_operators`: die Menschen, die die Installation betreiben;
- `rustango_db_servers` und `rustango_tenant_databases`: gespeicherte
  Server und die Datenbanken, die rustango darauf angelegt hat;
- `rustango_provisioning_runs` mit ihren Ereignissen, gemeinsame
  SSO-Anbieter, TOTP-Geräte der Operatoren.

Alles andere liegt **pro Tenant**: `rustango_users`, Rollen und Rechte,
`rustango_api_keys`, das Audit-Log und deine eigenen Modelle.

Ein Modell sagt mit `scope`, wo es liegt. `tenant` ist der Standard, also
schreibst du `scope = "registry"` nur für gemeinsame Tabellen:

```rust
use rustango::sql::Auto;
use rustango::Model;

// Eine gemeinsame Tabelle, in der Registry.
#[derive(Model)]
#[rustango(table = "billing_plans", scope = "registry")]
pub struct BillingPlan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
}

// Kein scope: `tenant` ist der Standard. Jeder Tenant hat seine eigene Tabelle.
#[derive(Model)]
#[rustango(table = "invoices")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub total_cents: i64,
}
```

Operatoren und Tenant-Benutzer mischen sich nie. Operatoren liegen in der
Registry und melden sich auf der Apex-Domain an. Tenant-Benutzer liegen in
ihrem Tenant und sehen die Konsole nie.

[![Registry-Tabellen mit scope registry, migriert von migrate-registry; Tenant-Tabellen (Benutzer, Rollen, API-Schlüssel, Audit-Log, deine Modelle) mit scope tenant, migriert von migrate-tenants; migrate führt beides der Reihe nach aus](../img/tenancy-registry.png)](../img/tenancy-registry.png)

## Wie eine Anfrage ihren Tenant findet

Ein **Resolver** macht aus einer Anfrage eine `Org`. Der Server probiert eine
Kette von Resolvern der Reihe nach, und der erste Treffer gewinnt:

1. **Host.** Der `Host`-Header ist gleich dem `host_pattern` des Tenants,
   zum Beispiel `acme.app.com`. Der Vergleich ist exakt. Gibst du keinen Host an,
   setzt `create-tenant` `<slug>.<apex>`, aber nur ohne `--path-prefix` und
   wenn der Apex gesetzt ist.
2. **Weitere Hosts.** Ein Hostname, der in `rustango_org_hosts` an den
   Tenant gebunden ist. Er schlägt nie den eigenen Host eines anderen
   Tenants.
3. **Pfad-Präfix, nur auf dem Apex.** `app.com/acme/...` trifft den Tenant,
   dessen `path_prefix` `/acme` ist. Auf jedem anderen Host wählt der Pfad
   keinen Tenant.
4. **Header (optional).** `Builder::header_resolver` fügt nach den anderen
   einen Header im Stil von `X-Org` hinzu. Kombiniere ihn mit
   `HeaderResolver::allow_only`: der Client wählt den Header-Wert. Auf der
   Prod-Stufe startet der Server ohne ihn nicht
   (`TenancyError::OpenHeaderResolver`), und `ChainResolver::push` und `TenantAdminBuilder::build` lösen eine Panic aus, außer du rufst
   `.allow_any_tenant("Grund")` auf, weil jede Anmeldung an einen Tenant gebunden ist.

Nur **aktive** Tenants werden getroffen. Der Apex allein
(`RUSTANGO_APEX_DOMAIN`) führt zu keinem Tenant: er zeigt die
Operator-Konsole. Der Apex plus ein Pfad-Präfix führt zu einem, ebenso eine
Apex-Anfrage mit dem Header `X-Org`, wenn `HeaderResolver` aktiv ist. Eine Anfrage ohne Tenant bekommt von den Tenant-Routen ein
404, oder geht an [`unresolved_tenant`](operator-console.md#unbekannte-hosts),
wenn du einen gesetzt hast.

**Port.** Der eingebaute Server (`Builder::serve`, `run-server`) hat kein
Port-Routing und keinen Weg, `PortResolver` in seine Kette zu nehmen. Ein
Tenant, der nur über seinen Port erreichbar ist, wird dort nicht erreicht.
`PortResolver` (er liest den Port des Listeners, nie die URI des Clients)
wirkt nur in einer Kette, die du selbst baust und betreibst.

Ein Tenant ohne Host, ohne Pfad-Präfix und ohne Port ist **nicht
erreichbar** und wird abgelehnt: von `create-tenant`, von der Konsole und von
einer Änderung am Routing.

Ergebnisse werden 30 Sekunden gecacht. Ein anderer Server sieht einen
neuen, gelöschten, gesperrten oder reaktivierten Tenant innerhalb von zwei
Fingerprint-Abfragen (`RUSTANGO_HOST_GEN_CHECK_SECS`, Standard 5 Sekunden).
Eine Änderung an `host_pattern`, `database_url` oder `schema_name` bewegt
den Fingerprint nicht; sie greift nach dem 30-Sekunden-Cache.

Im Handler nimmst du `TenantScope` (hält keine Verbindung) oder `Tenant`
(hält eine Verbindung für die Anfrage):

```rust
use axum::http::StatusCode;
use rustango::tenancy::extractors::TenantScope;
use rustango::sql::CounterPool as _;

async fn invoice_count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.org` ist die gefundene Org. `t.pool()` ist ihr Pool.
    let n = Invoice::objects()
        .count(t.pool())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("{}: {n} invoices", t.org.slug))
}
```

## Zwei Wege zu einem Tenant

| Weg | Beispiel | Cookie-`Path` |
|---|---|---|
| Der eigene Host des Tenants | `acme.app.com/admin` | `/` |
| Der Apex plus sein Pfad-Präfix | `app.com/acme/admin` | `/acme` |

Auf seinem eigenen Host hat ein Tenant den Host für sich, also nutzen
Cookies `Path=/`. Browser trennen Cookies nach Host.

Unter einem Pfad-Präfix teilen sich viele Tenants den Apex-Host. Darum nutzen
die Cookies des Tenants `Path=/<prefix>`, und die Cookies von `/acme` gehen
nicht an `/acmecorp`. Links und Weiterleitungen im Tenant-Admin tragen das
Präfix ebenfalls.

Host-Routing ist die stärkere Wahl für die Produktion. Pfad-Präfixe sind
praktisch in der Entwicklung, wo du nur einen Host hast.

Tenants mit Pfad-Präfix teilen sich außerdem den Apex-Origin mit der
Betreiberkonsole. Ein Skript auf einer Tenant-Seite läuft dann im Origin der
Konsole und kann dort als angemeldeter Betreiber handeln, oder im Admin eines
anderen Präfix-Tenants. Der Server warnt beim Start, wenn er beides ausliefert.
Gib Tenants in Produktion eigene Hosts, oder öffne im Browser, den du für die
Konsole nutzt, keine Tenant-Seiten.

## Speichermodi

Jeder Tenant hat einen `storage_mode`: `schema` oder `database`. In Rust ist
`Org.storage_mode` ein `StorageMode` und `Org.backend_kind` ein `BackendKind`,
beide als Text gespeichert (siehe [Enum-Felder](models.md#enum-felder-als-text-gespeichert)).

[![Schema-Modus: eine Postgres-Datenbank mit einem Schema pro Tenant, der search_path ist das Tenant-Schema plus Schemas nur mit Erweiterungen, und der Pool lehnt ein fehlendes Schema, ein nach einer Rolle benanntes Schema oder ein public mit einer fehlenden Tenant-Tabelle ab. Datenbank-Modus: jeder Tenant hat seine eigene Datenbank auf demselben Backend wie die Registry](../img/tenancy-storage-modes.png)](../img/tenancy-storage-modes.png)

### Schema-Modus (nur Postgres)

Alle Tenants teilen die Postgres-Datenbank der Registry. Jeder Tenant hat
sein eigenes Schema, benannt nach dem Slug, wenn du kein `schema_name`
setzt. Der `search_path` einer Tenant-Verbindung ist:

1. das Schema des Tenants;
2. dann jedes Schema, das nur Erweiterungen enthält, damit Typen und
   Funktionen von Erweiterungen weiter funktionieren.

`public` steht nur dann im Pfad, wenn dort eine Erweiterung liegt. Jedes
andere Schema kommt nur dazu, wenn es nichts als Erweiterungsobjekte enthält
und keine Org es nennt. So erscheinen die Schemas anderer Tenants nie im
Pfad.

Mit Engine v1 bleibt `public` mit einer Erweiterung im Tenant-Pfad
(Migrationen fügen es immer hinzu),
eine im Tenant-Schema fehlende Tabelle wird also aus `public` gelesen. Engine
v2 lässt `public` weg, außer es enthält nur Erweiterungsobjekte; eine fehlende
Tabelle schlägt dann fehl.

Ein Tenant-Pool **öffnet nicht**, wenn:

- das Schema fehlt (führe `migrate-tenants` dafür aus);
- das Schema den Namen einer Datenbank-Rolle hat, deren Sitzungen es zuerst
  sehen würden;
- ein Erweiterungs-Schema im Pfad, etwa `public`, eine Tenant-Tabelle hat,
  die dem Schema des Tenants fehlt. Abfragen würden sonst diese Tabelle
  lesen;
- ein Schemaname im Pfad einen Tabulator oder Zeilenumbruch enthält. Benennen Sie
  das Schema um.

**Jeder Schema-Tenant meldet sich mit seiner eigenen Rolle an.** Tenant-Pools verbinden sich als Rolle (`rgo_t_<hash>`), die das Schema des Tenants nutzen darf und, mit
[`[tenancy.schema_aliases]`](schema-aliases.md#namen-pro-tenant-tenancyschema_aliases),
seine eigenen Geschwister-Schemas (gemeinsame nur lesend), und sonst nichts. Tenant-SQL, das das Schema eines anderen Tenants oder eine Registry-Tabelle nennt, bekommt
`permission denied`, auch nach einem `SET ROLE` oder `set_config('role', …)`.
Migrationen, Provisionierung, Manage-Verben und die Operator-Konsole behalten den Registry-Login. Ein Tenant-Pool liest und schreibt Zeilen, legt aber nichts an: keine Tabelle, keinen Trigger, keine Funktion, kein temporäres Objekt. Für DDL zur Laufzeit, etwa eine Jobs-Tabelle, nutze `pools.ddl_pool(&org)`: den Registry-Login auf dem Schema des Tenants.

- Der Registry-Login braucht `CREATEROLE`
  (`ALTER ROLE <login> CREATEROLE`); CLI und Server starten nicht ohne es, sobald ein Schema-Tenant existiert.
- Rollen-Passwörter sind ein HMAC unter `RUSTANGO_TENANT_ROLE_SECRET` (Base64,
  32+ Bytes: `openssl rand -base64 32`). Setze es auf der Prod-Stufe, auf jedem Prozess gleich; Dev behält eines in `./var/.rustango_tenant_role.key`.
  Der Server erhält nur einen SCRAM-Verifier, nie das Passwort.
- Provisionierung legt die Rolle und ihre Rechte an, Migrationen frischen die Rechte auf. Ein Tenant von vor 0.66.0 bekommt seine Rolle beim ersten Login;
  `cargo run -- ensure-tenant-roles` erledigt das für alle auf einmal.
  Das Löschen eines Tenants löscht seine Rolle.
- Der Registry-Login bekommt TEMP auf der Datenbank und CREATE auf jedem Schema von PUBLIC, wo er darf. Wo er nicht kann (auf Postgres 14 und älter gehört `public` dem Bootstrap-Superuser), verweigert der Start und nennt das `REVOKE`, das der Eigentümer ausführen muss. Andere Rollen, die temporäre Tabellen brauchen, brauchen ihr eigenes `GRANT TEMPORARY`.
- Zum Rotieren des Secrets setze den neuen Wert in `RUSTANGO_TENANT_ROLE_SECRET`
  und den alten in `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` auf jedem Prozess.
  Pools melden sich mit dem an, den die Rolle hat. Dann führe `ensure-tenant-roles` aus und lösche danach den alten Wert. Ein Pool setzt nie selbst ein Passwort zurück, sodass zwei Prozesse mit verschiedenen Secrets einander nicht rückgängig machen.
  Datenbank-Tenants haben auf PostgreSQL und MySQL ebenfalls eigene Logins;
  SQLite-Tenants haben keinen, nur eine Datei. Siehe
  [der eigene Login eines Tenants](tenant-databases.md#5-der-eigene-login-eines-tenants).
- `pg_hba.conf` muss diese Rollen wie den Registry-Login anmelden lassen. Hinter PgBouncer gib ihm eine `auth_query`, damit er sie authentifizieren kann. PgBouncer hält einen Server-Pool pro Benutzer, also bekommt jeder aktive Tenant seinen eigenen: plane `max_db_connections` (oder ein `pool_size` pro Benutzer), nicht `default_pool_size` mal die Tenant-Zahl.
- `max_cached_scoped_pools = 0` wird beim Start abgelehnt: Jede Anfrage würde einen neuen Login öffnen.
- `TenantPoolsConfig::default().with_schema_tenant_roles(false)` schaltet das ab und teilt den Registry-Login, wie vor 0.66.0.

Eine Erweiterung im eigenen Schema des Tenants ist kein Problem: dieses
Schema steht zuerst im Pfad. Eine Erweiterung im Schema eines anderen
Tenants, oder in einem Schema mit eigenen Objekten, bleibt mit einer Warnung
außerhalb des Pfads. Verschiebe
sie mit `ALTER EXTENSION <name> SET SCHEMA public`.

Auf MySQL und SQLite wird der Schema-Modus mit einem Hinweis auf den
Datenbank-Modus abgelehnt.

### Datenbank-Modus (Postgres, MySQL, SQLite)

Jeder Tenant hat seine eigene Datenbank. `database_url` enthält die
Verbindung: eine literale URL, eine `env://VAR`-Referenz oder einen
versiegelten `enc:v1:`-Wert. Es gibt zwei Wege dahin:

- eine vorhandene Datenbank-URL mitbringen;
- rustango die Datenbank und einen eigenen Login auf einem gespeicherten
  Server anlegen lassen. Siehe
  [Tenant-Datenbanken auf einem gespeicherten Server](tenant-databases.md).

Ein Tenant nutzt das Backend der Registry.

### Welchen wählen

| | Schema-Modus | Datenbank-Modus |
|---|---|---|
| Backends | Postgres | Postgres, MySQL, SQLite |
| Isolation | Schemas in einer Datenbank, ein Login | je eine Datenbank, und ein eigener Login auf einem gespeicherten Server |
| Verbindungen | zum Registry-Server | pro Tenant-Datenbank |
| Backup und Wiederherstellung | die ganze Datenbank | pro Tenant |
| Gut für | viele kleine Tenants | weniger, größere oder regulierte Tenants |

Du wählst pro Tenant, also kann eine Installation beides haben.

```bash
cargo run -- create-tenant acme                                  # Schema-Modus, auf einer Postgres-Registry
cargo run -- create-tenant globex --server main                  # Datenbank-Modus, auf einem gespeicherten Server angelegt
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

## Pools

`TenantPools` gibt pro Tenant einen Pool aus. Was es tut:

- **Beim ersten Gebrauch gebaut.** Die erste Anfrage für einen Tenant löst
  seine URL auf und verbindet sich. Viele Anfragen für einen kalten Tenant
  teilen sich einen Aufbau.
- **Gecacht und begrenzt.** Bis zu 64 Pools im Datenbank-Modus und 16
  Tenants im Schema-Modus, getrennt gezählt. Über der Grenze wird der am längsten nicht
  genutzte Tenant entfernt und verbindet sich bei seiner nächsten Anfrage neu.
- **Zwei pro Tenant auf Postgres.** Einer für Abfragen (`t.pool()`), einer
  für die Verbindung, die ein `Tenant`-Extraktor hält. So wartet eine
  gehaltene Verbindung nie auf die Abfragen.
- **Bei Änderung neu gebaut.** Ein Pool merkt sich die URL oder das Schema,
  aus dem er gebaut wurde. Nennt die `Org` etwas anderes, baut die nächste
  Anfrage einen neuen Pool.
- **Markiert.** Eine Postgres-Verbindung im Datenbank-Modus trägt
  `application_name=rustango-tenant:<org id>`, damit ein Purge ihre
  Sitzungen beenden kann. Pools im Schema-Modus sind nicht markiert.

Standards: 16 Verbindungen pro Pool im Datenbank-Modus; pro Tenant im
Schema-Modus 3 im Abfrage-Pool und 1 im Halte-Pool, 16 Tenants im Cache;
keine warm gehaltenen Verbindungen, Leerlauf-Timeout
10 Minuten, maximale Lebensdauer 30 Minuten, Acquire-Timeout 30 Sekunden.

Verbindungen multiplizieren sich mit Tenants und Prozessen. Stelle sie mit
`Builder::tenant_pools` ein:

```rust
use rustango::tenancy::{TenantDb, TenantPoolsConfig};

fn sized<DB: TenantDb>(b: rustango::server::Builder<DB>) -> rustango::server::Builder<DB> {
    b.tenant_pools(TenantPoolsConfig::default()
        .with_max_cached_database_pools(200)
        .with_database_pool_max_connections(4))
}
```

Um den Pool jedes aktiven Tenants im Datenbank-Modus vorab zu öffnen, führe
[`prewarm-pools`](manage.md#prewarm-pools) aus, nutze den Knopf in der
Konsole oder setze `.with_prewarm_active_tenants(true)`.

Kalte Pool-Aufbauten sind begrenzt: höchstens 16 gleichzeitig
(`max_concurrent_pool_builds`) und 600 pro Minute (`max_pool_builds_per_minute`);
darüber erhält eine Anfrage ein 503 mit `Retry-After`. `0` hebt eine Grenze auf.

Generischer Tenancy-Code nimmt `DB: TenantDb`, ein versiegeltes Trait für Postgres,
MySQL und SQLite (wie `sized` oben). `DB::into_pool(p)` macht aus einem `rustango::sql::DbPool<DB>`
ein `rustango::sql::Pool`. `pools.scoped_pool(&org)` gibt den Pool eines Tenants
zurück, `pools.acquire(&org)` hält eine seiner Verbindungen und `pools.ddl_pool(&org)`
darf seine Tabellen ändern; alle drei verweigern einen Tenant in Wartung. Ein
Datenbank-Tenant ohne `database_url` öffnet die URL aus `TenantPools::url_template`,
`{slug}` durch seinen Slug ersetzt. `TenantPools::<DB>::with_registry(pool)` nimmt eine
Registry auf einem anderen Backend als die Tenants, etwa SQLite-Tenants in Postgres.
Ein Tenant-Pool öffnet eine SQLite-Datei und legt nie eine an, auch nicht mit
`mode=rwc` in URL oder Template: Das Provisioning und die Migrationen des Tenants
legen sie an. Eine fehlende Datei (etwa die eines gelöschten Tenants) scheitert mit
`TenancyError::DatabaseMissing`.

Ein Datenbank-Tenant, dessen `backend_kind` nicht zum Backend der Pools passt, wird mit `TenancyError::BackendMismatch` abgelehnt; korrigiere die Zeile mit `repair-tenant --backend` oder leite den Tenant auf einen passenden Server. Ein Pool, der sich nicht verbinden kann, scheitert mit `PoolError::Connect`, das eine `ConnectDiagnosis` trägt: Sie nennt, was zu ändern ist, und zeigt nie das Passwort. Eine SQLite-Tenant-Datei, die über das Acquire-Timeout hinaus belegt oder gesperrt bleibt, bekommt diese Diagnose.

### Tenant-Pools in einer Hintergrundaufgabe

Ein Request kennt seinen Tenant. Eine Schleife, die du selbst startest, kennt
ihn nicht: Sie hat keinen Request, also gibt ihr niemand einen Pool.
`Cli::tenant_tasks` gibt deinem Code ein `TenantPoolsHandle`. Denk an den
Schlüsselbund des Hausmeisters: ein Bund, und er öffnet jede Wohnung.

```rust
use std::time::Duration;
use rustango::manage::Cli;
use rustango::tenancy::TenantPoolsHandle;

async fn count_invoices_every_hour(pools: TenantPoolsHandle) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tick.tick().await;
        let sweep = pools
            .for_each_tenant(|org, pool| async move {
                let n = Invoice::objects().count(&pool).await?;
                println!("{}: {n} invoices", org.slug);
                Ok::<_, rustango::sql::ExecError>(())
            })
            .await;
        match sweep {
            Ok(s) => println!("{} done, {} failed", s.succeeded(), s.failed()),
            Err(e) => eprintln!("could not list the tenants: {e}"),
        }
    }
}

fn with_tasks(cli: Cli) -> Cli {
    cli.tenancy().tenant_tasks(|pools| async move {
        tokio::spawn(count_invoices_every_hour(pools)); // start it, do not wait for it
        Ok(())
    })
}
```

Das Handle zeigt auf die Pools, die der Server selbst nutzt. Deine Aufgabe
öffnet keine zweiten Verbindungen, und die Grenzen oben zählen sie mit. Es zu
klonen kostet fast nichts.

| Aufruf | Was du bekommst |
|---|---|
| `pools.for_each_tenant(f)` | Führt `f` für jeden aktiven Tenant aus, einen nach dem anderen; ein Fehler hält die anderen nicht auf. Lies den Bericht, den es zurückgibt |
| `pools.with_tenant(&org, f)` | Führt `f` auf dem Pool eines Tenants aus |
| `pools.active_tenants()` | Die `Org`-Zeilen der aktiven Tenants |
| `pools.typed::<DB>()` | Die `TenantPools<DB>` dahinter, für Aufrufe, die sie brauchen, etwa `TenantJobs::for_org` |

Gut zu wissen:

- Deine Funktion läuft nach den Migrationen und bevor der Server antwortet.
  Starte die Arbeit mit `tokio::spawn` und kehre zurück. Ein `Err` bricht den
  Start ab.
- Sie läuft in jedem `run-server`- **und** jedem `run-workers`-Prozess. Darf nur
  einer die Arbeit tun, schütze sie mit einer Sperre
  ([Jobs](jobs.md)).
- `for_each_tenant` gibt dir die Pools der Tenants. Schreibe aus einer Aufgabe
  nicht in die Registry.
- Ohne `Cli::tenancy()` verweigert der Server den Start und sagt warum.
- In einem eigenen Befehl liefert `ctx.tenant_pools()` das gleiche Handle. Baust
  du den Server selbst, nimm `TenantPoolsHandle::new(builder.pools().clone())`
  nach dem letzten Setter am Builder: Ein späteres `tenant_pools(..)` baut neue Pools.

## Migrationen

Jede Migrationsdatei zielt auf die Registry oder die Tenants. In einem Tenancy-Projekt schreibt `dbmigrate make` die
beiden Arten in getrennte Dateien. Siehe [Engine v2](migrations-v2.md).

| Befehl | Was er ausführt |
|---|---|
| `dbmigrate apply` | die Registry-Kette, dann die jedes Tenants, auch inaktiver (`--active-only` lässt sie aus) |
| `dbmigrate down` | braucht `--registry`, `--tenant <slug>` oder `--all-tenants`; die Tenants rollen vor der Registry zurück |
| `dbmigrate status` / `dbmigrate check --drift` | die Registry, dann jeden Tenant |

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

Ein Engine-v1-Projekt (MariaDB oder noch nicht umgestellt) nutzt stattdessen diese; dort wählt
`makemigrations --scope` eine Art. Siehe [Migrationen](migrations.md).

| Befehl | Was er ausführt |
|---|---|
| `migrate` | Registry-Migrationen, dann Tenant-Migrationen auf jedem aktiven Tenant |
| [`migrate-registry`](manage.md#migrate-registry) | Registry-Migrationen, nur auf der Registry |
| [`migrate-tenants`](manage.md#migrate-tenants) | Tenant-Migrationen, auf jedem aktiven Tenant |

Jeder Tenant hat sein eigenes Migrations-Ledger, in seinem Schema oder
seiner Datenbank. Ein fehlschlagender Tenant hält die anderen nicht auf; der
Befehl meldet am Ende jeden Tenant. Im Schema-Modus wird `public` während
der Migration ans Ende des Pfads gesetzt, und die strengen Pfad-Prüfungen
laufen danach. Mit `[tenancy.schema_aliases]` nennt jedes
`TenantMigrationOutcome::databases`, was der Lauf dieses Tenants schreibt:
seine eigene Datenbank (Schema), dann seine Geschwister pro Tenant; geteilte
Geschwister sind nur lesbar und fehlen in der Liste.

Ein Engine-v2-Tenancy-Server migriert beim Start die Registry und jeden
Tenant (`[server] migrate_on_boot = false` schaltet das ab). Ein Engine-v1-Server
migriert nie beim Start: Führe `migrate` als Deploy-Schritt aus. Die Konsole
kann einen Tenant migrieren; `migrate-tenants` nimmt keinen Slug.

### Die Flotte aus Code starten

`rustango::tenancy::migrate_tenants(&pools, dir, MigrateOptions::new())` ist der eine Einstiegspunkt für die Flotte. Er migriert die Registry, dann jeden Tenant, mit der Engine, die das Projekt in `dir` nutzt (der Flottenlauf von Engine v2 oder die Registry- und Tenant-Durchläufe von Engine v1). Die `migrate_tenants_*`-Varianten sind versteckt; nutze diese.

- Er gibt einen `TenantMigrationReport` zurück: `registry` listet die angewendeten Registry-Migrationen, und `tenants` enthält ein `TenantMigrationOutcome` pro Tenant (`slug`, `applied`, `error`, `databases`).
- Ein Tenant, der scheitert, steht in `error` seines Outcomes und wird nicht zurückgegeben; die anderen laufen weiter.
- Er gibt `Err` zurück für die Registry-Kette, für eine Ablehnung vor jedem Schreiben (Engine v2: ein Blocker oder ein anderer unfertiger Flottenplan), für eine Registry, deren Name das `[tenancy.schema_aliases]`-Muster trifft, und wenn die Orgs nicht lesbar sind.
- `MigrateOptions::new().registry_url(url)` gibt die URL der Registry. Nur Schema-Modus-Tenants brauchen sie: Ihre Migrations-Pools melden sich als Registry an.
- `MigrateOptions::new().observer(&obs)` nimmt eine `Fn(TenantMigrationEvent)` oder einen `TenantMigrationObserver`. Engine v1 streamt jedes Ereignis; Engine v2 meldet den Plan und das Ergebnis jedes Tenants, sobald der Flottenlauf endet. Der Observer darf nicht blockieren.

### Nach der Migration eines Tenants etwas tun

Ein neuer Tenant braucht oft ein paar Zeilen zum Start: einen Gratis-Plan, eine
Standardrolle, eine Willkommensseite. `Cli::on_tenant_migrated` führt deine
Funktion auf einem Tenant aus, sobald seine Migrationen fertig sind. Erst stehen
die Wände, dann kommen die Möbel.

```rust
use rustango::manage::Cli;
use rustango::tenancy::TenantMigrated;

type HookError = Box<dyn std::error::Error + Send + Sync>;

/// Every tenant starts with one free plan.
async fn add_free_plan(tenant: TenantMigrated) -> Result<(), HookError> {
    let free = Plan::objects().filter("name", "free".to_owned());
    if free.count(tenant.pool()).await? > 0 {
        return Ok(()); // an earlier run added it
    }
    let mut plan = Plan { id: Auto::default(), name: "free".into() };
    plan.insert(tenant.pool()).await?;
    println!("{}: free plan added", tenant.org().slug);
    Ok(())
}

fn with_hook(cli: Cli) -> Cli {
    cli.tenancy().on_tenant_migrated(add_free_plan)
}
```

`tenant.pool()` ist der eigene Pool des Tenants, `tenant.org()` seine Zeile in der
Registry, und `tenant.applied()` nennt die Migrationen, die dieser Lauf angewendet
hat.

Der Hook läuft für Schema- und Datenbank-Tenants, auf Engine v1 und v2.

| Was passiert | Läuft der Hook? |
|---|---|
| Ein neuer Tenant wird angelegt (Befehl, Konsole, Webhook) | Ja, bevor der Tenant live geht |
| `dbmigrate apply`, `migrate`, `migrate-tenants`, der Lauf beim Start | Ja, für jeden Tenant |
| Derselbe Befehl noch einmal, ohne offene Migration | **Ja, wieder.** `applied()` ist leer |
| Ein Lauf, nachdem der Hook gescheitert ist | Ja, wieder |
| Die Migrationen des Tenants sind gescheitert | Nein |
| `dbmigrate apply --phase expand` | Nein, das macht der nächste volle Lauf |
| Ein Rollback (`down`, `downgrade`) | Nein |

Schreib ihn also so, dass ein zweiter Lauf nichts ändert: erst nachsehen, dann
anlegen, wie oben. Überspring die Arbeit nicht, wenn `applied()` leer ist. Nach
einem gescheiterten Hook ist es auch leer.

**Wenn er scheitert.** Ein Fehler oder eine Panic zählt als Fehler dieses Tenants.
Der Befehl nennt den Tenant und endet mit einem Fehler, die anderen laufen weiter.
Die Migrationen des Tenants bleiben angewendet. Auf Engine v2 antwortet der Tenant
mit 503, bis ein späterer Lauf gelingt, wie nach einer gescheiterten Migration; ein
neuer Tenant bleibt inaktiv.

```text
tenant `acme`: 3 migration(s) were applied, but the on_tenant_migrated hook failed: no plan table
```

Im Code ist der Fehler `TenancyError::MigratedHook`.

Gut zu wissen:

- Halte ihn kurz. Der Migrationslauf wartet auf ihn, ein Tenant nach dem anderen
  (oder `--parallel` zugleich). Lange Arbeit gehört in einen Job.
- Starte darin keine Migration: Der Lauf hält die Sperre und würde auf sich selbst
  warten.
- Mit einem Hook öffnet jeder Lauf von Engine v2 jeden Tenant, auch die ohne offene
  Migration.
- Mehrere Aufrufe fügen mehrere Hooks hinzu; sie laufen in dieser Reihenfolge, und
  der erste Fehler stoppt die übrigen für diesen Tenant.
- Ohne `Cli` nimm `Builder::on_tenant_migrated` oder `TenantPools::on_tenant_migrated`.
- Eine App mit einer Datenbank hat dafür `Cli::seed`; `on_tenant_migrated` ohne
  `Cli::tenancy()` wird abgelehnt.

### Geschwister-Datenbanken pro Tenant

Ein Modell mit `#[rustango(schema = "data_warehouse")]` kann in einer Datenbank
neben der eigenen jedes Tenants liegen, pro Tenant benannt durch
`[tenancy.schema_aliases]`:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"                       # oder "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"           # pro Tenant: nutzt jede Capture
reference = "shared_reference"           # geteilt: keine Capture
```

Die Tenant-Datenbank `app_0123456789ab_web` liest `app_0123456789ab_dw`. Die
Schlüssel stehen in [Schema-Aliase](schema-aliases.md#namen-pro-tenant-tenancyschema_aliases).
Jede Abfrage über einen Tenant-Pool, eine Transaktion oder Verbindung nutzt
die Namen dieses Tenants; ebenso `with_tenant`, `for_each_tenant`, Jobs und
der Scheduler sowie Handler, die der `Tenant`-Extractor mit einer blanken
Verbindung versorgt (der Server öffnet dafür einen Slot pro Anfrage). Die
Registry bekommt die `no_tenant`-Namen. MySQL nutzt Geschwister-Datenbanken,
Postgres Schemas; SQLite wird nicht unterstützt.

- **Geschwister pro Tenant** (ein Template mit Capture) enthalten verwaltete
  oder nicht verwaltete Modelle. Migrationen legen sie und ihre Tabellen an
  (siehe [Migrationen](migrations.md) und
  [Engine v2](migrations-v2.md#tabellen-in-einer-anderen-datenbank)); ein
  Löschen entfernt sie (siehe [Tenant-Datenbanken](tenant-databases.md)).
- **Geteilte Geschwister** (ein Name ohne Capture) sind eine Datenbank für
  alle Tenants, also sieht jeder Tenant dieselben Zeilen. Sie enthalten nur
  nicht verwaltete Modelle (`managed = false`): nichts migriert, legt an oder
  löscht sie, und Engine v2 lehnt einen FK darauf ab.
- **Claims.** Die Registry-Tabelle `rustango_tenant_siblings` hält fest, welcher
  Tenant welchen Namen (auch seine eigene Datenbank) auf welchem Server besitzt,
  ein Besitzer pro Name per Unique-Index; auf MySQL ein Besitzer pro Name über jede Schreibweise des Servers (`localhost`, `127.0.0.1`). Löschen, Rechtevergabe und die
  Regelprüfung richten sich nach diesen Claims, nie danach, was die Regel heute
  ergibt. Ein neuer Tenant, dessen eigenen Namen die Regel eines anderen Tenants rendert, wird abgelehnt, auch bevor dieser ihn beansprucht hat. Die Claims eines Tenants entstehen mit seinem ersten Migrationslauf
  oder mit dem ersten Flottenlauf für alle Tenants. Geschwister-Namen bestehen
  aus Kleinbuchstaben, Ziffern und `_`.
- **Rechte auf Postgres.** Die Rolle eines Tenants bekommt `USAGE` auf jedem
  seiner Geschwister-Schemas, Zeilenrechte (`SELECT`, `INSERT`, `UPDATE`,
  `DELETE`) auf deren Tabellen und die Sequenzen sowie Default Privileges für
  später angelegte Tabellen. Ein geteiltes Schema bekommt nur `USAGE` und
  `SELECT`. Migrationen frischen sie mit den übrigen Rechten der Rolle auf. Die
  MySQL-Rechte stehen in [Tenant-Datenbanken](tenant-databases.md#hinweise-zu-mysql).
- **Die Regel ändern** für bestehende Tenants wird nicht unterstützt: Der
  Operator darf es nicht tun. Die Claims-Prüfung lehnt einen Lauf ab, dessen
  Namen von den beanspruchten abweichen. Es gibt keinen Befehl, neue Namen zu
  akzeptieren.

## Zugangsdaten und Caches hängen an der Org-ID

Ein Slug kann zurückkommen. Lösche `acme` endgültig und lege ein neues `acme`
an: es bekommt eine neue Zeile, also eine neue `id`. rustango bindet den
Zustand eines Tenants an einen `TenantSlug`, also an die Org-ID **plus** den
Slug. So bekommt das neue `acme` nichts vom Zustand des alten.

[![TenantSlug enthält die Org-ID und den Slug, Namensraum #org:7:acme; daran hängen das Sitzungs-Cookie des Tenants, das Impersonation-Handoff-Token, JWT-Claims, HMAC- und MCP-Agent-Schlüssel, Scoped- und Seiten-Cache, Idempotenz-Schlüssel, Locks und Reset-Links; nach einem Purge bekommt ein neues acme die ID 8, also werden altes Cookie und JWT abgelehnt und alte Cache-Einträge nie getroffen](../img/tenancy-identity.png)](../img/tenancy-identity.png)

Was ihn trägt:

- das Sitzungs-Cookie des Tenants und das Impersonation-Handoff-Token;
- JWTs: die Claims `tenant` und `org_id` müssen beide passen;
- HMAC-Signaturschlüssel und MCP-Agent-Schlüssel, die an einen Tenant
  gebunden sind;
- `CacheScope::for_tenant`, der Seiten-Cache, Idempotenz-Schlüssel und
  `CacheScope::locks`, alle mit dem Schlüssel `#org:<id>:<slug>`;
- Links zum Zurücksetzen des Passworts und zur Bestätigung.

API-Schlüssel und Benutzer eines Tenants liegen in seinem eigenen Speicher,
den ein Purge löscht. Eine `Org` ohne ID (nicht aus der Registry gelesen) hat
keinen `TenantSlug`, und die Anmeldung lehnt sie ab.

```rust
use rustango::cache::{BoxedCache, CacheScope};
use rustango::tenancy::extractors::TenantScope;
use rustango::core::tenant::TenantSlug;

fn tenant_cache(cache: BoxedCache, t: &TenantScope) -> Option<BoxedCache> {
    // `None` nur für eine Org, die nicht aus der Registry gelesen wurde.
    let tenant = TenantSlug::of(&t.org)?;
    Some(CacheScope::for_tenant(cache, &tenant).app())
}
```

Mehr unter [Caching unter Multi-Tenancy](caching.md#caching-unter-multi-tenancy).

## Lebenszyklus

| Schritt | Konsole | CLI |
|---|---|---|
| Anlegen | **Organizations → New tenant** | `create-tenant <slug>` |
| Routing, URL, Branding ändern | **Organizations → Edit** | `edit-tenant <slug>` |
| Sperren (Daten bleiben) | **Deactivate** auf der Seite des Tenants | `drop-tenant <slug>` oder `edit-tenant <slug> --deactivate` |
| Zurückholen | die Bearbeiten-Seite des Tenants | `edit-tenant <slug> --activate` |
| Endgültig löschen (kein Zurück) | **Purge** | `purge-tenant <slug>`, im Datenbank-Modus mit `--purge-database` |

Ein gesperrter Tenant wird nicht aufgelöst, also bekommen seine Hosts keinen
Tenant. Sein Slug bleibt bis zu einem Purge vergeben. Ein Purge löscht das
Schema oder die Datenbank, dann die `Org`-Zeile. Auf einem gespeicherten
Server löscht er auch den Login des Tenants; siehe
[einen Tenant löschen](tenant-databases.md#6-einen-tenant-löschen).

Details: [die Operator-Konsole](operator-console.md) und
[Tenancy-Befehle](manage.md#tenancy-befehle).

### Eine Zeile, die sich nicht lesen lässt

Ist der gespeicherte `storage_mode` oder `backend_kind` eines Tenants kein Wert,
den diese Version kennt (ein von Hand geschriebener Tippfehler, etwa `Schema`),
scheitert die Auflösung dieses Tenants mit einem klaren Fehler. Andere Tenants
laufen weiter, und eine schlechte Zeile öffnet nie den Schutzschalter der
Registry. Durchläufe (alle Tenants migrieren, Pre-Warm, die Tenant-Liste in
Konsole und CLI, die Job-Schleife pro Tenant) überspringen die Zeile und melden sie.

```bash
cargo run -- check-tenants                                # listet unlesbare Zeilen (Fehler) und alte Schreibweisen
cargo run -- repair-tenant acme --storage-mode schema     # schreibt den falschen Wert neu
cargo run -- repair-tenant globex                         # schreibt eine alte Schreibweise wie `pg` neu
```

`repair-tenant` liest die Zeile als Rohtext und korrigiert nur einen unlesbaren
Wert oder eine alte Schreibweise; es verschiebt nie einen Tenant in einen anderen Modus.
