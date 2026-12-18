# Promesse de stabilité

À partir de 1.0.0, Rustango suit le [versionnage sémantique](https://semver.org). Cette page dit ce que cela couvre et ce que cela ne couvre pas.

## Ce que veut dire un numéro de version

- **Patch** (1.0.x) : corrections de bugs uniquement. Pas de nouvel élément public, pas de changement de comportement auquel vous devriez réagir.
- **Mineure** (1.x.0) : nouvelles fonctionnalités, nouveaux éléments optionnels, dépréciations. Le code qui compile avec 1.0 compile toujours et se comporte de la même façon.
- **Majeure** (x.0.0) : changements cassants. Chacun figure dans [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) avec sa correction.

Un élément déprécié reste jusqu'à la prochaine version majeure. Il n'est jamais retiré dans une mineure.

## Ce qui est couvert

- Tout élément public accessible par un chemin documenté : types, fonctions, traits, macros et leurs signatures.
- Les macros derive et d'attribut : les attributs qu'elles acceptent et le code qu'elles vous font écrire.
- Les deux variantes de l'ORM ([guide de l'ORM](orm.md#variantes-stricte-et-souple)). Stricte : les constantes de colonne typées et leurs méthodes `Column` (`eq`, `set`, `set_expr`, `f`, `asc`, `desc`, …), `TypedFilter`, `TypedExpr`, `TypedAssignment`, `TypedOrder`, `TypedNullsOrder`, `ModelExpr`, et les traits que prennent les builders (`IntoOrderBy`, `IntoWindowOrder`, `IntoModelExpr`, `ColumnRef`, `ColumnOf`, `RelatedField`, `ForeignKeyOf`, `ForeignKeyValue`). Un appel strict qui compile continue de compiler, et une colonne du mauvais modèle continue d'échouer. Souple : les formes en chaînes (`filter("title__icontains", ..)`, `order_by(&[("id", true)])`, `F("col")`) et le `QueryError` qu'elles renvoient.
- Les noms de features. Une feature n'est jamais renommée ni retirée dans une mineure. Son contenu peut grandir.
- Les formats que vous stockez ou envoyez : formats de session et de cookie signé, format de hachage des mots de passe, format des fichiers de migration, tables du registre des migrations, et l'enveloppe des payloads de jobs scellés `{"$rustango_sealed":1,"kid":"…","ct":"…"}` (version 1 ; `kid` nomme la clé, une version ultérieure reçoit un nouveau numéro, et une version qui ne sait pas la lire laisse la ligne à une qui sait). L'enveloppe ne lie pas l'id de la ligne : quelqu'un qui peut écrire dans la table peut rejouer une ligne scellée.
- Le JSON envoyé par un ViewSet : les enveloppes de liste (page, curseur, limit/offset), les codes `error` et le statut HTTP associé à chacun. Un jeton de curseur d'une version 1.x antérieure reste accepté. Une réponse peut gagner de nouvelles clés.
- Les formats d'erreur des réponses du framework ([conventions d'API](api-conventions.md#un-seul-format-derreur)) : les clés `Rustango` `error`, `message`, `status`, `details`, et les membres RFC 7807 `type`, `title`, `status`, `detail`, `instance`, `details`. `type` vaut `about:blank` par défaut ; une app peut poser le sien par erreur via un rendu personnalisé. `instance` est le chemin de la requête, jamais la query. De nouvelles clés peuvent s'ajouter.
- Les commandes CLI et leurs options sous `manage` et `cargo rustango`.
- Le comportement par défaut de la suppression logique, figé : les querysets d'un modèle `#[rustango(soft_delete)]` et les raccourcis de `Model` construits dessus masquent les lignes supprimées, sauf si la requête appelle `.with_trashed()` (ou lève le global scope `"soft_delete"`). Les lectures depuis une ligne que vous tenez — les méthodes d'instance indexées par la clé primaire, une `ForeignKey` directe, `select_related` — les voient toujours. Voir [Suppression logique](orm.md#suppression-logique).

## Ce qui n'est pas couvert

Ces parties peuvent changer dans une version mineure :

- **Tout ce qui est `#[doc(hidden)]` ou commence par `__`**, comme `rustango::__rt` : modules cachés, réexportations, fonctions et méthodes de trait (la plupart des méthodes de `Dialect`, les internes du moteur v1 dans `migrate`). Ils existent pour les macros et le framework ; ne les utilisez pas directement.
- **Les échappatoires vers le pilote** : tout élément dont la signature nomme un type sqlx — `rustango::sql::sqlx`, `Pool::as_postgres` / `as_mysql` / `as_sqlite`, les variantes de `Pool`, `Pool::connect_postgres` et ses semblables, `PoolConn::conn` / `PoolTx::conn`, et tout autre qui en prend ou en rend un, comme `TenantPools::new` ou `Tenant::pool_conn`. Ils vous donnent les types du pilote et suivent donc ses versions (voir plus bas).
- **Les features qui commencent par `_`**, comme `_axum` ou `_tera`. C'est de la plomberie interne ; activez plutôt la feature publique.
- **Le texte exact** des messages d'erreur, des lignes de log, du HTML de l'admin et des templates par défaut. Testez les variantes d'erreur, pas leur texte.
- **Quelle erreur du pilote représente « aucune ligne ».** Utilisez `ExecError::is_not_found()`, le test stable ; le `sqlx::Error::RowNotFound` qu'elle enveloppe suit le pilote.
- **Le SQL émis par Rustango.** Les résultats restent les mêmes ; les requêtes exactes peuvent changer.
- **Les valeurs par défaut qui sont des limites de sécurité** (délais, tailles maximales, limites de débit) peuvent devenir plus strictes dans une mineure si un correctif de sécurité l'exige. Le changement figure dans le CHANGELOG.

## Les traits que vous implémentez

Quand nous ajoutons une méthode à un trait public que vous implémentez (par exemple un backend de stockage, de cache ou d'authentification), la nouvelle méthode a toujours un corps par défaut. Votre implémentation compile toujours. Une file de tâches maison implémente `JobRegistry`, `JobSink` et `JobQueue`.

Les traits scellés (`Dialect`, `TenantDb`, `TenantPoolInvalidator`, `TenantProvisioner`, `TenantBound`) ne peuvent pas être implémentés hors de Rustango ; ils peuvent donc gagner des méthodes dans une version mineure.

## Méthodes des modèles

`#[derive(Model)]` garde ces méthodes inhérentes, figées pour 1.x : `objects`, `insert` / `insert_on` / `insert_tx`, `save` / `save_on` / `save_tx`, `save_if` / `save_if_on`, `delete` / `delete_on` / `delete_tx`, et les hooks cachés `__rustango_*`. Un champ portant l'un de ces noms est une erreur de compilation.

Toutes les autres méthodes de modèle sont sur les traits du prélude `ModelShortcuts`, `PkShortcuts` et `SoftDeleteShortcuts`, que seul le derive implémente. Ils peuvent gagner des méthodes dans une version mineure. Un champ ou une méthode inhérente à vous du même nom l'emporte, et le raccourci reste accessible par `<Post as ModelShortcuts>::count(&pool)`. Si un nouveau raccourci entre en conflit avec une méthode d'un autre trait en portée (erreur E0034), appelez-le de la même façon.

## Dépendances dans l'API publique

L'API publique de Rustango expose des types d'**axum**, de **sqlx** et de **Tera**, ainsi que `indexmap::IndexMap` dans le modèle OpenAPI. Une nouvelle version majeure de l'une d'elles est un changement cassant pour vous ; elle n'arrive donc que dans une nouvelle version **majeure** de Rustango.

Les autres dépendances sont privées. Nous les mettons à jour dans n'importe quelle version.

## Version minimale de Rust (MSRV)

- Rustango 1.0 demande **Rust 1.94** ou plus récent.
- La MSRV ne monte que dans une version **mineure**, jamais dans un patch, et les notes de version le disent.
- Nous restons au moins deux versions de Rust derrière la stable actuelle.

## Les noms qui restent en paire

Un comportement a un seul nom. Ces paires diffèrent volontairement :

- `QuerySet::only(cols)` et `defer(cols)` : formes d'inclusion et d'exclusion d'une projection, toutes deux renvoient un `ValuesQuerySet` ; `only` est le même IR que `values_dict`.
- `order_by_asc(col)` / `order_by_desc(col)` et `order_by(&[(col, desc)])` : les deux premiers sont des raccourcis à une colonne qui ajoutent à la même liste.
- `reorder(items)` et `order_by(items)` : `reorder` remplace la liste, `order_by` ajoute.

## Types qui peuvent grandir

- Chaque enum public, et les structs de sortie seule (rapports, résultats, événements), sont `#[non_exhaustive]`. Ajouter une variante ou un champ n'est pas un changement cassant. Terminez un `match` dessus par `_`. Quelques enums restent fermés.
- Les structs que vous construisez (config, options, réglages, et enregistrements comme `Operator`, `TenantContext`, `WebhookState`, `PendingEntry`, `ProvisionPayload`) sont aussi `#[non_exhaustive]`. Construisez-les avec `new` ou `Default` et les setters `with_*`, par exemple `Operator::new` ou `ConflictClause::do_update`. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) liste chaque type et son constructeur.
- Les hooks reqwest de `rustango::http::reqwest` (`client_builder`, `client`, `ClientConfig`, `FromReqwest`, `WithHttp`, `WithClientConfig`) sont exclus de semver. Ils suivent la version de reqwest.

## Avant 1.0

Les versions antérieures à 1.0.0 (0.x) ne suivent pas ces règles : une mineure 0.x peut casser des choses. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) liste chaque rupture et sa correction.
