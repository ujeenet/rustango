# Rendre Rustango rapide sur axum

D'abord la bonne nouvelle : une application Rustango est rapide dès le départ.
Vous n'avez rien à régler pour servir des dizaines de milliers de requêtes par
seconde.

Cette page est pour le jour où vous voulez plus. Elle montre les quelques
réglages qui comptent vraiment, ce que chacun apporte, et comment le mesurer
vous-même. Petit spoiler : la plupart du temps, la limite est la base de
données, pas votre code Rust.

> **Un terme est nouveau ?** *pool*, *middleware*, *couche* — voir le
> [glossaire](glossary.md). Les chiffres à côté d'autres frameworks sont dans
> [Benchmarks](benchmarks.md).

## Table des matières

- [Mesurer d'abord](#mesurer-dabord)
- [L'allocateur : mimalloc](#lallocateur--mimalloc)
- [Le pool : quand la base de données est la limite](#le-pool--quand-la-base-de-données-est-la-limite)
- [Demander une fois, pas dans une boucle](#demander-une-fois-pas-dans-une-boucle)
- [Les threads workers](#les-threads-workers)
- [SQLite pour le développement](#sqlite-pour-le-développement)
- [Middleware : ce qui coûte, ce qu'on garde](#middleware--ce-qui-coûte-ce-quon-garde)
- [Une courte checklist](#une-courte-checklist)
- [Chiffres mesurés](#chiffres-mesurés)
- [Voir aussi](#voir-aussi)

---

## Mesurer d'abord

Ne réglez jamais au feeling. Mesurez, changez une seule chose, mesurez encore.

Trois chiffres comptent :

- **Requêtes par seconde (rps) :** combien de requêtes l'application traite
  chaque seconde.
- **Latence :** combien de temps dure une requête. Regardez p50 (une requête
  normale) et p99 (la plus lente sur 100). Les utilisateurs sentent le p99.
- **CPU par requête :** combien de travail coûte chaque requête. Moins de CPU,
  c'est plus de place sur le même serveur et une facture cloud plus petite.

Un outil de charge simple est [oha](https://github.com/hatoo/oha). Installez-le
une fois :

```bash
cargo install oha
```

Puis compilez votre application en mode release et visez un endpoint :

```bash
cargo build --release
RUST_LOG=warn ./target/release/myapp &

# 64 clients at once, for 10 seconds.
oha -z 10s -c 64 http://127.0.0.1:8080/api/products
```

oha affiche les requêtes par seconde et la répartition de la latence. Lancez-le
trois fois et gardez le résultat du milieu. Une seule mesure peut être bruitée.

Astuces contre les faux résultats :

- **Toujours `--release`.** Un build debug, c'est chronométrer un sprinteur en
  chaussures de ski. Les chiffres ne disent rien.
- **Chauffez d'abord.** Les premières secondes ouvrent des connexions et
  remplissent des caches. Lancez oha une fois et jetez ce résultat.
- **Surveillez le CPU pendant le test** (`top` ou `htop`). Si votre application
  est à 100 % sur chaque cœur, c'est elle la limite. Sinon, c'est autre chose :
  souvent la base de données ou le pool.
- **Pensez aux logs.** Le journal d'accès écrit une ligne par requête au niveau
  `info`. `RUST_LOG=warn` le coupe pour le test. En production, vous voulez
  en général ce journal : mesurez donc les deux cas.

## L'allocateur : mimalloc

Tout programme Rust demande sans arrêt de petits morceaux de mémoire : une
chaîne ici, une liste là. L'**allocateur** est la partie qui les distribue et
les reprend.

Imaginez une cuisine pleine qui distribue des assiettes. L'allocateur par
défaut, c'est une seule étagère d'assiettes pour tous les cuisiniers. Ils se
bousculent devant. **mimalloc** donne à chaque cuisinier sa petite pile
d'assiettes. Moins de bousculade, service plus rapide.

**Comment l'activer.** Un projet créé avec `cargo rustango new` l'a déjà.
Regardez votre `Cargo.toml` :

```toml
[dependencies]
mimalloc = { version = "0.1", optional = true }

[features]
default = ["postgres", "mimalloc"]
mimalloc = ["dep:mimalloc"]
```

et le haut de `src/main.rs` :

```rust
// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
```

Un projet plus ancien peut copier ces lignes. Notez que `mimalloc` est une
feature de **votre** application, pas de Rustango.

Pour revenir à l'allocateur du système, compilez sans elle :

```bash
cargo build --release --no-default-features --features postgres
```

**Ce que ça apporte :**

- Plus de requêtes par seconde là où votre application fait le travail
  elle-même (texte brut, JSON, lectures SQLite rapides) : environ 7–12 % de
  plus.
- À peu près les mêmes rps là où la base de données est la limite. Mais chaque
  requête utilise moins de CPU (11–21 % de moins), donc le serveur garde de la
  place pour autre chose.
- Ça coûte un peu de mémoire : quelques Mio de plus par processus.

Gardez-le donc activé. C'est l'un des gains les moins chers qui soient.

## Le pool : quand la base de données est la limite

Un **pool** est un ensemble de connexions ouvertes à la base, partagées par les
requêtes. Imaginez une station de taxis. Une requête prend un taxi (une
connexion), va jusqu'à la base, puis rend le taxi. Ouvrir une nouvelle
connexion est lent, alors le pool garde quelques taxis qui attendent.

Quand tous les taxis sont partis, la requête suivante fait la queue. C'est le
sens de « **le pool est la limite** » : l'application pourrait travailler plus,
mais elle n'a pas de connexion pour le faire.

Comment le voir : le CPU n'est pas plein, mais la latence monte quand vous
ajoutez des clients. Dans notre benchmark, le pool n'avait aucune connexion
libre 59–76 % du temps sur les endpoints base de données. Et trois piles web
différentes ont toutes atteint le même plafond d'environ 36 000 rps. La limite
était la base de données, pas le code.

**Que faire :**

1. **Faire moins de requêtes SQL par requête HTTP.** C'est de loin le plus
   gros gain. Récupérez les lignes liées en une seule requête plutôt qu'une
   par ligne (voir [L'ORM](orm.md)). Une requête de moins bat n'importe quel
   réglage de cette page.
2. **Dimensionner le pool.** Réglez `pool_max_size` dans `[database]`, ou
   `RUSTANGO_DB_MAX_CONNECTIONS` dans l'environnement :

   ```toml
   [database]
   pool_max_size = 16
   ```

   Une bonne première estimation : environ deux fois le nombre de cœurs CPU du
   serveur de **base de données**. Ensuite, mesurez. Un pool plus grand n'est
   pas toujours plus rapide : à partir d'un certain point, la base jongle
   seulement avec plus de connexions à la fois.
3. **Compter chaque réplique.** La base a sa propre limite (PostgreSQL :
   souvent 100). Dix serveurs d'application avec un pool de 16 demandent 160
   connexions. Voir [`pool_max_size`](database-tuning.md#pool_max_size).

**En multi-tenant (mode schéma),** chaque tenant a son propre petit pool :
3 connexions par défaut (`scoped_pool_max_connections` dans
`TenantPoolsConfig`). Un tenant très actif peut atteindre ce plafond bien avant
que la base soit occupée. Les réglages des pools de tenants sont dans
[manage](manage.md).

**Vérifiez que les réglages sont appliqués.** `Cli::with_settings(...)` et
`Cli::with_settings_from_env()` appliquent `[database]` à chaque pool. Si votre
`Cli` n'a pas de settings (le modèle d'API simple), appelez ceci en tout
premier dans `run()` :

```rust
rustango::sql::configure_pools(rustango::sql::PoolTuning::default());
```

Cet appel coupe aussi les statistiques mémoire de SQLite (voir les sections
suivantes). Les variables d'environnement marchent dans tous les cas.

## Demander une fois, pas dans une boucle

Vous avez une liste d'ids et vous voulez les lignes. Ne lancez pas une requête
par id. Chaque requête est un aller-retour vers la base de données.

C'est comme faire les courses : prenez toute la liste une seule fois. Ne rentrez
pas chez vous après chaque tomate.

```rust
// Slow: 50 ids, 50 trips to the database.
let mut products = Vec::new();
for id in &ids {
    products.extend(Product::objects().where_(Product::id.eq(*id)).fetch(&pool).await?);
}

// Fast: 50 ids, one trip.
let products = Product::objects().where_(Product::id.is_in(ids)).fetch(&pool).await?;
```

Les lignes peuvent arriver dans n'importe quel ordre : ajoutez `.order_by(...)`
si l'ordre compte. Une liste vide est acceptée et ne renvoie aucune ligne. Pour
les lignes liées, utilisez `select_related` ou `prefetch_related` : voir
[l'ORM](orm.md).

## Les threads workers

Un **thread worker** est un des threads qui exécutent vos handlers.
`#[rustango::main]` en démarre un par cœur de CPU. C'est en général le bon
choix.

Pour changer ce nombre, utilisez une variable d'environnement :

```bash
TOKIO_WORKER_THREADS=4 ./target/release/myapp
```

Quand le changer :

- **Dans un conteneur avec une limite de CPU.** Alignez-vous sur la limite.
  Quatre threads qui se battent pour deux cœurs, c'est quatre personnes pour
  deux chaises.
- **Quand la base de données tourne sur la même machine.** Laissez-lui
  quelques cœurs.

Plus de threads que de cœurs ne rend pas l'application plus rapide. Ça ajoute
juste des changements de contexte.

## Un runtime par cœur

Cette section n’existe pour l’instant qu’en anglais :
[One runtime per core](https://github.com/ujeenet/rustango/blob/main/docs/speed-tuning.md#one-runtime-per-core).

## SQLite pour le développement

SQLite est parfait pour le développement et les tests : pas de serveur, juste
un fichier. Rustango le règle déjà pour la vitesse :

- **Mode WAL** pour une base dans un fichier. Les lecteurs ne bloquent pas
  l'écrivain.
- **`synchronous = NORMAL`** en WAL. Un commit saute l'écriture lente sur le
  disque. Un crash de l'application ne perd rien. Une coupure de courant peut
  perdre les derniers commits.
- **Statistiques mémoire coupées.** Allumées, chaque allocation de SQLite prend
  un verrou pour tout le processus. Un endpoint de liste très utilisé passe
  alors le plus clair de son temps à attendre. `configure_pools` les coupe au
  démarrage (voir
  [la section sur le pool](#le-pool--quand-la-base-de-données-est-la-limite)).
  Laissez `sqlite_memory_stats` à `false`.
- **Un checkpoint WAL chaque seconde,** pour que le fichier WAL ne grossisse
  pas sans fin.

Rappel : SQLite n'a **qu'un seul écrivain à la fois**, quelle que soit la taille
du pool. Un pool plus grand aide les lectures, jamais les écritures. En
production avec beaucoup d'écritures, prenez PostgreSQL ou MySQL. Détails dans
[Réglage de la base de données](database-tuning.md#les-backends-diffèrent).

## Middleware : ce qui coûte, ce qu'on garde

Un **middleware** est du code qui tourne autour de chaque requête : avant votre
handler et après. Chaque morceau est une **couche**. Plus de couches, plus de
travail par requête. La liste complète est dans [Middleware](middleware.md).

Nous avons mesuré toute la pile que `Cli` installe, pas chaque couche seule.
Sur les endpoints sans travail en base, la pile est une vraie part du coût CPU.
Sur les endpoints qui parlent à la base, elle est petite à côté de la requête.

**Gardez celles-ci.** Elles coûtent peu et elles vous protègent. Les couper
pour gagner un benchmark, c'est enlever les freins d'une voiture pour
l'alléger.

| Couche | Pourquoi la garder |
|---|---|
| En-têtes de sécurité | Bloquent le clickjacking, le sniffing et compagnie. Voir [En-têtes de sécurité](middleware.md#en-têtes-de-sécurité). |
| Id de requête | Relie toutes les lignes de log d'une même requête. |
| Format d'erreur | Chaque réponse d'erreur a la même forme, panics compris. |
| Garde contre les panics | Un panic dans un handler devient un 500, pas une connexion coupée. |
| Limite de body, timeout de requête | Empêchent un énorme upload ou une requête bloquée de manger le serveur. |
| Hôtes autorisés, CSRF | Bloquent les requêtes falsifiées. |

**Regardez celles-ci de plus près.** Elles coûtent plus, ou n'aident que
certaines applications.

| Couche | Ce qu'il faut savoir |
|---|---|
| Journal d'accès | Une ligne de log par requête. Gardez-le en production, mais écrivez les logs vite (stdout, pas un fichier lent). `[logging] access_log = false` le coupe. Voir [Le journal d'accès](logging.md#le-journal-daccès). |
| Compression | Coûte du CPU sur chaque grosse réponse. Souvent mieux faite par votre proxy (nginx, un CDN). |
| ETag | Calcule un hash du body de la réponse. N'aide que si les clients envoient `If-None-Match`. |
| Nonce CSP | Avec la feature `admin`, `Cli` l'ajoute à chaque réponse. Une application purement API peut compiler sans `admin`. |
| Panneau de debug, rechargement à chaud | Développement seulement. Jamais en production. |

## Une courte checklist

1. Compilez avec `--release`. Toujours.
2. Gardez mimalloc activé.
3. Comptez les requêtes SQL par requête HTTP. Enlevez celles qui ne servent à
   rien.
4. Dimensionnez le pool selon la base, et comptez chaque réplique.
5. Vérifiez que `configure_pools` tourne avant l'ouverture du premier pool.
6. Alignez les threads workers sur le CPU que vous avez vraiment.
7. Gardez les couches de sécurité. N'enlevez que celles réservées au
   développement.
8. Mesurez encore. Fêtez ça. Peut-être avec un café (un serré).

<!-- measured-version -->
## Chiffres mesurés

Ces chiffres viennent d'un seul benchmark, mesuré avec la version 0.97.1 le
2026-12-19. Machine : Apple M3 Pro, 4 threads workers, un pool de 16 (SQLite :
10), oha sur la même machine, chaque chiffre est le médian de 3 mesures. Ils
bougent un peu d'une version à l'autre. Les tableaux complets sont sur la page
[Benchmarks](benchmarks.md).

**Requêtes par seconde, 64 clients, mimalloc activé :**

| Endpoint | PostgreSQL | MySQL | SQLite |
|---|--:|--:|--:|
| Texte brut | 192 690 | 193 865 | 194 490 |
| JSON | 193 102 | 194 262 | 194 359 |
| Une ligne par id | 35 888 | 34 325 | 137 513 |
| Liste de 50 lignes | 30 815 | 16 337 | 58 414 |
| Créer une ligne | 22 458 | 7 979 | 29 698 |

**mimalloc face à l'allocateur du système :**

| | Texte brut / JSON | Une ligne | Liste | Création | CPU par requête (une ligne, liste) |
|---|--:|--:|--:|--:|--:|
| PostgreSQL | +7 % | +1 % | +2 % | -1 % | -11 % |
| MySQL | +8 % | +1 % | +2 % | 0 % | -14 à -21 % |
| SQLite | +8 % | +12 % | +10 % | -1 % | -11 % |

Le pic de mémoire (RSS) a monté de 2–4 Mio par processus avec mimalloc.

**Le pool :** sur PostgreSQL, avec un pool de 16, le pool n'avait aucune
connexion libre 59–76 % du temps sur les endpoints base de données. Chaque appel
à l'ORM faisait un seul aller-retour avec la base.

**La pile de middleware :** le même ORM servi par actix-web, sans les couches
de `Cli`, utilisait environ 22 % de CPU en moins par requête sur le texte brut,
aux mêmes rps. Voir [Rustango avec actix-web](actix-web.md#chiffres-mesurés).

## Voir aussi

- [Réglage de la base de données](database-tuning.md) : tous les réglages du pool.
- [Middleware](middleware.md) : toutes les couches intégrées.
- [Journalisation](logging.md) : le journal d'accès et les niveaux de log.
- [Benchmarks](benchmarks.md) : Rustango à côté d'autres frameworks.
- [Rustango avec actix-web](actix-web.md) : l'ORM sans axum.
