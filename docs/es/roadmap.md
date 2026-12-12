# Hoja de ruta y estado de las funciones

Esta página dice hacia dónde va Rustango y qué tan completa está hoy cada función. La tabla de estado está comprobada contra el código y las guías de este release; si una fila y el código no coinciden, manda el código y la fila es un error que puedes reportar.

## Hoja de ruta

El objetivo es terminar el trabajo que debe hacerse antes de 1.0 y estabilizarlo antes de que acabe 2026, y luego publicar 1.0.0 con la promesa de la [página de estabilidad](stability.md). Son objetivos, no garantías: una versión puede moverse, reducirse o dividirse si una corrección necesita más tiempo.

| Versión | Objetivo |
|---|---|
| 0.95.0 | La última versión que puede romper la API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lista cada ruptura con su arreglo. |
| 0.96.0 | Fiabilidad de migraciones y jobs, y logins de base de datos por inquilino. |
| 0.97.0 | Informes en el ORM (agregados con expresiones, agrupar por fecha, proyecciones con joins), la API de jobs y un único formato de error. |
| 0.98.0 | Documentación, experiencia de desarrollo y calidad de CI. |
| 1.0.0 | axum 0.9 y la congelación de la API. |
| 1.1 | Fuentes de permisos y single sign-on compartido. |

Hasta 1.0.0 una versión menor 0.x puede romper cosas, así que fija una versión que hayas probado.

## Estado de las funciones

Valores de estado:

- **done**: funciona en los backends que cita la nota y tiene una guía.
- **partial**: funciona, con una laguna o límite que cita la nota.
- **planned**: aún no está hecho; la nota dice dónde se planea.
- **not planned**: sin plan por ahora.

| Área | Función | Estado | Nota |
|---|---|---|---|
| ORM | Modelos, relaciones, filtros, transacciones, borrado lógico | done | PostgreSQL, MySQL 8 y SQLite desde un modelo. Ver la [guía del ORM](orm.md). |
| ORM | Agregados, funciones de ventana, funciones SQL | done | Faltan las funciones trigonométricas; usa la vía de escape de SQL crudo. |
| ORM | Agregados con expresiones, agrupar por fecha, proyecciones con joins | planned | 0.97.0. |
| ORM | Columnas JSON | partial | `json_contains` funciona en PostgreSQL y MySQL, no en SQLite. Extraer una ruta da texto en todos los backends, así que las comparaciones numéricas pasan por un cast. |
| Migraciones | Motor v2 (`dbmigrate`) | done | Recomendado. PostgreSQL, SQLite y MySQL 8.0.16+. Ver [migraciones v2](migrations-v2.md). |
| Migraciones | Motor v1 (`makemigrations`, `migrate`) | done | Congelado: se mantiene para MariaDB y para proyectos aún no migrados; `dbmigrate adopt` pasa un proyecto a v2. |
| Migraciones | Trabajo de fiabilidad | planned | 0.96.0. |
| Multi-inquilino | Modo esquema | done | Solo PostgreSQL; un rol de login por inquilino. Ver [multi-inquilino](tenancy.md). |
| Multi-inquilino | Modo base de datos | done | PostgreSQL, MySQL y SQLite; bases de datos y logins creados en un servidor guardado (ver [bases de datos de inquilinos](tenant-databases.md)). |
| Multi-inquilino | Alias de esquema | done | Un modelo puede vivir en otro esquema o base de datos; cambiar la regla para inquilinos existentes no está soportado. |
| Multi-inquilino | Logins de base de datos por inquilino | partial | Hoy existen logins; más trabajo en 0.96.0. |
| REST | ViewSets, serializadores, paginación, filtros | done | Ver [ViewSets](viewsets.md) y [serializadores](serializers.md). |
| REST | Un formato de error para toda la API | partial | Planeado en 0.97.0. |
| REST | GraphQL | planned | 1.x o posterior. |
| OpenAPI | Especificación generada desde ViewSets | done | Tras la feature `openapi`. Ver [OpenAPI](openapi.md). |
| Auth | Sesiones, contraseñas, límite de intentos de login | done | Ver [sesiones](auth-sessions.md) y [contraseñas](auth-passwords.md). |
| Auth | JWT: HS256, y RS256/ES256 con JWKS | done | Las formas de clave pública son opcionales (`jwt-asym`, `jwt-jwks`). Ver [JWT](auth-jwt.md). |
| Auth | Claves de API y HMAC | done | Ver [claves de API](auth-api-keys.md) y [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) y TOTP | done | Tras las features `passkey` y `totp`. Ver [seguridad](security.md). |
| Auth | SSO con OIDC y proveedores incluidos | done | Ver [SSO](sso.md). |
| Auth | Fuentes de permisos, SSO compartido | planned | 1.1. |
| Admin | Admin automático, registro de auditoría, permisos | done | Los operadores de una app multi-inquilino tienen una [consola de operador](operator-console.md). |
| Jobs | Cola (memoria o base de datos) y programador | done | La cola en base de datos funciona en PostgreSQL, MySQL 8 y SQLite. Ver [jobs](jobs.md). |
| Jobs | Cambios en la API de jobs | planned | 0.97.0. |
| Caché | Backends en memoria, Redis y base de datos | done | Redis está tras `cache-redis`. Ver [caché](caching.md). |
| Almacenamiento | Disco local, compatible con S3, Azure Blob | done | Ver [archivos](files.md). |
| Correo | Backends de consola, SMTP y memoria | done | SMTP está tras `email-smtp`. Ver [correo](email.md). |
| Webhooks | Verificación de firma y entrega en cola | done | Tras `webhook` y `webhook-delivery`. |
| Límite de tasa | Por IP, usuario, clave de API o cabecera | done | Un límite compartido entre procesos necesita la caché Redis. Ver [middleware](middleware.md). |
| i18n | Catálogos, plurales, resolución de idioma | done | Ver [i18n](i18n.md). |
| Plantillas | Vistas renderizadas en el servidor | done | Plantillas Tera. Ver [vistas HTML](html-views.md). |
| Tiempo real | WebSockets y SSE | done | Ver [WebSockets y SSE](websockets.md). |
| Agentes de IA | Servidor MCP incluido | done | Tras la feature `mcp`. Ver [MCP](mcp.md). |
| Testing | Cliente de pruebas, fábricas, ayudas de base de datos | done | Cliente de pruebas tras `admin` o `test-client`. Ver [testing](testing.md). |
| Despliegue | Guía para Kubernetes | done | [Desplegar en Kubernetes](deploying-kubernetes.md): Job o migración al arrancar, sondas, códigos de salida, PgBouncer y despliegues en una flota de tenants, probado con réplicas reales en los tres backends. Sin chart de Helm. |
| Bases de datos | PostgreSQL | done | El backend por defecto. |
| Bases de datos | MySQL 8 | done | El motor v2 necesita 8.0.16 o posterior. |
| Bases de datos | SQLite | done | 3.35 o posterior, incluido. |
| Bases de datos | MariaDB | partial | Funciona con el driver de MySQL y solo con el motor de migraciones v1; el motor v2 la rechaza. |
| Bases de datos | MongoDB | planned | Prioridad baja. |
| Modelos | Modelos definidos en tiempo de ejecución | not planned | Los modelos son tipos de Rust comprobados al compilar. |

## Contribuir

Los issues y comentarios son bienvenidos en el [repositorio de GitHub](https://github.com/ujeenet/rustango/issues). Una función que falta, una fila errónea de la tabla de arriba o una guía que no coincide con el código merecen un reporte.
