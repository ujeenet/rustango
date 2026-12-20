# Multi-tenancy

Une app rustango peut servir de nombreux clients. Chaque client est un
**tenant** : une ligne `Org` dans la base **registry**. Chaque requête est
reliée à son tenant, et les données du tenant vivent dans son propre schéma
ou sa propre base.

Cette page explique comment les pièces s'assemblent. Pour les étapes, voir
[la console opérateur](operator-console.md), [la CLI `manage`](manage.md#commandes-de-tenancy)
et [les bases de tenant sur un serveur enregistré](tenant-databases.md).

[![Une requête passe par la chaîne de resolvers (hôte, hôtes supplémentaires, préfixe de chemin, en-tête optionnel) jusqu'à une ligne Org du registry ; l'Org choisit le pool du tenant, qui atteint un schéma Postgres ou la base propre du tenant](../img/tenancy.png)](../img/tenancy.png)

## Table des matières

- [Registry et tenant](#registry-et-tenant)
- [Comment une requête trouve son tenant](#comment-une-requête-trouve-son-tenant)
- [Deux façons d'atteindre un tenant](#deux-façons-datteindre-un-tenant)
- [Modes de stockage](#modes-de-stockage)
- [Pools](#pools)
- [Migrations](#migrations)
- [Identifiants et caches liés à l'id de l'org](#identifiants-et-caches-liés-à-lid-de-lorg)
- [Cycle de vie](#cycle-de-vie)

## Registry et tenant

Le **registry** est la seule base que l'app connaît au démarrage
(`DATABASE_URL`). Il contient ce que tout le déploiement partage :

- `rustango_orgs` : une ligne par tenant, avec son slug, son mode de
  stockage, son URL de base, son hôte, son préfixe de chemin, son port et
  son état actif ;
- `rustango_org_hosts` : les noms d'hôte supplémentaires d'un tenant ;
- `rustango_operators` : les personnes qui font tourner le déploiement ;
- `rustango_db_servers` et `rustango_tenant_databases` : les serveurs
  enregistrés et les bases que rustango y a créées ;
- `rustango_provisioning_runs` et leurs événements, les fournisseurs SSO
  partagés, les appareils TOTP des opérateurs.

Tout le reste vit **par tenant** : `rustango_users`, rôles et permissions,
`rustango_api_keys`, le journal d'audit et vos propres modèles.

Un modèle indique où il vit avec `scope`. `tenant` est la valeur par défaut,
donc vous n'écrivez `scope = "registry"` que pour les tables partagées :

```rust
use rustango::sql::Auto;
use rustango::Model;

// Une table partagée, dans le registry.
#[derive(Model)]
#[rustango(table = "billing_plans", scope = "registry")]
pub struct BillingPlan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
}

// Pas de scope : `tenant` est la valeur par défaut. Chaque tenant a sa table.
#[derive(Model)]
#[rustango(table = "invoices")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub total_cents: i64,
}
```

Opérateurs et utilisateurs de tenant ne se mélangent jamais. Les opérateurs
vivent dans le registry et se connectent sur le domaine apex. Les
utilisateurs de tenant vivent dans leur tenant et ne voient jamais la
console.

[![Tables du registry avec scope registry, migrées par migrate-registry ; tables de tenant (utilisateurs, rôles, clés d'API, audit, vos modèles) avec scope tenant, migrées par migrate-tenants ; migrate exécute les deux dans l'ordre](../img/tenancy-registry.png)](../img/tenancy-registry.png)

## Comment une requête trouve son tenant

Un **resolver** transforme une requête en `Org`. Le serveur essaie une chaîne
de resolvers dans l'ordre, et le premier qui trouve gagne :

1. **Hôte.** L'en-tête `Host` est égal au `host_pattern` du tenant, par
   exemple `acme.app.com`. La comparaison est exacte. Sans hôte donné,
   `create-tenant` met `<slug>.<apex>`, mais seulement sans `--path-prefix`
   et si l'apex est défini.
2. **Hôtes supplémentaires.** Un nom d'hôte lié au tenant dans
   `rustango_org_hosts`. Il ne passe jamais devant l'hôte propre d'un autre
   tenant.
3. **Préfixe de chemin, sur l'apex seulement.** `app.com/acme/...` trouve le
   tenant dont le `path_prefix` est `/acme`. Sur tout autre hôte, le chemin
   ne choisit aucun tenant.
4. **En-tête (optionnel).** `Builder::header_resolver` ajoute un en-tête du
   type `X-Org` après les autres. Associez-le à
   `HeaderResolver::allow_only` : c'est le client qui choisit la valeur. Sur
   le palier prod, le serveur refuse de démarrer sans lui
   (`TenancyError::OpenHeaderResolver`), et `ChainResolver::push` et `TenantAdminBuilder::build` paniquent, sauf si vous appelez
   `.allow_any_tenant("raison")` parce que chaque identifiant est lié à un tenant.

Seuls les tenants **actifs** sont trouvés. L'apex seul
(`RUSTANGO_APEX_DOMAIN`) ne mène à aucun tenant : il sert la console
opérateur. L'apex plus un préfixe de chemin mène à un tenant, de même qu'une
requête sur l'apex avec l'en-tête `X-Org` quand `HeaderResolver` est actif.
Une requête sans tenant reçoit un 404 des routes de tenant, ou va
à [`unresolved_tenant`](operator-console.md#hôtes-inconnus) si vous en avez
défini un.

**Port.** Le serveur intégré (`Builder::serve`, `run-server`) n'a pas de
routage par port, ni de moyen d'ajouter `PortResolver` à sa chaîne. Un
tenant joignable seulement par son port n'y est pas atteint. `PortResolver`
(il lit le port du listener, jamais l'URI du client) ne marche que dans une
chaîne que vous construisez et servez vous-même.

Un tenant sans hôte, sans préfixe de chemin et sans port est **injoignable**,
et il est refusé : par `create-tenant`, par la console et par une
modification qui touche au routage.

Les résultats sont mis en cache 30 secondes. Un autre serveur voit un
tenant ajouté, supprimé, suspendu ou réactivé en deux lectures d'empreinte
(`RUSTANGO_HOST_GEN_CHECK_SECS`, 5 secondes par défaut). Une modification
de `host_pattern`, `database_url` ou `schema_name` ne change pas
l'empreinte ; elle s'applique après le cache de 30 secondes.

Dans un handler, prenez `TenantScope` (ne garde aucune connexion) ou
`Tenant` (garde une connexion pour la requête) :

```rust
use axum::http::StatusCode;
use rustango::tenancy::extractors::TenantScope;
use rustango::sql::CounterPool as _;

async fn invoice_count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.org` est l'Org trouvée. `t.pool()` est son pool.
    let n = Invoice::objects()
        .count(t.pool())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("{}: {n} invoices", t.org.slug))
}
```

## Deux façons d'atteindre un tenant

| Accès | Exemple | `Path` du cookie |
|---|---|---|
| L'hôte propre du tenant | `acme.app.com/admin` | `/` |
| L'apex plus son préfixe de chemin | `app.com/acme/admin` | `/acme` |

Sur son propre hôte, le tenant a l'hôte pour lui seul, donc les cookies
utilisent `Path=/`. Les navigateurs séparent les cookies par hôte.

Sous un préfixe de chemin, de nombreux tenants partagent l'hôte apex. Les
cookies du tenant utilisent donc `Path=/<prefix>`, et les cookies de `/acme`
ne sont pas envoyés à `/acmecorp`. Les liens et redirections de l'admin du
tenant portent aussi le préfixe.

Le routage par hôte est le meilleur choix en production. Les préfixes de
chemin sont pratiques en développement, quand vous n'avez qu'un hôte.

Les tenants à préfixe de chemin partagent aussi l'origine de l'apex avec la
console opérateur. Un script sur une page du tenant s'exécute alors sur
l'origine de la console et peut y agir comme un opérateur connecté, ou dans
l'admin d'un autre tenant à préfixe. Le serveur avertit au démarrage quand il
sert les deux. En production, donnez à chaque tenant son propre hôte, ou
n'ouvrez pas de pages de tenant dans le navigateur utilisé pour la console.

## Modes de stockage

Chaque tenant a un `storage_mode` : `schema` ou `database`. En Rust,
`Org.storage_mode` est un `StorageMode` et `Org.backend_kind` un `BackendKind`,
tous deux stockés en texte (voir [champs enum](models.md#champs-enum-stockés-en-texte)).

[![Mode schéma : une base Postgres avec un schéma par tenant, le search_path est le schéma du tenant plus les schémas qui ne contiennent que des extensions, et le pool refuse un schéma manquant, un schéma au nom d'un rôle ou un public qui contient une table de tenant absente du schéma. Mode base : chaque tenant a sa propre base sur le même backend que le registry](../img/tenancy-storage-modes.png)](../img/tenancy-storage-modes.png)

### Mode schéma (Postgres seulement)

Tous les tenants partagent la base Postgres du registry. Chaque tenant a son
schéma, nommé d'après le slug sauf si vous fixez `schema_name`. Le
`search_path` d'une connexion de tenant est :

1. le schéma du tenant ;
2. puis chaque schéma qui ne contient que des extensions, pour que les types
   et fonctions des extensions marchent toujours.

`public` n'est dans le chemin que si une extension y vit. Tout autre schéma
n'y entre que s'il ne contient que des objets d'extension et qu'aucune org
ne le nomme : les schémas des autres tenants n'apparaissent donc jamais dans
le chemin.

Avec le moteur v1, `public` avec une extension reste dans le chemin du tenant
(les migrations l'ajoutent toujours) : une table absente du schéma du tenant est lue dans `public`. Le
moteur v2 laisse `public` dehors sauf s'il ne contient que des objets
d'extension, et une table absente échoue.

Un pool de tenant **refuse de s'ouvrir** quand :

- le schéma manque (lancez `migrate-tenants` pour lui) ;
- le schéma porte le nom d'un rôle de la base, dont les sessions le
  verraient en premier ;
- un schéma d'extensions du chemin, comme `public`, contient une table de
  tenant absente du schéma du tenant. Les requêtes liraient cette table à la
  place ;
- un nom de schéma du chemin contient une tabulation ou un saut de ligne.
  Renommez le schéma.

**Chaque tenant en mode schéma se connecte avec son propre rôle.** Les pools de tenants se connectent avec un rôle (`rgo_t_<hash>`) qui peut utiliser le schéma du tenant et, avec
[`[tenancy.schema_aliases]`](schema-aliases.md#noms-par-tenant-avec-tenancyschema_aliases),
ses propres schémas sœurs (les partagés en lecture seule), et rien d'autre. Un SQL de tenant qui nomme le schéma d'un autre tenant ou une table du registry reçoit
`permission denied`, même après un `SET ROLE` ou `set_config('role', …)`.
Les migrations, le provisionnement, les verbes manage et la console opérateur gardent le login du registry. Un pool de tenant lit et écrit des lignes mais ne crée rien : ni table, ni trigger, ni fonction, ni objet temporaire. Pour du DDL à l'exécution, comme une table de jobs, utilisez `pools.ddl_pool(&org)` : le login du registry sur le schéma du tenant.

- Le login du registry a besoin de `CREATEROLE`
  (`ALTER ROLE <login> CREATEROLE`) ; la CLI et le serveur refusent de démarrer sans lui dès qu'un tenant en mode schéma existe.
- Les mots de passe des rôles sont un HMAC sous `RUSTANGO_TENANT_ROLE_SECRET` (base64,
  32+ octets : `openssl rand -base64 32`). Définissez-le sur le palier prod, identique sur chaque processus ; le dev garde une clé dans `./var/.rustango_tenant_role.key`.
  Le serveur ne reçoit qu'un vérificateur SCRAM, jamais le mot de passe.
- Le provisionnement crée le rôle et ses droits, et les migrations rafraîchissent les droits. Un tenant d'avant 0.66.0 reçoit son rôle à sa première connexion ;
  `cargo run -- ensure-tenant-roles` le fait pour tous d'un coup.
  Purger un tenant supprime son rôle.
- Le login du registry reçoit TEMP sur la base et CREATE sur chaque schéma depuis PUBLIC, là où il le peut. Là où il ne le peut pas (sur Postgres 14 et antérieur, `public` appartient au superutilisateur d'amorçage), le démarrage refuse et nomme le `REVOKE` à exécuter en tant que propriétaire. Les autres rôles qui ont besoin de tables temporaires ont besoin de leur propre `GRANT TEMPORARY`.
- Pour faire tourner le secret, mettez la nouvelle valeur dans `RUSTANGO_TENANT_ROLE_SECRET`
  et l'ancienne dans `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` sur chaque processus.
  Les pools se connectent avec celle que le rôle a. Puis lancez `ensure-tenant-roles` et, une fois fini, supprimez l'ancienne valeur. Un pool ne réinitialise jamais un mot de passe lui-même, donc deux processus sur des secrets différents ne se défont pas.
  Les tenants en mode base de données ont aussi leurs logins sur PostgreSQL et
  MySQL ; les tenants SQLite n'en ont pas, seulement un fichier. Voir
  [le login propre d'un tenant](tenant-databases.md#5-le-login-propre-dun-tenant).
- `pg_hba.conf` doit laisser ces rôles se connecter comme le login du registry. Derrière PgBouncer, donnez-lui une `auth_query` pour qu'il puisse les authentifier. PgBouncer garde un pool serveur par utilisateur, donc chaque tenant actif a le sien : budgétez `max_db_connections` (ou un `pool_size` par utilisateur), pas `default_pool_size` fois le nombre de tenants.
- `max_cached_scoped_pools = 0` est refusé au démarrage : chaque requête ouvrirait une nouvelle connexion.
- `TenantPoolsConfig::default().with_schema_tenant_roles(false)` désactive cela et partage le login du registry, comme avant 0.66.0.

Une extension dans le schéma du tenant ne pose pas de problème : ce schéma
est le premier du chemin. Une extension dans le schéma d'un autre tenant, ou
dans un schéma qui a ses propres objets, reste hors du chemin, avec un
avertissement. Déplacez-la
avec `ALTER EXTENSION <name> SET SCHEMA public`.

Sur MySQL et SQLite, le mode schéma est refusé avec un message qui renvoie
au mode base.

### Mode base (Postgres, MySQL, SQLite)

Chaque tenant a sa propre base. `database_url` contient la connexion : une
URL littérale, une référence `env://VAR` ou une valeur scellée `enc:v1:`. Il
y a deux façons de l'obtenir :

- apporter l'URL d'une base existante ;
- laisser rustango créer la base et un login dédié sur un serveur
  enregistré. Voir
  [les bases de tenant sur un serveur enregistré](tenant-databases.md).

Un tenant utilise le backend du registry.

### Lequel choisir

| | Mode schéma | Mode base |
|---|---|---|
| Backends | Postgres | Postgres, MySQL, SQLite |
| Isolation | des schémas dans une base, un login | une base chacun, et son propre login sur un serveur enregistré |
| Connexions | vers le serveur du registry | par base de tenant |
| Sauvegarde et restauration | toute la base | par tenant |
| Bon pour | beaucoup de petits tenants | moins de tenants, plus gros ou réglementés |

Vous choisissez par tenant, donc un déploiement peut avoir les deux.

```bash
cargo run -- create-tenant acme                                  # mode schéma, sur un registry Postgres
cargo run -- create-tenant globex --server main                  # mode base, créée sur un serveur enregistré
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

## Pools

`TenantPools` donne un pool par tenant. Ce qu'il fait :

- **Construit au premier usage.** La première requête pour un tenant résout
  son URL et se connecte. Plusieurs requêtes pour un tenant froid partagent
  une seule construction.
- **En cache et plafonné.** Jusqu'à 64 pools en mode base et 16 tenants en mode
  schéma, comptés à part. Au-delà, le tenant utilisé il y a le plus
  longtemps est évincé et se reconnecte à sa prochaine requête.
- **Deux par tenant sur Postgres.** Un pour les requêtes (`t.pool()`), un
  pour la connexion que garde un extracteur `Tenant` : une connexion gardée
  n'attend jamais les requêtes.
- **Reconstruit en cas de changement.** Un pool retient l'URL ou le schéma
  dont il est issu. Quand l'`Org` en nomme un autre, la requête suivante
  construit un nouveau pool.
- **Marqué.** Une connexion Postgres en mode base porte
  `application_name=rustango-tenant:<org id>`, pour qu'une purge puisse
  terminer ses sessions. Les pools en mode schéma ne sont pas marqués.

Par défaut : 16 connexions par pool en mode base ; par tenant en mode schéma 3 dans le
pool de requêtes et 1 dans le pool tenu, 16 tenants en cache ;
aucune connexion inactive gardée au chaud, délai d'inactivité 10 minutes,
durée de vie maximale 30 minutes, délai d'acquisition 30 secondes.

Les connexions se multiplient par tenant et par processus. Réglez-les avec
`Builder::tenant_pools` :

```rust
use rustango::tenancy::{TenantDb, TenantPoolsConfig};

fn sized<DB: TenantDb>(b: rustango::server::Builder<DB>) -> rustango::server::Builder<DB> {
    b.tenant_pools(TenantPoolsConfig::default()
        .with_max_cached_database_pools(200)
        .with_database_pool_max_connections(4))
}
```

Pour ouvrir d'avance le pool de chaque tenant actif en mode base, lancez
[`prewarm-pools`](manage.md#prewarm-pools), utilisez le bouton de la console
ou mettez `.with_prewarm_active_tenants(true)`.

Les constructions de pool à froid sont bornées : au plus 16 à la fois
(`max_concurrent_pool_builds`) et 600 par minute (`max_pool_builds_per_minute`) ;
au-delà une requête reçoit un 503 avec `Retry-After`. `0` lève une limite.

Le code tenancy générique prend `DB: TenantDb`, un trait scellé pour Postgres,
MySQL et SQLite (comme le fait `sized` plus haut). `DB::into_pool(p)` transforme un
`rustango::sql::DbPool<DB>` en `rustango::sql::Pool`. `pools.scoped_pool(&org)` renvoie le
pool d'un tenant, `pools.acquire(&org)` tient une de ses connexions et
`pools.ddl_pool(&org)` peut modifier ses tables ; les trois refusent un tenant en
maintenance. Un tenant en mode base sans `database_url` ouvre l'URL de
`TenantPools::url_template`, `{slug}` remplacé par son slug. `TenantPools::<DB>::with_registry(pool)`
prend un registre sur un autre backend que les tenants, comme des tenants SQLite listés dans Postgres.
Un pool de tenant ouvre un fichier SQLite et n'en crée jamais, même avec
`mode=rwc` dans l'URL ou le template : le provisionnement et les migrations du
tenant le créent. Un fichier absent (comme celui d'un tenant purgé) échoue avec
`TenancyError::DatabaseMissing`.

Un tenant en base dédiée dont le `backend_kind` n'est pas celui des pools est refusé avec `TenancyError::BackendMismatch` ; corrigez la ligne avec `repair-tenant --backend` ou routez le tenant vers un serveur adapté. Un pool qui ne peut pas se connecter échoue avec `PoolError::Connect`, qui porte un `ConnectDiagnosis` : il dit quoi changer et n'affiche jamais le mot de passe. Un fichier SQLite de tenant resté occupé ou verrouillé au-delà du délai d'acquisition reçoit ce diagnostic.

### Pools des tenants dans une tâche de fond

Une requête connaît son tenant. Une boucle que vous lancez vous-même ne le
connaît pas : elle n'a pas de requête, donc personne ne lui donne de pool.
`Cli::tenant_tasks` donne à votre code un `TenantPoolsHandle`. Pensez au
trousseau du gardien : un seul trousseau ouvre tous les appartements.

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

Le handle pointe vers les pools que le serveur utilise lui-même. Votre tâche
n'ouvre pas un second jeu de connexions, et les limites ci-dessus la comptent
aussi. Le cloner ne coûte presque rien.

| Appel | Ce que vous obtenez |
|---|---|
| `pools.for_each_tenant(f)` | Exécute `f` pour chaque tenant actif, un à la fois ; un échec n'arrête pas les autres. Lisez le rapport renvoyé |
| `pools.with_tenant(&org, f)` | Exécute `f` sur le pool d'un tenant |
| `pools.active_tenants()` | Les lignes `Org` des tenants actifs |
| `pools.typed::<DB>()` | Le `TenantPools<DB>` derrière, pour les appels qui le demandent, comme `TenantJobs::for_org` |

Bon à savoir :

- Votre fonction s'exécute après les migrations et avant que le serveur réponde.
  Lancez le travail avec `tokio::spawn` et revenez. Un `Err` arrête le démarrage.
- Elle s'exécute dans chaque processus `run-server` **et** chaque `run-workers`.
  Si un seul doit faire le travail, protégez-le par un verrou ([jobs](jobs.md)).
- `for_each_tenant` vous donne les pools des tenants. N'écrivez pas dans le
  registre depuis une tâche.
- Sans `Cli::tenancy()`, le serveur refuse de démarrer et le dit.
- Dans une commande à vous, `ctx.tenant_pools()` renvoie le même type de handle.
  Si vous construisez le serveur vous-même, prenez
  `TenantPoolsHandle::new(builder.pools().clone())` après le dernier réglage du
  builder : un `tenant_pools(..)` ultérieur crée de nouveaux pools.

## Migrations

Chaque fichier de migration cible le registre ou les tenants. Dans un projet tenancy, `dbmigrate make` écrit les deux
sortes dans des fichiers séparés. Voir [le moteur v2](migrations-v2.md).

| Commande | Ce qu'elle lance |
|---|---|
| `dbmigrate apply` | la chaîne du registre, puis celle de chaque tenant, inactifs compris (`--active-only` les laisse de côté) |
| `dbmigrate down` | demande `--registry`, `--tenant <slug>` ou `--all-tenants` ; les tenants sont annulés avant le registre |
| `dbmigrate status` / `dbmigrate check --drift` | le registre, puis chaque tenant |

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

Un projet moteur v1 (MariaDB, ou pas encore passé) utilise plutôt ceux-ci ; `makemigrations --scope` y choisit une
sorte. Voir [migrations](migrations.md).

| Commande | Ce qu'elle lance |
|---|---|
| `migrate` | les migrations du registry, puis celles des tenants sur chaque tenant actif |
| [`migrate-registry`](manage.md#migrate-registry) | les migrations du registry, sur le registry seulement |
| [`migrate-tenants`](manage.md#migrate-tenants) | les migrations de tenant, sur chaque tenant actif |

Chaque tenant a son propre registre de migrations, dans son schéma ou sa
base. Un tenant en échec n'arrête pas les autres ; la commande rend compte
de chaque tenant à la fin. En mode schéma, `public` est ajouté à la fin du
chemin pendant la migration du tenant, et les vérifications strictes du
chemin passent ensuite. Avec `[tenancy.schema_aliases]`, chaque
`TenantMigrationOutcome::databases` nomme ce que la migration de ce tenant
écrit : sa propre base (schéma), puis ses bases sœurs par tenant ; les bases
sœurs partagées sont en lecture seule et n'y figurent pas.

Un serveur tenancy moteur v2 migre le registre et chaque tenant au démarrage
(`[server] migrate_on_boot = false` le désactive). Un serveur moteur v1 ne
migre jamais au démarrage : lancez `migrate` comme étape de déploiement. La
console peut migrer un seul tenant ; `migrate-tenants` ne prend pas de slug.

### Lancer la flotte depuis le code

`rustango::tenancy::migrate_tenants(&pools, dir, MigrateOptions::new())` est l'unique point d'entrée de la flotte. Il migre le registry, puis chaque tenant, avec le moteur que le projet dans `dir` utilise (l'exécution de flotte du moteur v2, ou les passes registry et tenants du moteur v1). Les variantes `migrate_tenants_*` sont cachées ; utilisez celle-ci.

- Il renvoie un `TenantMigrationReport` : `registry` liste les migrations du registry appliquées, et `tenants` contient un `TenantMigrationOutcome` par tenant (`slug`, `applied`, `error`, `databases`).
- Un tenant qui échoue est signalé dans l'`error` de son résultat, pas renvoyé ; les autres continuent.
- Il renvoie `Err` pour la chaîne du registry, pour un refus avant toute écriture (moteur v2 : un bloqueur, ou un autre plan de flotte inachevé), pour un registry dont le nom correspond au motif `[tenancy.schema_aliases]`, et quand les orgs ne peuvent pas être lues.
- `MigrateOptions::new().registry_url(url)` donne l'URL du registry. Seuls les tenants en mode schéma en ont besoin : leurs pools de migration se connectent en tant que registry.
- `MigrateOptions::new().observer(&obs)` prend une `Fn(TenantMigrationEvent)` ou un `TenantMigrationObserver`. Le moteur v1 diffuse chaque événement ; le moteur v2 rapporte le plan et le résultat de chaque tenant à la fin de l'exécution de flotte. L'observateur ne doit pas bloquer.

### Faire quelque chose après la migration d'un tenant

Un nouveau tenant a souvent besoin de quelques lignes pour démarrer : une offre
gratuite, un rôle par défaut, une page d'accueil. `Cli::on_tenant_migrated` exécute
votre fonction sur un tenant une fois ses migrations appliquées. D'abord les murs,
ensuite les meubles.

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

`tenant.pool()` est le pool du tenant, `tenant.org()` sa ligne dans le registre, et
`tenant.applied()` les noms des migrations appliquées par cette exécution.

Le hook fonctionne pour les tenants en schéma et en base, avec les moteurs v1 et v2.

| Ce qui se passe | Le hook s'exécute-t-il ? |
|---|---|
| Un tenant est créé (commande, console, webhook) | Oui, avant que le tenant soit actif |
| `dbmigrate apply`, `migrate`, `migrate-tenants`, l'exécution au démarrage | Oui, pour chaque tenant |
| La même commande encore, sans rien à migrer | **Oui, à nouveau.** `applied()` est vide |
| Une exécution après l'échec du hook | Oui, à nouveau |
| Les migrations du tenant ont échoué | Non |
| `dbmigrate apply --phase expand` | Non, la prochaine exécution complète le fait |
| Un retour en arrière (`down`, `downgrade`) | Non |

Écrivez-le donc pour qu'une seconde exécution ne change rien : regardez d'abord,
ajoutez ensuite, comme ci-dessus. Ne sautez pas le travail quand `applied()` est
vide. Après l'échec d'un hook, il est vide aussi.

**En cas d'échec.** Une erreur ou un panic compte comme l'échec de ce tenant. La
commande nomme le tenant et se termine en erreur, les autres continuent. Les
migrations du tenant restent appliquées. Avec le moteur v2, le tenant répond 503
jusqu'à ce qu'une exécution suivante réussisse, comme après une migration en échec ;
un nouveau tenant reste inactif.

```text
tenant `acme`: 3 migration(s) were applied, but the on_tenant_migrated hook failed: no plan table
```

Dans le code, l'erreur est `TenancyError::MigratedHook`.

Bon à savoir :

- Gardez-le court. La migration l'attend, un tenant après l'autre (ou `--parallel`
  à la fois). Pour un travail long, mettez un job en file.
- N'y lancez pas de migration : l'exécution tient le verrou et s'attendrait
  elle-même.
- Avec un hook, chaque exécution du moteur v2 ouvre tous les tenants, même ceux qui
  n'ont rien à migrer.
- Appelez-le plusieurs fois pour ajouter des hooks ; ils s'exécutent dans cet ordre,
  et le premier échec arrête les suivants pour ce tenant.
- Sans `Cli`, prenez `Builder::on_tenant_migrated` ou `TenantPools::on_tenant_migrated`.
- Une application à une seule base a `Cli::seed` pour cela ; `on_tenant_migrated`
  sans `Cli::tenancy()` est refusé.

### Bases sœurs par tenant

Un modèle avec `#[rustango(schema = "data_warehouse")]` peut vivre dans une base
à côté de celle de chaque tenant, nommée par tenant par
`[tenancy.schema_aliases]` :

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"                       # ou "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"           # par tenant : utilise chaque capture
reference = "shared_reference"           # partagé : aucune capture
```

La base de tenant `app_0123456789ab_web` lit `app_0123456789ab_dw`. Les clés
sont dans [alias de schéma](schema-aliases.md#noms-par-tenant-avec-tenancyschema_aliases). Toute
requête passant par un pool, une transaction ou une connexion de tenant utilise
les noms de ce tenant ; de même `with_tenant`, `for_each_tenant`, les jobs et le
scheduler, et les handlers à qui l'extracteur `Tenant` donne une connexion nue
(le serveur ouvre un slot par requête pour eux). Le registry reçoit les noms
`no_tenant`. MySQL utilise des bases sœurs, Postgres des schémas ; SQLite n'est
pas pris en charge.

- **Les sœurs par tenant** (un template avec capture) contiennent des modèles
  gérés ou non. Les migrations les créent avec leurs tables (voir
  [migrations](migrations.md) et
  [moteur v2](migrations-v2.md#tables-dans-une-autre-base-de-données)) ; une
  purge les supprime (voir [bases de tenant](tenant-databases.md)).
- **Les sœurs partagées** (un nom sans capture) sont une seule base pour tous
  les tenants : chaque tenant voit donc les mêmes lignes. Elles ne contiennent
  que des modèles non gérés (`managed = false`) : rien ne les migre, crée ou
  supprime, et le moteur v2 refuse une FK vers elles.
- **Revendications.** La table de registry `rustango_tenant_siblings`
  enregistre quel tenant possède chaque nom (sa propre base aussi) sur chaque
  serveur, un propriétaire par nom grâce à un index unique ; sur MySQL, un propriétaire par nom quelle que soit l'écriture du serveur (`localhost`, `127.0.0.1`). La purge, les droits
  et la vérification de la règle s'appuient sur ces revendications, jamais sur
  ce que la règle donne aujourd'hui. Un nouveau tenant dont le nom propre est rendu par la règle d'un autre tenant est refusé, même avant que celui-ci l'ait réclamé. Les revendications d'un tenant sont faites
  par sa première exécution de migration, ou par la première exécution de flotte
  pour tous les tenants. Les noms de sœurs sont des minuscules, des chiffres et
  `_`.
- **Droits sur Postgres.** Le rôle d'un tenant reçoit `USAGE` sur chacun de ses
  schémas sœurs par tenant, des droits de lignes (`SELECT`, `INSERT`, `UPDATE`,
  `DELETE`) sur leurs tables et séquences, et des privilèges par défaut pour les
  tables créées ensuite. Un schéma partagé reçoit seulement `USAGE` et
  `SELECT`. Les migrations les rafraîchissent avec les autres droits du rôle.
  Les droits MySQL sont dans [bases de tenant](tenant-databases.md#notes-mysql).
- **Changer la règle** pour des tenants existants n'est pas pris en charge :
  l'opérateur ne doit pas le faire. La vérification des revendications refuse
  une exécution dont les noms diffèrent des noms revendiqués. Aucune commande
  n'accepte de nouveaux noms.

## Identifiants et caches liés à l'id de l'org

Un slug peut revenir. Purgez `acme`, puis créez un nouvel `acme` : il a une
nouvelle ligne, donc un nouvel `id`. rustango lie l'état d'un tenant à un
`TenantSlug`, c'est-à-dire l'id de l'org **plus** le slug. Le nouvel `acme`
ne reçoit donc rien de l'état de l'ancien.

[![TenantSlug contient l'id de l'org et le slug, espace de noms #org:7:acme ; il lie le cookie de session du tenant, le jeton de passage d'impersonation, les claims JWT, les clés HMAC et d'agents MCP, les caches à portée et de page, les clés d'idempotence, les verrous et les liens de réinitialisation ; après une purge, un nouvel acme reçoit l'id 8, donc l'ancien cookie et l'ancien JWT sont refusés et les anciennes entrées de cache ne servent jamais](../img/tenancy-identity.png)](../img/tenancy-identity.png)

Ce qui le porte :

- le cookie de session du tenant et le jeton de passage d'impersonation ;
- les JWT : les claims `tenant` et `org_id` doivent tous deux correspondre ;
- les clés de signature HMAC et les clés d'agents MCP liées à un tenant ;
- `CacheScope::for_tenant`, le cache de page, les clés d'idempotence et
  `CacheScope::locks`, tous avec la clé `#org:<id>:<slug>` ;
- les liens de réinitialisation de mot de passe et de vérification.

Les clés d'API et les utilisateurs du tenant vivent dans son propre
stockage, qu'une purge supprime. Une `Org` sans id (non lue depuis le
registry) n'a pas de `TenantSlug`, et l'authentification la refuse.

```rust
use rustango::cache::{BoxedCache, CacheScope};
use rustango::tenancy::extractors::TenantScope;
use rustango::core::tenant::TenantSlug;

fn tenant_cache(cache: BoxedCache, t: &TenantScope) -> Option<BoxedCache> {
    // `None` seulement pour une Org qui n'a pas été lue depuis le registry.
    let tenant = TenantSlug::of(&t.org)?;
    Some(CacheScope::for_tenant(cache, &tenant).app())
}
```

Plus de détails dans [la mise en cache en multi-tenancy](caching.md#la-mise-en-cache-en-multi-tenancy).

## Cycle de vie

| Étape | Console | CLI |
|---|---|---|
| Créer | **Organizations → New tenant** | `create-tenant <slug>` |
| Modifier routage, URL, image de marque | **Organizations → Edit** | `edit-tenant <slug>` |
| Suspendre (garde les données) | **Deactivate** sur la page du tenant | `drop-tenant <slug>` ou `edit-tenant <slug> --deactivate` |
| Réactiver | la page d'édition du tenant | `edit-tenant <slug> --activate` |
| Purger (sans retour) | **Purge** | `purge-tenant <slug>`, plus `--purge-database` en mode base |

Un tenant suspendu n'est pas résolu, donc ses hôtes n'ont pas de tenant. Son
slug reste pris jusqu'à une purge. Une purge supprime le schéma ou la base,
puis la ligne `Org`. Sur un serveur enregistré, elle supprime aussi le login
du tenant ; voir [purger un tenant](tenant-databases.md#6-purger-un-tenant).

Détails : [la console opérateur](operator-console.md) et
[les commandes de tenancy](manage.md#commandes-de-tenancy).

### Une ligne illisible

Si le `storage_mode` ou le `backend_kind` stocké d'un tenant n'est pas une valeur
connue de cette version (une faute écrite à la main, par exemple `Schema`), ce
tenant échoue à la résolution avec une erreur claire. Les autres tenants
continuent, et une mauvaise ligne n'ouvre jamais le disjoncteur du registre. Les
balayages (migrer tous les tenants, pré-chauffage, la liste des tenants dans la
console et la CLI, la boucle de tâches par tenant) sautent la ligne et la signalent.

```bash
cargo run -- check-tenants                                # liste les lignes illisibles (échec) et les anciennes graphies
cargo run -- repair-tenant acme --storage-mode schema     # réécrit la mauvaise valeur
cargo run -- repair-tenant globex                         # réécrit une ancienne graphie comme `pg`
```

`repair-tenant` lit la ligne en texte brut et ne corrige qu'une valeur illisible
ou une ancienne graphie ; il ne déplace jamais un tenant vers un autre mode.
