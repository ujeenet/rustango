# Notas de la versión

Cada cambio visible para el usuario llega con una entrada en el changelog. Esta página es la ruta hacia ellas, porque hasta ahora el sitio de documentación no tenía ninguna — quien leía aquí veía encabezados etiquetados con una versión dentro de las guías y nada más, y así fue como un encabezado clavado en 0.42 acabó leyéndose como «la documentación se detuvo en 0.42».

## Dónde viven las notas

| Qué | Dónde | Mejor para |
|---|---|---|
| Historial completo, todas las versiones | [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md) | «cuándo cambió esto, y qué más se movió con ello» |
| Una página por versión | [GitHub Releases](https://github.com/ujeenet/rustango/releases) | «qué hay en la versión a la que acabo de actualizar» |
| Qué hay en la API ahora mismo | [docs.rs/rustango](https://docs.rs/rustango) | firmas, documentación por elemento |

El changelog es la fuente; una página de release es el mismo contenido para una sola versión. Ambos están solo en inglés.

## Cómo leer una entrada

Las entradas se agrupan bajo `Added` (añadido), `Changed` (cambiado), `Fixed` (corregido), `Removed` (eliminado) y `Security` (seguridad), la versión más nueva primero, siguiendo [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Dos convenciones que conviene conocer:

- **Las entradas dicen por qué, no solo qué.** Una entrada que cambia el comportamiento explica lo que ocurría antes, porque eso es lo que te dice si te afecta.
- **Las entradas antiguas nombran un issue.** El número entre paréntesis enlaza la discusión que produjo el cambio, que suele tener más detalle del que cabe en la entrada.

## Versiones

La más reciente primero. Cada entrada enlaza [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) para los pasos y la página de release de GitHub para las notas completas.

### 0.95.0 (2026-12-12)

La última versión que rompe la API antes de la 1.0.0. Gracias a Aleksandr Pastukhanov, que lideró el motor de migraciones v2. [Actualización](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0950) · [Página del release](https://github.com/ujeenet/rustango/releases/tag/v0.95.0)

- Paso de actualización: los roles tienen un indicador `managed`, en false en las filas existentes. Tras `migrate`, ejecuta `manage adopt-role <tenant> <name>` por cada rol que nombren tus seeds o tus mapas de roles SSO.
- El motor v2 es el motor de migraciones por defecto. El motor v1 queda congelado para 1.x: solo correcciones de errores, y los proyectos MariaDB se quedan en él.
- Alias de esquema: `#[rustango(schema = "...")]` pone un modelo en una tabla de otra base o de otro esquema, resuelto por tenant mediante `[tenancy.schema_aliases]`.
- Una sola regla de permisos: quien no es superusuario solo concede codenames que tiene. Los cambios de permisos se auditan, y las funciones de concesión toman un `Grantor`.
- Valores seguros por defecto: el admin del tenant exige `auth.access_admin`, los routers MCP exigen una elección de autenticación explícita, y las tablas de permisos son `admin_only`.

### 0.90.0 (2026-12-05)

[Actualización](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0900) · [Página del release](https://github.com/ujeenet/rustango/releases/tag/v0.90.0)

- sqlx 0.9, Tera 2 y reqwest 0.13. La versión mínima de Rust es 1.94.
- El conjunto de features por defecto es más delgado. `batteries` conserva el conjunto completo anterior.
- El código de tenancy es genérico sobre un solo trait sellado `TenantDb` (Postgres, MySQL, SQLite).
- `ExecError::is_not_found()` y `ExecError::db_code()` reemplazan el match sobre errores del driver.
- `manage check --templates` informa errores de sintaxis de plantillas con archivo y línea, sin base de datos.

### 0.80.0 (2026-12-04)

[Actualización](https://github.com/ujeenet/rustango/blob/main/history/UPGRADING.md#0800) · [Página del release](https://github.com/ujeenet/rustango/releases/tag/v0.80.0)

- Los módulos raíz pasaron a grupos (`testkit`, `text`, `crypto`, `middleware`, `http`, `templates`, `api`, `orm`, `auth`). Las rutas antiguas están obsoletas.
- Se eliminan todos los elementos obsoletos de versiones anteriores.
- Los enums públicos y los structs de solo salida son `#[non_exhaustive]`.
- La API de permisos toma ids tipados, `UserId` y `RoleId`.
- Las revocaciones JWT van por defecto a un almacén de base compartido, así que un cierre de sesión llega a cada réplica.

## Versionado

El proyecto sigue [SemVer](https://semver.org/) desde la 1.0.0. Lo que eso promete, y lo que deja fuera, está en [Estabilidad](stability.md): los parches solo corrigen errores, las menores añaden funciones y marcan obsoletos, los cambios incompatibles esperan a una mayor.

Antes de la 1.0.0 (las versiones 0.x), una versión menor aún puede cambiar una API. La 0.95.0 es la última versión pensada para romper la API, y cada ruptura de las versiones 0.9x está en [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) con su solución. Fija una versión que hayas probado en lugar de un rango.

Se retiraron dos versiones. `0.51.0` y `0.51.1` prometían una reconciliación de migraciones que nunca se disparó contra una base de datos real; actualiza directamente a `0.51.2` o posterior, que corrige ambas. Consulta [Migraciones](migrations.md) para saber qué hacer si estás en una de ellas.

## Actualizar

Sube el pin, ejecuta tus tests y lee las entradas `Changed` y `Removed` de todas las versiones que te saltaste — no solo la de destino. La mayoría de las actualizaciones son una subida de versión y nada más.

Si cambió un modelo, `cargo run -- dbmigrate make --check` (motor v1: `makemigrations`) te muestra qué se movió antes de que nada toque la base de datos.
