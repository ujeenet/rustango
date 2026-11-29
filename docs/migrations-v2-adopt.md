# Migrations engine v2: a table you made by hand (instead of `--fake`)

Sometimes a table or column already exists: someone made it by hand, a script made it, or another system owns
the schema and your app joined later. Engine v1 had `migrate --fake` for this: mark the migration as applied and
run nothing. Engine v2 has no `--fake`. It has two ops, `adopt_table` and `adopt_column`, that **check** the
existing object against your definition and run no DDL, or **create** it when it is missing, so one file works
on the database that has the table and on a fresh one.

Unlike `--fake`, nothing is taken on trust: if the table differs from the file, the run stops and lists the
differences. See [every operation](migrations-v2-operations.md) for the other ops and [engine v2](migrations-v2.md)
for the verbs.

## Adopt a table

Say `gift_card` exists, and you added a `GiftCard` model for it.

1. Run `manage dbmigrate make --app orders gift_card`. It writes a file with a `create_table` op.
2. Change that op's name from `create_table` to `adopt_table`. The other keys stay (`table`, `indexes`,
   `checks`), so the file is the full definition of the table as it should be:

   ```json
   {"op": "adopt_table", "v": 1,
    "table": {"name": "gift_card", "scope": "tenant",
     "fields": [
      {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
      {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
      {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"}]},
    "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
   ```

3. Run `manage dbmigrate apply --plan`. The file shows its name and no SQL.
4. Run `manage dbmigrate apply`. The engine reads the table from the database and compares it with the
   definition: columns, types, null rules, defaults, keys, indexes, checks and FKs, and an extra index, check or
   FK on the table counts as a difference. If they match, the migration is recorded and the rows are untouched.
   If the table does not exist (a fresh database, a new developer), it is created from the definition.
5. `manage dbmigrate check --drift` shows no drift afterwards.

If you already ran `apply` on the `create_table` version, it failed with "relation already exists" (the message
differs per backend) and the migration shows `[!]` in `status`. The file now counts as run, so editing it is
refused (`MV2-E021`). Roll it back first: `manage dbmigrate down 1` runs nothing, because the failed step made
nothing, and your table and rows stay. Then change the op and `apply`.

### When the check fails

`MV2-E023` lists each difference as `<object> <what>: want <x>, got <y>`. Nothing is changed. Either fix the table in the database, or fix the definition in the file. The advice that follows the
list ("run `manage migrate` from the commit before `dbmigrate adopt`") is written for the framework's own tables;
for a table of yours, only the list matters.

Write the names the table already has for its indexes, checks and FKs.

## Adopt a column

When only one column (and its indexes) exists already, use `adopt_column` in place of `add_column`:

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

If the column is there it is compared with this definition. A missing column is added, and each index that is
missing is created; an index that exists is compared. The column cannot carry an `fk`: write a separate `add_fk`
op after it.

## Rolling back an adopt

Rolling back an `adopt_table` or `adopt_column` runs no SQL. The table or column stays, whether it was there
before or the adopt created it on a fresh database; the migration is only taken out of the ledger. This is the
same "fake rollback" you had before, so a rollback of the file never drops a table you made by hand. To drop it,
write a `drop_table` op in a later file.

## Related

- A change made by hand to something other than a table or column (an index on its own, a check) is recorded
  with a `state_only` op, which runs no SQL; the database must already match, or `check --drift` says so.
- A project that already runs on engine v1 moves over with `dbmigrate adopt`, which writes one checkpoint per app.
  That is a different command; see [engine v2](migrations-v2.md).
- `apply --accept-drift <reason>` is only for an adopt checkpoint written by `dbmigrate adopt`, not for these ops.
