# Serializers

Un serializer transforme une instance de modèle en une forme typée, prête pour le
JSON — et inversement à l'entrée. C'est la couche entre vos modèles et la
surface JSON de votre API :
déclarer une structure, annoter ses champs, et l'on obtient une sortie contrôlée
(renommage, masquage, calcul, imbrication), une validation au niveau du champ et
de l'objet, ainsi qu'un point d'ancrage propre vers les ViewSets.

Une chose à intégrer d'emblée : un serializer Rustango
**façonne les données, il ne les persiste pas**. Il n'existe pas de
`serializer.save()` qui écrit dans la base de données — c'est l'ORM qui s'en
charge. Le serializer met en correspondance un modèle avec du JSON (`from_model` →
`to_value`), déclare quels champs sont accessibles en écriture, et valide. On le
compose avec l'ORM et les ViewSets plutôt que d'acheminer les écritures *à
travers* lui.

> **Un terme nouveau ici ?** — *serializer*, *model*, *ORM* ? Le
> [glossaire](glossary.md) définit chacun en langage clair.

[![Un serializer Rustango : read_only, renommage via source, un champ méthode calculé, une FK imbriquée et un champ write_only — déclarés sur une seule structure](../img/serializers.png)](../img/serializers.png)

> **Source :** `rustango::api::serializer` (`ModelSerializer`, `#[derive(Serializer)]`,
> les attributs de champ `#[serializer(...)]`) — derrière la feature `serializer`
> (activée par défaut).
>
> **Versions exécutables :** le serializer minimal est fourni dans l'exemple testé
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs),
> et le comportement complet du derive est couvert par les tests unitaires du
> framework lui-même — `crates/rustango/tests/serializer_derive.rs` et
> `serializer_cross_validate.rs`. Si un extrait semble incorrect, comparer avec
> eux.

---

## Table des matières
- [Démarrage rapide](#démarrage-rapide) · [Le trait `ModelSerializer`](#le-trait-modelserializer)
- [Attributs de champ](#attributs-de-champ) — la référence complète
- [Champs calculés](#champs-calculés) · [Serializers imbriqués](#serializers-imbriqués) · [Collections](#collections-many) · [Champs slug](#champs-slug)
- [Validation](#validation) · [Champs enum](#champs-enum) · [Validation d'unicité combinée](#validation-dunicité-combinée)
- [Sortie hyperliée](#sortie-hyperliée) · [Sérialiser des listes](#sérialiser-des-listes)
- [Utiliser un serializer avec un ViewSet](#utiliser-un-serializer-avec-un-viewset) · [Valider dans un handler personnalisé](#valider-dans-un-handler-personnalisé)
- [OpenAPI](#schémas-openapi) · [Scaffolding](#scaffolding) · [Renommer des clés](#renommer-et-masquer-des-clés-avec-serde) · [Ajustements et limites](#ajustements-et-limites-actuelles)

---

## Démarrage rapide

Un serializer est une simple structure avec `#[derive(Serializer)]` et un
`#[serializer(model = …)]` pointant vers le modèle qu'elle met en correspondance.
Elle nécessite deux derives compagnons : `serde::Deserialize` (pour pouvoir aussi
parser le JSON entrant) et `Default` (pour que les champs exclus/optionnels
puissent être initialisés).

```rust
use rustango::Serializer;
use rustango::api::serializer::ModelSerializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,

    #[serializer(source = "body")]      // JSON key `content`, read from model.body
    pub content: String,

    #[serializer(read_only)]            // in output, never accepted on write
    pub published_at: Auto<DateTime<Utc>>,
}
```

Utilisation :

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");

let one  = PostSerializer::from_model(&post).to_value();   // a JSON object
let many = PostSerializer::many_to_value(&posts);          // a JSON array
```

`from_model` clone les champs du modèle dans la structure (en respectant les
attributs ci-dessous) ; `to_value` la sérialise (en ignorant les champs
`write_only`). Voilà toute la boucle centrale.

---

## Le trait `ModelSerializer`

`#[derive(Serializer)]` implémente `ModelSerializer` (plus un `serde::Serialize`
qui respecte `write_only`, et une impl `OpenApiSchema` sous la feature `openapi`).
La surface du trait :

| Méthode | Signature | Notes |
|---|---|---|
| `from_model` | `fn(model: &Self::Model) -> Self` | Met en correspondance un modèle → serializer. Généré ; non redéfinissable. |
| `to_value` | `fn(&self) -> serde_json::Value` | Sérialise en JSON (ignore `write_only`). Redéfinissable. |
| `many` | `fn(&[Self::Model]) -> Vec<Self>` | `from_model` par lot. Redéfinissable. |
| `many_to_value` | `fn(&[Self::Model]) -> serde_json::Value` | Lot → tableau JSON. Redéfinissable. |
| `readable_source_fields` | `fn() -> &'static [&'static str]` | Les **colonnes du modèle** que la sortie copie directement depuis le modèle (résolues via `source` ; sans `write_only`, `skip`, champs calculés ni relations). `?ordering=` d'un ViewSet se replie sur celles-ci. Généré. |
| `writable_fields` | `fn() -> &'static [&'static str]` | Noms des champs du serializer acceptés en écriture (exclut `read_only`, `skip`, `method`, `nested`, `many`, `slug`). |
| `writable_source_fields` | `fn() -> &'static [&'static str]` | Les **colonnes du modèle** des champs accessibles en écriture (résolues via `source`). Le chemin d'écriture du ViewSet ne persiste que celles-ci. Généré. |
| `from_writable_json` | `fn(&Value) -> Result<Self, FormErrors>` | Construit une instance à partir d'un corps de requête en n'utilisant que les champs accessibles en écriture (le reste prend sa valeur par défaut) ; les erreurs de parsing par champ → `FormErrors`. Généré. |
| `validate_patch` | `fn(&Self::Model, &Value) -> Result<(), FormErrors>` | Valide une mise à jour partielle : les règles de champ ne portent que sur les clés envoyées ; le point d'ancrage inter-champs voit la ligne stockée avec ces clés superposées. Généré. |
| `validate` | `fn(&self) -> Result<(), FormErrors>` | Exécute les contraintes déclaratives, puis les validateurs par champ, puis l'inter-champs. Sans effet quand il n'y a rien à vérifier. Généré quand il y en a. |

« Redéfinissable » vaut pour un `impl ModelSerializer` écrit à la main. Le derive
écrit son propre bloc d'impl, donc sur un serializer dérivé ces méthodes sont
fixes ; une méthode inhérente du même nom ne change que les appels directs, pas
ce qu'exécute un ViewSet.

Il n'y a délibérément **aucun** `create` / `update` / `save` sur le trait — les
écritures passent par l'ORM (`model.save(&pool)`). Quand un serializer est câblé
dans un [ViewSet](viewsets.md), le chemin create/update utilise
`from_writable_json()` + `validate()` + `writable_source_fields()` pour valider et
filtrer la requête avant l'enregistrement.

---

## Attributs de champ

Tout est contrôlé par `#[serializer(...)]` sur chaque champ. L'ensemble complet :

| Attribut | Ce que fait `from_model` | Dans la sortie JSON ? | Accessible en écriture ? |
|---|---|---|---|
| *(aucun)* | met en correspondance depuis le modèle | oui | oui |
| `read_only` | met en correspondance depuis le modèle | oui | **non** |
| `write_only` | `Default::default()` | **non** | oui |
| `source = "x"` | met en correspondance depuis `model.x` (renomme) | oui | oui |
| `skip` | `Default::default()` — à définir soi-même | oui | non |
| `method = "fn"` | appelle `Self::fn(&model)` | oui | non |
| `nested` | parcourt une FK → `Child::from_model(parent)` | oui | non |
| `nested(strict)` | idem, mais `from_model` panique si la FK n'a pas été chargée (un ViewSet rend `null` à la place) | oui | non |
| `requires_perm = "codename"` | sortie et entrée seulement pour un appelant qui détient le codename ; voir [ViewSets](viewsets.md) | selon l'appelant | selon l'appelant |
| `method = "fn", context` | la méthode reçoit aussi l'appelant : `fn(&Model, &SerializerContext)` | oui | non |
| `many = ChildSer` | initialise `Vec::new()` ; remplir via `set_<field>(&[Child])` | oui | non |
| `slug = "name"` | clone `model.<source>.value()?.name` | oui | non |
| `validate = "fn"` | validateur par champ exécuté par `validate(&self)` | s/o | s/o |
| `validate_in = "fn"` sur la struct | contrôle async de tout le corps dans la transaction de l'écriture ; voir [Validation](#validation) | s/o | s/o |

**Mutuellement exclusifs** (erreurs de compilation si combinés) : `read_only` +
`write_only` ; `method` + `source` ; `slug` + l'un de `method` / `nested` /
`many`.

**Validateurs déclaratifs.** `max_length = N`, `min_length = N`, `min = N` et
`max = N` ajoutent une validation à l'écriture sur un champ sans changer la forme
de sa sortie (et un champ dépourvu de ceux-ci hérite des bornes du modèle). Voir
[Validation](#validation).

`write_only` est destiné aux données entrantes uniquement (un mot de passe, un
jeton à usage unique) : présent dans `writable_fields()`, absent de la sortie.
`skip` est l'échappatoire inverse — le champ n'est pas lu depuis le modèle et
n'est pas accessible en écriture, on le renseigne donc à la main après
`from_model` (par exemple une liste d'ids de tags récupérée séparément).

> **`write_only` ne transforme pas la valeur.** Un champ `write_only` est accepté
> en écriture et persisté **tel quel** — le serializer ne le hache ni ne le
> chiffre jamais. Pour un mot de passe, le hacher soi-même (voir
> [Mots de passe](auth-passwords.md)) avant `save()` ; les champs `read_only`, à
> l'inverse, sont silencieusement ignorés à l'écriture plutôt que rejetés.

---

## Champs calculés

Avec `method = "fn"`, le champ est calculé au lieu d'être lu dans une colonne. Déclarer le
champ, puis écrire une fonction associée `fn(&Model) -> FieldType` ; elle est
appelée durant `from_model` :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub title: String,
    #[serializer(method = "excerpt")]
    pub excerpt: String,
}

impl PostSerializer {
    fn excerpt(model: &Post) -> String {
        model.body.chars().take(80).collect::<String>() + "…"
    }
}
```

Les champs calculés sont en sortie seule (exclus de `writable_fields()`).

---

## Champs enum

Un enum est une liste fixe de choix, comme les tailles S, M et L. Un champ de modèle
stocké comme [`TextEnum`](models.md) s'écrit tel quel dans un sérialiseur :

```rust
#[derive(rustango::TextEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Status { #[default] Draft, OnAir }

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub title: String,
    pub status: Status, // "draft" / "on_air"
}
```

```text
POST /api/posts {"title": "Hi", "status": "burnt"}
422 { "error": "validation_failed", "details": { "status": ["…"] }, … }
```

Le JSON contient le nom stocké. Un nom absent de la liste donne un `422` qui nomme le
champ, et le document [OpenAPI](openapi.md) liste les noms permis. Pour décrire l'enum
vous-même, implémentez `OpenApiSchema` ; c'est alors le vôtre qui sert.

---

## Serializers imbriqués

`nested` intègre un autre serializer en parcourant une clé étrangère chargée. Le
type du champ est le serializer enfant :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Comment)]
pub struct CommentSerializer {
    pub id: Auto<i64>,
    pub body: String,
    #[serializer(nested)]               // reads the loaded `author` FK
    pub author: AuthorBrief,
}
```

La FK doit déjà être chargée (via `select_related` / une récupération anticipée).
Une `Option<ForeignKey<T>>` nullable va dans un champ `Option<Child>`, et un NULL
s'affiche `null`. Si elle **ne l'était pas**, le champ retombe sur `Default::default()` plutôt que
de paniquer — la production se dégrade gracieusement en cas de prefetch manquant.
Dans les tests, utiliser `#[serializer(nested(strict))]` pour transformer ce repli
en panique afin qu'un prefetch oublié soit détecté. Pointer vers une FK au nom
différent avec `source` :

```rust
#[serializer(nested, source = "owner")]
pub author: AuthorBrief,
```

Les champs imbriqués sont en **lecture seule** dans la forme de sortie — les
objets imbriqués accessibles en écriture ne sont pas encore pris en charge (voir
[limites](#ajustements-et-limites-actuelles)).

---

## Collections (`many`)

Pour des enfants un-à-plusieurs ou M2M, `many = ChildSerializer` déclare un champ
`Vec<…>`. Comme l'accesseur M2M/associé est asynchrone, la macro ne peut pas le
charger automatiquement ; elle initialise le vec vide et émet un assistant
`set_<field>(&[ChildModel])` à appeler après avoir récupéré les enfants :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostWithTags {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(many = TagBrief)]
    pub tags: Vec<TagBrief>,
}

// usage
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;   // ids, not rows
let tags = Tag::find_many(tag_ids, &pool).await?;
let mut s = PostWithTags::from_model(&post);
s.set_tags(&tags);                       // generated setter, named set_<field>
let json = s.to_value();
```

---

## Champs slug

`slug = "name"` expose une relation via un champ lisible : au lieu d'un id de
FK ou d'un objet imbriqué complet, émettre un unique champ nommé extrait du parent
chargé.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(slug = "name", source = "author")]   // author.name as a flat field
    pub author_name: String,
}
```

Comme nested, il lit depuis une FK chargée et retombe sur la valeur par défaut
lorsqu'elle n'est pas chargée ; une `Option<ForeignKey<T>>` NULL s'affiche `null`
dans un champ `Option`. Il est en affichage seul (non accessible en écriture).

---

## Validation

Trois couches, toutes remontant sous forme de `rustango::forms::FormErrors` (et,
lors d'une écriture via ViewSet, un `422` avec les messages par champ dans `details`). Elles s'exécutent dans
cet ordre : contraintes déclaratives, puis validateurs par champ, puis le point
d'ancrage inter-champs.

**Contraintes déclaratives (héritées automatiquement du modèle).**
`max_length`, `min_length`, `min` et `max` sont des attributs de champ — et
lorsqu'on les omet, un champ **hérite des** `max_length` / `min` / `max` /
`choices` du modèle. Ainsi, une colonne `#[rustango(max_length = 200)]` voit sa
longueur vérifiée sans aucun attribut de serializer. Elles sont vérifiées sur chaque champ accessible en
écriture, transformant des `500` de contrainte de base de données potentiels en
aimables `422` :

```rust
#[serializer(model = Widget)]
struct WidgetSerializer {
    pub code: String,               // inherits the model's max_length
    #[serializer(max_length = 4)]   // overrides the model's bound
    pub note: String,
    pub priority: i64,              // inherits the model's min / max
    pub status: String,             // inherits the model's choices
}
```

Les messages sont les suivants :
`"Ensure this value has at most N characters."`,
`"Ensure this value has at least N characters."`, `"Ensure this value is ≥ N."` /
`"≤ N"`, et `"Select a valid choice."` pour une valeur non vide hors de `choices`. Une chaîne
vide sur un champ à choix qui n'est pas `blank` échoue plutôt à la vérification du modèle :
``"`` is not one of: draft, published"``. (`min_length` est propre au serializer ;
`choices` est hérité du modèle — il n'existe pas d'attribut `choices`.)

**Par champ** (personnalisé) — déclarer `validate = "fn"` et écrire
`fn(value: &FieldType) -> Result<(), String>` :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 { Err("title must be at least 3 chars".into()) } else { Ok(()) }
    }
}
```

Le derive génère un `validate(&self)` qui exécute chaque validateur par champ et
collecte les échecs dans un `FormErrors` indexé par nom de champ.

**Inter-champs** — ajouter `#[serializer(validate = "cross_validate")]` sur la
structure et écrire `fn cross_validate(&self) -> Result<(), FormErrors>`. Il
s'exécute en dernier, et ses erreurs fusionnent avec celles des champs. Utiliser
ce point d'ancrage, pas un `fn validate(&self)` inhérent écrit à la main : un
ViewSet appelle le `validate` du trait et ne voit jamais un inhérent.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate = "cross_validate")]
pub struct PostSerializer {
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn cross_validate(&self) -> Result<(), rustango::forms::FormErrors> {
        let mut errors = rustango::forms::FormErrors::default();
        if self.title.is_empty() {
            errors.add("title", "title cannot be empty");          // field error
        }
        if self.body.starts_with(&self.title) {
            errors.add_non_field("body must not repeat the title"); // object-level error
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
```

`FormErrors` sépare les erreurs de **champ** (`add(field, msg)`, un
`HashMap<String, Vec<String>>`) des erreurs **hors-champ**
(`add_non_field(msg)`). L'inspecter avec `.fields()`, `.non_field()`,
`.get(field)`, `.is_empty()`, et le combiner avec `.merge(other)`. Au-delà des
contraintes déclaratives ci-dessus (`max_length` / `min_length` / `min` / `max` /
`choices` hérités), les règles personnalisées sont de simples fonctions — il n'y a
pas de magie `email`/regex, ce qui garde la validation personnalisée explicite et
testable. Hors d'un ViewSet, le framework ne rend pas la carte des champs pour
vous. `?` vers un `RustangoError` répond `422`, mais avec les erreurs en un seul
message texte. Pour la forme `{field: [msgs]}` d'un ViewSet, construire le corps
`422` soi-même à partir de `.fields()` et `.non_field()`.

Sur une mise à jour partielle (`PATCH`), un ViewSet appelle `validate_patch` à la
place : les règles de champ ne portent que sur les clés envoyées, et le point
d'ancrage inter-champs voit la ligne stockée avec ces clés superposées.

**Un contrôle qui interroge la base** — `validate` ne peut pas lancer de requête.
`validate_in` le peut : c'est une `async fn` exécutée dans la transaction de l'écriture,
après les contrôles simples.

```rust
use rustango::api::serializer::ValidateCtx;
use rustango::http::api_errors::ApiError;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate_in = "title_is_free")]
pub struct PostIn { pub title: String }

impl PostIn {
    async fn title_is_free(&self, ctx: &mut ValidateCtx<'_>) -> Result<(), ApiError> {
        let mut same = Post::objects().where_(Post::title.eq(self.title.clone()));
        if let Some(SqlValue::I64(id)) = ctx.key() {
            same = same.where_(Post::id.ne(*id)); // la ligne elle-même ne compte pas
        }
        let found = same.count_on(ctx.tx()).await;
        match found.map_err(|e| ApiError::internal(e.to_string()))? {
            0 => Ok(()),
            _ => Err(ApiError::validation("invalid input")
                .with_details(serde_json::json!({ "title": ["is already taken"] }))),
        }
    }
}
```

```text
POST /api/posts {"title": "Hello"}
422 { "error": "validation_failed", "details": { "title": ["is already taken"] }, … }
```

- Il tourne pour la création, la création groupée, PUT et PATCH d'un ViewSet. Sur un PATCH,
  `self` est la ligne stockée avec les changements envoyés.
- `ctx.tx()` est la transaction, `ctx.key()` la clé de la ligne modifiée (`None` à la
  création), et `ctx.parts()`, `ctx.user_id()` et `ctx.is_superuser()` disent qui demande.
- Gardez aussi la contrainte d'unicité dans la base : deux requêtes peuvent contrôler au
  même moment, et seule la base voit les deux.

---

## Validation d'unicité combinée

Pour vérifier avant enregistrement qu'une ligne candidate n'entrera pas en
collision sur un index d'unicité multi-colonnes, appeler
`check_unique_together` avant l'enregistrement (il prend en dernier un
`&Pool`, ou un `&mut PoolTx` ouvert pour vérifier dans la transaction ; il fonctionne sur chaque backend) :

```rust
use std::collections::HashMap;
use rustango::core::SqlValue;
use rustango::api::serializer::check_unique_together;

let mut values: HashMap<&'static str, SqlValue> = HashMap::new();
values.insert("org_id",  SqlValue::I64(self.org_id));
values.insert("user_id", SqlValue::I64(self.user_id));

// None on insert; Some(&pk) on update so the row doesn't clash with itself.
check_unique_together(Membership::SCHEMA, &values, None, &pool).await?;
```

Il parcourt les index d'unicité multi-colonnes déclarés du modèle et retourne
`Err(FormErrors)` avec une erreur hors-champ par collision
(`"The fields a, b must be unique together."`). L'unicité mono-colonne `unique`
est laissée à la gestion des conflits de l'insertion ; les index partiels
(`unique_when`) sont ignorés. Une contrainte dont une colonne manque dans `values`
ou vaut `SqlValue::Null` est ignorée aussi, car un NULL n'entre jamais en
collision. Une requête en échec renvoie `Err` plutôt que « aucune collision ».

---

## Sortie hyperliée

Pour une forme hyperliée (URLs de ressource au lieu
d'ids nus), deux assistants post-traitent le JSON :

```rust
use rustango::api::serializer::{hyperlink_url, hyperlinked_to_value};
use std::collections::HashMap;

let base = PostSerializer::from_model(&post).to_value();

let mut fk_templates = HashMap::new();
fk_templates.insert("author_id", "/api/users/{pk}");

let out = hyperlinked_to_value(base, "/api/posts/{pk}", "id", &fk_templates);
// → { "url": "/api/posts/42", "author_id_url": "/api/users/7", "id": 42, ... }
```

`hyperlink_url(template, &pk)` remplace chaque `{pk}`, encodé en un seul segment de chemin ;
`hyperlinked_to_value` ajoute un `url` de premier niveau plus un `<fk>_url` par
template (FK nulle → URL nulle). Les clés id/`<fk>_id` d'origine sont conservées
(les supprimer ensuite si l'on veut s'en débarrasser).

---

## Sérialiser des listes

`many_to_value(&models)` retourne un tableau JSON d'objets sérialisés. Les
ViewSets enveloppent une page d'entre eux dans l'enveloppe standard :

```json
{ "count": 100, "page": 1, "page_size": 20, "last_page": 5, "results": [ { … }, { … } ] }
```

(C'est l'enveloppe par défaut à numéro de page ; voir
[Pagination](viewsets.md#pagination) pour les formes cursor et limit/offset.)

---

## Utiliser un serializer avec un ViewSet

Câbler un serializer dans un [ViewSet](viewsets.md) et il pilote toute la
ressource REST — **sortie et entrée**, sur chaque backend (PostgreSQL, MySQL,
SQLite) :

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, title, body", serializer = crate::PostSerializer, ordering = "-published_at")]
pub struct PostViewSet;
// or, on the builder: ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).serializer::<PostSerializer>()…
```

- **Sortie** — les réponses `list` / `retrieve` / `create` / `update` sont rendues
  via `from_model`, si bien que `source` / `method` / `read_only` / `write_only`
  façonnent le JSON.
- **Entrée** — `create` / `update` exécutent le `validate()` du serializer (un
  échec est un `422` avec `details` = `{field: [msgs]}`), et seuls les champs
  accessibles en écriture sont écrits — les champs `read_only` / calculés qu'un
  client poste sont ignorés, résolus via `source` vers la colonne du modèle.

Le ViewSet pilote cela via trois méthodes `ModelSerializer` que le derive
génère : `validate()`, `writable_source_fields()` et `from_writable_json()`. Voir
le [guide des ViewSets](viewsets.md#le-mariage-du-sérialiseur--entrée--sortie) pour le
comportement complet et un exemple concret.

On peut aussi utiliser un serializer **de façon autonome** — mettre une ligne en
correspondance et émettre son JSON depuis n'importe quel handler :

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");
let body = PostSerializer::from_model(&post).to_value();   // shaped JSON
```

---

## Valider dans un handler personnalisé

Hors d'un ViewSet, le serializer dérive `serde::Deserialize`, on peut donc parser
un corps de requête vers lui, exécuter `.validate()`, et — en cas de succès —
mettre les données en correspondance avec un modèle et `save(&pool)`.
`from_writable_json()` construit une instance à partir des seules clés accessibles
en écriture (les champs read-only / calculés prennent leur valeur par défaut), et
`writable_fields()` / `writable_source_fields()` indiquent quelles clés sont
acceptées — la même mécanique que le ViewSet utilise en interne.

---

## Schémas OpenAPI

Avec la feature `openapi` activée, le derive émet aussi une impl `OpenApiSchema` :
les types de champ correspondent à des types JSON-schema, `Option<T>` devient
nullable-et-non-requis, et les champs `write_only` sont exclus du schéma de
réponse. C'est ce qui alimente la documentation d'API générée — aucun schéma
distinct à maintenir.

> **Approfondissement :** [OpenAPI](openapi.md) — transformer ce schéma (plus les
> chemins CRUD de votre ViewSet) en une spécification OpenAPI 3.1 complète servie
> avec Swagger UI / Redoc.

---

## Scaffolding

Générer un squelette de serializer avec la CLI manage :

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Elle écrit un module de départ à compléter :

```rust
//! Auto-scaffolded by `manage make:serializer PostSerializer`.

use rustango::sql::Auto;
use rustango::Serializer;

use crate::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    // A serializer field must match its model field's type exactly.
    // ...
    #[serializer(read_only)]
    pub id: Auto<i64>,
    // pub title: String,
    // #[serializer(source = "body")]   // publish under a different name
    // pub content: String,
}
```

Le fichier va dans `src/post_serializer.rs` ; `--model` vaut `Post` par défaut,
et un fichier existant n'est jamais écrasé. Enregistrer ensuite le module :
`pub mod post_serializer;` dans `src/lib.rs` (ou `mod post_serializer;` dans
`src/main.rs` quand le projet n'a pas de `lib.rs`). La commande affiche la ligne
à ajouter.

---

## Permissions, contexte et prefetch

Deux choses exigent la feature `tenancy`. `#[serializer(requires_perm = "codename")]` retire le champ de la sortie sauf si l'utilisateur connecté détient le codename, et une écriture qui l'envoie reçoit `403`. `#[serializer(method = "fn", context)]` reçoit un `SerializerContext` avec l'utilisateur et ses codenames. Les deux lisent l'utilisateur qu'un ViewSet prend dans la requête ; sans `tenancy`, il n'existe pas : un champ `requires_perm` est donc toujours masqué et une écriture qui l'envoie toujours en `403`, même pour un superuser. `context` ne voit pas non plus d'utilisateur. Utilisez-les avec un ViewSet sur `tenant_router` (voir [ViewSets](viewsets.md)).

Un champ `nested` ou `many` lit des relations que la requête a déjà chargées : ajoutez `select_related` / `prefetch_related` sur le ViewSet (voir [ViewSets](viewsets.md)) ; une relation non chargée donne `null` ou une liste vide.

Le contexte lit aussi la requête : `ctx.header("accept-language")`, `ctx.query("expand")` et `ctx.extension::<T>()` (voir [ViewSets](viewsets.md#rendre-pour-lappelant)).

---

## Renommer et masquer des clés avec `#[serde(...)]`

La clé JSON est le nom du champ. Pour en écrire une autre, par exemple `type`, un
mot réservé en Rust, mettez `#[serde(rename = "…")]` sur le champ :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Ticket)]
pub struct TicketSerializer {
    #[serde(rename = "type")] // le JSON dit "type", la colonne du modèle reste `kind`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")] // pas de clé "note" quand il est vide
    pub note: Option<String>,
}
```

`{ "type": "bug" }` est alors la sortie, et aussi ce qu'un ViewSet lit du client.
Le derive comprend `rename`, `skip`, `skip_serializing`, `skip_deserializing` et
`skip_serializing_if` sur un champ, et `rename_all = "camelCase"` sur la struct.
Ils agissent de la même façon dans `to_value()`, dans un ViewSet et dans votre
propre `Json(out)`. `source` va dans l'autre sens : le champ a son propre nom, et
`source` dit quelle colonne du modèle le remplit.

---

## Ajustements et limites actuelles

Quelques angles saillants et échappatoires qu'il vaut la peine de connaître :

- **Champs conditionnels.** Il n'y a pas de sélection de champ à l'exécution (les
  champs sont fixés à la compilation). Un champ `Option<T>` vide s'affiche en
  `null` ; avec `#[serde(skip_serializing_if = "Option::is_none")]`, il disparaît.
- **Forme de sortie personnalisée.** Pour un objet JSON entièrement sur mesure,
  post-traiter le résultat de `to_value()`, ou écrire `impl ModelSerializer` à
  la main (avec votre propre `serde::Serialize`) au lieu de le dériver.
- **Les objets imbriqués accessibles en écriture** ne sont pas pris en charge —
  les champs `nested` / `many` / `slug` sont en sortie seule. Accepter les
  écritures sous forme d'ids scalaires et les résoudre soi-même.
- **Les validateurs intégrés se limitent à longueur/plage/choix** — `max_length` /
  `min_length` / `min` / `max` (et les `choices` hérités) sont déclaratifs ; les
  autres règles (`email`, regex, …) sont des fonctions que l'on écrit (voir
  [Validation](#validation)).
- **Un seul validateur par champ, par champ.** Pour plusieurs règles sur un champ,
  les combiner dans la fonction de ce champ, ou ajouter un point d'ancrage
  `validate = "fn"` sur la structure.
- **Le serializer ne persiste pas.** Mettre en correspondance → valider → confier
  les données à l'ORM ; il n'y a pas de `serializer.save()`.

---

## À essayer

Le serializer minimal est fourni dans l'exemple
[`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)
(étape 13 du guide de démarrage). Le comportement complet du derive — les
attributs de champ, les champs computed/nested/many, et les deux couches de
validation — est couvert par les tests unitaires du framework lui-même (aucune
base de données requise) :

```bash
cd crates/rustango
cargo test --test serializer_derive          # field attrs, method, nested, many, slug, OpenAPI
cargo test --test serializer_cross_validate  # per-field + cross-field validation aggregation
```

---

## Voir aussi

- [ViewSets](viewsets.md) — câbler un serializer dans une API CRUD JSON.
- [Vues HTML](html-views.md) — l'alternative rendue côté serveur à une API JSON.
- [OpenAPI](openapi.md) — les champs d'un serializer deviennent un schéma de composant.
- [Recueil de recettes ORM](orm.md) — les modèles depuis lesquels les serializers mettent en correspondance.
