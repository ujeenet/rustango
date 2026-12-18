# Modèles à l'exécution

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
- Les vues sont mises en cache par pool et par table (`cache_cap`, 1024 par
  défaut). Après un `ALTER TABLE`, appelez `DynRouter::invalidate`, ou
  incrémentez la version de la ligne de spec ; une erreur d'une table
  modifiée (colonne absente, cellule illisible) retire aussi l'entrée.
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
