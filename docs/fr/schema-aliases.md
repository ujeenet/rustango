# Alias de schéma

Un modèle peut vivre dans une base (MySQL) ou un schéma (Postgres) à côté de celle du tenant. Marquez-le avec `#[rustango(schema = "…")]`. Avec `[tenancy.schema_aliases]` le nom est logique : chaque tenant le résout en son propre nom physique.

Pour aller plus loin :

- Droits, logins, purge et la section « Changer la règle » : [bases de tenants](tenant-databases.md).
- Noms de schéma ou de base lus dans des données stockées : [noms issus de données stockées](tenant-databases.md#noms-lus-dans-les-données).
- Migrations : [moteur v2](migrations-v2.md#tables-dans-une-autre-base-de-données) et [moteur v1](migrations.md#tables-dans-une-autre-base-de-données).
- L'attribut de modèle lui-même : [modèles](models.md#tables-dans-une-autre-base-de-données).

## Noms par tenant avec `[tenancy.schema_aliases]`

Quand chaque tenant a ses propres sœurs (`app_<hex>_web` à côté de
`app_<hex>_dw`), faites de `schema` un nom logique et donnez la règle qui
transforme le nom de base d'un tenant en nom physique :

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"            # ou "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // géré : les migrations la créent
pub struct Fact { /* … */ }
```

La règle est comparée à la base dans laquelle se trouve la connexion de la
requête (mode schéma Postgres : le schéma du tenant). Le tenant
`app_0123456789ab_web` lit `app_0123456789ab_dw`.`facts` ; un autre tenant
lit la sienne. Les querysets, `select_related`, les filtres de relation, les
insertions, mises à jour, suppressions, écritures en masse, les ViewSets,
l'admin et les permissions le résolvent tous, tout comme les transactions et
les connexions prises d'un pool de tenant, `with_tenant` / `for_each_tenant`,
les jobs et le planificateur (le contexte du job porte le tenant). Les noms
sont résolus une fois par nom de base et mis en cache.

- `no_tenant` : une base que le pattern ne reconnaît pas (le registry, le pool
  propre d'un outil) reçoit une erreur sur toute requête aliasée avec
  `"error"`, le nom logique avec `"logical"`. Le démarrage refuse un registry
  dont le nom de base correspond au pattern.
- Le pattern porte sur le nom entier : `app_0123456789ab_web_old` ne
  correspond pas au pattern ci-dessus, avec ou sans `^` et `$`.
- Un modèle de nom avec captures doit utiliser chaque capture nommée du
  pattern, pour que deux tenants n'obtiennent jamais un même nom. Un modèle
  sans capture est un nom que tous les tenants partagent. Un tenant dont le nom
  laisse une capture vide est refusé.
- Aucun nom partagé, et avec `no_tenant = "logical"` aucune clé de la map, ne
  peut correspondre au pattern : la base propre d'un tenant pourrait porter ce
  nom.
- Un nom de table prend un seul schéma : deux modèles sur une table avec des
  valeurs `schema` différentes sont refusés au démarrage et par les commandes
  de migration.
- Vérifié au démarrage (`Cli::with_settings`, ou
  `rustango::tenancy::install_schema_aliases` avec une `SchemaAliasRule` dans
  le code) : le pattern compile, chaque `{name}` est une capture nommée, les
  modèles de nom et les noms logiques sont des identifiants, et chaque nom
  logique utilisé par un modèle est dans la map. Les noms rendus sont vérifiés
  par tenant.
- La règle est installée une fois par processus ; une seconde installation est
  refusée. Changer la règle pour des tenants existants n'est pas pris en
  charge : l'opérateur ne doit pas le faire. La vérification des
  revendications refuse une exécution dont les noms diffèrent des noms
  revendiqués (voir [bases de tenant](tenant-databases.md#changer-la-règle)).
- Sans `[tenancy.schema_aliases]`, rien ne change : `schema` est le nom
  littéral.
- SQL brut et code hors d'un scope de tenant : voir
  [les noms dans votre propre code](#les-noms-dans-votre-propre-code).
- **Les noms partagés** (une entrée de map sans capture) sont une seule base
  pour chaque tenant : seuls les modèles `managed = false` peuvent s'y trouver,
  les tenants lisent les mêmes lignes et n'ont que `SELECT`.
- **Les tables gérées** ont besoin de la règle : les migrations les créent,
  les modifient et les suppriment dans la base physique (voir
  [migrations](migrations.md#tables-dans-une-autre-base-de-données)). Sans
  règle, un modèle géré avec `schema` est refusé quand les migrations
  s'exécutent ; marquez-le plutôt `managed = false`.
- **SQLite** n'est pas pris en charge avec une règle : une requête aliasée
  échoue avec une erreur claire.

## Les noms dans votre propre code

- SQL brut : `rustango::sql::tenant_schema("data_warehouse", &pool)` donne le
  nom physique pour un pool, une transaction, `PoolConn`, `Tenant`,
  `TenantScope` ou `SchemaNames` ; `tenant_schema(…, &CurrentTask)` lit le
  tenant de la tâche ; `tenant_schema_on(…, &mut conn)` interroge la
  connexion. Un `&mut PgConnection` brut dans la requête d'un autre tenant
  prend les noms de cette requête : utilisez `&mut TenantConn` ou le pool du
  tenant.
- Un nom lu dans des données : `rustango::sql::tenant_schema_strict(name, &pool)`
  accepte une clé de la map ou une des bases propres du tenant et refuse tout
  autre nom ; `tenant_databases(&pool)` les liste (voir
  [noms lus dans les données](tenant-databases.md#noms-lus-dans-les-données)).
- Code qu'aucun scope de tenant n'englobe (une tâche CLI, un test, une
  connexion que vous avez ouverte) : exécutez-le dans
  `rustango::sql::with_schema_names(names, fut)`. Sous une règle, les
  connexions simples et `CurrentTask` dans `fut` utilisent `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  compile une instruction avec `names`, pour du SQL que vous exécutez
  vous-même.
- `tenant_schema` accepte toute `SchemaSource` : un pool, une transaction, un
  extracteur de tenant, `SchemaNames` ou `CurrentTask`. `source.own_name()` est
  le nom de la base propre du tenant (Postgres en mode schéma : son schéma), ou
  `None` si la source n'est pas celle d'un tenant.
- `SchemaNames::mapped(tenant, [(logical, physical)])` construit des noms à la
  main ; `names.physical(logical)` en lit un.
- Une règle construite dans le code :
  `SchemaAliasRule::new(pattern, NoTenant::Error, map)`, puis
  `rustango::tenancy::install_schema_aliases(rule)` avant la première requête.
- Chaque refus est un `SchemaAliasError` typé.

Limites :

- **Pas de `truncate_cascade`.** `Model::truncate` vide la table propre du
  modèle (un nom partagé le refuse comme toute écriture) ; `truncate_cascade`
  renvoie `ExecError::QualifiedTableUnsupported`, car il ne trouve pas les
  tables qui pointent vers une table d'une autre base. Sur MySQL,
  `truncate_cascade` sur une table de tenant vide aussi ses tables enfants dans
  les bases sœurs.
- Les tables de jonction M2M vivent dans la base propre du tenant.
- Le login de la connexion a besoin de droits sur l'autre base (MySQL : par
  exemple ``GRANT ALL ON `app\_0123456789ab\_dw`.*``, sur ce nom exact).

## Erreurs

Chaque refus est un `SchemaAliasError`. Il est `#[non_exhaustive]` : terminez un `match` par `_`. Les plus fréquents :

- `NoMatch` / `NoTenant` / `NoMapEntry` : le nom de la base ne correspond pas au motif, aucun tenant n'est connu et `no_tenant = "error"`, ou la table `map` n'a pas le nom logique.
- `SharedReadOnly` : une écriture sur un modèle à nom partagé.
- `NotOwn` : le résolveur strict a reçu un nom qui n'est pas celui du tenant.
- `RuleChanged` : la règle donne maintenant un autre nom que celui réclamé. Rétablissez la règle (voir [changer la règle](tenant-databases.md#changer-la-règle)).
- `AlreadyInstalled` : une seconde règle dans le même processus.
- `TwoSchemas`, `Collision`, `Reserved`, `BadSiblingName`, `EmptyCapture` : la règle ou un modèle enfreint l'une des règles ci-dessus.

## Annuler une migration

`rustango::migrate::downgrade_plan(&pool, dir, steps)` (moteur v1 ; aussi `Builder::downgrade_plan`) renvoie le SQL qu'un retour arrière exécuterait, sans l'exécuter. Les tables aliasées montrent les noms physiques que cette base résout. Un retour arrière supprime des tables, jamais une base sœur. Pour le moteur v2, voir [retour arrière](migrations-v2-rollback.md).
