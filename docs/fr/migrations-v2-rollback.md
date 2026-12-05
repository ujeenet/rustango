# Moteur de migrations v2 : annuler

`manage dbmigrate down` annule les migrations appliquées, la plus récente d'abord, à partir du fichier que chacune a exécuté (stocké dans le
ledger) ; une annulation fonctionne donc encore après que vous avez modifié ou supprimé le fichier. Pour les verbes et options, voir
[le moteur v2](migrations-v2.md).

## Planifier d'abord

```sh
manage dbmigrate down 2 --plan
```

`down` planifie chaque annulation avant d'exécuter quoi que ce soit. Un bloquant n'importe où signifie qu'aucune instruction ne s'exécute, et chaque
bloquant est affiché avec la requête qui trouve les lignes. `--plan` (ou `--dry-run`) affiche ce plan et n'exécute
rien. Prenez-en l'habitude : une annulation peut supprimer des données.

## Revenir de N migrations

```sh
manage dbmigrate down        # one migration
manage dbmigrate down 3      # the last three
```

N compte les migrations appliquées dans l'ordre où le ledger les a enregistrées, toutes apps confondues, et non dans l'ordre des fichiers. Un checkpoint de
squash enregistré par-dessus des fichiers déjà exécutés ne compte pas comme une étape à lui seul, pas plus qu'un
checkpoint d'adopt : `down` prend les fichiers des autres apps de part et d'autre. Un `down N` qui va au-delà jusqu'à un
checkpoint d'adopt est refusé en entier (`MV2-E022`) : rien n'est annulé. `down --to <id d'adopt>` annule tout ce qui
vient après.

## Revenir à une migration nommée

```sh
manage dbmigrate down --to 0004_rename
```

`--to <id>` garde `<id>` appliquée et annule ce qui en descend : les fichiers suivants de la même app (via
`parents`) et les fichiers de n'importe quelle app qui en dépendent par `depends_on`. Les fichiers d'apps sans rapport exécutés après elle restent. L'id
doit être appliqué ici, sinon la commande s'arrête avec « is not applied here ». `down 3` et `--to` ensemble sont refusés.
Écrivez `<app>:<id>` (`catalog:0004_rename`) quand plusieurs apps ont cet id : un id seul qu'elles partagent est refusé,
en nommant chaque `<app>:<id>`.

## Revenir à zéro

Il n'y a pas de mot-clé `zero` : `down --to zero` échoue avec « `zero` is not applied here ». Comptez ce qui est appliqué
(`manage dbmigrate status`) et donnez à `down` au moins ce nombre. Un nombre plus grand convient ; il s'arrête au
plus ancien fichier appliqué.

```sh
manage dbmigrate down 100 --plan
manage dbmigrate down 100 --accept-data-loss
```

Ce que vous obtenez :

- Vos tables sont supprimées, avec leurs lignes. Annuler un `create_table` supprime toujours la table.
- Le ledger est vide ensuite, et `apply` reconstruit tout. Les tables `rustango_*` propres au framework
  restent : elles ont leur propre chaîne.
- Une base avec des données a généralement des bloquants. Le plan les liste un par un (voir plus bas). `--accept-data-loss` lève ceux
  qui concernent des tables et colonnes supprimées en les recréant vides. Il ne lève pas les autres.
- Un `down` qui atteint un checkpoint d'adopt (le moteur v2 n'annule jamais vers le moteur v1) ou, après
  `squash --prune`, le checkpoint de squash est refusé en entier (`MV2-E022`) et n'annule rien. Sur un tel projet,
  utilisez `down --to <id du checkpoint>` : il annule tout ce qui vient après le checkpoint.
- Avec tenancy, `down` demande `--registry`, `--tenant <slug>` ou `--all-tenants` ; voir
  [le moteur v2](migrations-v2.md).

Sur une base jetable, supprimer la base et lancer `apply` est plus rapide.

## Ce qui bloque une annulation

- **Des données supprimées.** Un `drop_table` ou `drop_column` dans une migration que vous annulez ne peut pas ramener ses lignes. Il
  demande `--accept-data-loss` (la table ou colonne revient vide), ou une opération de données qui la `restores`, ou une
  archive : une colonne NOT NULL sans valeur par défaut ne peut revenir que par `"restore": "archive"` sur son drop.
- **Des lignes qui ne tiennent pas dans l'ancien schéma.** Avant d'exécuter quoi que ce soit, l'annulation vérifie les lignes : des NULL là où
  NOT NULL revient, des doublons là où revient un index unique (partiel aussi), des orphelines là où revient une FK,
  des valeurs trop longues ou hors plage pour un type plus étroit, et des lignes qui violent un check. Chaque résultat est affiché avec
  sa requête. Corrigez les lignes et relancez le plan. Les lignes créées après un drop archivé n'ont pas de valeur archivée, donc une
  colonne NOT NULL ne peut pas revenir pour elles.
- **Des étapes sans retour.** Une opération `raw_sql` sans `down` pour un backend où elle a tourné, une opération de données dont le `down` est
  `{"irreversible": ...}`, une étape de données que le build n'enregistre pas, un `create_extension`.
- **Le plancher.** Un checkpoint d'adopt, ou un checkpoint de squash dont les fichiers remplacés ont été supprimés par prune.
- **La ligne d'une version plus récente.** Une ligne du ledger dans un état qu'une version plus récente de rustango
  a ajouté, ou une ligne à moitié faite dont le plan a été écrit par une version plus récente. Mettez d'abord rustango
  à jour ; voir [déploiements progressifs](migrations-v2.md#déploiements-progressifs).

Annuler un `adopt_table`, un `adopt_column`, un `state_only` ou un `extern_table` n'exécute aucun SQL. Voir
[adopter une table à la main](migrations-v2-adopt.md).

## Dépendances entre apps et `--cascade`

`down --to <id>` refuse quand des migrations d'autres apps dépendent de `<id>`. Il les liste et demande `--cascade`,
qui les annule aussi.

```sh
manage dbmigrate down --to 0003_fields_contract --cascade --accept-data-loss
```

Un squash peut faire apparaître cela là où ce n'était pas le cas avant. Un checkpoint représente chaque fichier qu'il remplace, et son
`depends_on` pointe vers les fichiers des autres apps dont dépendaient les fichiers remplacés. Une app dont le checkpoint dépend du
vôtre devient donc dépendante de chaque fichier que votre checkpoint a remplacé. Par exemple, annuler `catalog` jusqu'à
`0004_rename` n'exigeait pas `--cascade` avant le squash ; après, le checkpoint d'`orders` dépend de celui de `catalog` et la commande demande
`--cascade`.

Un checkpoint en cascade enregistré par-dessus des fichiers encore sur le disque est seulement retiré du ledger : pas de SQL, et ses
tables et lignes restent. Un `apply` ultérieur enregistre de nouveau le checkpoint, après avoir exécuté les fichiers remplacés qui ne sont plus appliqués.

## Si une annulation s'arrête en route

Une migration dont l'annulation a échoué ou a été interrompue est à moitié annulée. Relancez le même `down` : il termine celle-là
d'abord, et elle compte comme l'un de vos N. Pour aller vers l'avant à la place, lancez `apply --resume-forward`. Un `apply` simple
refuse une migration à moitié annulée.

`apply <earlier id>` irait aussi en arrière ; il demande `--allow-rollback`. Préférez `down` : il planifie et
affiche les bloquants.
