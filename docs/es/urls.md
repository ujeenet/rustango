# Nombres de URL y reverse

Codificar URLs a mano (`/posts/42`) por todos los handlers y templates es frágil —
cambia una ruta y cada literal se rompe en silencio. **Rustango** te da la
respuesta a eso: **nombra un patrón de URL una vez, luego construye la URL por
su nombre en todas partes** — en Rust con `reverse(...)`, en templates con
`{{ url(...) }}`, y en redirecciones con `redirect_to_view(...)`; `resolve_url(...)`
acepta indistintamente un nombre o una ruta ya formada.

[![URLs reverse con nombre: register_url! nombra un patrón, reverse() construye la URL en Rust, y {{ url(...) }} construye la URL en un template](../img/urls.png)](../img/urls.png)

> **Fuente:** `rustango::http::urls` (`register_url!`, `reverse`, `reverse_owned`,
> `all_routes`, `duplicates`, `register_url_tag`) y `rustango::http::shortcuts`
> (`resolve_url`, `redirect_to_view`).

> **¿Nuevo con algún término aquí?** *ruta*, *reverse*, *namespacing* — consulta
> el [glosario](glossary.md).

---

## Tabla de contenidos
- [Registrar una URL con nombre](#registrar-una-url-con-nombre)
- [Reverse en Rust](#reverse-en-rust) · [Reverse en templates](#reverse-en-templates)
- [Redirigir por nombre](#redirigir-por-nombre) · [Con vistas de template](#con-vistas-de-template) · [Namespacing](#namespacing)
- [Inspeccionar el mapa de URLs](#inspeccionar-el-mapa-de-urls) · [Errores](#errores)
- [Patrones regex y de ruta tipados](#patrones-regex-y-de-ruta-tipados) · [Notas y límites](#notas-y-límites)

---

## Registrar una URL con nombre

`register_url!("name", "/pattern")` registra un mapeo nombre → patrón. Se ejecuta
al cargar el módulo (vía `inventory`), así que la ruta aterriza en un registro
global en el momento en que su módulo se enlaza — sin archivo de rutas central que editar,
y nada que cablear a mano.

```rust
use rustango::register_url;

register_url!("post-detail", "/posts/{id}");
register_url!("user-posts",  "/users/{user_id}/posts/{post_id}");
register_url!("home",        "/");
```

Los placeholders usan la sintaxis de ruta `{name}` de axum. El patrón es la misma
cadena en la que montas el handler — mantenlos sincronizados (registra el nombre
junto a donde construyes la ruta).

---

## Reverse en Rust

`reverse(name, &params)` sustituye los `{placeholders}` del patrón por los valores
dados (percent-encodando cada uno) y devuelve la URL:

```rust
use std::collections::HashMap;
use rustango::http::urls::reverse;

let mut params = HashMap::new();
params.insert("id", "42".to_string());

let url = reverse("post-detail", &params)?;   // → "/posts/42"
```

Para claves dinámicas (p. ej. valores ensamblados a partir de una petición),
`reverse_owned` toma `HashMap<String, String>` en lugar de
`HashMap<&str, String>`:

```rust
use rustango::http::urls::reverse_owned;
let url = reverse_owned("post-detail", &owned_params)?;
```

`reverse` es **estricto**: un placeholder faltante, o una clave `params` extra que
el patrón no tiene, es un error (no un desajuste silencioso) — consulta
[Errores](#errores).

---

## Reverse en templates

Los templates obtienen una función `url` para Tera. Regístrala una
vez en tu instancia `Tera` durante el setup (está detrás del feature
`template_views`):

```rust
rustango::http::urls::register_url_tag(&mut tera);
```

Luego llama a `url(name=..., <param>=...)` en cualquier template — `name` es
obligatorio, y cada otro argumento con nombre es un parámetro de ruta (se aceptan
cadenas, números y booleanos):

```jinja
<a href="{{ url(name='post-detail', id=42) }}">View post</a>
<a href="{{ url(name='user-posts', user_id=7, post_id=42) }}">…</a>
```

Para guardar el resultado en una variable, usa el `{% set %}` de Tera:

```jinja
{% set post_url = url(name='post-detail', id=post.id) %}
<a href="{{ post_url }}">{{ post.title }}</a>
```

Un argumento `null` (normalmente una variable de template no definida) falla
ruidosamente en lugar de producir en silencio una URL rota.

Para query strings, `rustango::http::urls::register_querystring_filter(&mut tera)` añade
un filtro `querystring`. Toma la query actual y reemplaza claves:
`{{ qs | querystring(page=2) }}`. Un valor `null` quita una clave, y un resultado
vacío es la cadena vacía, sin `?` colgando.

---

## Redirigir por nombre

`rustango::http::shortcuts` ofrece helpers de redirección que trabajan con nombres de
ruta, de modo que los handlers nunca codifican un `Location` a mano:

```rust
use std::collections::HashMap;
use rustango::http::shortcuts::{redirect_to_view, resolve_url};

// redirect('post-detail', id=42) → 302 Location: /posts/42
let mut params = HashMap::new();
params.insert("id", "42".to_string());
let response = redirect_to_view("post-detail", &params)?;
```

`resolve_url(spec, &params)` acepta ambas cosas: una URL del mismo sitio (una ruta
`/…` que no sea `//host` ni `/\host`, `./`, `../`) se devuelve sin cambios; en caso
contrario se trata como un nombre de ruta y se resuelve por reverse. Útil para un
parámetro `?next=` o un ajuste que pueda contener *o bien* una ruta *o bien* un
nombre:

```rust
let url = resolve_url("post-detail", &params)?;  // name  → "/posts/42"
let url = resolve_url("/dashboard", &params)?;   // path  → "/dashboard" (as-is)
```

(Para redirecciones crudas a una URL conocida, `rustango::http::shortcuts::redirect(url)`
devuelve un simple `302`.)

**`resolve_url` nunca devuelve una URL de otro sitio.** `http://evil.example` y
`//evil.example` no son nombres de ruta y fallan con `UnknownName`. Para redirigir a
propósito a una URL absoluta, compruébala con
`rustango::http::urls::url_has_allowed_host_and_scheme(url, &allowed_hosts, require_https)`
y pásala directamente a `redirect`.

---

## Con vistas de template

`CreateView`, `UpdateView` y `DeleteView` aceptan un nombre de ruta como
`success_url`, leído como `resolve_url` lee un valor: una ruta del mismo sitio
sigue siendo una ruta, y todo lo demás es un nombre. `.success_url("post-detail")`
en un `CreateView` lleva al navegador a la página de la fila nueva. Los `{pk}` e
`{id}` del nombre toman la clave primaria de la fila, y cualquier otro `{campo}`
toma el valor de ese campo en la fila guardada (solo al crear; después de una
edición o un borrado solo se conoce la clave).

Un nombre sin registrar, una URL externa o un parámetro que la vista no puede
rellenar detiene la construcción del router con un panic. Un parámetro NULL en
la fila guardada da un 500 registrado. El navegador nunca recibe un nombre sin
resolver como `Location`. Los templates enlazan con `url(...)` como arriba.
[Vistas HTML](html-views.md#enlaces-entre-páginas-urls-con-nombre) muestra el
ejemplo completo.

---

## Namespacing

No hay un namespace de app auto-aplicado — cada `register_url!`
aterriza en un único registro global. El namespacing es una **convención en el
nombre mismo**: prefija con `app:` y pasa el nombre completo a
`reverse("app:detail")`.

```rust
register_url!("blog:post-detail", "/blog/posts/{id}");
register_url!("shop:product",     "/shop/products/{slug}");
```

```rust
reverse("blog:post-detail", &params)?;   // "/blog/posts/42"
```

Los dos puntos son simplemente parte de la cadena registrada — elige un prefijo
consistente por app para evitar colisiones.

---

## Inspeccionar el mapa de URLs

Lista cada ruta registrada desde la CLI — útil para una auditoría rápida o para
scriptear:

```bash
cargo run -- showurls                  # plain table of name → pattern
cargo run -- showurls --format json    # machine-readable
```

En código, `all_routes()` devuelve todo el registro, y `duplicates()` devuelve
cualquier nombre registrado más de una vez (gana el primero en caso contrario —
conviene aseverarlo al arrancar):

```rust
use rustango::http::urls::{all_routes, duplicates};

for route in all_routes() {
    println!("{} → {}", route.name, route.pattern);
}

let dups = duplicates();
assert!(dups.is_empty(), "duplicate URL names: {dups:?}");
```

---

## Errores

`reverse` / `reverse_owned` / `resolve_url` / `redirect_to_view` devuelven
`Result<_, rustango::http::urls::ReverseError>`:

| Variante | Cuándo |
|---|---|
| `UnknownName(name)` | Ningún `register_url!` se ejecutó para ese nombre (errata, o su módulo no se enlazó). |
| `MissingParam { name, param }` | El patrón tiene `{param}` pero `params` no lo proporcionó. |
| `UnexpectedParam { name, param }` | `params` llevaba una clave que el patrón no tiene (atrapa erratas). |
| `MalformedPattern { name, detail }` | El patrón registrado está malformado (p. ej. una `{` sin cerrar). |

En los templates estos afloran como errores de render de Tera (un 500 vía
`http::shortcuts::render` / `template_views`), así que un `{{ url(...) }}` erróneo falla
de forma visible en lugar de renderizar un enlace roto.

---

## Patrones regex y de ruta tipados

**Rustango no tiene rutas con regex, y nunca se aplica ningún convertidor de ruta.** Un
segmento de patrón es o bien un literal (`/posts/new`) o un placeholder `{name}`
que captura exactamente un segmento; `{*name}` captura el resto de la ruta. Ese es
todo el vocabulario — no hay `r'(?P<year>[0-9]{4})'`, y `{int:id}` **no** restringe
`id` a un entero.

### Por qué — el matcher no es un motor de regex

El enrutamiento *es* [axum](https://docs.rs/axum) 0.8, y axum empareja rutas con
[`matchit`](https://docs.rs/matchit), un router de **radix-trie (árbol radix)**.
Recorre la URL un segmento a la vez por un árbol de prefijos, de modo que un match
cuesta O(longitud de la ruta) y es independiente de cuántas rutas hayas registrado.
Un router de regex hace lo contrario: evalúa una lista de patrones de arriba abajo,
ejecutando la regex de cada entrada contra la ruta hasta que una coincide. El trie
compra emparejamiento en tiempo constante y una precedencia inequívoca de «gana el
literal más específico» — a costa de no expresar restricciones de clase de
caracteres *en la ruta misma*.

Rustango hereda ese matcher por completo. **No hay un segundo resolvedor basado en
regex** superpuesto, y `register_url!` registra deliberadamente las *mismas*
cadenas `{name}` que el router ya entiende — nunca compila una regex. Así que las
rutas regex no están «apagadas»; la capa de enrutamiento simplemente nunca fue un
motor de regex de entrada.

La forma `{int:id}` se acepta solo como **facilidad de portado** para `reverse()`:
el constructor divide el placeholder por `:` y conserva solo el nombre, descartando
el prefijo de tipo ([`urls.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/http/urls.rs)). Eso permite que
`reverse()` funcione sobre un patrón copiado literalmente de una definición de
ruta tipada de otro framework — pero nada valida que el valor suministrado sea
realmente un entero.

### Cómo expresar una ruta restringida

Empareja el segmento con un simple `{placeholder}`, luego impón su forma donde se
usa el valor. Una ruta que solo deba aceptar años de cuatro cifras queda así:

```rust
register_url!("article-by-year", "/articles/{year}");
// router:
.route("/articles/{year}", get(article_by_year))

async fn article_by_year(Path(year): Path<String>) -> impl IntoResponse {
    // the router accepted any single segment; enforce [0-9]{4} here
    match year.parse::<u16>() {
        Ok(y) if (1000..=9999).contains(&y) => render_year(y).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
```

Para rechazar *antes* de que el handler se ejecute, pon la comprobación en un extractor axum personalizado
(`FromRequestParts`) y toma ese tipo como argumento del handler en lugar de
`Path<String>` — el framework no incluye ninguno, pero el trait de extractor de
axum es la costura prevista. El crate `regex` ya es una dependencia (el ORM lo usa
para los lookups `__regex`), así que un extractor validador puede compilar una
`Regex` una vez y reutilizarla entre peticiones.

---

## Notas y límites

- **El registro es en tiempo de enlace.** Un `register_url!` solo surte efecto si su
  módulo se compila en el binario. Un error `UnknownName` normalmente significa que
  el nombre es una errata *o* que su módulo no se referencia en ningún sitio (así
  que el linker lo descartó).
- **Los patrones no se validan contra tus rutas reales.** `register_url!` registra
  un mapeo nombre → cadena; no comprueba que haya realmente un handler montado en
  ese patrón. Registra el nombre junto a donde montas la ruta para que se mantengan
  sincronizados.
- **Los valores se percent-encodan** con `reverse`, así que son seguros para
  colocar en un header `Location` o un `href`. Un catch-all `{*rest}` toma la clave
  `rest` y conserva sus separadores `/`.
- **Sin convertidores regex/tipados** en los patrones (del tipo `<int:pk>`);
  los placeholders son simples `{name}` y los valores se sustituyen tal cual
  (después de codificar). Consulta [Patrones regex y de ruta tipados](#patrones-regex-y-de-ruta-tipados)
  para el porqué, y cómo restringir una ruta en su lugar.


---

## Véase también

- [Vistas HTML](html-views.md)
- [ViewSets](viewsets.md)
- [Middleware](middleware.md)
