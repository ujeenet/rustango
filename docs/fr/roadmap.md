# Feuille de route et état des fonctionnalités

Cette page dit où va Rustango et à quel point chaque fonctionnalité est complète aujourd'hui. Le tableau d'état est vérifié par rapport au code et aux guides de ce release ; si une ligne et le code divergent, le code fait foi et la ligne est un bogue que tu peux signaler.

## Feuille de route

L'objectif est de terminer le travail à faire avant 1.0 et de le stabiliser avant la fin de 2026, puis de publier 1.0.0 avec la promesse de la [page de stabilité](stability.md). Ce sont des objectifs, pas des garanties : une version peut être décalée, réduite ou scindée si un correctif demande plus de temps.

| Version | Objectif |
|---|---|
| 0.95.0 | La dernière version autorisée à casser l'API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) liste chaque rupture avec sa correction. |
| 0.96.0 | Fiabilité des migrations et des jobs, et logins de base de données par locataire. |
| 0.97.0 | Rapports dans l'ORM (agrégats avec expressions, regroupement par date, projections de jointures), l'API des jobs et un seul format d'erreur. |
| 0.98.0 | Documentation, expérience de développement et qualité de la CI. |
| 1.0.0 | axum 0.9 et le gel de l'API. |
| 1.1 | Sources de permissions et authentification unique partagée. |

Jusqu'à 1.0.0, une version mineure 0.x peut casser des choses : fixe une version que tu as testée.

## État des fonctionnalités

Valeurs d'état :

- **done** : fonctionne sur les backends cités dans la note et dispose d'un guide.
- **partial** : fonctionne, avec une lacune ou une limite citée dans la note.
- **planned** : pas encore réalisé ; la note dit où c'est prévu.
- **not planned** : pas de plan pour l'instant.

| Domaine | Fonctionnalité | Statut | Note |
|---|---|---|---|
| ORM | Modèles, relations, filtres, transactions, suppression logique | done | PostgreSQL, MySQL 8 et SQLite depuis un seul modèle. Voir le [guide de l'ORM](orm.md). |
| ORM | Agrégats, fonctions de fenêtre, fonctions SQL | done | Les fonctions trigonométriques manquent ; utilise l'échappatoire SQL brut. |
| ORM | Agrégats avec expressions, regroupement par date, projections de jointures | planned | 0.97.0. |
| ORM | Colonnes JSON | partial | `json_contains` marche sur PostgreSQL et MySQL, pas sur SQLite. Une extraction de chemin donne du texte sur tous les backends, donc les comparaisons numériques passent par un cast. |
| Migrations | Moteur v2 (`dbmigrate`) | done | Recommandé. PostgreSQL, SQLite et MySQL 8.0.16+. Voir [migrations v2](migrations-v2.md). |
| Migrations | Moteur v1 (`makemigrations`, `migrate`) | done | Figé : conservé pour MariaDB et les projets pas encore basculés ; `dbmigrate adopt` fait passer un projet en v2. |
| Migrations | Travail de fiabilité | planned | 0.96.0. |
| Multi-locataire | Mode schéma | done | PostgreSQL seulement ; un rôle de login par locataire. Voir [multi-locataire](tenancy.md). |
| Multi-locataire | Mode base de données | done | PostgreSQL, MySQL et SQLite ; bases et logins créés sur un serveur enregistré (voir [bases de données des locataires](tenant-databases.md)). |
| Multi-locataire | Alias de schéma | done | Un modèle peut vivre dans un autre schéma ou une autre base ; changer la règle pour des locataires existants n'est pas pris en charge. |
| Multi-locataire | Logins de base de données par locataire | partial | Des logins existent aujourd'hui ; plus de travail en 0.96.0. |
| REST | ViewSets, sérialiseurs, pagination, filtres | done | Voir [ViewSets](viewsets.md) et [sérialiseurs](serializers.md). |
| REST | Un format d'erreur pour toute l'API | partial | Prévu en 0.97.0. |
| REST | GraphQL | planned | 1.x ou plus tard. |
| OpenAPI | Spécification générée depuis les ViewSets | done | Derrière la feature `openapi`. Voir [OpenAPI](openapi.md). |
| Auth | Sessions, mots de passe, limitation des connexions | done | Voir [sessions](auth-sessions.md) et [mots de passe](auth-passwords.md). |
| Auth | JWT : HS256, et RS256/ES256 avec JWKS | done | Les formes à clé publique sont optionnelles (`jwt-asym`, `jwt-jwks`). Voir [JWT](auth-jwt.md). |
| Auth | Clés d'API et HMAC | done | Voir [clés d'API](auth-api-keys.md) et [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) et TOTP | done | Derrière les features `passkey` et `totp`. Voir [sécurité](security.md). |
| Auth | SSO avec OIDC et fournisseurs intégrés | done | Voir [SSO](sso.md). |
| Auth | Sources de permissions, SSO partagé | planned | 1.1. |
| Admin | Admin automatique, journal d'audit, permissions | done | Les opérateurs d'une appli multi-locataire ont une [console d'opérateur](operator-console.md). |
| Jobs | File (mémoire ou base de données) et planificateur | done | La file en base de données tourne sur PostgreSQL, MySQL 8 et SQLite. Voir [jobs](jobs.md). |
| Jobs | Changements de l'API des jobs | planned | 0.97.0. |
| Cache | Backends mémoire, Redis et base de données | done | Redis est derrière `cache-redis`. Voir [cache](caching.md). |
| Stockage | Disque local, compatible S3, Azure Blob | done | Voir [fichiers](files.md). |
| E-mail | Backends console, SMTP et mémoire | done | SMTP est derrière `email-smtp`. Voir [e-mail](email.md). |
| Webhooks | Vérification de signature et envoi en file | done | Derrière `webhook` et `webhook-delivery`. |
| Limitation de débit | Par IP, utilisateur, clé d'API ou en-tête | done | Une limite partagée entre processus demande le cache Redis. Voir [middleware](middleware.md). |
| i18n | Catalogues, pluriels, résolution de la langue | done | Voir [i18n](i18n.md). |
| Templates | Vues rendues côté serveur | done | Templates Tera. Voir [vues HTML](html-views.md). |
| Temps réel | WebSockets et SSE | done | Voir [WebSockets et SSE](websockets.md). |
| Agents IA | Serveur MCP intégré | done | Derrière la feature `mcp`. Voir [MCP](mcp.md). |
| Tests | Client de test, fabriques, aides base de données | done | Client de test derrière `admin` ou `test-client`. Voir [tests](testing.md). |
| Déploiement | Conseils pour Kubernetes | done | [Déployer sur Kubernetes](deploying-kubernetes.md) : Job ou migration au démarrage, sondes, codes de sortie, PgBouncer et déploiement sur une flotte de tenants, testé avec de vraies répliques sur les trois backends. Pas de chart Helm. |
| Bases de données | PostgreSQL | done | Le backend par défaut. |
| Bases de données | MySQL 8 | done | Le moteur v2 demande 8.0.16 ou plus récent. |
| Bases de données | SQLite | done | 3.35 ou plus récent, embarqué. |
| Bases de données | MariaDB | partial | Tourne via le pilote MySQL, avec le seul moteur de migrations v1 ; le moteur v2 la refuse. |
| Bases de données | MongoDB | planned | Priorité basse. |
| Modèles | Modèles définis à l'exécution | not planned | Les modèles sont des types Rust vérifiés à la compilation. |

## Contribuer

Les issues et retours sont les bienvenus dans le [dépôt GitHub](https://github.com/ujeenet/rustango/issues). Une fonctionnalité manquante, une ligne erronée du tableau ci-dessus ou un guide qui ne correspond pas au code méritent un signalement.
