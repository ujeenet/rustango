# Promesa de estabilidad

Desde 1.0.0, Rustango sigue el [versionado semántico](https://semver.org). Esta página dice qué cubre y qué no.

## Qué significa un número de versión

- **Patch** (1.0.x): solo correcciones de errores. Ningún elemento público nuevo, ningún cambio de comportamiento al que tengas que reaccionar.
- **Menor** (1.x.0): funciones nuevas, elementos opcionales nuevos, deprecaciones. El código que compila con 1.0 sigue compilando y se comporta igual.
- **Mayor** (x.0.0): cambios incompatibles. Cada uno aparece en [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) con su solución.

Un elemento deprecado se queda hasta la siguiente versión mayor. Nunca se elimina en una menor.

## Qué está cubierto

- Todo elemento público al que llegas por una ruta documentada: tipos, funciones, traits, macros y sus firmas.
- Las macros derive y de atributo: los atributos que aceptan y el código que te hacen escribir.
- Las dos variantes del ORM ([guía del ORM](orm.md#variantes-estricta-y-flexible)). Estricta: las constantes de columna tipadas y sus métodos de `Column` (`eq`, `set`, `set_expr`, `f`, `asc`, `desc`, …), `TypedFilter`, `TypedExpr`, `TypedAssignment`, `TypedOrder`, `TypedNullsOrder`, `ModelExpr`, y los traits que toman los builders (`IntoOrderBy`, `IntoWindowOrder`, `IntoModelExpr`, `ColumnRef`, `ColumnOf`, `RelatedField`, `ForeignKeyOf`, `ForeignKeyValue`). Una llamada estricta que compila sigue compilando, y una columna del modelo equivocado sigue fallando. Flexible: las formas con strings (`filter("title__icontains", ..)`, `order_by(&[("id", true)])`, `F("col")`) y el `QueryError` que devuelven.
- Los nombres de features. Una feature nunca se renombra ni se elimina en una menor. Su contenido puede crecer.
- Los formatos que guardas o envías: formatos de sesión y de cookie firmada, formato del hash de contraseñas, formato de los archivos de migración, tablas del registro de migraciones, y el sobre de los payloads de jobs sellados `{"$rustango_sealed":1,"kid":"…","ct":"…"}` (versión 1; `kid` nombra la clave, una versión posterior recibe un número nuevo, y una versión que no sabe leerlo deja la fila para una que sí). El sobre no liga el id de la fila: alguien que puede escribir en la tabla puede repetir una fila sellada.
- El JSON que envía un ViewSet: los sobres de lista (página, cursor, limit/offset), los códigos `error` y el estado HTTP que corresponde a cada uno. Un token de cursor de una versión 1.x anterior se sigue aceptando. Una respuesta puede ganar claves nuevas.
- Los formatos de error de las respuestas del framework ([convenciones de API](api-conventions.md#un-formato-de-error)): las claves `Rustango` `error`, `message`, `status`, `details`, y los miembros RFC 7807 `type`, `title`, `status`, `detail`, `instance`, `details`. `type` es `about:blank` por defecto; una app puede poner el suyo por error con un renderizador propio. `instance` es la ruta de la petición, nunca la query. Se pueden añadir claves nuevas.
- Los comandos CLI y sus opciones bajo `manage` y `cargo rustango`.
- El comportamiento por defecto del borrado lógico, congelado: los querysets de un modelo `#[rustango(soft_delete)]` y los atajos de `Model` construidos sobre ellos ocultan las filas borradas, salvo que la consulta llame a `.with_trashed()` (o levante el global scope `"soft_delete"`). Las lecturas desde una fila que ya tienes — los métodos de instancia por clave primaria, una `ForeignKey` directa, `select_related` — las siguen viendo. Ver [Borrado lógico](orm.md#borrado-lógico-soft-delete).

## Qué no está cubierto

Estas partes pueden cambiar en una versión menor:

- **Todo lo que es `#[doc(hidden)]` o empieza por `__`**, como `rustango::__rt`: módulos ocultos, reexportaciones, funciones y métodos de trait (la mayoría de los métodos de `Dialect`, los internos del motor v1 en `migrate`). Existen para las macros y el framework; no los uses directamente.
- **Las salidas al driver**: todo elemento cuya firma nombra un tipo de sqlx — `rustango::sql::sqlx`, `Pool::as_postgres` / `as_mysql` / `as_sqlite`, las variantes de `Pool`, `Pool::connect_postgres` y similares, `PoolConn::conn` / `PoolTx::conn`, y cualquier otro que reciba o devuelva uno, como `TenantPools::new` o `Tenant::pool_conn`. Te dan los tipos del driver, así que siguen sus versiones (ver abajo).
- **Las features que empiezan por `_`**, como `_axum` o `_tera`. Son fontanería interna; activa la feature pública en su lugar.
- **El texto exacto** de mensajes de error, líneas de log, HTML del admin y plantillas por defecto. Compara variantes de error, no su texto.
- **Qué error del driver es un «sin filas».** Usa `ExecError::is_not_found()`, la prueba estable; el `sqlx::Error::RowNotFound` que envuelve sigue al driver.
- **El SQL que emite Rustango.** Los resultados siguen igual; las sentencias exactas pueden cambiar.
- **Los valores por defecto que son límites de seguridad** (timeouts, tamaños máximos, límites de tasa) pueden volverse más estrictos en una menor si un arreglo de seguridad lo necesita. El cambio aparece en el CHANGELOG.

## Traits que implementas

Cuando añadimos un método a un trait público que implementas (por ejemplo un backend de almacenamiento, de caché o de autenticación), el método nuevo siempre tiene un cuerpo por defecto. Tu implementación sigue compilando. Una cola de trabajos propia implementa `JobRegistry`, `JobSink` y `JobQueue`.

Los traits sellados (`Dialect`, `TenantDb`, `TenantPoolInvalidator`, `TenantProvisioner`, `TenantBound`) no se pueden implementar fuera de Rustango, así que pueden ganar métodos en una versión menor.

## Métodos de los modelos

`#[derive(Model)]` mantiene estos métodos inherentes, congelados para 1.x: `objects`, `insert` / `insert_on` / `insert_tx`, `save` / `save_on` / `save_tx`, `save_if` / `save_if_on`, `delete` / `delete_on` / `delete_tx`, y los hooks ocultos `__rustango_*`. Un campo con uno de estos nombres es un error de compilación.

Todos los demás métodos de modelo están en los traits del preludio `ModelShortcuts`, `PkShortcuts` y `SoftDeleteShortcuts`, que solo implementa el derive. Pueden ganar métodos en una versión menor. Un campo o un método inherente tuyo con el mismo nombre gana, y el atajo sigue disponible como `<Post as ModelShortcuts>::count(&pool)`. Si un atajo nuevo choca con un método de otro trait en ámbito (error E0034), llámalo igual.

## Dependencias en la API pública

La API pública de Rustango expone tipos de **axum**, **sqlx** y **Tera**, y `indexmap::IndexMap` en el modelo OpenAPI. Una nueva versión mayor de cualquiera de ellas es un cambio incompatible para ti, así que solo llega en una nueva versión **mayor** de Rustango.

Las demás dependencias son privadas. Las actualizamos en cualquier versión.

## Versión mínima de Rust (MSRV)

- Rustango 1.0 necesita **Rust 1.94** o posterior.
- La MSRV solo sube en una versión **menor**, nunca en un patch, y las notas de la versión lo dicen.
- Nos mantenemos al menos dos versiones de Rust por detrás de la estable actual.

## Nombres que siguen en pareja

Un comportamiento tiene un nombre. Estas parejas difieren a propósito:

- `QuerySet::only(cols)` y `defer(cols)`: formas de inclusión y exclusión de una proyección, ambas devuelven un `ValuesQuerySet`; `only` es el mismo IR que `values_dict`.
- `order_by_asc(col)` / `order_by_desc(col)` y `order_by(&[(col, desc)])`: las dos primeras son atajos de una columna que añaden a la misma lista.
- `reorder(items)` y `order_by(items)`: `reorder` reemplaza la lista, `order_by` añade.

## Tipos que pueden crecer

- Cada enum público, y los structs solo de salida (informes, resultados, eventos), son `#[non_exhaustive]`. Añadir una variante o un campo no es un cambio incompatible. Termina un `match` sobre ellos con `_`. Unos pocos enums siguen cerrados.
- Los structs que construyes (config, opciones, ajustes y registros como `Operator`, `TenantContext`, `WebhookState`, `PendingEntry`, `ProvisionPayload`) también son `#[non_exhaustive]`. Constrúyelos con `new` o `Default` y los setters `with_*`, por ejemplo `Operator::new` o `ConflictClause::do_update`. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lista cada tipo y su constructor.
- Los hooks de reqwest en `rustango::http::reqwest` (`client_builder`, `client`, `ClientConfig`, `FromReqwest`, `WithHttp`, `WithClientConfig`) quedan fuera de semver. Siguen la versión de reqwest.

## Antes de 1.0

Las versiones anteriores a 1.0.0 (0.x) no siguen estas reglas: una menor 0.x puede romper cosas. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lista cada ruptura y su solución.
