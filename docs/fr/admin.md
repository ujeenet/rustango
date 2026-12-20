# L'admin

> **Vidéo de démo :** [L'admin en 8 minutes](https://www.youtube.com/watch?v=JYdRTRmiBA0) (en anglais) : deux modèles avec un bloc admin, migrations et données de démo, connexion, filtres, une erreur de formulaire corrigée puis enregistrée, une action groupée et un admin du personnel avec moins de droits.

**Rustango** génère une interface d'administration complète à partir de vos
modèles — un back-office prêt à l'emploi pour parcourir et modifier vos
données, mais avec **zéro boilerplate par modèle**. Ajoutez
`#[derive(Model)]`, montez l'admin une fois, et chaque modèle obtient une vue
liste avec recherche, filtres, tri, pagination et actions groupées ; un
formulaire de création/édition regroupé en fieldsets ; l'édition inline des
enfants ; une piste d'audit par ligne ; et une référence de modèle en direct.
Tout ce qui suit est configuré de manière déclarative dans un bloc
`admin(...)` sur le derive, ou avec une poignée de méthodes `Builder` et de
macros d'enregistrement au niveau du module.

[![L'admin auto-généré : une liste de posts avec des facettes de filtre, la recherche, des actions groupées et la pagination — tout à partir d'un seul bloc `admin(...)`](../img/admin.png)](../img/admin.png)

> **Source :** `rustango::admin` (les options du derive `admin(...)`, l'API
> `Builder` et les macros d'enregistrement) — derrière la feature `admin`
> (activée par défaut).
>
> **Version exécutable :** chaque fonctionnalité de cette page est illustrée
> dans un exemple testé et compilable à
> [`crates/rustango/examples/admin_demo`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/admin_demo).
> Les captures d'écran de cette page proviennent de cet exemple. Si un extrait
> semble incorrect, comparez-le à celui-ci.

> **Un terme nouveau ici ?** *modèle*, *fieldset*, *piste d'audit* — voir le
> [glossaire](glossary.md).

---

## Table des matières
- [Le monter](#le-monter) · [La page d'accueil](#la-page-daccueil)
- [Configurer un modèle : le bloc `admin(...)`](#configurer-un-modèle--le-bloc-admin)
- [La vue liste](#la-vue-liste) — colonnes, recherche, filtres, hiérarchie de dates, tri, pagination
- [Le formulaire de modification](#le-formulaire-de-modification) — fieldsets, widgets, édition des FK, champs prépeuplés et en lecture seule
- [Inlines](#inlines) · [Actions groupées](#actions-groupées) · [Piste d'audit](#piste-daudit)
- [Colonnes calculées et filtres personnalisés](#colonnes-calculées-et-filtres-personnalisés)
- [Vues personnalisées, querysets et permissions](#vues-personnalisées-querysets-et-permissions)
- [Authentification](#authentification) · [Accès staff](#accès-staff) · [Thème et image de marque](#thème-et-image-de-marque)
- [Référence `Builder`](#référence-builder) · [Référence des routes](#référence-des-routes)
- [La référence de modèle (`__docs`)](#la-référence-de-modèle) · [Essayer l'exemple](#essayer-lexemple)

---

## Le monter

> **L'admin est ouvert par défaut.** Il découvre et sert automatiquement
> *chaque* modèle — liste, création, édition, suppression — sans
> authentification jusqu'à ce que vous l'ajoutiez. Ne l'exposez pas
> publiquement avant d'avoir câblé la connexion : voir
> [Authentification](#authentification) ci-dessous.

L'admin est un `axum::Router` que vous construisez à partir d'un pool de base
de données et que vous nichez (« nest ») sous un chemin :

```rust
use rustango::admin;

let admin_router = admin::Builder::new(pool.clone())
    .title("Admin Demo")
    .subtitle("rustango auto-admin showcase")
    .admin_prefix("/admin")          // MUST match the nest path below
    .build();

let api = axum::Router::new().nest("/admin", admin_router);
```

L'auto-admin découvre **automatiquement** chaque `#[derive(Model)]` de votre
binaire via le registre `inventory` — vous n'enregistrez pas les modèles un
par un. Ouvrez `http://localhost:8080/admin` et ils apparaissent regroupés
dans la barre latérale.

> **`admin_prefix` doit être égal au chemin de nesting.** L'admin construit
> ses liens et les actions de formulaire à partir de `admin_prefix` (par
> défaut `/__admin`). Si vous nichez sous `/admin` mais laissez le préfixe par
> défaut, chaque lien renvoie une 404. Réglez-les de façon identique.

> **Lier le registre.** L'enregistrement inventory n'est lié dans le binaire
> final que si les types de modèles sont référencés quelque part. Un crate
> bibliothèque dont les modèles ne sont pas utilisés ailleurs peut avoir
> besoin d'un petit coup de pouce `let _ = std::any::type_name::<Post>();`
> dans `main` (c'est ce que fait l'exemple) — sinon le linker les élimine et
> ils n'apparaissent jamais.

### La page d'accueil

La racine de l'admin (`GET /<prefix>`) liste chaque modèle enregistré,
regroupé par app, avec le nom de table et le nombre de champs de chaque
modèle — plus un flux **Actions récentes** des derniers changements audités.

[![La page d'accueil de l'admin : chaque modèle enregistré regroupé par app avec le nombre de tables et de champs, et un flux d'activité des actions récentes](../img/admin-home.png)](../img/admin-home.png)

---

## Configurer un modèle : le bloc `admin(...)`

Tout ce qui concerne l'apparence d'un modèle est réglé dans un bloc
`admin(...)` sur le derive. Voici le `Post` de démonstration de l'exemple, qui
exerce presque tous les réglages :

```rust
#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(
        list_display       = "id, title, author_id, status, view_count, published_at",
        list_display_links = "id, title",
        list_filter        = "status, author_id",
        search_fields      = "title, body",
        search_help_text   = "Search posts by title or body",
        ordering           = "-published_at",
        list_per_page      = 10,
        date_hierarchy     = "published_at",
        fieldsets          = "Content: title, slug, body, status | Publishing: author_id, published_at, view_count",
        actions            = "publish, archive",
    ),
    audit(track = "title, body, status"),
)]
pub struct Post { /* … */ }
```

`display = "title"` (sur le modèle, en dehors de `admin(...)`) définit le
libellé humain utilisé partout où une ligne est référencée — les colonnes FK
dans les listes d'autres modèles, le fil d'Ariane, le titre de la page de
détail.

### Toutes les options `admin(...)`

| Clé | Exemple | Ce que ça fait |
|---|---|---|
| `list_display` | `"id, title, status"` | Colonnes affichées dans la liste, dans l'ordre. Les colonnes FK affichent la valeur `display` de la cible. Les colonnes calculées (voir plus bas) peuvent être nommées ici. Vide = chaque champ scalaire. |
| `list_display_links` | `"id, title"` | Quelles cellules de `list_display` renvoient vers la page de détail. Doit être un sous-ensemble de `list_display`. |
| `list_filter` | `"status, author_id"` | Cartes de facettes dans la colonne de droite — valeurs distinctes + compteurs, cliquez pour filtrer. Fonctionne sur les colonnes scalaires et FK. |
| `search_fields` | `"title, body"` | Champs que la boîte de recherche `?q=` compare (`ILIKE`/`LIKE` insensible à la casse). |
| `search_help_text` | `"Search by title"` | Légende affichée à côté de la boîte de recherche. |
| `ordering` | `"-published_at, id"` | Tri par défaut. Préfixe `-` = DESC ; nu = ASC. Plusieurs clés séparées par des virgules. |
| `list_per_page` | `10` | Taille de page (par défaut 50). |
| `date_hierarchy` | `"published_at"` | Bandeau de forage année → mois → jour au-dessus de la liste, sur une colonne Date/DateTime. |
| `fieldsets` | `"Content: title, body \| Meta: status"` | Regroupe le formulaire de modification en sections titrées. La barre `\|` sépare les sections, la virgule sépare les champs ; la légende `Title:` est optionnelle. |
| `actions` | `"publish, archive"` | Actions groupées proposées dans le sélecteur d'actions de la liste (chacune nécessite un gestionnaire enregistré — voir [Actions groupées](#actions-groupées)). |
| `readonly_fields` | `"created_at"` | Champs affichés en texte (sans saisie) sur le formulaire de modification. |
| `raw_id_fields` | `"author_id"` | Champs FK édités via une saisie d'id brut + un lien de recherche (bien adapté aux grandes tables cibles). |
| `autocomplete_fields` | `"author_id"` | Champs FK édités via un typeahead Ajax adossé à l'endpoint `__autocomplete` de la cible. |
| `prepopulated_fields` | `"slug:title"` | Remplit automatiquement un champ en slugifiant un autre au fur et à mesure de la saisie (`target:source` ; combinez les sources avec `+`). |
| `list_select_related` | `"all"` / `"none"` / `"author_id"` | Contrôle la JOIN automatique des colonnes FK dans la requête de liste. `"all"` (par défaut) joint chaque FK ; `"none"` désactive ; une liste CSV restreint aux FK nommées. |
| `formfield_overrides` | `"status:textarea"` | Remplace le widget de formulaire d'un champ (`field:widget`) — voir le [tableau des widgets](#widgets-de-formulaire). |
| `actions_on_top` | `true` | Affiche la barre d'actions groupées au-dessus de la liste (par défaut `true`). |
| `actions_on_bottom` | `false` | Affiche une seconde barre d'actions sous la liste (par défaut `false`). |

---

## La vue liste

`GET /<prefix>/<table>` affiche la liste. À partir du seul bloc `admin(...)`
ci-dessus, vous obtenez des colonnes triables, une boîte de recherche avec son
texte d'aide, les cartes de facettes statut/auteur avec des compteurs en
direct, le forage par date, la pagination à 10 par page, et le sélecteur
d'actions publier/archiver.

**Filtrage.** Cliquez sur une valeur dans une carte de facette `list_filter`
pour restreindre la liste ; le filtre actif s'affiche sous forme de puce avec
un lien **effacer**, et le nombre de lignes ainsi que les compteurs de
facettes se mettent à jour. Les filtres, la recherche, le tri et la hiérarchie
de dates se combinent tous dans la chaîne de requête et peuvent être associés.
`?<field>=` ne fonctionne que sur une colonne `list_filter`, affichée, FK ou
parent d'inline, jamais sur une colonne secrète, et `?<field>__isnull=1` liste
les lignes NULL, `?<field>__isempty=1` celles au texte vide.

Une carte de facette affiche jusqu'à 15 valeurs ; les autres se replient dans
un lien « +N de plus » (`?facet_show_all=<field>`), qui en liste au plus 200.

[![La liste des posts filtrée par status=published : une puce de filtre actif, la facette correspondante mise en évidence, la boîte de recherche et le sélecteur d'actions groupées](../img/admin-list-filtered.png)](../img/admin-list-filtered.png)

**Tri.** L'ordre de la liste vient de l'option `ordering` de l'admin. Les en-têtes
de colonne ne trient pas et `?sort=` est ignoré.

**Pagination.** `list_per_page` fixe la taille de page ; naviguez avec
`?page=N` ; une page au-delà de la ligne 100 000 (liste et journal d'audit)
répond 400, affinez avec la recherche ou les filtres. Pour les très grandes tables, enregistrez-les avec
`Builder::skip_count_for([...])` pour éviter le `SELECT COUNT(*)` (le
pagineur affiche alors « Page N » sans total global) ; un `?count=skip` par
requête fait la même chose ponctuellement. Une telle table n'affiche pas non
plus les facettes `list_filter` ni les tranches de la hiérarchie de dates (seul
le fil d'Ariane reste), car chacune lit toute la table.

**Recherche.** Quand `search_fields` est défini, une boîte de recherche
apparaît et fait correspondre ces champs avec `ILIKE` (PostgreSQL) / `LIKE`
(MySQL, SQLite). `search_help_text` s'affiche comme légende.

**Hiérarchie de dates.** Avec `date_hierarchy` défini, un fil d'Ariane
année → mois → jour se place au-dessus du tableau ; forer dans cette
hiérarchie ajoute des filtres de plage semi-ouverte sur cette colonne en
utilisant l'extraction de date tri-dialecte (PostgreSQL `EXTRACT`, MySQL,
SQLite `strftime`).

---

## Le formulaire de modification

`GET /<prefix>/<table>/new` (création) et `GET /<prefix>/<table>/<pk>/edit`
(édition) affichent le formulaire. `fieldsets` regroupe les saisies en
sections titrées ; sans lui, tous les champs modifiables apparaissent en un
seul bloc.

Un formulaire de création qui omet une colonne obligatoire (not null, sans valeur par
défaut) ne pourrait jamais enregistrer : la construction de l'admin panique et nomme le
modèle et la colonne. Une table `read_only` est exemptée.

[![Le formulaire de modification de Post regroupé en fieldsets Content et Publishing, chaque champ avec le widget de saisie adapté à son type](../img/admin-fieldsets.png)](../img/admin-fieldsets.png)

Soumettre un formulaire valide la saisie, écrit la ligne, enregistre une
entrée d'audit, et redirige vers la vue **détail** en lecture seule
(`GET /<prefix>/<table>/<pk>`), qui affiche chaque champ ainsi que les
inlines et la carte d'audit (ci-dessous). Les boutons **Éditer** et
**Supprimer** de la page de détail mènent au formulaire et à la confirmation
de suppression.

### Widgets de formulaire

Chaque champ affiche une saisie correspondant à son type par défaut —
`<input type="number">` pour les entiers, `type="date"`/`datetime-local` pour
les dates, `type="checkbox"` pour les booléens, un `<textarea>` pour les
chaînes longues, et ainsi de suite.
Une colonne FK est une saisie simple (voir plus bas).
Un champ `choices` ou `text_enum` est un `<select>` de ses valeurs ; toute autre
valeur envoyée est refusée avec une erreur de formulaire.
Remplacez-le par champ avec `formfield_overrides = "field:widget"` :

| Widget | S'applique à | Affiche |
|---|---|---|
| `textarea` | String | `<textarea>` multi-lignes |
| `password` | String | `<input type="password">` |
| `email` | String | `<input type="email">` |
| `url` | String | `<input type="url">` |
| `color` | String | `<input type="color">` |
| `slug` | String | saisie texte avec un motif de slug |
| `ipaddress` | String | saisie texte avec un motif d'IP |
| `json` | Json | `<textarea>` monospace |
| `hidden` | any | `<input type="hidden">` |

### Éditer les clés étrangères

Les colonnes FK ont trois modes d'édition :

- **Par défaut** — une simple saisie de l'id cible.
- **`raw_id_fields`** — une simple saisie d'id plus un lien de recherche ;
  préférable quand la table cible est trop grande pour être recherchée à la
  main.
- **`autocomplete_fields`** — une saisie avec `<datalist>` qui récupère des suggestions en interrogeant les
  `search_fields` du modèle cible via
  `GET /<prefix>/<target>/__autocomplete?q=…`.

Les champs plusieurs-à-plusieurs ne sont pas modifiables dans l'admin. Le formulaire n'a pas
de champ pour une relation `m2m(...)` : un enregistrement laisse ses lignes de jonction telles
quelles. Modifiez-les dans le code avec l'accesseur de la relation, par exemple
`product.tags_m2m().set(...)`.

### Champs prépeuplés et en lecture seule

`prepopulated_fields = "slug:title"` émet du JS côté client qui slugifie le
champ source vers la cible au fur et à mesure de la saisie (combinez
plusieurs sources avec `+`, p. ex. `"slug:section+title"`).
`readonly_fields` affiche les champs nommés en texte échappé sur le
formulaire au lieu de saisies.

---

## Inlines

Les inlines affichent les lignes d'un modèle enfant directement sur la page du
parent, si bien que les deux se modifient dans un seul formulaire. Enregistrez-en
un au niveau du module :

```rust
rustango::register_admin_inline!(
    parent = "posts",
    child  = "comments",
    fk     = "post_id",                                     // child column → parent PK
    kind   = rustango::admin::inlines::InlineKind::Tabular, // or Stacked
    label  = "Comments",
    fields = &["author_name", "body", "created_at"],
);
```

Sur la page **détail** du parent, les enfants s'affichent sous forme de
tableau en lecture seule ; sur la page **édition**, ils deviennent un
FormSet modifiable (ajouter / modifier / supprimer des lignes sur place).
Options : `kind` (`Tabular` — une ligne de tableau par enfant, ou `Stacked` —
un fieldset par enfant), `label`, `fields` (par défaut : chaque scalaire sauf
la FK), `extra` (lignes vierges proposées pour l'ajout), `max_num`, et
`readonly_fields`.

[![La page de détail d'un post : champs en lecture seule, le tableau inline Comments, et la carte de piste d'audit montrant l'entrée de création sous forme de diff JSON](../img/admin-detail.png)](../img/admin-detail.png)

Pour les lignes enfants rattachées par une clé étrangère générique (paire
type-de-contenu + pk-d'objet) plutôt que par une seule colonne FK, utilisez
`register_admin_inline_generic!(parent, child, ct = "content_type_id", pk =
"object_pk", …)` — les mêmes options par ailleurs.

---

## Actions groupées

Nommez les actions dans `admin(actions = "...")`, puis enregistrez un
gestionnaire par action sur le `Builder`. Le gestionnaire reçoit un `ActionCtx` :
la transaction d'écriture de l'admin, les clés primaires des lignes sélectionnées
qui ont passé les vérifications de droits, l'utilisateur pour qui elles ont
tourné et (avec tenancy) le tenant :

```rust
use rustango::admin::{ActionPerm, AdminError};
use rustango::core::SqlValue;

let admin_router = admin::Builder::new(pool)
    .register_action("posts", "publish", ActionPerm::Change, |mut ctx| {
        Box::pin(async move {
            let query = Post::objects()
                .filter("id__in", SqlValue::List(ctx.pks().to_vec()))
                .update()
                .set("status", "published")
                .compile()
                .map_err(|e| AdminError::Internal(e.to_string()))?;
            rustango::sql::update_tx(&query, ctx.tx()).await?;
            Ok(())
        })
    })
    .register_action("posts", "archive", ActionPerm::Change, /* … */)
    .build();
```

Choisissez les lignes avec les cases à cocher, sélectionnez l'action dans le
sélecteur, et soumettez (`POST /<prefix>/<table>/__action`).
`delete_selected` est intégré — vous ne l'enregistrez pas. Un nom d'action
listé dans `admin(actions = ...)` sans gestionnaire enregistré n'apparaît
simplement pas.

`ActionPerm::Change` vérifie l'action comme une modification : `{table}.change`
plus un hook d'objet nommé d'après l'action. Une action qui supprime doit
passer `ActionPerm::Delete`, pour qu'elle exige `{table}.delete` et exécute le hook `delete` à la place. Elle
exige toujours `{table}.change`, et elle est auditée et signalée comme une
modification.

Le gestionnaire écrit via `ctx.tx()`, donc ses écritures et leurs lignes
d'audit sont validées ou annulées ensemble. N'écrivez que via cette
transaction : une seconde connexion peut bloquer un pool SQLite à une seule
connexion. `ctx.actor()` est qui a lancé l'action ; `ctx.method()`, `ctx.path()`
et `ctx.client_ip()` décrivent la requête. La requête brute (cookies compris) est
derrière `ctx.raw_request_parts_with_credentials()` : gardez-la hors des logs.

---

## Piste d'audit

Ajoutez `audit(track = "field1, field2")` à un modèle et chaque création,
mise à jour et suppression est enregistrée dans la table
`rustango_audit_log` (créée pour vous lors de l'exécution de `migrate`).
`track` sélectionne les champs capturés dans le diff (omettez-le pour suivre
tous les scalaires). Les écritures de l'admin, lignes inline comprises, sont
journalisées pour tout modèle : pour un modèle `audit(...)` dans la transaction
de l'écriture, si bien qu'une entrée en échec annule l'écriture ; pour tout autre
modèle au mieux, après le commit.

```rust
#[rustango(table = "posts", audit(track = "title, body, status"))]
```

Chaque entrée stocke la table, la clé primaire, l'opération, la source, un
diff par champ (`{before, after}`) en JSON, l'acteur, un horodatage, et une
empreinte inviolable. Deux endroits l'exposent :

- La **page de détail** du modèle gagne une carte **Piste d'audit** listant
  les changements récents (qui, quand, et le diff), avec un lien **Voir
  l'historique complet** (visible dans la [capture de détail](#inlines)
  ci-dessus).
- Les entrées d'une ligne sont classées sous le texte canonique de sa clé : `/posts/007`
  et `/posts/7` partagent un historique.
- La vue **Activité** de la barre latérale (`GET /<prefix>/__audit`) est un
  flux transversal, du plus récent au plus ancien, avec des cartes de
  facettes par entité / opération / source et un formulaire de nettoyage pour
  purger les entrées plus anciennes que N jours (lui-même enregistré comme
  une entrée d'audit).
  Chaque carte de facette affiche jusqu'à 15 valeurs plus la valeur active ;
  « +N de plus » (`?facet_show_all=<col>`) en liste au plus 200, donc filtrez
  le flux pour atteindre les autres.

[![Le flux Activité : chaque changement audité à travers les modèles avec des diffs JSON, des cartes de facettes par table/opération/source, et un formulaire de nettoyage](../img/admin-audit.png)](../img/admin-audit.png)

---

## Colonnes calculées et filtres personnalisés

Quand le bloc déclaratif ne suffit pas, deux macros au niveau du module
étendent la vue liste :

**Colonnes calculées** — une colonne dérivée, hors base de données :

```rust
rustango::register_admin_computed!(
    "posts", "word_count", "Words",
    |row| row.get("body").and_then(|v| v.as_str())
             .unwrap_or_default().split_whitespace().count().to_string(),
);
// then add `word_count` to admin(list_display = "...").
```

La closure reçoit la ligne comme `serde_json::Value` et renvoie du HTML
pré-échappé. Une forme à 5 arguments ajoute `link = |row| Option<String>`
pour envelopper la cellule dans un `<a>`.

**Filtres de liste personnalisés** — une logique de filtrage que les
facettes automatiques ne peuvent pas exprimer :

```rust
fn by_status(value: &str) -> Vec<rustango::core::Filter> { /* map value → predicates */ }

rustango::register_admin_list_filter!(
    "posts", "status", "Status",
    &[("draft", "Drafts"), ("published", "Published")],   // (value, label) choices
    by_status,                                            // fn(&str) -> Vec<Filter>
);
```

---

## Vues personnalisées, querysets et permissions

Trois macros d'enregistrement supplémentaires se greffent sur le comportement
d'un modèle enregistré :

- **Pages d'admin personnalisées** —
  `register_admin_view!("posts", "duplicate", Method::POST, "Duplicate", handler)`
  monte une page/action supplémentaire à `/<prefix>/posts/duplicate`. Le
  gestionnaire est une `fn(Pool, Request) -> Response` asynchrone. (Les
  suffixes réservés comme `new`, `__action`, `__autocomplete`, `{pk}`,
  `{pk}/edit`, `{pk}/delete` sont ignorés avec un avertissement.) Sous
  `with_user_perms`, un GET demande `{table}.view` et un POST/PUT/PATCH/DELETE
  `{table}.change` ; ajoutez `perm = "publish"` pour exiger `{table}.publish`.
  [Plus bas](#une-page-à-vous-dans-le-cadre-de-ladmin) : l'afficher dans le cadre de l'admin.
- **Restriction de queryset** —
  `register_queryset_scope!("posts", hook)` où
  `hook: fn(&Parts) -> Vec<Filter>` restreint ce qu'une requête peut voir
  (p. ex. seulement les lignes de l'utilisateur courant). Plusieurs hooks sur
  une table se combinent. Une création, une modification ou une ligne inline dont une FK
  vise une ligne cible que ses hooks, le soft delete ou le hook `view` cachent est refusée
  avec « no such object ».
- **Permissions au niveau de la ligne** —
  `register_object_permission!("posts", "change", check)` où
  `check: fn(&Parts, Option<&Value>) -> bool` autorise ou refuse par ligne.
  Les gestionnaires intégrés consultent les actions `add`, `change`,
  `delete` et `view` ; plusieurs hooks se combinent avec un ET logique. Une
  création, une édition ou une ligne inline dont la ligne enregistrée serait
  masquée par le hook `view` donne un 403 qui n'écrit rien. Les éditions,
  suppressions et actions groupées jugent la ligne verrouillée dans la
  transaction d'écriture. Un hook `view` masque aussi des lignes dans la liste, l'autocomplétion, les noms
  des facettes FK et les noms des cellules FK. La liste l'exécute sur chaque
  ligne que ses filtres et sa recherche retiennent : les totaux, les facettes,
  les tranches de dates et la recherche excluent donc les lignes masquées ;
  au-delà de 10 000 lignes (`Builder::view_hook_scan_cap`), elle les retient à
  la place. Un hook de queryset fait cela en SQL et passe à l'échelle.
- **Champs secrets** — un champ avec le widget `password`
  (`formfield_overrides = "x: password"`) n'affiche jamais sa valeur et n'est
  jamais recherché, filtré ni utilisé en facette. Rien d'autre ne marque un
  secret : donnez aussi ce widget aux champs `token` / `api_key`.

Pour un contrôle d'accès plus grossier basé sur des codenames,
`Builder::with_user_perms([...])` conditionne chaque table sur
`{table}.view` / `.add` / `.change` / `.delete` : l'absence de `view` masque
le modèle et renvoie une 403 nommant `{table}.view` à un utilisateur connecté (404 sans connexion) sur les accès directs, l'absence de `change` le
rend en lecture seule, et l'absence de `add` / `delete` retire ces boutons.

### Une page à vous dans le cadre de l'admin

Une vue personnalisée peut renvoyer n'importe quelle réponse. Pour que sa page
ressemble au reste de l'admin (barre latérale, marque, messages), demandez à la
requête son `AdminViewCtx` et laissez-le afficher la page :

```rust
use axum::response::{IntoResponse, Response};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
use rustango::sql::Pool;

async fn stats(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response(); // not an admin request
    };
    let mut body = AdminHtml::text("42 posts, 3 drafts");
    if ctx.holds("posts", "publish") {
        body = body
            .push(AdminHtml::trusted(r#"<form method="post" action=""#))
            .push(AdminHtml::text(&ctx.url("/posts/publish-all")))
            .push(AdminHtml::trusted(r#"">"#))
            .push(ctx.csrf_input())
            .push(AdminHtml::trusted(
                "<button>Publish the drafts</button></form>",
            ));
    }
    ctx.render(AdminPage::new("Post statistics", body))
}

rustango::register_admin_view!("posts", "stats", Method::GET, "Statistics", stats);
```

- **Qui entre** ne change pas : l'admin vérifie d'abord la session et le codename
  de la vue. Ensuite seulement la requête porte un `AdminViewCtx` ; partout
  ailleurs `from_extensions` renvoie `None`.
- **`holds(table, codename)`** interroge la vérification des permissions de
  l'admin lui-même. Un superutilisateur a tout, et un refus personnel l'emporte sur
  le droit d'un rôle. C'est `false` pour une table que cet admin ne montre pas, et
  pour `add`, `change` et `delete` sur une table en lecture seule. Vérifiez-le
  encore dans la vue qui fait le travail : cacher un bouton n'empêche personne
  d'envoyer la requête.
- **`AdminHtml`** a deux entrées. `text` échappe ; utilisez-le pour chaque valeur
  venant d'un utilisateur ou de la base. `trusted` écrit le balisage tel quel ;
  réservez-le à votre propre balisage ou à un modèle qui échappe ses valeurs.
- **`csrf_input()`** va dans chaque formulaire envoyé à l'admin. Un `<script>` ou
  `<style>` en ligne a besoin de `nonce="{csp_nonce()}"` sous une politique de
  sécurité du contenu stricte.
- `AdminPage` accepte aussi `with_subtitle`, `with_crumbs` (liens vers les pages
  parentes, avec `AdminCrumb::new(label, url)`) et `with_status`, par exemple 422
  pour un formulaire réaffiché avec ses erreurs.
- **Vos pages seulement.** Avec `#[rustango(access = "own_pages")]` sur le modèle,
  l'admin n'a ni liste, ni formulaire, ni suppression, ni action groupée pour la
  table, même pour un superutilisateur. Vos vues peuvent alors prendre leurs
  chemins : `""` est la page que la barre latérale ouvre, `"new"` le lien
  d'ajout, `"{id}"` une ligne. Les noms de permission marchent comme avant.
- **`read_only(table)`** dit si l'admin y est en lecture seule pour tous.
  Demandez-le avant une écriture qui exige une permission à vous, comme `publish`.

---

## Authentification

Par défaut, l'admin est **ouvert** — quiconque peut y accéder peut l'utiliser.
Verrouillez-le de l'une des deux façons suivantes :

- **Authentification par session (intégrée).** `Builder::with_session_auth(secret)`
  monte `/login` + `/logout` (et une page optionnelle de changement de mot de
  passe `/account/password`) et enveloppe chaque autre route dans un
  middleware qui redirige les requêtes anonymes vers le formulaire de
  connexion. Les identifiants vivent dans la table
  `rustango_admin_users` (`username`, `password_hash` argon2,
  `is_superuser`, `active`, `created_at`) ; changer un mot de passe révoque
  les autres sessions de cet utilisateur. Une double authentification TOTP
  optionnelle est disponible derrière la feature `totp`, avec l'inscription
  sous `/account/totp`.

  ```rust
  let admin = admin::Builder::new(pool)
      .with_session_auth(session_secret)
      .secure_cookies(true)              // HTTPS-only cookie in production
      .build();
  ```

- **Le protéger avec votre propre authentification.** Laissez l'admin ouvert
  et placez une authentification HTTP Basic, OAuth2, ou un SSO d'entreprise
  devant le chemin de nesting avec votre propre middleware.
  L'admin ne monte le CSRF qu'avec l'auth par session, et le navigateur renvoie
  l'auth Basic de lui-même, donc les mutations d'un admin en Basic sont falsifiables
  cross-site ; voir [Sécurité → CSRF](security.md#se-protéger-contre-le-csrf).
  [Prise en main, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt) montre comment
  construire un tel middleware, avec des jetons Bearer pour une API.

Lorsque l'authentification par session est active, le pied de la barre latérale
affiche une ligne **« Connecté en tant que _username_ »** et un bouton
**Déconnexion** (un formulaire `POST`). Les admins autonomes postent vers
`{admin_prefix}/logout` par défaut ; un admin de tenant se trouve derrière la
route de déconnexion propre à la couche de multi-tenancy, alors pointez le
bouton dessus avec `Builder::logout_url`. La déconnexion horodate le
`sessions_revoked_at` de l'utilisateur, ce qui termine ses sessions sur chaque
appareil :

```rust
let admin = admin::Builder::new(pool)
    .with_session_auth(session_secret)
    .logout_url("/staff-logout")       // POST target for the sidebar Logout button
    .build();
```

Le builder d'admin de tenant câble cela automatiquement sur son
`RouteConfig::logout_url`, de sorte que le bouton atteint toujours une route qui
existe.

L'admin refuse une modification qui décoche **active** sur la propre ligne de
l'utilisateur connecté, comme la console opérateur : demandez à un autre admin.

Décocher **active** dans l'admin horodate aussi `sessions_revoked_at`. Une
écriture ORM directe sur `active` ne le fait pas ; dans votre propre code,
utilisez `rustango::auth::signed_cookie::deactivate::<AdminUser>(&pool, id)` (ou
`Operator`, `User`), pour qu'une réactivation ultérieure ne ranime aucun ancien
cookie.

---

## Accès staff

Par défaut, seuls les superutilisateurs peuvent se connecter à un admin avec
`with_session_auth`. Activez la feature `admin-staff` pour laisser entrer
d'autres utilisateurs admin, chacun limité à ce que ses rôles accordent. Elle
ajoute quatre tables (`rustango_admin_roles`, `rustango_admin_role_permissions`,
`rustango_admin_user_roles`, `rustango_admin_user_permissions`) via l'app
système `rustango_admin_staff` ; lancez `migrate` après l'avoir activée. Elle
ne demande pas la tenancy.

Choisissez qui entre avec `Builder::console_access(rule)` :

| Règle | Qui se connecte |
|---|---|
| `ConsoleAccess::SuperusersOnly` | Les superutilisateurs seulement (par défaut). |
| `ConsoleAccess::AccessAdmin` | Les superutilisateurs et les utilisateurs qui ont `auth.access_admin`. |
| `ConsoleAccess::AnyActiveUser` | Tout utilisateur admin actif. Refusé par `build()` au niveau prod. |

Un utilisateur refusé ne reçoit pas de cookie : le formulaire de connexion dit
ce qui manque. `console_access` et `with_user_perms` fixent tous deux la façon
dont l'admin vérifie l'accès ; le dernier appel l'emporte.

Ce que voit un utilisateur staff :

- Un modèle apparaît s'il a `{table}.view`. Un accès direct à un modèle caché
  reçoit un 403 qui nomme le codename. Créer, modifier et supprimer demandent
  `{table}.add` / `.change` / `.delete` ; une écriture refusée est un 403 qui
  nomme `{table}.{action}`.
- Sans rien de partagé, il voit « No models are shared with you yet ».
- Un refus (`granted = false` sur une permission utilisateur) l'emporte sur
  tout rôle.
- Les changements valent dès la requête suivante ; pas besoin de se déconnecter.
- Les tables réservées à l'admin (utilisateurs admin, réglages SSO, tables de
  droits d'autres features) restent réservées aux superutilisateurs, quoi
  qu'accorde un rôle. Listez celles que le staff peut atteindre avec
  `Builder::staff_tables([...])`. Les tables de droits du staff s'atteignent
  par codename, pour déléguer la gestion des rôles.
- Un utilisateur staff ne peut pas accorder plus qu'il n'a, ni changer ses
  propres droits, ni renommer ou supprimer un rôle géré. Les codenames que
  l'admin ne connaît pas sont refusés ; les formulaires de permissions
  proposent une liste des codenames connus.

La migration crée un rôle géré `staff` qui a `auth.access_admin`. Gérez les
rôles en ligne de commande (lancez d'abord `migrate` : les commandes créent les tables manquantes, mais seule la migration crée `staff`) :

```bash
cargo run -- create-admin-role editors --perm auth.access_admin --perm post.view --perm post.change
cargo run -- create-admin alice --role editors
cargo run -- grant-admin-role bob editors
cargo run -- list-admin-roles --user bob
```

Les commandes sont dans [manage](manage.md). Les rôles se modifient aussi dans
l'admin lui-même.

En code, appelez `admin::Builder::new(pool).with_session_auth(secret).console_access(ConsoleAccess::AccessAdmin).staff_tables(["invoice"])` avant `build()` (`ConsoleAccess` est dans `rustango::admin::access` ; `invoice` désigne un modèle de l'app avec `access = "admin_only"`).

**Erreurs.** Une table que l'utilisateur ne peut pas voir ou écrire répond 403
avec `AdminError::MissingPermission { table, action }`. Une attribution qu'un
utilisateur staff ne peut pas faire est refusée avec `GrantRefusal` (`NotHeld`,
`OwnGrants`, `UnknownCodename`, `Managed`, …), affiché sur le formulaire.
`ConsoleAccess::AnyActiveUser` avec l'auth par session panique au `build()` sur le tier prod.

**Tenancy.** `admin-staff` est pour l'admin nu et ses `rustango_admin_users`.
L'admin de tenant utilise les rôles et attributions propres à chaque tenant
([Permissions](auth-backends.md#permissions--require_perm)) ; `console_access` y
prend les mêmes valeurs `ConsoleAccess`.

**Backends.** Les quatre tables et les contrôles sont les mêmes sur PostgreSQL,
MySQL et SQLite. Les codenames se comparent exactement, donc `Post.view` n'est
pas `post.view`.

---

## Thème et image de marque

| Méthode | Effet |
|---|---|
| `.theme_mode("light" \| "dark" \| "auto")` | Thème de couleur par défaut (définit `data-theme` sur `<html>`). |
| `.title(s)` / `.subtitle(s)` | Texte d'en-tête de la barre latérale. |
| `.brand_logo_url(url)` | Logo affiché au-dessus du titre. |
| `.brand_name(s)` / `.brand_tagline(s)` | Surcharges par tenant du titre/sous-titre. |
| `.primary_color("#2c6fb0")` | Couleur de marque : boutons, liens et élément de menu actif. Le texte dessus passe au sombre quand le blanc serait peu lisible. |
| `.tenant_brand_css(css)` | Un bloc CSS `:root{…}` de variables déjà construit, inliné pour des palettes par tenant. |
| `.from_settings(pool, &settings)` | Construit l'image de marque + la visibilité à partir des sections `[admin]` / `[brand]` de votre fichier de configuration ; voir ci-dessous. |

### Configuration : `[admin]` et `[brand]`

`Builder::from_settings(pool, &settings)` lit `[admin]` depuis
`config/default.toml` ou `config/<env>_settings.toml`, et se replie sur
`[brand]` pour l'habillage. Le `urls.rs` d'un projet généré l'appelle déjà. Les
appels au `Builder` faits après lui l'emportent toujours.

```toml
[admin]
title            = "Acme Admin"
subtitle         = "Back office"
logo_url         = "/static/acme-logo.png"
theme_mode       = "auto"           # auto | light | dark
url_prefix       = "/admin"
allowed_tables   = []               # empty = every registered model
read_only_tables = ["orders"]
```

| Clé | Défaut | Repli sur | Rôle |
|---|---|---|---|
| `title` | `Rustango Admin` | `[brand] name` | Titre de la barre latérale et `<title>` de la page |
| `subtitle` | aucun | `[brand] tagline` | Ligne sous le titre |
| `logo_url` | aucun : pas de logo | `[brand] logo_url` | Image à côté du titre |
| `theme_mode` | `auto` | `[brand] theme_mode` | Thème de départ, le `data-theme` de `<html>` |
| `url_prefix` | `/__admin` | `[routes] admin_url` | Préfixe de chaque lien de l'admin. Montez le routeur au même chemin : `Builder::settings_prefix(&settings)` le renvoie, et le projet généré se replie sur `/admin` |
| `allowed_tables` | `[]`, chaque modèle | | Comme `show_only` |
| `read_only_tables` | `[]` | | Comme `read_only` |
| `require_access_admin` | `true` | | Admin tenant seulement : un non-superutilisateur a besoin de `auth.access_admin`, sinon 403. `false` laisse entrer tout utilisateur actif, limité à ses permissions de table |

Une app multi-tenant (`Cli::tenancy()`) applique aussi `title`, `subtitle`,
`url_prefix`, `allowed_tables` et `read_only_tables` à l'admin de tenant.

`[brand]` habille aussi les pages d'erreur intégrées, qu'active `[errors]` ; voir [Pages d'erreur](html-views.md#pages-derreur).

`[brand] primary_color` teinte cet admin, la console opérateur et les pages
d'erreur. Via `Cli` et
`Builder::from_settings`, le cookie de session est `Secure` sauf si
`[security] secure_cookies = false`. Un `Builder::new` seul n'est `Secure` que
sur le palier prod : appelez-y `.secure_cookies(true)`.

Le `config/dev_settings.toml` du projet généré définit `[brand] tagline = "dev"`,
qui s'affiche ici comme sous-titre ; voir
[les slogans par niveau](operator-console.md#les-slogans-dev-et-staging).

**Votre propre logo.** `logo_url` va tel quel dans `<img src>`. Servez le
fichier depuis votre application : placez-le dans `assets/acme-logo.png`,
ajoutez `.with_static("/static", "./assets")` à votre chaîne `Cli::new()` dans
`main.rs`, et mettez `logo_url = "/static/acme-logo.png"`. L'admin et le
montage statique partagent un hôte, donc un chemin fonctionne. Une URL complète
vers un CDN fonctionne aussi. `[brand] logo_path` ne sert qu'à la console
opérateur ; cet admin l'ignore.

### Couleurs, polices et thème

Toutes les pages intégrées partagent un thème : l'admin, la connexion des locataires, la console opérateur, les pages d'erreur, la page d'accueil et les pages de débogage. Ce sont deux fichiers dans `styles/` :

- `tokens.css` contient chaque jeton de design sous forme de propriété personnalisée CSS : couleurs (`--rg-bg`, `--rg-fg`, `--rg-primary`, …, clair et sombre côte à côte via `light-dark()`), polices (`--rg-font-body`, `--rg-font-head`, `--rg-font-mono`), tailles de texte (`--rg-fs-xs` … `--rg-fs-2xl`), espacements (`--rg-s1` … `--rg-s7`), rayons (`--rg-r1` … `--rg-r4`), ombres (`--rg-shadow-1` … `-3`) et empilement (`--rg-z-*`).
- `theme.css` contient les règles des composants et ne lit que ces jetons.

Aucun autre template ni chaîne Rust ne contient de bloc `<style>`, d'attribut `style="…"` ni de couleur ; un test échoue si c'est le cas.

**Votre propre thème.** Pointez `[theme] css` vers une feuille de style, ou appelez `Builder::theme_css(css)`, ou `rustango::theme::set_css(css)` dans le code. Elle se charge après le thème intégré sur chaque page, donc redéfinir un jeton restyle toutes les pages :

```toml
[theme]
css = "static/theme.css"
```

```css
/* static/theme.css */
:root {
  --rg-brand: #0f766e;
  --rg-r2: 2px;
  --rg-font-body: "Inter", system-ui, sans-serif;
}
```

Le fichier est lu une fois au démarrage et servi sous le nom `theme-override.css?v=<hash>` à côté de `theme.css` ; les pages qui intègrent le thème en ligne (pages d'erreur, accueil) l'intègrent aussi. Un fichier qui contient `</style` est refusé. `[brand] primary_color` reste le raccourci de `--rg-brand` ; les teintes de survol, douce et sombre en dérivent. Les surcharges de blocs de template fonctionnent toujours par-dessus.

Le thème suit le système (`auto`) jusqu'à ce que l'utilisateur choisisse clair ou sombre avec le bouton de la barre du haut ; le choix est gardé dans `localStorage`. Les jetons demandent un navigateur de 2024 ou plus récent (`light-dark()`, couleurs relatives).

`theme.css` est servi sous l'URL statique (`/__static__` par défaut) avec ses polices : Instrument Sans, Red Hat Text et Spline Sans Mono, sous-ensemble latin, auto-hébergées sous la SIL Open Font License (`fonts/OFL.txt` est à côté). Rien ne vient d'un CDN. Chaque pile de polices retombe sur les polices du système. Les liens portent `?v=<hash>`, si bien que les fichiers sont mis en cache un an et qu'un nouveau build reçoit de nouvelles URL. Si vous pointez `static_url` vers un autre hôte, servez-y aussi `theme.css`, `theme-override.css` et `fonts/`.

**CSP stricte.** Les feuilles de style et les polices sont de même origine, donc `default-src 'self'` les couvre. La couleur de marque est un `<style>` en ligne et les scripts sont des balises `<script>` en ligne, chacun avec le nonce de la requête. Aucune page n'utilise d'attribut `style="…"` ni de gestionnaire d'événement en ligne.

Après une création, un enregistrement, une suppression ou une action groupée, la page suivante affiche une courte confirmation qui se masque seule au bout de cinq secondes. La redirection porte un code fixe (`?_notice=saved`), jamais du texte, si bien qu'un lien forgé ne peut afficher qu'un des messages de série.

La page de connexion liste des faits lus dans la configuration de ce serveur : méthodes de connexion, double authentification, drapeaux du cookie de session et journal d'audit. Elle n'affiche jamais la version ; la page d'accueil l'affiche après la connexion.

### L'admin du tenant

Dans un projet tenancy, l'admin de chaque tenant est servi sur l'hôte de ce
tenant, à `/admin` (`RouteConfig::admin_url` ; la valeur par défaut `/__admin`
du `Builder` seul ne s'applique pas). Les anciens liens `/__admin` y mènent
toujours, sauf si `RouteConfig::legacy()` fait de `/__admin` le chemin principal.

Un `TenantAdminBuilder` construit à la main doit choisir son authentification
avant `build()` : `.with_session(secret)` pour la connexion du tenant, ou
`.without_auth("raison")` pour une démo ou un intranet de confiance, où tout
visiteur peut lire et modifier le tenant. Sans l'un ou l'autre, `build()` ne
compile pas ; la raison est journalisée au démarrage. `server::Builder` et `Cli`
ajoutent la session pour vous.

Avec une session, un non-superutilisateur n'entre qu'avec `auth.access_admin`
(directement ou via un rôle) ; sinon il reçoit un 403. Désactivez avec
`.require_access_admin(false)` ou `[admin] require_access_admin = false`.
Dans les tables des rôles, permissions de rôle, rôles d'utilisateur et
permissions d'utilisateur, un non-superutilisateur n'accorde ou ne retire que
les codenames qu'il détient, n'attribue que des rôles dont il détient tous les
codenames, et ne modifie jamais ses propres rôles ou permissions. Supprimer ou
renommer un rôle compte comme retirer tous ses codenames. Un rôle marqué géré
(créé par `create_role`, `get_or_create_role` ou `create-role`) est celui que
les seeds et les correspondances de rôles SSO trouvent par son nom : seul un
superutilisateur peut en créer un ici, le renommer, le supprimer ou changer
`managed`. Chaque modification
laisse une ligne d'audit.

Tant qu'un opérateur usurpe une identité, aucune ligne d'utilisateur n'est
connectée : `AdminSession.user_id` vaut `None` (un `Option<i64>`), tout comme
`TenantSessionPayload::user_id()`. Les pages de changement de mot de passe et de
TOTP de l'admin refusent un opérateur qui usurpe.

L'admin du tenant prend son nom dans `brand_name` de la ligne `Org`, sinon
`[admin] title`, sinon `[brand] name`, sinon le nom affiché du tenant ; la
barre latérale, le `<title>` et le titre l'affichent. Le reste vient de la
ligne `Org` : le logo est celui envoyé sur la page d'édition de la
console, sinon le logo du framework (`rustango.png` sous l'URL statique) ; le
thème est `theme_mode` et la couleur d'accent `primary_color`, qui colore aussi les liens. Voir
[l'identité visuelle par tenant](operator-console.md#identité-visuelle-par-tenant).

---

## Référence `Builder`

Chaque méthode de `admin::Builder` (chacune renvoie `Self` pour le chaînage
sauf indication contraire) :

| Méthode | Objet |
|---|---|
| `new(pool)` | Construit à partir de n'importe quel pool (PostgreSQL / MySQL / SQLite). Par défaut : préfixe `/__admin`, cookies de développement. |
| `from_settings(pool, &settings)` | Construit à partir d'une configuration analysée (feature `config`). |
| `settings_prefix(&settings)` | Fonction associée, pas une étape du builder : le préfixe de montage demandé par les réglages (`[admin] url_prefix`, sinon `[routes] admin_url`), ou `None`. |
| `title(s)` / `subtitle(s)` | En-tête / sous-en-tête de la barre latérale. |
| `admin_prefix(p)` | Préfixe d'URL — **doit correspondre au chemin de nesting**. Par défaut `/__admin`. |
| `audit_url(u)` | Chemin de la vue activité/audit. Par défaut `/__audit`. |
| `static_url(u)` | Préfixe pour les ressources embarquées (favicon, logo). Par défaut `/__static__`. L’admin simple sert un préfixe de chemin sous son montage. |
| `change_password_url(u)` | Chemin de la page libre-service de changement de mot de passe (ajoute le lien dans la barre latérale). |
| `show_only([tables])` | Liste blanche des tables qui apparaissent ; les autres renvoient une 404 et sont masquées. |
| `read_only([tables])` | Affiche ces tables mais interdit la création/édition/suppression. |
| `read_only_all()` | Marque **toutes** les tables en lecture seule. |
| `count_cap(n)` | Nombre maximal de lignes comptées par liste et journal d'audit (10 000 par défaut) ; au-delà, « N+ rows ». |
| `skip_count_for([tables])` | Évite `COUNT(*)` sur les tables volumineuses (le pagineur affiche « Page N »). |
| `view_hook_scan_cap(rows)` | Nombre de lignes que la liste parcourt via les hooks `view` avant de retenir le reste. Par défaut 10 000. |
| `with_user_perms([codenames])` | Conditionne les tables sur `{table}.view/add/change/delete`. |
| `console_access(rule)` | (`admin-staff`) Qui peut se connecter : `SuperusersOnly` (par défaut), `AccessAdmin`, `AnyActiveUser`. Voir [Accès staff](#accès-staff). |
| `staff_tables([tables])` | (`admin-staff`) Tables réservées à l'admin que le staff peut atteindre par codename. |
| `register_action(table, name, perm, handler)` | Enregistre un gestionnaire d'action groupée ; son `ActionCtx` porte la transaction d'écriture (les lignes d'audit sont validées avec elle), les lignes vérifiées et l'utilisateur. |
| `with_session_auth(secret)` | Exige une connexion par cookie (`/login` + `/logout`). |
| `logout_url(u)` | Cible POST du bouton Déconnexion de la barre latérale. Par défaut `{admin_prefix}/logout` ; les admins de tenant la pointent vers leur route de déconnexion tenancy. |
| `secure_cookies(bool)` | Définit le drapeau `Secure` (HTTPS uniquement) sur le cookie de session. `new` suit `[security].secure_cookies`, sinon sécurisé au niveau prod. |
| `theme_mode(m)` | `"light"` / `"dark"` / `"auto"`. |
| `brand_logo_url(url)` | Logo au-dessus du titre. |
| `brand_favicon_url(url)` | URL du favicon ; sans valeur, l'icône fournie reste. |
| `brand_name(s)` / `brand_tagline(s)` | Surcharges de marque par tenant. |
| `primary_color(hex)` | Couleur de marque ; fixe le jeton `--rg-brand`. |
| `tenant_brand_css(css)` | Bloc CSS de variables par tenant. |
| `impersonated_by(operator_id)` | Affiche une bannière d'emprunt d'identité (console opérateur). |
| `tenant_mode()` | Masque les modèles à portée registre (défini automatiquement pour les admins de tenant). |
| `registry_mode()` | Sert un registre de tenancy : liste `Org`, `Operator` et les autres tables du registre qu'un admin simple masque. |
| `build()` | Finalise et renvoie le `axum::Router`. |

---

## Référence des routes

Tous les chemins sont relatifs à `admin_prefix` :

| Chemin | Méthode | Quoi |
|---|---|---|
| `/` | GET | Accueil — index des modèles + actions récentes. |
| `/<table>` | GET | Vue liste (recherche, filtres, tri, pagination). |
| `/<table>` | POST | Soumission de création. |
| `/<table>/new` | GET | Formulaire de création. |
| `/<table>/<pk>` | GET | Vue détail (lecture seule), avec inlines + carte d'audit. |
| `/<table>/<pk>` | POST | Soumission de mise à jour. |
| `/<table>/<pk>/edit` | GET | Formulaire de modification. |
| `/<table>/<pk>/delete` | POST | Suppression (après confirmation). Une ligne encore référencée répond 409 : une page pour un navigateur, du JSON sinon. |
| `/<table>/__action` | POST | Exécute une action groupée sur les PK sélectionnées. |
| `/<table>/__autocomplete` | GET | JSON du typeahead FK (`?q=`). |
| `/__docs` | GET | Référence de modèle. |
| `/__audit` (ou `audit_url`) | GET | Flux d'activité + nettoyage. |
| `/login`, `/logout` | GET/POST | Authentification par session (si activée). |
| `/account/password`, `/account/totp` | GET/POST | Changement de mot de passe libre-service / inscription TOTP. |
| `/account/totp/disable` | POST | Désactiver le TOTP avec un code actuel. |

Les routes personnalisées enregistrées avec `register_admin_view!` se
montent à `/<table>/<suffix>`.

---

## La référence de modèle

Chaque admin embarque une référence de modèle en direct à
`<prefix>/__docs` — un catalogue en lecture seule de chaque modèle
enregistré avec ses champs, colonnes, types, drapeaux (PK, unique, …) et
relations. Rien à configurer ; elle est générée à partir de vos modèles, donc
elle ne dérive jamais du schéma.

[![La référence de modèle : les champs de chaque modèle avec le nom de colonne, le type Rust, les drapeaux et les relations — générée à partir des modèles](../img/admin-model-reference.png)](../img/admin-model-reference.png)

---

## Essayer l'exemple

```bash
cd crates/rustango/examples/admin_demo
export DATABASE_URL=postgres://rustango:rustango@localhost:5432/admin_demo
cargo run -- migrate     # tables + the audit-log table
cargo run                # seeds demo data, serves the admin at /admin
```

Dans PowerShell :

```powershell
cd crates/rustango/examples/admin_demo
$env:DATABASE_URL = "postgres://rustango:rustango@localhost:5432/admin_demo"
cargo run -- migrate
cargo run
```

Puis ouvrez <http://localhost:8080/admin> et cliquez sur **Posts** pour voir
les filtres, la recherche, la hiérarchie de dates, les actions, les
fieldsets, les commentaires en inline, la piste d'audit, et la référence de
modèle — chaque capture d'écran de cette page — au même endroit.


---

## Voir aussi

- [Le cookbook de l'ORM](orm.md) — les modèles à partir desquels l'admin est généré (y compris la piste d'audit partagée).
- [Vues HTML](html-views.md) — les vues génériques basées sur des classes sur lesquelles l'admin est construit.
- [Backends d'authentification](auth-backends.md) · [Sessions](auth-sessions.md) — sécuriser l'admin derrière une connexion.
- [Guide de sécurité](security.md) — durcir avant de l'exposer.
