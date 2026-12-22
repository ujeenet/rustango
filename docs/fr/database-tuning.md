# Réglage de la base de données

Chaque connexion à la base de données que fait votre application vient
d'un **pool** : un ensemble de connexions maintenues ouvertes et
distribuées aux requêtes. Les valeurs par défaut du pool sont choisies
par le driver, pas par votre charge, et elles sont mauvaises pour la
plupart des déploiements en production sur au moins un point.

Cette page explique ce que fait chaque paramètre, ce qui casse quand on
n'y touche pas, et où le régler. Pour la vue d'ensemble (allocateur, threads
workers, middleware, mesure), voir
[Rendre Rustango rapide sur axum](speed-tuning.md).

## Où se trouve la base de données

Avant que le pool puisse ouvrir quoi que ce soit, l'application a besoin d'une
adresse. Donnez-la en parties, en variables d'environnement ou dans `[database]` :

| Variable | Clé dans `[database]` | Ce que c'est |
|---|---|---|
| `DB_DRIVER` | `driver` | `postgres` (par défaut), `mysql` (MariaDB aussi) ou `sqlite` |
| `DB_HOST` | `host` | Le nom ou l'adresse IP du serveur. Une valeur qui commence par `/` est un socket : un dossier pour PostgreSQL, un fichier pour MySQL |
| `DB_PORT` | `port` | Non définie : 5432 pour PostgreSQL, 3306 pour MySQL |
| `DB_USER` | `user` | L'identifiant |
| `DB_PASSWORD` | `password` | Écrit tel quel, avec `@` et `/` aussi : rien à échapper |
| `DB_PASSWORD_FILE` | `password_file` | Un fichier qui contient le mot de passe, comme les secrets Docker et Kubernetes. Définissez celui-ci ou le mot de passe, pas les deux |
| `DB_NAME` | `name` | La base de données. Pour SQLite, le chemin du fichier |
| `DB_PARAMS` | `params` | Des options en plus, comme `sslmode=require` |

Ou donnez-la en une seule ligne : `DATABASE_URL`, ou `url` dans `[database]`.
Sous cette forme, vous devez échapper vous-même les caractères spéciaux du mot
de passe.

**Laquelle est utilisée ?** Rustango regarde à trois endroits et prend le premier
qui a une adresse :

1. `DB_*` et `DATABASE_URL`
2. `RUSTANGO__DATABASE__HOST`, `RUSTANGO__DATABASE__URL` et les autres
3. `[database]` dans les fichiers de settings. Le palier prod refuse une adresse
   ici, et à côté de `RUSTANGO__DATABASE__*` il ne prend que le `driver` du fichier

Si un endroit a à la fois les parties et une URL, les parties gagnent quand elles
sont **complètes** :

| L'URL est pour | Complètes veut dire |
|---|---|
| PostgreSQL | `DB_HOST`, `DB_USER` et `DB_NAME` |
| MySQL ou SQLite | les trois mêmes et `DB_DRIVER` |
| n'importe laquelle, et vous voulez SQLite | `DB_DRIVER=sqlite` et `DB_NAME` |

Les parties doivent aussi couvrir ce que l'URL contient :

- un mot de passe dans l'URL : définissez aussi `DB_PASSWORD` ou `DB_PASSWORD_FILE` ;
- une URL qui exige TLS (`sslmode=require` ou plus strict, ou un certificat) :
  mettez aussi l'option TLS dans `DB_PARAMS`.

S'il manque une partie, l'URL reste utilisée, et l'avertissement nomme la partie.
Un `DB_HOST` oublié ne peut donc pas envoyer votre application, ni vos migrations,
vers une autre base. Dans les deux cas, le log contient un avertissement qui nomme
l'adresse utilisée, sans le mot de passe, et `check --deploy` le montre aussi.
`cargo run -- db:info` vous dit à quoi vous êtes connecté.

Sans aucune URL, `DB_USER` et `DB_NAME` suffisent, et l'hôte est `localhost`.

**Et le fichier `.env` ?** `rustango::env::load_dotenv()` le lit au démarrage. Ce
que vous définissez dans le shell, ou dans le conteneur, l'emporte sur le fichier :

| dans le shell | dans `.env` | utilisé |
|---|---|---|
| `DATABASE_URL` | les parties | `DATABASE_URL` |
| toutes les parties | `DATABASE_URL` | les parties |
| `DB_NAME=other` | toutes les parties | les parties, avec le nom `other` |
| `DB_PASSWORD` | les autres parties | toutes ensemble |

Ainsi, `DATABASE_URL=… cargo run -- migrate` modifie la base que vous nommez, quoi
que dise le fichier `.env`.

> **Vous chargez `.env` avec une autre crate ?** Alors Rustango ne peut pas voir
> quelles valeurs viennent du fichier, et les traite toutes comme définies dans le
> shell. Les parties du fichier l'emportent alors sur une `DATABASE_URL` que vous
> tapez.

## Pourquoi régler quoi que ce soit

Quatre pannes, chacune causée par une valeur par défaut différente :

**Votre dixième requête simultanée attend.** Le pool par défaut du driver
garde **10** connexions. La onzième requête n'échoue pas — elle *fait la
queue*, et votre latence p99 monte pendant que le CPU ne fait rien. Rien
dans les logs ne dit « pool épuisé » ; vous voyez des requêtes lentes.

**Une base de données injoignable met à terre le serveur entier.**
Lorsqu'une connexion ne peut pas être obtenue, l'appelant attend. La
valeur par défaut du driver est de 30 secondes, un chiffre d'outil de
traitement par lots : sur le chemin d'une requête, cela veut dire qu'un
worker est bloqué une demi-minute par requête, donc la panne d'*une* base
sature tous les workers et emporte des surfaces qui n'y touchent jamais.
C'est pourquoi rustango met **5 secondes** par défaut.

**Les connexions meurent en silence et la requête suivante paie.** Un
répartiteur de charge, un pare-feu ou le propre
`idle_in_transaction_session_timeout` de PostgreSQL ferme une connexion
restée inactive. Votre pool ne le sait pas. La requête suivante qui
l'emprunte reçoit un *broken pipe* — par intermittence, à faible trafic,
c'est-à-dire le type de bug le plus difficile à reproduire.

**Un basculement ou une rotation d'identifiants ne prend pas effet.** Les
connexions d'un pool sont durables par conception. Après un basculement,
ou après une rotation de mot de passe, un pool peut continuer à utiliser
des connexions ouvertes vers l'ancien serveur ou avec les anciens
identifiants jusqu'à ce que quelque chose les ferme.

## Où le régler

Trois endroits. **Le plus haut l'emporte**, pour qu'une surcharge
d'urgence au déploiement n'exige jamais un *push* de configuration ni un
redémarrage de votre chaîne de configuration.

| | où | à quoi ça sert |
|---|---|---|
| 1 | variables d'environnement | surcharges par déploiement, gestionnaires de secrets, réglage d'urgence |
| 2 | `[database]` dans votre palier de settings | les valeurs avec lesquelles votre projet tourne normalement, versionnées |
| 3 | valeurs par défaut du framework | ce que vous obtenez si vous ne réglez rien |

### Dans un palier de settings

Les settings vivent dans `config/*_settings.toml`, un fichier par
environnement. Mettez les valeurs dans le palier auquel elles
appartiennent — celles de développement dans `dev_settings.toml`, celles
de production dans `prod_settings.toml` :

```toml
[database]
pool_max_size             = 50
pool_min_size             = 5
pool_acquire_timeout_secs = 5
pool_idle_timeout_secs    = 600
pool_max_lifetime_secs    = 1800
```

### En variables d'environnement

Chaque paramètre a une surcharge par environnement, qui prime sur le
TOML :

```bash
RUSTANGO_DB_MAX_CONNECTIONS=50
RUSTANGO_DB_MIN_CONNECTIONS=5
RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS=5
RUSTANGO_DB_IDLE_TIMEOUT_SECS=600
RUSTANGO_DB_MAX_LIFETIME_SECS=1800
```

Une valeur qui n'est pas un entier positif est **ignorée avec un
avertissement** plutôt qu'obéie : une faute de frappe ne doit ni mettre
silencieusement une borne à zéro, ni faire échouer un démarrage.

### Une règle d'ordre

Les settings sont appliqués aux pools par `Cli::with_settings(...)`.
Appelez-le **avant** que quoi que ce soit n'ouvre une connexion. Un pool
construit plus tôt tourne avec les valeurs de l'environnement, et le
framework journalise un avertissement indiquant combien de pools sont
concernés, plutôt que de vous laisser le découvrir sous charge.

## Les paramètres

| setting | variable d'environnement | par défaut | effet |
|---|---|---|---|
| `pool_max_size` | `RUSTANGO_DB_MAX_CONNECTIONS` | 10 (driver) | Nombre maximal de connexions ouvertes. Les requêtes en trop font la queue. |
| `pool_min_size` | `RUSTANGO_DB_MIN_CONNECTIONS` | 0 (driver) | Connexions maintenues ouvertes même au repos. |
| `pool_acquire_timeout_secs` | `RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS` | 5 | Combien de temps un appelant attend une connexion avant d'échouer. |
| `pool_idle_timeout_secs` | `RUSTANGO_DB_IDLE_TIMEOUT_SECS` | 10 min (driver) | Ferme les connexions inactives depuis cette durée. |
| `pool_max_lifetime_secs` | `RUSTANGO_DB_MAX_LIFETIME_SECS` | 30 min (driver) | Ferme les connexions de cet âge, utilisées ou non. |
| `pool_test_before_acquire` | `RUSTANGO_DB_TEST_BEFORE_ACQUIRE` | `false` | Ping chaque connexion avant de la remettre. Désactivé, seules les connexions inactives depuis plus de `RUSTANGO_DB_IDLE_PING_SECS` sont pingées. |
| `pool_idle_ping_secs` | `RUSTANGO_DB_IDLE_PING_SECS` | 30 | Ping désactivé, ping une connexion inactive depuis au moins cette durée avant de la remettre. |
| `sqlite_synchronous` | `RUSTANGO_DB_SQLITE_SYNCHRONOUS` | `normal` sous WAL | SQLite seulement : `off`, `normal`, `full` ou `extra`. Voir plus bas. |
| `sqlite_memory_stats` | `RUSTANGO_DB_SQLITE_MEMORY_STATS` | `false` | SQLite seulement : garder les statistiques mémoire de SQLite. Voir plus bas. |
| `sqlite_checkpoint_ms` | `RUSTANGO_DB_SQLITE_CHECKPOINT_MS` | 1000 | SQLite seulement : fréquence du checkpoint WAL d'un pool sur fichier ; `0` le désactive. Voir plus bas. |

Le pool est celui de rustango (`rustango::sql::DbPool`), au-dessus des drivers
de sqlx. Une connexion y revient sans ping ; voir [Les types de pool](#les-types-de-pool).

Ne pas régler un paramètre n'est pas la même chose que le mettre à zéro.
Non réglé signifie *la valeur par défaut du driver s'applique* — le
comportement que vous aviez avant que le paramètre existe.

### `pool_max_size`

Le plafond du travail simultané sur la base. Augmentez-le quand les
requêtes font la queue pour une connexion ; le symptôme est une latence
qui croît avec le trafic alors que la base elle-même n'est pas chargée.

**C'est un plafond, pas une cible** — le pool ouvre des connexions à la
demande et seulement jusqu'à ce nombre.

La contrainte importante est de l'*autre* côté : votre serveur de base de
données a sa propre limite de connexions (le `max_connections` de
PostgreSQL, typiquement 100). La somme de tous les pools sur toutes les
répliques doit rester en dessous, sinon les nouvelles connexions sont
refusées. Dix pods avec `pool_max_size = 50`, cela fait 500 connexions
contre un serveur qui en autorise 100.

### `pool_min_size`

Des connexions maintenues ouvertes même quand personne ne s'en sert.
L'enjeu est la latence : à `0`, la première requête après une période
calme paie l'aller-retour complet TCP, TLS et authentification avant la
moindre requête SQL.

Dimensionnez-le sur votre charge de fond, pas sur votre pic. Les
connexions maintenues coûtent aussi des ressources côté serveur.

### `pool_acquire_timeout_secs`

Combien de temps un appelant attend une connexion avant d'abandonner —
ce qui couvre **à la fois** l'ouverture d'une nouvelle connexion **et**
l'attente d'une connexion libre.

C'est ce paramètre qui décide du comportement de votre application quand
la base est injoignable. Trop élevé, et les workers se bloquent sur une
base qui ne répondra jamais ; trop bas, et un pic de trafic légitime — où
faire la queue est un travail réel et productif — se transforme en
erreurs.

Les 5 secondes par défaut sont délibérément plus serrées que les 30 du
driver. Augmentez-les si vous avez des requêtes longues et un pool
saturé mais sain ; baissez-les si vous préférez rejeter la charge vite.

### `pool_idle_timeout_secs`

Ferme les connexions restées inutilisées. Réglez-le **en dessous** du
plus court délai d'inactivité présent sur le chemin entre votre
application et la base : un répartiteur de charge, un proxy, la table de
connexions d'un pare-feu, ou les délais du serveur lui-même. Si autre
chose ferme la connexion en premier, votre pool distribue une connexion
morte.

10 minutes est un point de départ courant.

### `pool_max_lifetime_secs`

Ferme les connexions au-delà d'un âge fixe, saines ou non. C'est le
paramètre qui fait que les basculements et les rotations d'identifiants
prennent réellement effet : sans lui, un pool peut continuer à parler au
serveur auquel il s'est connecté au démarrage.

30 minutes est un point de départ courant. Moins si vous obtenez des
identifiants à durée de vie courte depuis un gestionnaire de secrets.

## Les backends diffèrent

**SQLite n'est pas un serveur**, et dimensionner le pool n'y veut pas
dire la même chose. SQLite sérialise les écrivains globalement — un seul
à la fois, quelle que soit la taille du pool — donc augmenter
`pool_max_size` ajoute de la concurrence en lecture mais jamais en
écriture. Une base en mémoire est une seule base partagée par toutes les
connexions du pool : `sqlite::memory:` et `?mode=memory` activent tous
deux le cache partagé. Seul `cache=private` donne à chaque connexion sa
propre base vide.

**Sous WAL, les commits SQLite utilisent `synchronous = NORMAL`** sauf si
vous définissez `sqlite_synchronous`. Un commit évite alors son `fsync`, et
les écritures sont bien plus rapides. Un plantage de l'application ne perd
rien. Une coupure de courant ou un plantage du système peut perdre les
derniers commits, sans corrompre le fichier. Choisissez `full` si chaque
écriture confirmée doit survivre à une coupure de courant.

**Les statistiques mémoire de SQLite sont désactivées.** Activées, chaque
allocation de SQLite prend un verrou partagé par tout le processus, et un
endpoint de liste chargé passe l'essentiel de son temps à l'attendre.
rustango les désactive au démarrage, dans `configure_pools` (qu'appelle
`Cli::with_settings`), sauf si un pool SQLite a déjà été ouvert. Mettez
`sqlite_memory_stats = true` si vous lisez `sqlite3_memory_used`. Une
application qui ouvre SQLite elle-même avant, ou qui n'appelle jamais
`configure_pools`, peut compiler SQLite avec
`LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0`. Une application sans `Cli`, comme
[une application actix-web](actix-web.md#étape-3--dabord-les-réglages-du-pool),
appelle `configure_pools` elle-même avant son premier `Pool::connect`.

**SQLite ne lit `"x"` que comme un nom.** Par défaut, SQLite prend un nom
entre guillemets doubles qui n'est pas une colonne pour la chaîne `'x'` :
une requête sur une colonne supprimée renverrait son nom comme valeur. Dès
qu'un pool SQLite de rustango est construit, rustango désactive cela sur
chaque connexion SQLite du processus : une telle requête échoue avec
`no such column`. En SQL brut, mettez les chaînes entre apostrophes.

**Un pool SQLite sur fichier fait des checkpoints de son WAL.** Sous des
écritures continues, le checkpoint de SQLite ne trouve jamais de moment
pour réinitialiser le WAL, et le fichier grossit sans limite. Chaque
seconde, tant que le WAL dépasse 4 Mo, le pool le copie dans la base sans
prendre le verrou d'écriture. Au-delà de 64 Mo (le `journal_size_limit`
qu'il fixe), il tronque le WAL : cela retient les écritures au plus 100 ms,
et une troncature bloquée est retentée au tour suivant. Cela coûte une
connexion et un thread par pool tant qu'il y a des écritures ; la connexion
se ferme après 30 tours inactifs. Les pools de tenants sur SQLite font de
même, et utilisent WAL et `synchronous` comme le pool du registre.

**PostgreSQL et MySQL** imposent tous deux une limite de connexions côté
serveur. Dimensionnez vos pools dans ce budget, toutes répliques
confondues, et rappelez-vous que les *poolers* comme PgBouncer changent
le calcul.
PgBouncer garde un pool serveur par utilisateur, et les tenants en mode schéma se connectent avec leurs propres rôles : plafonnez donc le total avec `max_db_connections`, pas seulement avec `default_pool_size`.

**Nommer le backend.** `[database] backend` accepte `"postgres"`, `"mysql"` ou `"sqlite"`. Vous en avez rarement besoin : sans lui, le backend est lu dans le schéma de l'URL. C'est une promesse, pas un interrupteur. L'URL décide toujours à quoi l'app se connecte, et `check --deploy` signale un `backend` qui la contredit. Il avertit aussi quand `backend` n'est pas `postgres` et que la feature `tenancy` est active, car les locataires en mode schéma exigent Postgres.

```toml
[database]
backend = "postgres"
```

## Les types de pool

`rustango::sql::Pool`, la poignée que prend chaque appel de l'ORM, contient le
pool propre à rustango au-dessus des drivers de sqlx. Vous n'avez besoin du pool
typé que pour appeler sqlx vous-même, tenir une connexion brute ou construire un
pool à la main.

| Type | Ce que c'est |
|---|---|
| `DbPool<DB>` | Le pool. Le cloner est bon marché et le partage. `&DbPool` exécute des requêtes sqlx. |
| `PgPool` / `MySqlPool` / `SqlitePool` | `DbPool` pour un backend (feature `postgres` / `mysql` / `sqlite`). |
| `DbPoolOptions<DB>` (`PgPoolOptions`, …) | Le builder. Mêmes noms de méthodes que `PoolOptions` de sqlx. |
| `DbConn<DB>` | Une connexion empruntée. Se déréférence vers la connexion du driver (`sqlx::PgConnection`, …) et revient au pool au drop. |
| `DbTx<'_, DB>` | Une transaction sur une connexion : `commit()` ou `rollback()`. Se déréférence vers la connexion du driver. |

`Pool::connect(url)` et `Pool::connect_from_env()` construisent le pool avec les
réglages `[database]` ci-dessus. Pour en construire un vous-même, utilisez les
options et transformez le résultat en `Pool` avec `From` :

```rust
use std::time::Duration;
use rustango::sql::{Pool, SqlitePool, SqlitePoolOptions};

let typed: SqlitePool = SqlitePoolOptions::new()
    .max_connections(4)
    .acquire_timeout(Duration::from_secs(5))
    // Lancé sur chaque nouvelle connexion. Une erreur la jette et réessaie.
    .after_connect(|conn| Box::pin(async move {
        sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
        Ok(())
    }))
    .connect("sqlite::memory:")
    .await?;

// `&typed` est un exécuteur sqlx.
let (one,): (i64,) = sqlx::query_as("SELECT 1").fetch_one(&typed).await?;

// Une connexion pour plusieurs requêtes. Passez `&mut conn`, pas `&mut *conn`.
let mut conn = typed.acquire().await?;
sqlx::query("CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)").execute(&mut conn).await?;
drop(conn);

// Une transaction : ses requêtes passent par `&mut *tx`.
let mut tx = typed.begin().await?;
sqlx::query("INSERT INTO note (body) VALUES ('hi')").execute(&mut *tx).await?;
tx.commit().await?;

// L'ORM prend le `Pool` ; `as_sqlite()` réemprunte le pool typé.
let pool = Pool::from(typed);
assert!(pool.as_sqlite().is_some());
```

Un pool construit ainsi ne reçoit que ce que dit son URL. `Pool::connect` et les
variantes typées `Pool::connect_postgres` / `connect_mysql` / `connect_sqlite`
appliquent aussi les réglages `[database]` et, sur SQLite, activent les clés
étrangères, un busy timeout de 5 s, le WAL pour un fichier et le réglage
`synchronous`. Utilisez-les sauf si vous avez besoin d'un hook ou d'une taille à vous.

**Options et leurs valeurs par défaut.** `DbPoolOptions::new()` part de celles-ci.
`Pool::connect` passe le timeout d'acquisition à 5 s et applique les réglages
`[database]` par-dessus.

| Méthode | Défaut | Ce qu'elle fait |
|---|---|---|
| `max_connections(n)` | 10 | Nombre maximal de connexions ouvertes. `0` est lu comme 1. |
| `min_connections(n)` | 0 | Connexions gardées ouvertes au repos. Plafonné à `max_connections`. |
| `acquire_timeout(d)` | 30 s | Durée d'attente d'un emprunt, file et connexion comprises. |
| `idle_timeout(d)` | 10 min | Ferme une connexion inactive depuis ce temps. `None` la garde. |
| `max_lifetime(d)` | 30 min | Ferme une connexion de cet âge. `None` la garde. |
| `test_before_acquire(on)` | `false` | Ping chaque connexion avant un emprunt. |
| `idle_ping_after(d)` | 30 s | Sans le test, ne ping qu'une connexion inactive depuis ce temps. |
| `after_connect(f)` | aucun | Lance `f(&mut conn)` sur chaque nouvelle connexion. |

`connect(url)` ouvre `min_connections` (au moins une), donc une mauvaise adresse
échoue là. `connect_lazy(url)` se connecte au premier usage. Sur le pool,
`size()`, `num_idle()`, `options()`, `connect_options()`,
`set_connect_options(..)` (les nouvelles connexions prennent de nouveaux
identifiants), `try_acquire()` et `close()` font ce que dit leur nom.

**Rendre une connexion.** Une connexion revient sans ping, ce qui divise par deux
les allers-retours d'une requête courte. Elle est fermée au lieu d'être réutilisée quand :

- sa requête a été annulée pendant que le driver attendait le serveur ;
- une `DbTx` a été droppée pendant son `commit` ou son `rollback` ;
- vous avez appelé `conn.close_on_drop()`. Appelez-le après un `BEGIN` brut, ou
  après avoir changé un état de session (`SET ...`) que l'appelant suivant ne
  doit pas voir.

Une laissée entre deux lignes d'un résultat, ou utilisée via un simple
`&mut *conn`, reçoit d'abord un ping, qui la vide. Une `DbTx` droppée sans
`commit` ni `rollback` est annulée par ce ping et la connexion est gardée : une
base SQLite en mémoire ou attachée dessus survit ; un rollback qui échoue la
ferme. `conn.detach()` retire la
connexion du driver du pool pour de bon.

**Erreurs.** `acquire` et `begin` renvoient `sqlx::Error` : `PoolTimedOut` après
le timeout d'acquisition, `PoolClosed` après `close()`, ou l'erreur de connexion
du driver. `Pool::connect` renvoie `PoolError` : `UnsupportedScheme`,
`FeatureNotEnabled` (le backend de l'URL n'est pas compilé) ou `Connect` (avec
une `ConnectDiagnosis`).

**Ce qui change par rapport au pool de sqlx.** `after_connect` prend un seul
argument (`|conn|`). Il n'y a ni `before_acquire` ni `after_release` : utilisez
`test_before_acquire` ou `idle_ping_after`. `sqlx::Acquire` n'est pas
implémenté : appelez `pool.acquire()` ou `conn.begin()`. `From<sqlx::PgPool> for
Pool` n'existe plus. Voir [UPGRADING](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md).

**Backends.**

- PostgreSQL : `sqlx::postgres::PgListener` a besoin d'un pool sqlx. Construisez
  pour lui un pool `sqlx::postgres::PgPoolOptions` d'une connexion à partir de `pg.connect_options()`.
- MySQL : rien ne diffère.
- SQLite : un pool en mémoire garde une connexion de plus ouverte, pour que la
  base survive aux connexions que vous droppez. Un pool sur fichier lance le
  checkpoint WAL décrit plus haut.

**Tenancy.** Les pools de tenant sont aussi des `DbPool`, construits depuis
`TenantPoolsConfig`, pas depuis `[database]`. `TenantDb::into_pool` transforme un
`DbPool<DB>` en `Pool`. Si vous changez vous-même un état de session sur une
connexion de tenant brute, appelez `close_on_drop()` pour qu'un emprunt suivant n'en hérite pas.

## Les options de connexion sont autre chose

Les paramètres ci-dessus concernent le *pool*. Les options d'une
*connexion* individuelle — TLS, délais de connexion, le nom
d'application que voit le serveur — voyagent dans l'URL de connexion :

```
postgres://user:pw@host:5432/db?sslmode=require&connect_timeout=10&application_name=myapp
mysql://user:pw@host:3306/db?ssl-mode=REQUIRED
sqlite://./dev.db?mode=rwc
```

Elles sont transmises telles quelles au driver : tout ce qu'accepte son
analyseur d'URL fonctionne.

**Les connexions MySQL en `caching_sha2_password` (le défaut de MySQL 8) exigent TLS** : Rustango compile le driver sans échange de clés RSA, donc avec `ssl-mode=DISABLED` une connexion que le serveur n'a pas en cache (après un redémarrage ou un changement de mot de passe) est refusée. Gardez le défaut `PREFERRED`, ou `REQUIRED`. Les pools MySQL fixent la collation de connexion à `utf8mb4_unicode_ci` ; ajoutez `collation=…` à l'URL pour en choisir une autre.

## Pools de tenants

Dans une application multi-tenant, chaque tenant en mode base de données
a son propre pool, et ceux-ci se configurent séparément via
`TenantPoolsConfig` — voir [Réglage des pools de tenants](manage.md) dans
le guide `manage`. Leurs valeurs par défaut diffèrent de celles du pool
principal ; en particulier le délai d'acquisition des tenants est plus
généreux (30 secondes), ce qui mérite un examen si vous exploitez de nombreux tenants
sur des bases pouvant devenir injoignables indépendamment.
