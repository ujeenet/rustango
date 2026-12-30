# Vues HTML — pages rendues côté serveur

Une vue HTML transforme un modèle en **pages web rendues côté serveur** — une
page de liste, une page de détail, et des formulaires de création/édition/suppression — à partir
d'une seule déclaration. C'est le **pendant des [ViewSets](viewsets.md)** : là où un ViewSet émet
du JSON pour des clients d'API, une vue HTML émet une page rendue pour un navigateur. Les deux sont
construits à partir du même `#[derive(Model)]`, et vous pouvez servir un modèle des *deux* façons à
la fois.

Chaque type de vue (`ListView`, `DetailView`, `CreateView`, `UpdateView`,
`DeleteView`) couvre un cas standard et effectue son rendu via des templates
[Tera](https://keats.github.io/tera/).

[![Les vues HTML dans Rustango : un modèle alimente ListView, DetailView et CreateView/UpdateView/DeleteView, chacune effectuant le rendu d'un template Tera en une page rendue côté serveur](../img/html-views.png)](../img/html-views.png)

> **Un terme vous est inconnu ?** Si *modèle*, *template*, *routeur* ou *rendu côté serveur* ne
> vous sont pas familiers, le [glossaire](glossary.md) explique chacun d'eux en langage simple.

> **Source :** `rustango::templates::views` (`ListView`, `DetailView`, `CreateView`,
> `UpdateView`, `DeleteView`, `TemplateView`, `RedirectView`) — derrière la
> fonctionnalité `template_views` (activée par défaut).
>
> **Version exécutable :** l'exemple API-vs-HTML ci-dessous est fixé par le
> test du framework
> [`html_and_api_contrast_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite --test html_and_api_contrast_sqlite_live`).
> Les vues individuelles sont couvertes par `template_view.rs` et
> `template_views_context_object_name_sqlite_live.rs`.

## Table des matières

- [Vues API vs vues HTML — laquelle vous faut-il ?](#vues-api-vs-vues-html--laquelle-vous-faut-il-)
- [Les cinq vues de modèle](#les-cinq-vues-de-modèle)
- [ListView](#listview) · [DetailView](#detailview)
- [CreateView, UpdateView, DeleteView](#createview-updateview-deleteview)
- [Liens entre les pages avec des URL nommées](#liens-entre-les-pages-avec-des-url-nommées)
- [Le contexte Tera](#le-contexte-tera) · [Filtres et vérifications de templates](#filtres-et-vérifications-de-templates)
- [TemplateView et RedirectView](#templateview-et-redirectview)
- [Mono-locataire vs multi-locataire](#mono-locataire-vs-multi-locataire)
- [Servir un modèle des deux façons](#servir-un-modèle-des-deux-façons)
- [Pages d'erreur](#pages-derreur)
- [Aides pour les pages : messages flash, CSV et fichiers SEO](#aides-pour-les-pages--messages-flash-csv-et-fichiers-seo)
- [Voir aussi](#voir-aussi)

---

## Vues API vs vues HTML — laquelle vous faut-il ?

C'est la première décision. Les deux transforment un modèle en points d'accès ; elles diffèrent par
*ce qui en ressort* et *qui appelle*.

| | **Vue API** — [ViewSet](viewsets.md) | **Vue HTML** — ce guide |
|---|---|---|
| Module | `rustango::api::viewset` | `rustango::templates::views` |
| Renvoie | des **données JSON** | une **page HTML rendue côté serveur** |
| Conçue pour | SPA, applications mobiles, autres services | navigateurs, sites rendus côté serveur, CRUD façon admin |
| Une « création » | `POST` JSON → `201` + le nouvel objet | `POST` d'un formulaire → redirection `303` vers une page de succès |
| En cas d'entrée invalide | `422` + une carte d'erreurs JSON indexée par champ | re-rend le formulaire avec les erreurs affichées |
| Lit une liste comme | une enveloppe JSON paginée | un `<table>`/une boucle dans votre template |
| Authentifiée en général par | jetons / JWT / clés d'API | cookies de session |

Vous n'avez pas à choisir globalement — choisissez par ressource, et vous pouvez monter **les deux
sur le même modèle** (voir [ci-dessous](#servir-un-modèle-des-deux-façons)). Règles empiriques :

- Vous construisez un **backend JSON** pour un framework frontend ou une application mobile → ViewSet.
- Vous construisez un **site rendu côté serveur** (le serveur renvoie des pages HTML) → vues
  HTML.
- Vous avez besoin des deux (une API publique *et* des pages CRUD internes) → montez les deux.

> Vous cherchez le côté JSON ? Il a son propre approfondissement : [ViewSets — API REST
> CRUD](viewsets.md).

---

## Les cinq vues de modèle

Chaque vue est `for_model(SCHEMA)` plus un `.router(prefix, tera, pool)`. Les monter au même
`prefix` (disons `/posts`) donne l'ensemble d'URL CRUD classique :

| Vue | Rend | Routes montées | Template par défaut |
|---|---|---|---|
| [`ListView`](#listview) | une liste paginée | `GET <prefix>` | `<table>_list.html` |
| [`DetailView`](#detailview) | une ligne | `GET <prefix>/{pk}` | `<table>_detail.html` |
| [`CreateView`](#createview-updateview-deleteview) | un formulaire de nouvel enregistrement | `GET`/`POST <prefix>/new` | `<table>_form.html` |
| [`UpdateView`](#createview-updateview-deleteview) | un formulaire d'édition prérempli | `GET`/`POST <prefix>/{pk}/edit` | `<table>_form.html` |
| [`DeleteView`](#createview-updateview-deleteview) | une page de confirmation | `GET`/`POST <prefix>/{pk}/delete` | `<table>_confirm_delete.html` |

`<table>` est le nom de la table du modèle, donc un `Post` (table `posts`) recherche
`posts_list.html`, `posts_detail.html`, et ainsi de suite. Remplacez n'importe lequel d'entre eux
avec `.template("my_name.html")`.

### Qui peut utiliser une vue

Une vue de modèle refuse de se monter tant que vous n'avez pas dit qui peut
l'utiliser ; aucune page ne part ouverte par accident. Appelez l'une de ces
méthodes sur chaque vue :

| Appel | Qui entre |
|---|---|
| `.allow_anonymous()` | quiconque atteint le routeur ; placez votre propre couche d'auth devant si besoin ([exemple](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt)) |
| `.login_required()` | tout utilisateur connecté ; les autres reçoivent `401` |
| `.permissions(&["posts.change"])` | un utilisateur connecté qui a chaque codename ; les superutilisateurs passent |
| `.permissions_for_model()` | le codename du modèle : `view` pour List et Detail, `add`, `change`, `delete` pour les vues d'écriture |

Les trois dernières demandent la feature `tenancy` et vont sur
`.tenant_router(..)` : l'utilisateur y vient de `require_auth` /
`optional_auth` ou du cookie de session et doit appartenir à ce tenant. Sur un
`.router(prefix, tera, pool)` à pool fixe, seul compte un utilisateur posé par
votre propre couche d'auth mono-base ; l'utilisateur d'un tenant reçoit `403`. Avec
`permissions_for_model()`, un `ListView` avec `.bulk_actions(true)` demande
`view`, `change` et `delete` pour son POST. Pour envoyer les visiteurs anonymes
vers une page de connexion plutôt qu'un `401`, entourez le routeur de `auth::decorators::login_required("/login")`.

Les vues appliquent les mêmes règles de ligne qu'un ViewSet : les scopes
`register_queryset_scope!` restreignent chaque lecture et écriture, et le hook
`view` masque des lignes (`404` sur les pages de détail, d'édition et de
suppression ; absentes des listes, des actions groupées et des noms d'affichage
des FK). Les hooks `add`, `change` et `delete` refusent avec un `403`, jugés sur
la ligne verrouillée dans la transaction d'écriture, et une création ou une
édition dont la ligne sortirait des scopes ou du hook `view` donne un `403` qui
n'écrit rien. Un `delete_selected` qui contient une ligne refusée donne un `403` en entier. Un
formulaire ne peut pas pointer une FK vers une ligne que les scopes ou le hook
`view` de la cible masquent (erreur de formulaire). Une liste parcourt au plus
`view_hook_scan_cap` lignes (2 000 par défaut) pour le hook `view` ; au-delà, la
page donne un `400`.

---

## ListView

Une page de liste paginée. Vous fournissez un template qui boucle sur `object_list` ; la vue gère
la pagination, le tri, le filtrage et la recherche à partir des paramètres de requête.

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

// Escapes every template, not only `.html` ones.
let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)                       // rows per page (?page=N to navigate)
    .order_by("published_at", true)      // default sort, true = DESC
    .filter_fields(&["status", "author_id"])  // ?status=published
    .filter_json_paths(&[("meta__lang", JsonAs::String)])  // ?meta__lang=en, exact seulement
    .search_fields(&["title", "body"])        // ?search=rust
    .allow_anonymous()                        // a public page
    .router("/posts", Arc::new(tera), pool);
```

Un `posts_list.html` correspondant — notez `object_list` et les variables de pagination que la vue
estampille pour vous :

```html
<h1>Posts ({{ total }})</h1>
{% for post in object_list %}
  <article>
    <h2><a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a></h2>
    <p>{{ post.body }}</p>
  </article>
{% endfor %}

{% if prev_page_url %}<a href="{{ prev_page_url }}">← prev</a>{% endif %}
page {{ page }} / {{ total_pages }}
{% if next_page_url %}<a href="{{ next_page_url }}">next →</a>{% endif %}
```

`prev_page_url` et `next_page_url` sont des chaînes de requête comme `?page=2&search=rust`. Elles gardent la recherche, les filtres, `?ordering=` et `?page_size=`, et ne sont pas définies quand la page n'existe pas. Utilisez-les plutôt que d'écrire `?page=` vous-même : un lien écrit à la main perd les filtres quand le lecteur change de page.

`post-detail` est un nom de route ; voir [Liens entre les pages](#liens-entre-les-pages-avec-des-url-nommées).

`?page=`, `?status=` et `?search=` fonctionnent de la même façon que sur une liste
ViewSet — la différence tient uniquement au fait que le résultat est une page rendue plutôt qu'une
enveloppe JSON. Utilisez `.context_object_name("posts")` si vous préférez boucler sur `posts`
plutôt que sur `object_list` dans le template.

La taille de page vaut 20 par défaut. Un client peut demander `?page_size=N`,
plafonné par `.max_page_size(n)` (100 par défaut) ; une page au-delà de la ligne `.max_offset(n)` (10 000 par défaut, `0` lève la limite) répond 400. `.bulk_actions(true)` fait
accepter à la liste un POST avec un champ `action` et les pk choisies :
`delete_selected` est intégrée, `.action(...)` ajoute les vôtres, et
`.with_delete_confirmation(true)` affiche d'abord une page de confirmation.
`.with_fk_display(true)` ajoute une valeur `<column>_display` pour chaque clé
étrangère, au prix d'une requête de plus par colonne FK et par page.

**`?ordering=` est l'exception.** La liste blanche d'un `ListView` démarre *vide*, donc
le paramètre est ignoré tant que vous ne nommez pas vous-même les colonnes triables :

```rust
fn post_list() -> ListView {
    ListView::for_model(Post::SCHEMA)
        .allow_anonymous()
        .ordering_fields(&["title", "published_at"])
}
```

Sans cet appel, la liste retombe sur le `.order_by(...)` du builder, ou sur PK-ASC pour
que la pagination reste déterministe. Une seule colonne est acceptée, avec un `-`
initial pour l'ordre décroissant.

---

## DetailView

Une ligne, recherchée à partir de l'URL. Par défaut elle correspond à la clé primaire
(`/posts/42`) ; pointez-la vers une autre colonne avec `.lookup_field("slug")` pour des URL jolies
(`/posts/my-first-post`). Une ligne manquante est un `404`.

```rust
use rustango::templates::views::DetailView;

let app = DetailView::for_model(Post::SCHEMA)
    .lookup_field("slug")          // GET /posts/{slug} instead of /posts/{id}
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

Le template reçoit la ligne sous le nom `object` :

```html
<h1>{{ object.title }}</h1>
<p>{{ object.body }}</p>
<small>by author #{{ object.author_id }}</small>
```

---

## CreateView, UpdateView, DeleteView

Le côté écriture. Chacune gère un `GET` (rendre un formulaire / une page de confirmation) et un
`POST` (faire le travail, puis **rediriger**). La redirection-après-POST est le motif standard
**Post/Redirect/Get** — il empêche qu'un rafraîchissement du navigateur ne re-soumette.

**CreateView** — `GET /posts/new` rend un formulaire vide ; `POST /posts/new`
insère la ligne et fait un `303` vers `success_url` :

```rust
use rustango::templates::views::CreateView;

let app = CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("/posts")         // where to send the browser after a save
    .permissions_for_model()       // `posts.add`
    .tenant_router("/posts", Arc::new(tera));
```

La liste des champs est obligatoire. C'est la liste blanche d'écriture : le
formulaire n'affiche que ces champs et toute autre clé envoyée (par exemple
`id=1`) est ignorée. Avec UpdateView, un champ listé mais absent garde sa
valeur ; seul un `bool` passe à `false`, car une case décochée n'envoie rien. Avec
CreateView, un champ listé absent qui a un défaut de colonne reçoit ce défaut.

**Chaque champ listé est une saisie de l'utilisateur.** Ici le navigateur envoie
`author_id`, donc n'importe qui peut publier au nom d'un autre. CreateView ne sait
pas encore fixer un champ côté serveur : pour un champ que le serveur décide
(l'auteur connecté), écrivez votre propre handler. L'[exemple à une seule base](#pages-dans-une-application-à-une-seule-base) plus bas en montre un.

Le template de formulaire (`posts_form.html`) est partagé avec UpdateView. `is_update`
distingue les deux, et **`form`** porte à la fois les champs et les éventuels messages de
validation :

```html
<form method="post">
  {{ csrf_input | safe }}
  {% if form.errors.__all__ %}<p class="error">{{ form.errors.__all__ }}</p>{% endif %}
  {% for field in form.fields %}
    <label for="{{ field.name }}">{{ field.name }}</label>
    <input id="{{ field.name }}" name="{{ field.name }}" value="{{ field.value }}"
           {% if field.required %}required{% endif %}
           {% if field.max_length %}maxlength="{{ field.max_length }}"{% endif %}>
    {% if form.errors[field.name] %}
      <p class="error">{{ form.errors[field.name] }}</p>
    {% endif %}
  {% endfor %}
  <button>{% if is_update %}Save{% else %}Create{% endif %}</button>
</form>
```

Une écriture que la base refuse (une colonne NOT NULL que le formulaire omet, un CHECK) est une erreur de tout le formulaire sous `form.errors.__all__`, pas sous un champ ; affichez-la, sinon la page revient sans message.

Deux choses sont faciles à se tromper ici. `form.errors` associe un nom de champ à **une
seule chaîne**, pas à une liste — lui appliquer `join` est une erreur. Et il n'existe pas de
variable `errors` de premier niveau ; en itérer une est un échec de rendu Tera, si bien que la
page renvoie 500 au lieu d'afficher le message.

`{{ csrf_input | safe }}` a besoin du filtre : Tera échappe automatiquement les `.html`, donc
sans lui le jeton est rendu comme du texte et chaque POST est rejeté.

Un formulaire qui envoie un fichier est en `multipart/form-data`, et `{{ csrf_input | safe }}` seul y est refusé avec `403` : `_csrf` n'est lu que dans les corps urlencoded. Envoyez plutôt le jeton dans l'en-tête `X-CSRF-Token` (`fetch`, ou `hx-headers` avec HTMX) ; voir [Sécurité](security.md#se-protéger-contre-le-csrf).

**Validation.** Les règles de schéma (type, `max_length`, NOT NULL…) sont appliquées
automatiquement. Ajoutez les vôtres avec un validateur en closure — en cas d'`Err`, le formulaire
est re-rendu avec les messages et un statut `422` au lieu d'être enregistré :

```rust
use rustango::forms::FormErrors;

CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .validator(|data| {
        let mut errs = FormErrors::default();
        if data.get("title").map_or(true, |t| t.len() < 5) {
            errs.add("title", "must be at least 5 characters");
        }
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    })
    .success_url("/posts")
    .permissions_for_model()
    .tenant_router("/posts", Arc::new(tera));
```

Vous pouvez aussi réutiliser les validateurs d'une structure `#[derive(Form)]` avec `.form::<F>()`
(validation seulement pour l'instant — voir la documentation de l'API).

**UpdateView** — `GET /posts/{pk}/edit` rend le même formulaire prérempli à partir de la
ligne (`object` est renseigné, `is_update` vaut `true`) ; `POST` met à jour et fait un `303`.

```rust
use rustango::templates::views::UpdateView;

UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("/posts")
    .permissions_for_model()       // `posts.change`
    .tenant_router("/posts", Arc::new(tera));
```

**DeleteView** — `GET /posts/{pk}/delete` rend une page de confirmation
(`posts_confirm_delete.html`, avec `object`) ; `POST` supprime et fait un `303`.

```rust
use rustango::templates::views::DeleteView;

DeleteView::for_model(Post::SCHEMA)
    .success_url("/posts")
    .permissions_for_model()       // `posts.delete`
    .tenant_router("/posts", Arc::new(tera));
```

Montez les cinq au même préfixe et vous avez un CRUD HTML complet :

```rust
let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "body"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model().success_url("/posts").tenant_router("/posts", tera));
```

### Pages dans une application à une seule base

Les exemples Create, Update et Delete ci-dessus utilisent `.permissions_for_model()` et `.tenant_router(..)`, qui demandent la fonctionnalité `tenancy`. Une application à une seule base monte les mêmes vues avec `.router(prefix, tera, pool)`. Dans une application `Cli`, les deux arguments viennent d'ici :

- **Le pool.** `Cli::nest_with` et `Cli::try_nest_with` appellent votre fonction avec le pool que le serveur a ouvert ; des verbes comme `dbmigrate make` tournent donc toujours sans base.
- **Le Tera.** Construisez-le une fois avec `html_tera_from_glob`. Le glob est relatif au dossier où l'application s'exécute : placez `templates/` à la racine du projet, à côté de `Cargo.toml`. Le Dockerfile généré copie `migrations/` et `config/` mais pas `templates/` : ajoutez `COPY templates /app/templates`.

Voici une page de liste, une page de détail et un formulaire « nouvel article » avec son propre handler, dans `src/urls.rs`. Les vues de liste et de détail sont publiques. La route du formulaire a devant elle le garde de l'étape 14, si bien que le handler peut lire l'utilisateur connecté ; l'auteur vient de cet utilisateur :

```rust
use std::sync::Arc;

use axum::extract::{Extension, Form, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::templates::tera::{Context, Tera, TeraResult};
use rustango::templates::views::{DetailView, ListView};
use serde::Deserialize;

use crate::blog::auth::{require_user_for_writes, CurrentUser};
use crate::blog::models::Post;

#[derive(Clone)]
struct Pages {
    pool: Pool,
    tera: Arc<Tera>,
}

#[derive(Deserialize)]
struct NewPost {
    title: String,
    body: String,
}

/// The pages: a list, a detail page and a "new post" form.
pub fn pages(pool: Pool) -> TeraResult<Router> {
    let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*")?);
    let state = Pages { pool: pool.clone(), tera: tera.clone() };

    let new_post = Router::new()
        .route("/posts/new", get(new_post_form).post(create_post))
        .layer(from_fn_with_state(pool.clone(), require_user_for_writes))
        .with_state(state);

    Ok(new_post
        .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
        .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool)))
}

/// `GET /blog/posts/new`: the form, with a CSRF token in the page.
async fn new_post_form(State(pages): State<Pages>, headers: HeaderMap) -> Response {
    let mut ctx = Context::new();
    let set_cookie = rustango::forms::csrf::stamp_into_context(&headers, &mut ctx);
    let Ok(html) = pages.tera.render("posts_new.html", &ctx) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Html(html).into_response();
    if let Some(cookie) = set_cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// `POST /blog/posts/new`: the author is the signed-in user, never a form field.
async fn create_post(
    State(pages): State<Pages>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<NewPost>,
) -> Response {
    let mut post = Post {
        id: Auto::default(),
        title: form.title,
        body: form.body,
        status: "draft".to_owned(),
        author_id: user.id,
        published_at: Auto::default(),
        deleted_at: None,
    };
    match post.save(&pages.pool).await {
        Ok(_) => Redirect::to("/blog/posts").into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
```

Le formulaire, `templates/posts_new.html` :

```html
<form method="post">
  {{ csrf_input | safe }}
  <input name="title" required maxlength="200">
  <textarea name="body" required></textarea>
  <button>Create</button>
</form>
```

Ajoutez une ligne à la chaîne `Cli` dans `src/main.rs`. Les pages répondent sous `/blog/posts` ; `posts_list.html` et `posts_detail.html` sont dans `templates/`, à côté du formulaire :

```rust
.try_nest_with("/blog", urls::pages)
```

- Un handler écrit à la main n'a pas de `csrf_input` tant qu'il n'appelle pas `stamp_into_context`, et il doit renvoyer le cookie que cet appel retourne. Le POST lui-même est vérifié par la couche CSRF (`Cli::with_csrf()`, fonctionnalité `csrf`).
- `require_user_for_writes` est le garde à jeton Bearer de l'étape 14 : il convient à un client qui peut poser un en-tête (`fetch`, HTMX). Un simple formulaire de navigateur n'envoie aucun jeton : placez alors votre connexion par session devant la route ([Sessions](auth-sessions.md)) et lisez l'utilisateur de la même façon dans la requête.

---

## Liens entre les pages avec des URL nommées

Les pages d'un modèle se lient entre elles : la liste vers chaque ligne, une
ligne vers ses pages de modification et de suppression, un formulaire enregistré
vers la nouvelle ligne. Donnez un nom à chaque page une seule fois avec
`register_url!`, à côté des vues, et construisez chaque lien à partir du nom. Si
vous changez un préfixe, tous les liens suivent. [Noms d'URL & reverse](urls.md)
décrit toute l'API.

```rust
use rustango::register_url;

register_url!("post-list", "/posts");
register_url!("post-create", "/posts/new");
register_url!("post-detail", "/posts/{id}");
register_url!("post-update", "/posts/{id}/edit");
register_url!("post-delete", "/posts/{id}/delete");
```

`register_url!` nomme seulement un motif ; il ne monte pas de route. Gardez les
motifs égaux au préfixe passé à `.router(...)`.

**Dans les templates**, `url(name=..., <param>=...)` construit le lien.
`html_tera()` a déjà la fonction. La page de liste :

```html
<a href="{{ url(name='post-create') }}">New post</a>
{% for post in object_list %}
  <a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a>
{% endfor %}
```

La page de détail et la confirmation de suppression :

```html
<a href="{{ url(name='post-update', id=object.id) }}">Edit</a>
<a href="{{ url(name='post-delete', id=object.id) }}">Delete</a>
<a href="{{ url(name='post-list') }}">All posts</a>
```

```html
<form method="post">
  {{ csrf_input | safe }}
  <p>Delete "{{ object.title }}"?</p>
  <button>Delete</button>
  <a href="{{ url(name='post-detail', id=object.id) }}">Cancel</a>
</form>
```

**Après un enregistrement**, `success_url` accepte aussi un nom. Une création
peut envoyer le navigateur vers la page de la nouvelle ligne :

```rust
CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("post-detail")    // /posts/<the new id>
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("post-detail")    // back to the edited post
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
DeleteView::for_model(Post::SCHEMA)
    .success_url("post-list")
    .permissions_for_model()
    .tenant_router("/posts", tera);
```

Comment `success_url` est lu :

- Un chemin du même site (`/posts`, `/posts/{pk}`) reste un chemin, comme avant.
  Tout le reste est un nom de route.
- Les paramètres du nom sont remplis depuis la ligne. `{pk}` est la clé
  primaire, tout comme `{id}` (ou le champ `id`, si le modèle en a un). Tout
  autre `{champ}` prend la valeur de ce champ dans la ligne enregistrée, à la
  création seulement : après une modification ou une suppression, seule la clé
  primaire est connue.
- Les valeurs sont encodées en pourcentage : un `/` dans une valeur reste dans
  son segment.
- Sous `tenant_router`, un nom donne son motif enregistré tel quel : aucun
  préfixe de locataire n'est ajouté. Cela convient à la résolution par hôte ou
  sous-domaine. Avec un préfixe de chemin, utilisez plutôt un chemin relatif
  comme `./{pk}`.

Les erreurs échouent en mode fermé. Le navigateur ne reçoit jamais un nom brut
comme `Location` :

| Problème | Détecté | Résultat |
|---|---|---|
| Le nom n'est pas enregistré (une faute de frappe, ou une URL externe comme `https://…`) | à la construction du routeur | panic qui nomme la vue et le nom |
| Un paramètre ne correspond à aucun champ (`{slug}` sur un modèle sans `slug`) | à la construction du routeur | panic |
| Un paramètre autre que `{pk}` / `{id}` sur `UpdateView` ou `DeleteView` | à la construction du routeur | panic |
| Un paramètre est vide (NULL) dans la ligne enregistrée | après l'insertion | 500 journalisé, sans `Location` ; la ligne est enregistrée |
| L'URL remplie quitte le site (une valeur `{*rest}` qui commence par `/`) | après l'écriture | 500 journalisé, sans `Location` |
| Un nom avec paramètres sur un modèle à clé primaire composite | à la construction du routeur | panic |
| Un appel `url(...)` invalide dans un template (nom inconnu, paramètre manquant) | au rendu de la page | 500 journalisé |

---

## Le contexte Tera

Chaque vue estampille un contexte cohérent afin que les templates se portent proprement de l'une à
l'autre :

| Vue | Variables disponibles dans le template |
|---|---|
| `ListView` | `object_list` (les lignes de la page), `page`, `page_size`, `total`, `total_pages`, `has_next`, `has_prev`, `page_marks`, `prev_page_url` / `next_page_url`, `ordering`, `filters`, `search` (and `bulk_actions` when on) |
| `DetailView` | `object` (la ligne) |
| `CreateView` | `form` (`.fields`, `.errors`), `is_create` (true), `is_update` (false) — **pas d'`object`** |
| `UpdateView` | `form` (`.fields`, `.errors`), `object` (les champs listés, la clé primaire et les `.context_fields()`), `pk`, `is_create` (false), `is_update` (true) |
| `DeleteView` | `object` (la ligne à confirmer) |

Les lignes sont exposées sous forme de simples maps indexées par nom de colonne (`{{ post.title }}`),
avec le `NULL` SQL en `null`, qui se rend comme du texte vide. Utilisez `.context_object_name("posts" / "post")` pour
ajouter un alias plus convivial à côté de `object_list` / `object`.

Chaque entrée de `form.fields` porte `name`, `column`, `ty`, `required`, `nullable`, `max_length` et
`value`. `form.errors` est indexé par nom de champ et contient un message par champ, pas une
liste. Chaque vue estampille aussi `csrf_token` et `csrf_input`, et chaque routeur de vue
rejette un POST sans jeton correspondant.

Une case à cocher et une chaîne `blank` ne sont jamais `required`, ni un champ avec
`default` dans un formulaire de création : envoyé vide, il prend la valeur par défaut de la colonne.

`CreateView` n'estampille aucun `object`, donc `{{ object.title }}` dans un formulaire de
création est indéfini plutôt que vide — utilisez `{{ field.value }}` depuis `form.fields`, qui
est renseigné dans les deux cas.

### Filtres et vérifications de templates

Les templates sont rendus avec Tera 2 (`rustango::templates::tera` le réexporte).
`html_tera()` échappe chaque template et contient déjà les filtres et fonctions de
rustango (`url`, `querystring`, `localtime`, `json_encode`, `filesizeformat`,
`striptags`, `pluralize`, …) ainsi que tout filtre que vous enregistrez avec
`register_template_filter!`. `html_tera_from_glob(glob)` est identique, plus vos fichiers.

Tera vérifie chaque nom de filtre, de fonction et de test au chargement d'un template,
donc un filtre doit exister avant les templates. Enregistrez les filtres de toute
l'application avec la macro :

```rust
use std::collections::HashMap;
use serde_json::Value;

fn shout(value: &Value, _args: &HashMap<String, Value>) -> rustango::templates::extensions::Result<Value> {
    Ok(Value::String(value.as_str().unwrap_or("").to_uppercase()))
}
rustango::register_template_filter!("shout", shout);
```

Un filtre qui a besoin d'un état d'exécution (le traducteur, un manifeste d'assets)
se met d'abord sur la valeur `html_tera()` ; appelez ensuite
`rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")`.

`rustango::templates::default_filters::FILTERS` liste chaque filtre intégré par nom de gabarit ; `register_filters` les installe tous.

Tera 2 a retiré certains filtres intégrés de Tera 1 (`date`, `slice`, `urlencode`,
`slugify`, `json_encode`, …), en a renommé d'autres (`linebreaksbr` devient
`newlines_to_br`) et prend des arguments nommés (`default(value="")`, `truncate(length=20)`).
[UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) liste chaque changement. Le `json_encode`
de rustango échappe `<`, `>` et `&`, donc `{{ data | json_encode | safe }}` dans un
`<script>` ne peut pas le fermer.

`cargo run -- check --templates` charge vos templates sans base de données et
affiche chaque erreur de syntaxe et chaque nom inconnu avec son fichier et sa ligne
([manage check](manage.md#check---deploy)).

---

## TemplateView et RedirectView

Deux helpers sans modèle pour les pages que tout site possède :

**TemplateView** — rend un template statique avec un contexte fixe (une page « à propos », une page
d'atterrissage). Pas de modèle, pas de base de données :

```rust
use rustango::templates::views::TemplateView;

let app = TemplateView::new("about.html")
    .context_value("title", "About us")
    .router("/about", Arc::new(tera));
```

**RedirectView** — une redirection permanente ou temporaire sur une URL (pour les pages déplacées) :

```rust
use rustango::templates::views::RedirectView;

let app = RedirectView::to("/posts").router("/old-posts");
```

Elle répond `302 Found` ; `.permanent()` en fait un `301`.

**FormView** — un formulaire sans modèle. `FormView::<ContactForm>::for_form(handler)`
rend un formulaire `#[derive(Form)]` en GET (template `form.html` par défaut). En
POST, il valide et appelle votre handler async ; `Ok(())` redirige en `303`, et
`Err(msg)` ré-affiche le formulaire. Une saisie invalide le ré-affiche avec un
`422`. Son contexte est `errors` (une liste par champ ; les erreurs globales sous
`__all__`) et `values`. Comme pour toutes les vues ici, `.success_url` vaut `/` par
défaut.

---

## Mono-locataire vs multi-locataire

Chaque vue de modèle est livrée avec deux constructeurs de routeur — même builder, choisissez celui
qui correspond à la façon dont votre application gère les connexions à la base de données :

- **`.router(prefix, tera, pool)`** — mono-locataire ; capture un pool unique au moment du montage.
  Les exemples Create, Update et Delete ci-dessus utilisent `.tenant_router` ; pour une seule base, voir [Pages dans une application à une seule base](#pages-dans-une-application-à-une-seule-base).
- **`.tenant_router(prefix, tera)`** — multi-locataire ; résout une connexion par requête à partir
  de l'extracteur [`Tenant`](tenancy.md#comment-une-requête-trouve-son-tenant). Disponible avec les fonctionnalités
  `template_views` + `tenancy`. Les templates se portent inchangés de l'une à l'autre.

Cela reflète la séparation des ViewSets (`router` vs `tenant_router`).

---

## Servir un modèle des deux façons

Vous n'êtes pas limité à une seule porte d'entrée. Montez une API JSON *et* des pages HTML sur le
même modèle et le même pool — une API publique pour les clients, des pages rendues côté serveur
pour les personnes :

```rust
use rustango::api::viewset::ViewSet;
use rustango::templates::views::{ListView, DetailView};

let app = axum::Router::new()
    // JSON for API clients:
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).read_only().router("/api/posts", pool.clone()))
    // HTML pages for browsers:
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool));
```

Maintenant `GET /api/posts` renvoie l'enveloppe JSON paginée et `GET /posts`
renvoie une liste HTML rendue — mêmes lignes, même pool, deux formes. Cette configuration exacte est
ce qu'affirme le [test de support](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs).

---

## Pages d'erreur

Un layer transforme chaque 4xx/5xx de votre app en page pour les humains et
laisse les clients d'API tranquilles. Il est **désactivé par défaut** ; rien ne
change tant que vous ne l'activez pas. Nécessite la feature `template_views`.

### L'activer

Sur le serveur multi-locataire, le layer enveloppe tout : votre API, le login
du locataire, l'admin du locataire, la console opérateur et les layers du
framework.

```rust
use std::sync::Arc;
use rustango::http::error_pages::ErrorPagesLayer;

let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*.html")?);
let app = rustango::server::Builder::from_env().await?
    .api(my_app::urls::api())
    .error_pages(ErrorPagesLayer::new().templates(tera));
```

`AppBuilder::error_pages` fait de même pour une app à pool unique. Sur votre
propre routeur, montez-le avec `ErrorPagesRouterExt` et ajoutez le fallback 404 :

```rust
use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};

let app = Router::new()
    .route("/projects", get(projects))
    .fallback(rustango::http::error_pages::not_found)
    .error_pages(ErrorPagesLayer::new().templates(tera.clone()));
```

Avec `Cli` et un fichier de config, utilisez plutôt la section `[errors]` :

```toml
[errors]
enabled = true            # default false
templates = "templates"   # template root holding errors/404.html etc.; default "templates"
htmx_target = "#flash"    # HX-Retarget for htmx errors; default "#flash", "" sends none
```

Un répertoire `templates` absent est ignoré sans bruit ; un répertoire qui ne se
parse pas est journalisé. Dans les deux cas, les pages intégrées sont utilisées.

`cargo rustango new` écrit `[errors] enabled = true` dans
`config/default.toml`, donc un nouveau projet a les pages activées. Les projets
plus anciens restent désactivés tant qu'ils n'ajoutent pas la section.

### Ce que reçoit chaque client

| Requête | Réponse |
|---|---|
| Navigation navigateur (`Accept: text/html`, sans `HX-Request`) | Page HTML complète |
| htmx (`HX-Request`) | Fragment HTML, plus `HX-Retarget: <htmx_target>` et `HX-Reswap: innerHTML show:window:top` |
| Tout autre client (`fetch`, curl) | Corps inchangé ; un corps vide reçoit le message en texte brut |
| JSON / problem+json | Inchangé, sauf s'il porte un `Message` et qu'un navigateur ou htmx demande |
| `HEAD` | Inchangé |
| Une réponse marquée `rustango::http::error_pages::KeepBody` | Inchangée |

**Un corps d'erreur `text/html` est remplacé lui aussi**, sauf si la réponse est
marquée `KeepBody` : marquez toute page d'erreur HTML que vous construisez vous-même.

Seuls les corps texte (`text/plain`, `text/html`, aucun) et le JSON avec message
sont remplacés ; images et autres types passent. Une réponse habillée garde son
statut et ses en-têtes (`Retry-After` aussi) et reçoit `Vary: Accept, HX-Request`.

### Templates

Le premier template présent dans votre Tera l'emporte :

1. `errors/<code>.html`, p. ex. `errors/404.html`
2. `errors/4xx.html` ou `errors/5xx.html`
3. `errors/default.html`
4. la page intégrée

Les fragments htmx utilisent `errors/partial.html`, puis le fragment intégré.
Un template dont le rendu échoue est journalisé et la page intégrée est
utilisée ; une page d'erreur ne revient jamais vide.

`templates/errors/404.html` :

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ code }} · {{ title }}</h1>
  <p>{{ message }}</p>
  <p>Nothing at <code>{{ path }}</code>.</p>
  {% if user %}<p>Signed in as {{ user.username }}.</p>{% endif %}
  <a href="/">Back to the start</a>
</section>
{% endblock content %}
```

`templates/errors/5xx.html` :

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ title }}</h1>
  <p>{{ message }}</p>
  <form method="post" action="/feedback">{{ csrf_input | safe }}
    <button>Tell us what you were doing</button>
  </form>
</section>
{% endblock content %}
```

Contexte :

| Clé | Valeur |
|---|---|
| `code` | Le statut, p. ex. `404` |
| `title` | Un titre court par statut (« Not found ») |
| `message` | Ce qui s'est mal passé, pour l'utilisateur (voir plus bas) |
| `path` | Le chemin de la requête |
| `user` | `{ username, is_superuser }` de l'utilisateur connecté du locataire, ou null |
| `username`, `is_superuser` | La même chose, à plat |
| `csrf_token`, `csrf_input` | Un jeton CSRF et son input caché, sous le nom de cookie de votre layer CSRF. Le cookie n'est posé que si le template les utilise |
| `csp_nonce` | Le nonce CSP de cette requête, ou `""` |
| `brand_name`, `brand_logo_url`, `brand_css`, `theme_mode` | Depuis `[brand]` |

`user` nécessite la feature `tenancy` et un hôte de locataire ; ailleurs il vaut
null. Les templates sont par app : chaque locataire reçoit les mêmes.

### La page intégrée

HTML autonome : pas de CDN, pas de script, CSS inline avec le nonce CSP de la
requête, les tokens de thème de l'admin (clair et sombre). Avec `[errors]` dans
les settings, elle affiche `[brand] name` et `logo_url` ; `primary_color` et
`theme_mode` fixent les couleurs (ils nécessitent la feature `tenancy`, dont elle
réutilise le code de marque). `ErrorPagesLayer::brand(&settings.brand)` fait de
même en code.

### Le message

Un handler donne des mots à la page avec `rustango::http::error_pages::Message`, une
extension de réponse, ou avec `PageError`, qui en porte un :

```rust
use rustango::http::error_pages::{Message, PageError};

async fn project(Path(slug): Path<String>) -> Result<Html<String>, PageError> {
    let project = find_project(&slug)
        .await
        .map_err(PageError::server)?            // logged; the page says something generic
        .ok_or_else(|| PageError::not_found("No project with that name."))?;
    Ok(Html(render_project(&project)))
}

async fn archived() -> impl IntoResponse {
    (StatusCode::GONE, Message::new("This project was archived."))
}
```

Sans `Message`, un corps 4xx `text/plain` de 2 Kio au plus est le message (les
rejets d'axum, la vérification CSRF), sinon le texte par défaut du statut. La
première lettre passe en majuscule.

Un 5xx ne montre jamais sa cause : la page utilise le texte générique, et
`PageError::server(e)` journalise `e` et envoie le même corps opaque que tout
autre 5xx. Ce n'est que lorsque `RUSTANGO_DISCLOSE_ERRORS` est défini qu'une
page 5xx montre son message ou son corps — la même règle que pour tout corps 5xx
du framework.

`PageError::forbidden(msg)` et `PageError::new(status, msg)` couvrent les autres
statuts. `ErrorPagesLayer::htmx_swap(..)` change la valeur `HX-Reswap`.

### Ce qui est couvert

Monté par `Builder::error_pages` (ou `[errors]`), le layer se place à
l'intérieur des en-têtes de sécurité et à l'extérieur de tout le reste ; il
habille donc :

- les chemins et hôtes inconnus (404), et les 405 ;
- le 500 du panic guard ;
- le 403 du layer CSRF, avec sa raison ;
- les gardes `login_required_or_401` / `*_or_403` (401, 403) ;
- la limite de corps (413), le timeout de requête (504), le rate limit et le throttle de login (429) ;
- les rejets d'axum (400, 415, 422) ;
- les refus et 404 de l'admin du locataire, et les chemins inconnus de la console opérateur.

Les pages qui portent leurs propres contrôles gardent leur aspect : toute page
d'erreur HTML de l'admin, de l'admin tenant, de la console opérateur et des vues
génériques, comme un formulaire réaffiché avec son erreur, la page « admin
access required » (elle a un formulaire de déconnexion) et la page « table not
migrated ». Marquez vos propres réponses avec `KeepBody`
pour faire de même.

### Migrer depuis un middleware d'erreur écrit à la main

Une app qui avait son propre middleware `error_pages` peut supprimer :

- le middleware (`from_fn(error_pages)`) et son `.fallback(not_found)` ;
- sa table titres/messages : `rustango::http::error_pages::error_words` est la même table ;
- son extension de message privée : renvoyez `PageError` ou `Message` ;
- le clonage d'en-têtes/extensions qu'il faisait pour poser le CSRF et trouver l'utilisateur.

Gardez `templates/error.html` comme `templates/errors/default.html` et l'alerte
htmx comme `templates/errors/partial.html` ; les clés du contexte sont les mêmes.

---

## Aides pour les pages : messages flash, CSV et fichiers SEO

De petites briques dont la plupart des sites ont besoin tôt ou tard. Chacune est une simple fonction ou une couche que vous branchez ; rien n'est monté pour vous.

### Messages flash

Un message flash est une note qui ne s'affiche qu'une fois, comme « Enregistré. » Le handler la range dans un cookie signé et redirige ; la page suivante la lit et l'efface. Grâce à la signature, un visiteur ne peut pas écrire la sienne.

```rust
use rustango::http::messages;

const SECRET: &[u8] = b"load this from your secret store";

// After a save: stage the message and redirect, in one call.
async fn save(headers: axum::http::HeaderMap) -> axum::response::Response {
    messages::redirect_with_success(SECRET, &headers, "Saved.", "/items")
}
```

`redirect_with_info`, `redirect_with_warning` et `redirect_with_error` font la même chose à d'autres niveaux. Sur la page qui les affiche, `stamp_into_context(SECRET, &headers, &mut ctx)` met une liste `messages` dans le contexte Tera et renvoie le cookie qui l'efface. Renvoyez ce cookie, sinon les notes s'affichent deux fois :

```html
{% for msg in messages %}
  <div class="message message--{{ msg.level }}">{{ msg.body }}</div>
{% endfor %}
```

Le cookie est `HttpOnly` et `SameSite=Lax`, mais pas `Secure`. Gardez les secrets hors du texte du message et terminez TLS devant l'app.

### Téléchargements CSV

`CsvResponse` fait afficher au navigateur la boîte « Enregistrer sous ». Construisez le corps avec `csv_from_json_rows`, qui met les champs entre guillemets et neutralise aussi les cellules qui commencent par `=`, `+`, `-` ou `@`, pour qu'un tableur ne les exécute pas comme des formules.

```rust
use rustango::http::csv_response::CsvResponse;
use rustango::text::csv::csv_from_json_rows;
use serde_json::json;

async fn export() -> CsvResponse {
    let rows = vec![json!({"id": 1, "name": "Alice"}), json!({"id": 2, "name": "Bob, Jr."})];
    CsvResponse::new(csv_from_json_rows(&["id", "name"], &rows)).filename("users.csv")
}
```

`.inline()` affiche plutôt le fichier dans le navigateur. `CsvResponse` demande la feature `admin` ; `CsvWriter` (`headers`, `row`) est toujours là.

### Sitemaps et flux

Ces deux-là ne construisent que le texte XML. Vous ajoutez la route et fixez le `Content-Type` (`application/xml` pour un sitemap, `application/rss+xml` ou `application/atom+xml` pour un flux).

```rust
use rustango::templates::sitemaps::{render_sitemap, ChangeFreq, SitemapEntry};
use rustango::templates::syndication::{render_rss, Feed, FeedItem};

let sitemap = render_sitemap(&vec![
    SitemapEntry::new("https://example.com/articles/hello")
        .with_changefreq(ChangeFreq::Weekly)
        .with_priority(0.8),
]);

let feed = Feed {
    title: "Example blog".into(),
    link: "https://example.com/".into(),
    description: "Latest articles.".into(),
    language: Some("en".into()),
    last_build_date: None,
    items: vec![FeedItem::new("Hello", "https://example.com/articles/hello")],
};
let rss = render_rss(&feed); // render_atom(&feed) for Atom
```

Un site avec beaucoup de pages découpe le sitemap : `render_sitemap_index` écrit le fichier d'index qui pointe vers les morceaux. Utilisez des URL complètes ; les robots refusent les relatives.

### Pages plates et redirections

Pour des pages « À propos » et « Confidentialité » qui ne changent jamais, remplissez une `FlatPageMap` et montez `flatpages_middleware`. Pour des URL retirées, remplissez une `RedirectMap` et montez `redirects_middleware`. Les deux comparent le chemin exact et laissent passer toute autre requête.

```rust
use axum::{middleware::from_fn_with_state, Router};
use rustango::http::redirects::{redirects_middleware, RedirectMap};
use rustango::templates::flatpages::{flatpages_middleware, FlatPage, FlatPageMap};
use std::sync::Arc;

let pages = Arc::new(FlatPageMap::new().add("/about", FlatPage::new("About", "<h1>About us</h1>")));
let moved = Arc::new(RedirectMap::new().add_permanent("/old-blog", "/blog"));

let app: Router = Router::new()
    .layer(from_fn_with_state(pages, flatpages_middleware))
    .layer(from_fn_with_state(moved, redirects_middleware));
```

`add_permanent` envoie un `301`, `add` un `302`. Une requête autre que GET ou HEAD reçoit `308` ou `307`, si bien que son corps survit. La query string est conservée. Le corps d'une page plate est envoyé tel quel : n'y mettez jamais de texte d'utilisateur non échappé, et ne construisez la table de redirections qu'à partir de valeurs que vous contrôlez : une destination venue d'un visiteur est une redirection ouverte.

---

## Voir aussi

- [ViewSets — API REST CRUD](viewsets.md) — le pendant JSON/API, en profondeur.
- [Admin](admin.md) — l'admin auto-généré est construit sur ces mêmes vues.
- [URL & routage](urls.md) — comment composer ces routeurs dans votre application.
- [Sérialiseurs](serializers.md) — façonnez le JSON quand vous prenez la voie de l'API.
