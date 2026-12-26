# Notes de version

Chaque changement visible par l'utilisateur est livré avec une entrée de changelog. Cette page en est le point d'accès, car jusqu'ici le site de documentation n'en avait aucun — un lecteur n'y voyait que des titres étiquetés d'une version à l'intérieur des guides et rien d'autre, ce qui a fait qu'un titre figé sur 0.42 s'est lu comme « la documentation s'est arrêtée en 0.42 ».

## Où vivent les notes

| Quoi | Où | Idéal pour |
|---|---|---|
| Historique complet, chaque version | [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md) | « quand cela a-t-il changé, et qu'est-ce qui a bougé avec » |
| Une page par version | [GitHub Releases](https://github.com/ujeenet/rustango/releases) | « qu'y a-t-il dans la version vers laquelle je viens de migrer » |
| Ce que l'API expose en ce moment | [docs.rs/rustango](https://docs.rs/rustango) | signatures, documentation par élément |

Le changelog est la source ; une page de release reprend le même contenu pour une seule version. Les deux ne sont disponibles qu'en anglais.

## Comment lire une entrée

Les entrées sont regroupées sous `Added` (ajouté), `Changed` (modifié), `Fixed` (corrigé), `Removed` (supprimé) et `Security` (sécurité), la version la plus récente en premier, en suivant [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Deux conventions à connaître :

- **Les entrées disent pourquoi, pas seulement quoi.** Une entrée qui change un comportement explique ce qui se passait avant, car c'est cela qui vous dit si vous êtes concerné.
- **Les anciennes entrées citent une issue.** Le numéro entre parenthèses renvoie à la discussion qui a produit le changement, laquelle contient en général plus de détails que l'entrée ne peut en accueillir.

## Versions

La plus récente en premier. Chaque entrée renvoie vers [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) pour les étapes et vers la page de release GitHub pour les notes complètes.

### 0.95.0 (2026-12-12)

La dernière version qui casse l'API avant la 1.0.0. Merci à Aleksandr Pastukhanov, qui a mené le moteur de migrations v2. [Mise à jour](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0950) · [Page de release](https://github.com/ujeenet/rustango/releases/tag/v0.95.0)

- Étape de mise à jour : les rôles ont un indicateur `managed`, à false sur les lignes existantes. Après `migrate`, lancez `manage adopt-role <tenant> <name>` pour chaque rôle que vos seeds ou vos tables de rôles SSO nomment.
- Le moteur v2 est le moteur de migrations par défaut. Le moteur v1 est gelé pour la 1.x : corrections de bogues seulement, et les projets MariaDB restent dessus.
- Alias de schéma : `#[rustango(schema = "...")]` place un modèle sur une table d'une autre base ou d'un autre schéma, résolu par tenant via `[tenancy.schema_aliases]`.
- Une seule règle de droits : un non-superutilisateur n'accorde que les codenames qu'il détient. Les changements de droits sont audités, et les fonctions d'octroi prennent un `Grantor`.
- Défauts sûrs : l'admin du tenant exige `auth.access_admin`, les routeurs MCP exigent un choix d'authentification explicite, et les tables de droits sont `admin_only`.

### 0.90.0 (2026-12-05)

[Mise à jour](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0900) · [Page de release](https://github.com/ujeenet/rustango/releases/tag/v0.90.0)

- sqlx 0.9, Tera 2 et reqwest 0.13. La version minimale de Rust est 1.94.
- L'ensemble de features par défaut est plus mince. `batteries` garde l'ancien ensemble complet.
- Le code de tenancy est générique sur un seul trait scellé `TenantDb` (Postgres, MySQL, SQLite).
- `ExecError::is_not_found()` et `ExecError::db_code()` remplacent le filtrage sur les erreurs du pilote.
- `manage check --templates` signale les erreurs de syntaxe des templates avec fichier et ligne, sans base de données.

### 0.80.0 (2026-12-04)

[Mise à jour](https://github.com/ujeenet/rustango/blob/main/history/UPGRADING.md#0800) · [Page de release](https://github.com/ujeenet/rustango/releases/tag/v0.80.0)

- Les modules racine sont passés dans des groupes (`testkit`, `text`, `crypto`, `middleware`, `http`, `templates`, `api`, `orm`, `auth`). Les anciens chemins sont dépréciés.
- Tous les éléments dépréciés des versions précédentes sont supprimés.
- Les enums publiques et les structs de sortie seule sont `#[non_exhaustive]`.
- L'API des permissions prend des identifiants typés, `UserId` et `RoleId`.
- Les révocations JWT vont par défaut dans un store de base partagé, donc une déconnexion atteint chaque réplique.

## Versionnage

Le projet suit [SemVer](https://semver.org/) à partir de la 1.0.0. Ce que cela promet, et ce que cela laisse de côté, est sur [Stabilité](stability.md) : les correctifs ne corrigent que des bogues, les versions mineures ajoutent des fonctions et déprécient, les changements cassants attendent une version majeure.

Avant la 1.0.0 (les versions 0.x), une version mineure peut encore changer une API. La 0.95.0 est la dernière version censée casser l'API, et chaque rupture des versions 0.9x est listée avec sa correction dans [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md). Épinglez une version que vous avez testée plutôt qu'une plage.

Deux versions ont été retirées. `0.51.0` et `0.51.1` promettaient une réconciliation de migrations qui ne s'est jamais déclenchée face à une vraie base de données ; passez directement à `0.51.2` ou ultérieure, qui corrige les deux. Voyez [Migrations](migrations.md) pour savoir quoi faire si vous êtes sur l'une d'elles.

## Mise à niveau

Relevez l'épinglage, lancez vos tests et lisez les entrées `Changed` et `Removed` de chaque version que vous avez sautée — pas seulement celle sur laquelle vous arrivez. La plupart des mises à niveau se résument à un changement de version, et rien d'autre.

Si un modèle a changé, `cargo run -- dbmigrate make --check` (moteur v1 : `makemigrations`) vous montre ce qui a bougé avant que quoi que ce soit ne touche la base de données.
