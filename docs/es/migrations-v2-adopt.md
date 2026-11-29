# Motor de migraciones v2: una tabla creada a mano (en lugar de `--fake`)

A veces una tabla o columna ya existe: alguien la creó a mano, la creó un script, o es otro sistema quien posee
el esquema y tu app llegó después. El motor v1 tenía `migrate --fake` para esto: marcar la migración como aplicada y
no ejecutar nada. El motor v2 no tiene `--fake`. Tiene dos operaciones, `adopt_table` y `adopt_column`, que **comprueban** el
objeto existente contra tu definición y no ejecutan DDL, o lo **crean** cuando falta, de modo que un solo archivo funciona
en la base de datos que tiene la tabla y en una nueva.

A diferencia de `--fake`, nada se da por bueno: si la tabla difiere del archivo, la ejecución se detiene y lista las
diferencias. Consulta [todas las operaciones](migrations-v2-operations.md) para las demás operaciones y [el motor v2](migrations-v2.md)
para los verbos.

## Adoptar una tabla

Digamos que `gift_card` existe y añadiste un modelo `GiftCard` para ella.

1. Ejecuta `manage dbmigrate make --app orders gift_card`. Escribe un archivo con una operación `create_table`.
2. Cambia el nombre de esa operación de `create_table` a `adopt_table`. Las demás claves se quedan (`table`, `indexes`,
   `checks`), así que el archivo es la definición completa de la tabla tal como debe ser:

   ```json
   {"op": "adopt_table", "v": 1,
    "table": {"name": "gift_card", "scope": "tenant",
     "fields": [
      {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
      {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
      {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"}]},
    "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
   ```

3. Ejecuta `manage dbmigrate apply --plan`. El archivo muestra su nombre y ningún SQL.
4. Ejecuta `manage dbmigrate apply`. El motor lee la tabla de la base de datos y la compara con la
   definición: columnas, tipos, reglas de nulos, valores por defecto, claves, índices, checks y FK, y un índice, check o
   FK de más en la tabla cuenta como diferencia. Si coinciden, la migración se registra y las filas quedan intactas.
   Si la tabla no existe (una base de datos nueva, un desarrollador nuevo), se crea a partir de la definición.
5. `manage dbmigrate check --drift` no muestra drift después.

Si ya ejecutaste `apply` con la versión `create_table`, falló con "relation already exists" (el mensaje
cambia según el backend) y la migración aparece como `[!]` en `status`. El archivo cuenta ya como ejecutado, así que editarlo se
rechaza (`MV2-E021`). Revierte primero: `manage dbmigrate down 1` no ejecuta nada, porque el paso fallido no creó
nada, y tu tabla y sus filas se quedan. Después cambia la operación y ejecuta `apply`.

### Cuando falla la comprobación

`MV2-E023` lista cada diferencia como `<object> <what>: want <x>, got <y>`. No se cambia nada. O arreglas la tabla en la base de datos, o arreglas la definición en el archivo. El consejo que sigue a la
lista ("run `manage migrate` from the commit before `dbmigrate adopt`") está escrito para las tablas propias del framework;
para una tabla tuya solo importa la lista.

Escribe los nombres que la tabla ya tiene para sus índices, checks y FK.

## Adoptar una columna

Cuando solo existe ya una columna (y sus índices), usa `adopt_column` en lugar de `add_column`:

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Si la columna está, se compara con esta definición. Una columna que falta se añade, y cada índice que
falta se crea; un índice que existe se compara. La columna no puede llevar un `fk`: escribe después una operación
`add_fk` aparte.

## Revertir una adopción

Revertir un `adopt_table` o un `adopt_column` no ejecuta SQL. La tabla o columna se queda, tanto si estaba antes
como si la adopción la creó en una base de datos nueva; la migración solo sale del ledger. Es
el mismo "rollback de fake" que tenías antes, así que revertir el archivo nunca borra una tabla que creaste a mano. Para borrarla,
escribe una operación `drop_table` en un archivo posterior.

## Relacionado

- Un cambio hecho a mano en algo que no sea una tabla o columna (un índice suelto, un check) se registra
  con una operación `state_only`, que no ejecuta SQL; la base de datos ya debe coincidir, o `check --drift` lo dice.
- Un proyecto que ya corre en el motor v1 pasa con `dbmigrate adopt`, que escribe un checkpoint por app.
  Es otro comando; consulta [el motor v2](migrations-v2.md).
- `apply --accept-drift <reason>` es solo para un checkpoint de adopt escrito por `dbmigrate adopt`, no para estas operaciones.
