# Motor de migraciones v2: revertir

`manage dbmigrate down` deshace las migraciones aplicadas, la más reciente primero, usando el archivo que ejecutó cada una (guardado en el
ledger), así que una reversión sigue funcionando después de que edites o borres el archivo. Para los verbos y flags consulta
[el motor v2](migrations-v2.md).

## Planifica primero

```sh
manage dbmigrate down 2 --plan
```

`down` planifica cada reversión antes de ejecutar nada. Un bloqueo en cualquier parte significa que no se ejecuta ninguna sentencia, y cada
bloqueo se imprime con la consulta que encuentra las filas. `--plan` (o `--dry-run`) imprime ese plan y no ejecuta
nada. Hazlo costumbre: una reversión puede borrar datos.

## Retroceder N migraciones

```sh
manage dbmigrate down        # one migration
manage dbmigrate down 3      # the last three
```

N cuenta migraciones aplicadas en el orden en que las registró el ledger, entre todas las apps, no en el orden de los archivos. Un checkpoint de
squash registrado sobre archivos que ya se ejecutaron no cuenta como un paso propio, ni tampoco un checkpoint
de adopt: `down` toma archivos de otras apps a ambos lados de él. Un `down N` que llega más allá, hasta un checkpoint
de adopt, se rechaza entero (`MV2-E022`): no se revierte nada. `down --to <id de adopt>` deshace todo lo que viene
después.

## Retroceder hasta una migración con nombre

```sh
manage dbmigrate down --to 0004_rename
```

`--to <id>` deja `<id>` aplicada y revierte lo que desciende de ella: los archivos posteriores de la misma app (a través de
`parents`) y los archivos de cualquier app que dependan de ellos con `depends_on`. Los archivos de apps no relacionadas que se ejecutaron después se quedan. El id
debe estar aplicado aquí, o el comando se detiene con "is not applied here". `down 3` y `--to` juntos se rechazan.
Escribe `<app>:<id>` (`catalog:0004_rename`) cuando varias apps tienen ese id: un id solo que comparten se rechaza,
nombrando cada `<app>:<id>`.

## Volver a cero

No existe la palabra clave `zero`: `down --to zero` falla con "`zero` is not applied here". Cuenta lo que está aplicado
(`manage dbmigrate status`) y dale a `down` al menos ese número. Un número mayor sirve; se detiene en el
archivo aplicado más antiguo.

```sh
manage dbmigrate down 100 --plan
manage dbmigrate down 100 --accept-data-loss
```

Lo que obtienes:

- Tus tablas se borran, con sus filas. Revertir un `create_table` siempre borra la tabla.
- El ledger queda vacío después, y `apply` lo construye todo de nuevo. Las tablas `rustango_*` propias del framework
  se quedan: tienen su propia cadena.
- Una base de datos con datos suele tener bloqueos. El plan lista cada uno (ver abajo). `--accept-data-loss` despeja los
  relativos a tablas y columnas borradas recreándolas vacías. No despeja los demás.
- Un `down` que alcanza un checkpoint de adopt (el motor v2 nunca revierte hacia el motor v1) o, tras
  `squash --prune`, el checkpoint de squash se rechaza entero (`MV2-E022`) y no revierte nada. En un proyecto así
  usa `down --to <id del checkpoint>`: deshace todo lo que viene después del checkpoint.
- Con tenancy `down` necesita `--registry`, `--tenant <slug>` o `--all-tenants`; consulta
  [el motor v2](migrations-v2.md).

En una base de datos desechable, borrar la base de datos y ejecutar `apply` es más rápido.

## Qué bloquea una reversión

- **Datos borrados.** Un `drop_table` o `drop_column` en una migración que reviertes no puede devolver sus filas. Necesita
  `--accept-data-loss` (la tabla o columna vuelve vacía), o una operación de datos que la `restores`, o un
  archivo: una columna NOT NULL sin valor por defecto solo puede volver mediante `"restore": "archive"` en su drop.
- **Filas que no caben en el esquema anterior.** Antes de ejecutar nada, la reversión comprueba las filas: NULL donde
  vuelve NOT NULL, duplicados donde vuelve un índice único (también uno parcial), huérfanos donde vuelve una FK,
  valores demasiado largos o fuera de rango para un tipo más estrecho, y filas que rompen un check. Cada hallazgo se imprime con
  su consulta. Arregla las filas y ejecuta el plan de nuevo. Las filas creadas después de un drop archivado no tienen valor archivado, así que una
  columna NOT NULL no puede volver para ellas.
- **Pasos sin vuelta atrás.** Una operación `raw_sql` sin `down` para un backend en el que corrió, una operación de datos cuyo `down` es
  `{"irreversible": ...}`, un paso de datos que el build no registra, un `create_extension`.
- **El suelo.** Un checkpoint de adopt, o un checkpoint de squash cuyos archivos reemplazados se borraron con prune.
- **La fila de una versión más nueva.** Una fila del ledger en un estado que añadió una versión más nueva de
  rustango, o una fila a medias cuyo plan escribió una versión más nueva. Actualiza rustango primero; mira
  [despliegues progresivos](migrations-v2.md#despliegues-progresivos).

Revertir un `adopt_table`, un `adopt_column`, un `state_only` o un `extern_table` no ejecuta SQL. Consulta
[adoptar una tabla a mano](migrations-v2-adopt.md).

## Dependencias entre apps y `--cascade`

`down --to <id>` se niega cuando hay migraciones en otras apps que dependen de `<id>`. Las lista y pide `--cascade`,
que también las revierte.

```sh
manage dbmigrate down --to 0003_fields_contract --cascade --accept-data-loss
```

Un squash puede hacer que esto aparezca donde antes no. Un checkpoint representa todos los archivos que reemplaza, y su
`depends_on` apunta a los archivos de las otras apps de los que dependían los archivos reemplazados. Así, una app cuyo checkpoint depende del
tuyo pasa a depender de cada archivo que reemplazó tu checkpoint. Por ejemplo, revertir `catalog` hasta
`0004_rename` no necesitaba `--cascade` antes del squash; después, el checkpoint de `orders` depende del de `catalog` y el comando pide
`--cascade`.

Un checkpoint en cascada que se registró sobre archivos que siguen en disco solo sale del ledger: sin SQL, y sus
tablas y filas se quedan. Un `apply` posterior vuelve a registrar el checkpoint, tras ejecutar los archivos reemplazados que ya no estén aplicados.

## Si una reversión se detiene a medias

Una migración cuya reversión falló o se interrumpió está revertida a medias. Ejecuta el mismo `down` otra vez: termina esa
primero, y cuenta como una de tus N. Para ir hacia delante en cambio, ejecuta `apply --resume-forward`. Un `apply` normal
rechaza una migración revertida a medias.

`apply <earlier id>` también iría hacia atrás; pide `--allow-rollback`. Prefiere `down`: planifica e
imprime los bloqueos.
