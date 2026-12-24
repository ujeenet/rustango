# Modèles à l'exécution

> **Cette page est dépassée.** Le code est maintenant dans la crate `rustango-dynmodels`, et les exemples
> ci-dessous ne compilent plus. Lisez la [page en anglais](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md).

Certaines tables ne sont connues qu'à l'exécution : des entités propres à
chaque tenant, des tables d'entrepôt, une base héritée.
`rustango::dynmodel` (feature `dyn_models`, incluse dans `batteries`) leur
donne le même ORM, la même syntaxe de requête et les mêmes endpoints REST
qu'un `#[derive(Model)]`, sans SQL écrit à la main.

## Lire une table

```rust,ignore
use rustango::dynmodel::{DynIdent, DynModel, ReflectOptions};

let table = DynIdent::new("orders")?;
let orders = DynModel::reflect(&table, &pool).await?;

// Code-only options: hide, skip, freeze or retype columns.
let orders = DynModel::reflect_with(
    &table,
    ReflectOptions::default()
        .secret(&["card_token"])
        .read_only(&["created_at"])
        .soft_delete("deleted_at"),
    &pool,
).await?;
```

Un modèle se construit dans cet ordre et s'arrête au premier refus :

1. **Les noms, sans SQL.** Les noms de table et de colonne doivent être des
   identifiants simples d'au plus 63 octets, sans `__` (`DynIdent`). Les
   tables du framework (`rustango_*`), temporaires (`tmp_*`), SQLite et de
   jointure, ainsi que celles d'un modèle dérivé, sont refusées (ASCII,
   sans tenir compte de la casse).
2. **Le catalogue réel.** Chaque type de colonne devient un type de champ,
   avec la même table que `inspectdb`. Les types que l'ORM ne sait pas
   porter (enums et domaines PostgreSQL, `inet`, `SET` MySQL, une colonne
   SQLite sans type) donnent `UnsupportedType`, sauf si vous ignorez la
   colonne avec `skip`. Un `timestamp` PostgreSQL se lit en UTC et reste en
   lecture seule ; les entiers non signés MySQL se lisent dans le type
   signé plus large.
3. **Une seule colonne de clé primaire**, sinon `NoSinglePrimaryKey`.
4. **Internement.** Chaque forme distincte devient un `&'static ModelSchema`
   partagé par tous les pools de même forme. Les nouvelles formes
   s'arrêtent à un budget de 16 Mio (`InternLimit`) ; les formes connues
   continuent de servir.

## À partir d'une spec

Une spec est une donnée : elle peut venir des lignes d'un tenant. Elle n'a
pas de champ de schéma, de soft delete ni « non secret » ; ce sont des
décisions du code.

```rust,ignore
use rustango::dynmodel::{DynColumn, DynIdent, DynModelSpec, DynType};

let spec: DynModelSpec = serde_json::from_str(r#"{
  "table": "ud_notes",
  "columns": [
    {"name": "id", "ty": "i64", "nullable": false, "primary_key": true},
    {"name": "body", "ty": "string", "nullable": true, "primary_key": false}
  ]
}"#)?;
let notes = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await?;
```

Chaque colonne de la spec est vérifiée contre la table réelle : elle
existe, son type réel peut porter le type déclaré, la nullabilité
correspond, et la clé déclarée est la clé réelle (ou une colonne unique
NOT NULL). `secret: true` masque une colonne ; une spec ne peut pas en
démasquer. Les colonnes réelles absentes de la spec sont laissées de côté.

## Requêtes et écritures

```rust,ignore
let rows = orders
    .objects()
    .filter("status", "open")
    .filter("data__customer__tier__gte", 2_i64) // JSON key path
    .search(&["note"], "50%")                   // `%` matches itself
    .order_by_desc("id")
    .limit(20)
    .fetch(&pool)
    .await?;

let row = orders.insert(&serde_json::json!({"status": "open"}).as_object().unwrap(), &pool).await?;
orders.update(row.get("id").unwrap().as_i64().unwrap(), &patch, &pool).await?;
orders.delete(7_i64, &pool).await?;
```

- Les lookups sont ceux de `QuerySet::filter`. Un filtre ou un tri simple
  sur une colonne JSON, binaire ou propre à PostgreSQL donne
  `NotFilterable` ; les chemins de clés JSON fonctionnent.
- Les lignes sont des `DynRow`, décodées strictement : une cellule qui ne
  se décode pas est une erreur, jamais `null`. Les colonnes
  d'identifiants sont omises, et ni filtrées, ni cherchées, ni triées, sauf
  si vous appelez `.with_secrets()`.
- Les écritures prennent les valeurs JSON telles que typées (`""` reste une
  chaîne vide). Les colonnes en lecture seule, générées, d'identifiants et
  de clé automatique ne sont jamais écrites ; en nommer une est une erreur.
  Envoyez un décimal fractionnaire en chaîne (`"12.50"`).
- Les lignes en soft delete sont masquées. Seul `DynModel::delete(pk)` (et
  le DELETE REST) renseigne la colonne ; `DynQuerySet::delete` supprime
  vraiment les lignes trouvées, même sur un modèle en soft delete.
- Chaque appel vérifie, avant tout SQL, que le pool est celui d'où le
  modèle a été lu (`WrongTarget`). Les formes `_on` prennent une
  transaction de pool ou une connexion de tenant.

## Endpoints REST

Pour une table que votre code nomme, `viewset` donne un `ViewSet` qui ne
se monte que sur le pool du modèle et répond 500 à une cellule invalide :

```rust,ignore
let api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool.clone());
```

Pour les tables créées pendant l'exécution, un `DynRouter` résout le nom à
chaque requête :

```rust,ignore
use rustango::dynmodel::{DynRouter, DynSpecs, DynTables};

// Listed tables and columns only; a column added later is not served.
let tables = DynTables::allow(&[("orders", &["id", "status"])])?;
let api = DynRouter::new(tables).tenant_router("/api/data");

// Tables declared by spec rows, under a required prefix.
let specs = DynSpecs::new::<TableSpec>("ud_")?;
let api = DynRouter::new(specs).tenant_router("/api/custom");
```

- Une table refusée, inconnue ou absente reçoit le même 404 qu'un chemin
  que rien ne sert. Un nom que la liste refuse ne lit pas le catalogue ;
  une table absente est retenue quelques secondes.
- Lectures et écritures demandent les codenames `{table}.view` / `add` /
  `change` / `delete`, sauf si la vue en décide autrement
  (`DynView::permissions`, `public_reads`, `read_only`). Façonnez chaque vue
  avec un hook : `DynTables::view(|v| v.filter_fields(&["status"]))`.
- Le routeur vérifie l'appelant avant le résolveur ; un appelant refusé ne
  lit aucun catalogue. Par défaut il faut le codename de l'action (401 sans
  session, 403 sans codename). Les vues à d'autres codenames prennent
  `.access(DynAccess::SignedIn)`, les vues `public_reads` `.access(DynAccess::Public)`.
  `Public` lance le résolveur pour chaque appelant : placez une limite de
  débit devant.
- Les vues sont mises en cache par pool et par table (`cache_cap`, 1024 par
  défaut). Après un `ALTER TABLE`, appelez `DynRouter::invalidate`, ou
  incrémentez la version de la ligne de spec ; une erreur d'une table
  modifiée (colonne absente, cellule illisible) retire aussi l'entrée.
  `invalidate` n'agit que dans ce processus : les autres réplicas voient
  une nouvelle table au plus 5 secondes après.
- `TableSpec` est votre propre modèle avec les champs `name`, `spec` (JSON
  ou texte) et `version`, et `impl DynSpecSource for TableSpec {}`.

## Multi-tenant

- **Mode base de données** : le pool du tenant est sa base.
- **Mode schéma** (PostgreSQL) : la table est lue dans le schéma du tenant,
  et chaque requête le nomme (`"tenant"."orders"`) : une table de tenant
  supprimée ne retombe jamais sur `public`.
- **Alias de schéma** : `ReflectOptions::in_schema("dw")` lit la table dans
  le schéma logique `dw`. Une entrée partagée est en lecture seule :
  marquez chaque colonne en lecture seule, sinon `SharedSchemaWrite`.
  SQLite refuse les alias.

Hors périmètre : DDL, vues, clés composites, chemins de relations,
`select_related` / `prefetch_related` et OpenAPI pour ces tables. Les clés
étrangères s'affichent comme des ids.

## Référence

**Features.** `dyn_models` (dans `batteries`). `DynRouter`, `DynView`,
`DynTables`, `DynSpecs` et `DynModel::viewset` demandent aussi `admin` ou
`tenancy` ; `DynRouter::tenant_router` et `DynView::owned_by` demandent `tenancy`.

**`ReflectOptions`** (toutes vides par défaut ; code seulement, jamais depuis
des données de requête ou de tenant) :

| Méthode | Ce qu'elle fait |
|---|---|
| `secret(&[..])` | Cacher ces colonnes comme identifiants. |
| `not_secret(&[..])` | Servir ces colonnes même si leurs noms ressemblent à des identifiants. |
| `skip(&[..])` | Laisser ces colonnes de côté. |
| `read_only(&[..])` | Ne jamais écrire ces colonnes. |
| `soft_delete(col)` | Les lignes où cet horodatage nullable est posé comptent comme supprimées. |
| `ty(col, FieldType)` | Lire `col` dans ce type, quand son type réel peut le contenir. |
| `in_schema(logical)` | Lire la table dans un schéma logique (alias de schéma). |

**Types de spec** (`DynType`, en snake case dans le JSON) : `i16`, `i32`,
`i64`, `f32`, `f64`, `bool`, `string`, `date_time`, `date`, `time`, `uuid`,
`json`, `decimal`, `binary`. Une `DynColumn` a `nullable`, `primary_key`,
`max_length` et `secret`.

**`DynQuerySet`** : `filter`, `exclude`, `filter_op`, `where_raw`, `search`,
`order_by_asc`, `order_by_desc`, `limit`, `offset`, `with_secrets`, puis
`fetch`, `first`, `count`, `exists` ou `delete` (chacun avec une forme `_on`).
`DynModel` ajoute `get`, `insert`, `update` et `delete` par clé.

**`DynView`** (construit avec `DynView::new(&model, &fields)`) :

| Méthode | Défaut | Ce qu'elle fait |
|---|---|---|
| `filter_fields`, `search_fields`, `ordering_fields` | aucun | Filtres de query string, `?search=`, `?ordering=`. |
| `filter_json_paths(&[(path, JsonAs)])` | aucun | Chemins de clés JSON ouverts à la query string. |
| `permissions(ViewSetPerms)` | `{table}.view` / `add` / `change` / `delete` | Codenames par action. |
| `read_only()` | écritures permises | GET seulement. |
| `public_reads()` | les lectures demandent `view` | Lectures sans codename. Une vue avec une action sans codename ne se monte pas (`Undecided`) sauf si elle est `read_only()` avec `public_reads()`. |
| `owned_by(OwnedBy)` | aucun | Limiter les lignes à leur propriétaire (`tenancy`). |
| `with_version(n)` | `0` | Une nouvelle version remonte la vue. |

**`DynRouter`** : `new(resolver)`, `access(DynAccess)` (`Codenames` par défaut ; `SignedIn`, `Public`), `cache_cap(n)` (1024 vues par défaut, la
moins récemment utilisée part), `invalidate(&pool, table)`, `router(prefix, pool)`,
`tenant_router(prefix)`. Une table absente est mémorisée 5 secondes.
`DynTables::allow`, `all_columns` (chaque colonne hors identifiants, les nouvelles
aussi) et `view(hook)` ; `DynSpecs::new::<S>(prefix)`, `options(..)` et `view(hook)`.
`DynSpecSource` lit les champs `name`, `spec` et `version` ; redéfinissez
`NAME_FIELD`, `SPEC_FIELD` ou `VERSION_FIELD` pour d'autres noms.

**Erreurs** (`DynModelError`, `#[non_exhaustive]`) :

| Variante | Quand |
|---|---|
| `InvalidName` | Un nom de table, de colonne ou de préfixe qui n'est pas un identifiant simple. |
| `NotFound` | Pas de telle table sur ce pool. |
| `RegisteredTable` / `ReservedTable` | Une table d'un modèle dérivé, ou une table du framework, temporaire ou SQLite. |
| `UnsupportedType` | Un type de colonne qu'aucun type de champ ne porte ; utilisez `skip`. |
| `NoSinglePrimaryKey` | Pas de clé primaire sur une seule colonne. |
| `SpecMismatch { column, why }` | Une colonne de spec ou une option en désaccord avec la colonne réelle (`why` est un `SpecMismatchKind` : `Missing`, `Duplicate`, `Type`, `Nullable`, `PrimaryKey`, `MaxLength`, `Spec`, `SoftDelete`). |
| `UnknownField` | Un champ que le modèle n'a pas. |
| `InternLimit` | Le budget de 16 Mio pour de nouvelles formes est épuisé. |
| `NotFilterable` | Un filtre ou un tri simple sur une colonne JSON, binaire ou propre à PostgreSQL. |
| `WrongTarget` | Le pool n'est pas celui d'où le modèle a été lu. |
| `UntaggedTenantPool` | Un pool de tenant en mode schéma qui ne nomme pas son schéma. |
| `CredentialField` | Une vue ou une écriture qui nomme une colonne d'identifiants. |
| `SharedSchemaWrite` | Un modèle inscriptible dans un alias de schéma partagé. |
| `JsonPath` | Un chemin de clés JSON invalide. |
| `Undecided` | Une vue avec une action sans codename qui n'est pas publique. |
| `SearchOnDelete` | `delete` sur un query set qui utilise `search`. |
| `Catalog`, `Form`, `SchemaAlias`, `Query`, `Exec` | La lecture du catalogue, une valeur écrite, la carte d'alias, la requête ou le SQL a échoué. |

En REST, une table refusée ou inconnue donne le même 404 qu'un chemin que rien
ne sert, et une cellule qui ne se décode pas un 500, les deux dans le
[format d'erreur](api-conventions.md) de l'app.

**Backends.**

- PostgreSQL : tenants en mode schéma ; `timestamp` se lit en UTC et est en
  lecture seule ; les enums, domaines et `inet` ne sont pas pris en charge.
- MySQL : tenants en mode base ; les entiers non signés se lisent dans le type
  signé plus large suivant ; `SET` n'est pas pris en charge.
- SQLite : une colonne sans type n'est pas prise en charge ; les alias de schéma sont refusés.
