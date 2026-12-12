# Pasar del motor v1 al v2

El motor v2 es el motor recomendado; ver [Por qué el motor v2](migrations-v2.md#por-qué-el-motor-v2). El motor v1
(`manage migrate`, `makemigrations`) queda congelado en 1.0: solo correcciones de errores, sin funciones nuevas. Un proyecto
cambia una sola vez, con `manage dbmigrate adopt`.

## Antes de empezar

- **Backend.** El motor v2 funciona con PostgreSQL, SQLite y MySQL 8.0.16+. Todos los verbos, `adopt` incluido, rechazan un
  servidor MariaDB antes de escribir nada. Un proyecto MariaDB se queda en el motor v1.
- **Cada base en el head v1.** Ejecuta `manage migrate` con la última versión del motor v1 que usaste (con tenancy, también
  `migrate-registry` y `migrate-tenants`). No cambia nada en una base que ya está en ese head. También repara las FK del
  framework que las versiones anteriores a 0.61.4 crearon sin `ON DELETE CASCADE`; solo importa para una base cuya cadena
  del sistema empezó antes de 0.61.4.
- **Una hoja por app.** `adopt` rechaza una app con dos migraciones hoja. Fusiónalas antes.
- **Haz commit de tu trabajo.** `adopt` borra los archivos v1; git los conserva.

Una base cuyos archivos del proyecto o tablas del framework van por detrás del head se rechaza antes de escribir nada.
Migra con `manage migrate` desde el commit anterior a `adopt` y aplica de nuevo.

## Pasos

1. Ejecuta `manage dbmigrate adopt` una vez y haz commit del resultado. Escribe un checkpoint por carpeta de app y destino,
   a partir del último snapshot v1, y borra allí los archivos v1.
2. Lee lo que lista. Las operaciones de datos y callbacks del motor v1 se descartan: no se ejecutan en una instalación
   nueva tras el cambio. Pasa los que aún necesites a un [paso de datos en Rust](migrations-v2-data-steps.md).
3. Ejecuta `manage dbmigrate check` y luego `manage dbmigrate apply` en cada base.
4. Despliega. En CI, ejecuta `manage dbmigrate check --offline` y `manage dbmigrate make --check`.

Si una base difiere del checkpoint, `apply` rechaza. Corrige la diferencia, o registra el checkpoint igualmente con
`apply --accept-drift <motivo>`. `check --drift` muestra antes la diferencia.

## Con tenancy

Ejecuta `apply` una vez: cubre el registro y cada tenant, como cualquier ejecución de flota (ver
[Con tenancy](migrations-v2.md#con-tenancy)). Los verbos del motor v1 (`migrate`, `migrate-tenants`,
`migrate-registry`, `downgrade`) rechazan entonces el proyecto y nombran el verbo `dbmigrate`. Un tenant por detrás del
head v1 se rechaza antes de escribir, como arriba.

Tras actualizar a 0.95.0, la ejecución aplica también el paso del sistema `rustango_tenancy_role_managed`. Marca después cada
rol que nombran tus seeds y tus mapas de roles SSO con `manage adopt-role <tenant> <name>`. Ver
[Pasos del sistema](migrations-v2.md#pasos-del-sistema).

## Límites

- El cambio es de un solo sentido. Un rollback v2 se detiene en el checkpoint adopt.
- La carpeta `system/migrations` y la tabla de ledger v1 quedan como estaban. El motor v2 no las lee.
- Mezclar los dos motores en un proyecto se rechaza.
- Los nombres y valores por defecto del checkpoint se escriben como el motor v1 los generó en el backend conectado. Para otros
  backends, compruébalos con `manage dbmigrate check --backends pg,mysql,sqlite`.

## Kubernetes

Sustituye el antiguo paso de migración por `manage dbmigrate apply` y fija `[migrate] boot = "wait"`. Ver
[Despliegue en Kubernetes](deploying-kubernetes.md).
