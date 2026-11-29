# Moteur de migrations v2 : une table créée à la main (à la place de `--fake`)

Parfois une table ou une colonne existe déjà : quelqu'un l'a créée à la main, un script l'a créée, ou un autre système possède
le schéma et votre app est arrivée après. Le moteur v1 avait `migrate --fake` pour cela : marquer la migration comme appliquée et
ne rien exécuter. Le moteur v2 n'a pas de `--fake`. Il a deux opérations, `adopt_table` et `adopt_column`, qui **vérifient** l'objet
existant par rapport à votre définition sans exécuter de DDL, ou le **créent** quand il manque, de sorte qu'un seul fichier fonctionne
sur la base qui a la table et sur une base neuve.

Contrairement à `--fake`, rien n'est pris sur parole : si la table diffère du fichier, l'exécution s'arrête et liste les
différences. Voir [toutes les opérations](migrations-v2-operations.md) pour les autres opérations et [le moteur v2](migrations-v2.md)
pour les verbes.

## Adopter une table

Supposons que `gift_card` existe et que vous avez ajouté un modèle `GiftCard` pour elle.

1. Lancez `manage dbmigrate make --app orders gift_card`. Il écrit un fichier avec une opération `create_table`.
2. Changez le nom de cette opération de `create_table` en `adopt_table`. Les autres clés restent (`table`, `indexes`,
   `checks`), donc le fichier est la définition complète de la table telle qu'elle doit être :

   ```json
   {"op": "adopt_table", "v": 1,
    "table": {"name": "gift_card", "scope": "tenant",
     "fields": [
      {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
      {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
      {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"}]},
    "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
   ```

3. Lancez `manage dbmigrate apply --plan`. Le fichier montre son nom et aucun SQL.
4. Lancez `manage dbmigrate apply`. Le moteur lit la table dans la base et la compare à la
   définition : colonnes, types, règles de nullité, valeurs par défaut, clés, index, checks et FK, et un index, check ou
   FK en trop sur la table compte comme une différence. S'ils correspondent, la migration est enregistrée et les lignes ne sont pas touchées.
   Si la table n'existe pas (une base neuve, un nouveau développeur), elle est créée à partir de la définition.
5. `manage dbmigrate check --drift` n'affiche ensuite aucun drift.

Si vous avez déjà lancé `apply` sur la version `create_table`, il a échoué avec « relation already exists » (le message
varie selon le backend) et la migration apparaît `[!]` dans `status`. Le fichier compte désormais comme exécuté, donc le modifier est
refusé (`MV2-E021`). Annulez-le d'abord : `manage dbmigrate down 1` n'exécute rien, car l'étape en échec n'a rien
créé, et votre table et ses lignes restent. Changez ensuite l'opération et lancez `apply`.

### Quand la vérification échoue

`MV2-E023` liste chaque différence sous la forme `<object> <what>: want <x>, got <y>`. Rien n'est modifié. Corrigez soit la table dans la base, soit la définition dans le fichier. Le conseil qui suit la
liste (« run `manage migrate` from the commit before `dbmigrate adopt` ») est écrit pour les tables propres du framework ;
pour une table à vous, seule la liste compte.

Écrivez les noms que la table a déjà pour ses index, checks et FK.

## Adopter une colonne

Quand seule une colonne (et ses index) existe déjà, utilisez `adopt_column` à la place de `add_column` :

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Si la colonne est là, elle est comparée à cette définition. Une colonne manquante est ajoutée, et chaque index
manquant est créé ; un index existant est comparé. La colonne ne peut pas porter de `fk` : écrivez ensuite une opération
`add_fk` séparée.

## Annuler une adoption

Annuler un `adopt_table` ou un `adopt_column` n'exécute aucun SQL. La table ou la colonne reste, qu'elle ait été là avant
ou que l'adoption l'ait créée sur une base neuve ; la migration est seulement retirée du ledger. C'est
le même « rollback de fake » qu'avant : annuler le fichier ne supprime donc jamais une table créée à la main. Pour la supprimer,
écrivez une opération `drop_table` dans un fichier ultérieur.

## À voir aussi

- Un changement fait à la main sur autre chose qu'une table ou une colonne (un index seul, un check) s'enregistre
  avec une opération `state_only`, qui n'exécute aucun SQL ; la base doit déjà correspondre, sinon `check --drift` le dit.
- Un projet qui tourne déjà sur le moteur v1 bascule avec `dbmigrate adopt`, qui écrit un checkpoint par app.
  C'est une autre commande ; voir [le moteur v2](migrations-v2.md).
- `apply --accept-drift <reason>` ne vaut que pour un checkpoint d'adopt écrit par `dbmigrate adopt`, pas pour ces opérations.
