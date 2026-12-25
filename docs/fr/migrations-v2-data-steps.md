# Moteur de migrations v2 : étapes de données en Rust

Une étape de données déplace ou corrige des lignes dans une migration. Utilisez `data_sql` quand une instruction SQL suffit. Utilisez une étape Rust
(`data_rust`) quand il vous faut du code : couper un nom, appeler une fonction, lire une table pour en écrire une autre.

Une étape s'exécute dans la transaction propre de la migration, sur les définitions de tables telles qu'elles étaient à ce fichier, et non sur vos
modèles actuels. Voir [le moteur v2](migrations-v2.md) pour les verbes et
[la référence des opérations](migrations-v2-operations.md) pour les autres opérations.

## Écrire une étape

```sh
manage dbmigrate make --app customers --data-rust split_full_name \
  --tables customer --write customer.first_name,customer.last_name
```

`--tables` est la liste de lecture et `--write` la liste d'écriture (`table`, ou `table.column`). `make` écrit trois
choses :

- le fichier de migration `NNNN_split_full_name.json`, avec une opération `data_rust` ;
- le squelette de l'étape `data_steps/split_full_name.rs`, avec un test, et `pub mod split_full_name;` dans
  `data_steps/mod.rs`. Le dossier `data_steps/` se trouve à la racine du projet, à côté des dossiers d'apps ;
- une demande, une fois par projet, de compiler ce dossier depuis la racine de votre crate : `mod data_steps;`
  (ou `#[path = "../data_steps/mod.rs"] mod data_steps;` quand le dossier est à côté de `src/`).
  Il affiche cette ligne à chaque fois, même si vous l'avez déjà ajoutée.

L'opération dans le fichier :

```json
{"op": "data_rust", "v": 1, "id": "split_full_name_v1",
 "tables": {"read": ["customer"], "write": ["customer.first_name", "customer.last_name"]},
 "down": "rust"}
```

| Champ | Signification |
|---|---|
| `id` | Le nom de l'étape, associé au `#[data_step]` ci-dessous. Unique par app. Changez-le (`_v2`) pour un nouveau comportement. |
| `tables` | `read` et `write`. Une étape ne peut toucher que les tables listées ici ; une entrée d'écriture est aussi une lecture. |
| `down` | `"rust"` exécute le `down` de l'étape ; ou `{"noop": "<why>"}` ; ou `{"irreversible": "<why>"}`. |
| `batch` | Exécuter par lots, voir plus bas. |
| `undo` | `true` enregistre ce que l'étape change, pour que l'annulation puisse le remettre, voir plus bas. |
| `restores` | Entrées `table` ou `table.column` que le `down` de cette étape remet, de sorte qu'annuler un drop ultérieur de celles-ci n'exige pas `--accept-data-loss`. |
| `on_fresh` | `"run"` (par défaut) ou `"skip"` : laisser l'étape hors d'une installation sur une base vide. |

Sur une base vide, le moteur construit d'un coup le schéma final puis exécute les étapes `on_fresh: "run"`.
Si un fichier ultérieur modifie une table que l'étape utilise, ou si la chaîne contient une opération `raw_sql` ou `create_extension`, il exécute
les fichiers un par un à la place.

Un `down` `{"noop": ...}` passe `check` seulement si le fichier crée aussi ce que l'étape écrit (l'inverse
le supprime) ; sinon donnez un vrai `down`, ou faites taire `MV2-E028` avec une entrée `allow` accompagnée d'une raison.

## L'étape

```rust
use rustango::core::SqlValue;
use rustango::migrate::v2::{Batch, StepCtx, StepResult};

#[rustango::data_step(app = "customers", id = "split_full_name_v1")]
impl SplitFullName {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let rows = ctx.table("customer")?.query().order_by("id", false).fetch(ctx).await?;
        for row in rows {
            let id = row.key("id").expect("id");
            let full = match row.get("full_name") {
                Some(SqlValue::String(s)) => s.clone(),
                _ => String::new(),
            };
            let (first, last) = match full.trim().split_once(' ') {
                Some((f, l)) => (f.to_owned(), l.trim().to_owned()),
                None => (full.trim().to_owned(), String::new()),
            };
            ctx.table("customer")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("first_name", first.into()), ("last_name", last.into())])
                .await?;
        }
        Ok(batch.done())
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.table("customer")?
            .query()
            .update(ctx, &[("first_name", String::new().into()), ("last_name", String::new().into())])
            .await?;
        Ok(batch.done())
    }
}
```

`#[data_step(app, id)]` se place sur `impl Name`, déclare `pub struct Name;` pour vous et enregistre l'étape. `up` est
obligatoire, `down` facultatif. L'étape doit être compilée dans le binaire qui lance `dbmigrate` ; sinon,
`apply` et `check` s'arrêtent avec `MV2-E029` et nomment des ids proches. Deux étapes avec le même `(app, id)` sont refusées.

À savoir :

- **`ctx.table("name")`** donne la table telle qu'elle était à cette opération. Il refuse une table hors de `tables`, et une
  table absente de l'état à cette opération (`check` signale une telle entrée de `tables` par `MV2-E027`).
- **Les noms de colonnes sont les vrais noms de colonnes.** Un champ `ForeignKey<Customer>` nommé `customer` est la colonne
  `customer`, pas `customer_id`.
- **Lire :** `.query()` puis `filter_eq`, `filter_ne`, `filter_gt`, `filter_lt`, `filter_lte`, `filter_in`,
  `filter_is_null`, `order_by(column, desc)`, `limit(n)` (les filtres sont combinés par AND), puis `fetch(ctx)`,
  `count(ctx)` ou `exists(ctx)`. `fetch` renvoie des `HistRow` : `get(column)`, `key(column)`, `iter()`. Une cellule qui
  ne se lit pas comme le type de sa colonne est une erreur, jamais `NULL`.
- **Écrire :** `update(ctx, &[(column, value)])` et `delete(ctx)` sur une requête ; `insert`, `insert_ignore`,
  `upsert(ctx, &[conflict columns], row)` et `insert_many` sur la table. Un `update` de `table.column` exige cette
  entrée (ou la `table` entière) dans `write` ; `insert` et `delete` exigent la table entière. Les colonnes générées et scellées (sealed)
  refusent les écritures.
- **Les valeurs sont des `SqlValue` et ne font que s'élargir :** `I16` dans une colonne `i32` ou `i64`, `F32` dans `f64`, et `Null`
  dans une colonne nullable. Tout le reste (un `F64` dans un `decimal`, un `I64` dans un `i32`) est refusé :
  convertissez d'abord (par exemple avec `Decimal::from_f64`).
- **Clés automatiques :** laissez une clé entière automatique hors d'un insert. Pour en écrire une, appelez `.reset_sequence()` sur la table ;
  sur PostgreSQL, la séquence passe alors au-delà à la fin de l'unité. Une clé uuid automatique reçoit un uuid v7.
- **Pas de pools.** Tout appel qui prend le `Pool` de votre app (le `save()` d'un modèle, un queryset) échoue dans une étape avec
  « a migration data step cannot use a pool » ; l'étape lit et écrit uniquement par `ctx`.
- **Une instruction en échec empoisonne l'unité.** Si une instruction échoue et que l'étape continue, l'unité est quand même annulée.
  Pour récupérer volontairement, exécutez l'instruction risquée dans `ctx.savepoint(...)`, qui prend une closure
  renvoyant un future boxé : une erreur à l'intérieur revient au savepoint et l'unité continue.
- **Une panique** annule l'unité et laisse la migration reprenable.

### `ctx.raw`

`ctx.raw(template, binds, columns)` exécute une instruction SQL avec les mêmes marqueurs que `data_sql` : `{{t:table}}`,
`{{c:column}}` (ou `{{c:table.column}}`) et `{{?}}` pour la valeur suivante de `binds`. Avec `columns:
Some(("table", &["a", "b"]))` il renvoie les lignes, décodées comme ces colonnes de cette table ; avec `None` il ne renvoie
rien. Il refuse :

- un nom hors de `tables`, et une instruction qui écrit (après `UPDATE`, `INTO` ou `DELETE FROM`) une table que
  `write` n'a pas ;
- plus d'une instruction, et `PRAGMA` (sauf le `PRAGMA defer_foreign_keys` de SQLite) ;
- `BEGIN`, `COMMIT`, `ROLLBACK`, `START TRANSACTION`, `USE`, et tout `SET` qui survivrait à l'unité ou sur MySQL la
  validerait. Ce qui se termine avec l'unité s'exécute : `SET LOCAL`, `SET CONSTRAINTS` et `SET TRANSACTION` de
  PostgreSQL, variables utilisateur MySQL (`SET @x`) et tables temporaires ;
- sur MySQL, une instruction qui commence comme du DDL (`CREATE`, `ALTER`, `DROP`, `RENAME`, `TRUNCATE`, `GRANT`, ...),
  car MySQL la valide de lui-même. Écrivez-la comme une opération `raw_sql` avec `"tx": "autocommit"` et une sonde.

## Lots

Sans `batch`, `up` s'exécute une fois sur toute la table, dans une transaction, et renvoie `batch.done()`. Un déplacement long
demande des lots : ajoutez un `batch` à l'opération.

```json
{"op": "data_rust", "v": 1, "id": "restock_v1",
 "tables": {"read": ["stock_level"], "write": ["stock_level.qty"]},
 "down": "rust",
 "batch": {"table": "stock_level", "key": "id", "size": 10}}
```

Un déplacement par lots s'exécute pendant que `apply` tourne (ou pendant que le serveur démarre), et l'app attend qu'il se termine :
`check` avertit avec `MV2-W010`, et avec `MV2-W011` au-delà de la limite de lignes d'un déplacement long. Faites taire W010 avec une entrée `allow`
sur l'opération quand c'est voulu.

`key` est une colonne d'une table de `tables` : NOT NULL, unique à elle seule (la clé primaire, ou un index unique non
partiel), de type `i16`, `i32`, `i64`, `string` ou `uuid`. `size` vaut au moins 1. Une clé composite est refusée. Deux
réglages facultatifs ne changent rien au résultat : `sleep_ms` fait une pause entre les lots, et `max_batches_per_run` arrête
un `apply` en ligne de commande après ce nombre de lots (la prochaine exécution reprend ; le démarrage et les exécutions embarquées l'ignorent, pour que
`/ready` ne s'ouvre jamais sur un déplacement à moitié fait). `apply --max-duration <secs>` s'arrête aussi entre deux lots.

Chaque lot est sa propre transaction, et la clé atteinte est enregistrée dans la même. Le runner appelle `up` encore et encore :
lisez les lignes au-dessus de `batch.lo()`, au plus `batch.size()` d'entre elles, dans l'ordre des clés ; modifiez-les ; renvoyez
`batch.advance_to(last_key)`. `advance_to(None)` (aucune ligne) signifie terminé. Une clé qui n'avance pas est une erreur.

```rust
#[rustango::data_step(app = "inventory", id = "restock_v1")]
impl Restock {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.limit(i64::try_from(batch.size()).unwrap_or(i64::MAX)).fetch(ctx).await?;
        let mut last = None;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id.clone())
                .update(ctx, &[("qty", SqlValue::I32(qty + 5))])
                .await?;
            last = Some(id);
        }
        Ok(batch.advance_to(last))
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        // A down batch covers the keys above `lo` (all, if `None`) up to and including `hi`.
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.filter_lte("id", batch.hi().expect("a down batch has hi").clone()).fetch(ctx).await?;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("qty", SqlValue::I32(qty - 5))])
                .await?;
        }
        Ok(batch.done())
    }
}
```

En descendant, le runner parcourt depuis le haut la plage de clés que l'exécution vers l'avant a couverte, par tranches de `size`. Votre `down`
n'annule que les clés de `(lo, hi]` et renvoie `batch.done()` ; le runner l'appelle pour la tranche suivante. Un `down`
par lots qui ignore `hi` repasse sur les mêmes lignes à chaque tranche.

## Undo

Posez `"undo": true` et l'étape peut enregistrer ce qu'elle change. À l'annulation, le runner remet les anciennes valeurs, et
le `down` propre de l'étape ne s'exécute pas (gardez `"down": "rust"` et laissez `down` renvoyer `batch.done()`).

```rust
let old = o.get("total").cloned().unwrap_or(SqlValue::Null);
ctx.undo()?
    .update("orders", "id", id.clone(), "total", old, SqlValue::Decimal(total))
    .await?;
ctx.table("orders")?.query().filter_eq("id", id).update(ctx, &[("total", SqlValue::Decimal(total))]).await?;
```

`ctx.undo()` échoue si l'opération ne pose pas `undo`.

- `undo.insert(table, key_column, key)` : l'annulation supprime cette ligne.
- `undo.update(table, key_column, key, column, old, new)` : l'annulation remet l'ancienne valeur, sauf si la valeur n'est
  plus `new` (quelqu'un l'a modifiée depuis) ; dans ce cas la ligne est ignorée. Les valeurs se comparent telles que la
  colonne les stocke, pour chaque type : un `Decimal` relu avec une autre échelle (MySQL, SQLite) ou une heure coupée à la
  microseconde reste `new`.
- `undo.delete(table, key_column, &row)` : passez la ligne lue avant la suppression ; l'annulation la réinsère, sauf si
  une ligne portant cette clé est déjà revenue.

`undo` ne vaut que pour `data_rust` ; une opération `data_sql` avec `undo` est refusée.

## Pannes, nouvelles tentatives et reprise

- Une exécution interrompue brutalement (coupure de courant, `kill -9`) laisse la migration `running` ; `status` affiche `[~]`. Le prochain `apply`
  reprend. Une étape par lots continue au-dessus de la clé enregistrée, donc aucun lot n'est fait deux fois. Une étape sans lots s'est exécutée dans une
  transaction, donc rien n'en a été gardé et elle recommence. Écrivez quand même les étapes de façon que rejouer un lot
  soit sans danger : un timeout de verrou ou un deadlock (et sur SQLite, une base occupée) annule le lot et le relance,
  jusqu'à cinq fois avec une pause croissante.
- Une étape qui renvoie une erreur arrête `apply` avec cette erreur et laisse la migration `[!]` ou `[~]` dans `status`.
  Corrigez le code et relancez `apply`.
- Le ledger garde un hash du code source du bloc `impl` de chaque étape. Si vous changez le code d'une étape déjà
  appliquée, `apply` ne fait qu'avertir. Si vous changez celui d'une étape partielle ou en échec, `apply` refuse (`MV2-E032`) : lisez le
  changement, puis `apply --accept-step-change <step id> --reason "<why>"`. Les fonctions auxiliaires appelées par l'étape ne font pas partie du
  hash.
- `apply --plan` n'affiche que le nom de la migration pour une étape Rust : pas de SQL, car c'est le code qui décide. Un déplacement
  par lots reçoit en plus une ligne avec la table, la clé, la taille de lot et une estimation de lignes (marquée `MV2-W011` au-delà de la
  limite des déplacements longs).

## Tester une étape

`make --data-rust` écrit ce test à côté de l'étape :

```rust
#[tokio::test]
async fn down_restores_what_up_changed() {
    let Ok(url) = rustango::env::database_url_from_env() else { return };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("./migrations");
    let step = rustango::migrate::v2::testing::at_url(&url, &dir, "customers", "split_full_name_v1")
        .await
        .unwrap();
    step.assert_prefix_down().await.unwrap();
}
```

`testing::at_url` crée une base propre au test sur le serveur de `DATABASE_URL` (un fichier temporaire pour SQLite ; le
login doit pouvoir faire `CREATE DATABASE`), construit les tables telles qu'elles sont juste avant l'étape, aussi après un
squash, et lie l'étape enregistrée. La base disparaît à la fin du test, donc plusieurs tests partagent une URL, en
parallèle aussi. `testing::at(&pool, ...)` fait de même sur un pool que vous donnez, qui doit être une base vide.

| Méthode | Ce qu'elle fait |
|---|---|
| `pool()` | Le pool de la base : remplissez-la de lignes avec lui avant l'étape, et relisez-les après. |
| `up()` / `down()` | Exécutent l'étape une fois, comme une transaction qui valide, avec un lot de table entière (voir plus bas). |
| `dump()` | Chaque ligne des tables de `tables`, dans l'ordre des clés. |
| `assert_prefix_down()` | `up` puis `down` laisse les tables de `tables` comme elles étaient. |
| `assert_resume_equals_full()` | Une exécution interrompue avant son commit, puis relancée, finit là où finit une exécution complète. |

Le test généré part de tables vides : il ne prouve donc rien tant que vous n'y insérez pas de lignes avec `step.pool()`.

Une étape sans lots, et toute étape lancée par ces aides, reçoit un lot de table entière : `lo()` vaut `None` et `size()` vaut
`u64::MAX`. Bornez `size()` avant d'en faire un `LIMIT`, comme le fait l'exemple par lots ; un simple `size() as i64`
est négatif.
