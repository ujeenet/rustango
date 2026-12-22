# Feuille de route et état des fonctionnalités

Cette page dit où va Rustango, à quel point chaque fonctionnalité est complète aujourd'hui et comment il se compare à Django, Laravel et Cot. Le tableau d'état est vérifié par rapport au code et aux guides de ce release ; si une ligne et le code divergent, le code fait foi et la ligne est un bogue que tu peux signaler.

## Feuille de route

L'objectif est de terminer le travail à faire avant 1.0 et de le stabiliser, puis de publier 1.0.0 avec la promesse de la [page de stabilité](stability.md). Les dates sont des cibles, pas des promesses : une version peut être décalée, réduite ou scindée si un correctif demande plus de temps. 1.0.0 attend aussi axum 0.9, qui n'est pas encore sorti.

| Version | Date cible | Objectif |
|---|---|---|
| 0.95.0 | Publiée le 12 décembre 2026 | La dernière version autorisée à casser l'API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) liste chaque rupture avec sa correction. |
| 0.96.0 | Décembre 2026 (cible) | Fiabilité des migrations et des jobs, et logins de base de données par locataire. |
| 0.97.0 | Décembre 2026 (cible) | Rapports dans l'ORM (agrégats avec expressions, regroupement par date, projections de jointures), l'API des jobs et un seul format d'erreur. |
| 0.98.0 | Janvier 2027 (cible) | Vitesse, documentation, expérience de développement, qualité de la CI et coordination entre plusieurs serveurs. |
| 1.0.0 | Après 0.98.0, dès la sortie d'axum 0.9 | axum 0.9 et le gel de l'API. |
| 1.1.0 | Février 2027 (cible) | Identité et accès : sources de permissions, authentification unique partagée, codes de récupération 2FA, pages prêtes pour l'inscription et la réinitialisation du mot de passe. |
| 1.2.0 | Avril 2027 (cible) | Observabilité : export OpenTelemetry des traces, métriques et logs, spans des requêtes SQL et des jobs, contexte de trace sur les appels sortants, suivi des erreurs, tableaux de bord. |
| 1.3.0 | Juin 2027 (cible) | Jobs et planification : expressions cron, chaînes et lots, une file Redis, un tableau de bord des files. |
| 1.4.0 | Août 2027 (cible) | ORM et données : clés primaires composites, recherche plein texte sur MySQL et SQLite, migrations de données écrites en Rust. |
| 1.5.0 | Octobre 2027 (cible) | APIs : un serveur d'autorisation OAuth2 et GraphQL. |
| 1.6.0 | Décembre 2027 (cible) | Exploitation et expérience de développement : un shell interactif, des tests navigateur, un chart Helm, des tableaux de bord dans l'admin. |
| 1.7.0 | Février 2028 (cible) | Temps réel et front end : canaux de présence et privés avec un client JavaScript, partiels de templates, fichiers `.po`. |
| 2.0.0 | Second semestre 2028 (cible) | La prochaine version cassante : les valeurs par défaut que 1.x ne peut pas changer, et les prochaines versions majeures d'axum et de sqlx. |

Après 1.0.0, chaque version 1.x ne fait qu'ajouter : le nouveau comportement est optionnel, et rien de ce que tu utilises ne casse avant 2.0.0.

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
| Multi-locataire | Alias de schéma | done | Un modèle peut vivre dans un autre schéma ou une autre base ; changer la règle pour des locataires existants n'est pas pris en charge (voir [alias de schéma](schema-aliases.md)). |
| Multi-locataire | Logins de base de données par locataire | partial | Des logins existent aujourd'hui (voir [bases de données des locataires](tenant-databases.md)) ; plus de travail en 0.96.0. |
| REST | ViewSets, sérialiseurs, pagination, filtres | done | Voir [ViewSets](viewsets.md) et [sérialiseurs](serializers.md). |
| REST | Un format d'erreur pour toute l'API | partial | Prévu en 0.97.0. |
| REST | GraphQL | planned | 1.5.0. |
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
| Webhooks | Vérification de signature et envoi en file | done | Derrière `webhook` et `webhook-delivery` (voir [sécurité](security.md#webhooks-issus-de-webhook_delivery)). |
| Limitation de débit | Par IP, utilisateur, clé d'API ou en-tête | done | Une limite partagée entre processus demande le cache Redis. Voir [middleware](middleware.md). |
| i18n | Catalogues, pluriels, résolution de la langue | done | Voir [i18n](i18n.md). |
| Templates | Vues rendues côté serveur | done | Templates Tera. Voir [vues HTML](html-views.md). |
| Temps réel | WebSockets et SSE | done | Voir [WebSockets et SSE](websockets.md). |
| Agents IA | Serveur MCP intégré | done | Derrière la feature `mcp`. Voir [MCP](mcp.md). |
| Tests | Client de test, fabriques, aides base de données | done | Client de test derrière `admin` ou `test-client`. Voir [tests](testing.md). |
| Déploiement | Conseils pour Kubernetes | done | [Déployer sur Kubernetes](deploying-kubernetes.md) : Job ou migration au démarrage, sondes, codes de sortie, PgBouncer et déploiement sur une flotte de tenants, testé avec de vraies répliques sur les trois backends. Chart Helm : planned (1.6.0). |
| Observabilité | Spans de requête, métriques, ids de requête | partial | Les spans portent les noms OpenTelemetry et rejoignent un `traceparent` entrant ; pour les exporter, il faut ta propre couche `tracing-opentelemetry`. Export OpenTelemetry intégré, spans des requêtes SQL et des jobs et suivi des erreurs : planned (1.2.0). Voir [logging](logging.md). |
| Bases de données | PostgreSQL | done | Le backend par défaut. |
| Bases de données | MySQL 8 | done | Le moteur v2 demande 8.0.16 ou plus récent. |
| Bases de données | SQLite | done | 3.35 ou plus récent, embarqué. |
| Bases de données | MariaDB | partial | Tourne via le pilote MySQL, avec le seul moteur de migrations v1 ; le moteur v2 la refuse. |
| Bases de données | MongoDB | planned | Priorité basse. |
| Modèles | Modèles définis à l'exécution | not planned | Les modèles sont des types Rust vérifiés à la compilation. |

## Comparaison avec d'autres frameworks

Les trois tableaux ci-dessous comparent Rustango au framework que tu pourrais choisir à sa place. Ils ont été vérifiés en décembre 2026 face à Django 6.1 (et la LTS 5.2), Laravel 13.x et Cot 0.8.0. La colonne de l'autre framework cite son cœur ou le paquet connu que la plupart des projets utilisent, et dit lequel. Quand l'autre framework est en avance, la ligne le dit.

Valeurs d'état pour la comparaison :

- **done** : intégré aujourd'hui.
- **partial** : intégré, avec une lacune citée dans la note.
- **planned (version)** : prévu pour la version citée.
- **not planned** : pas de plan pour l'instant ; la note dit quoi utiliser à la place.

## Parité avec Django

| Fonctionnalité | Django a | Statut | Note |
|---|---|---|---|
| Performance (même benchmark de blog) | Django sous gunicorn : 697 req/s index sans cache, 11 012 avec cache ; 224 Mio en charge | done | En avance : Rustango a servi 6 341 / 200 167 req/s à environ 7 Mio dans la même série (0.60.6), puis 17 401 req/s sans cache après les correctifs du tour 2. Un portable, pages surtout en lecture ; voir [benchmarks](benchmarks.md). |
| Model relations | ForeignKey, OneToOne, ManyToMany, relations génériques | done | Les mêmes quatre, plus le many-to-many polymorphe. Voir [modèles](models.md). |
| Composite primary keys | `CompositePrimaryKey` | planned (1.4.0) | Aujourd'hui : une clé de substitution plus `unique_together`. |
| Queries and expressions | Q, F, Case, sous-requêtes, union | done | Filtres typés ; dans la variante stricte, une mauvaise colonne ne compile pas. Voir le [guide de l'ORM](orm.md). |
| Aggregates and GROUP BY | `aggregate`, `annotate`, agrégats conditionnels | partial | Agrégats, agrégats conditionnels et HAVING fonctionnent. Agrégats avec expressions et regroupement par date : planned (0.97.0). |
| Window functions | Expressions `Window` | done | Sur les trois backends. |
| Raw SQL | `raw()`, `connection.cursor()` | done | Une échappatoire SQL brut avec paramètres liés. |
| Avoiding N+1 queries | `select_related`, `prefetch_related`, modes de chargement | done | Les deux mêmes outils. Une clé étrangère n'est jamais chargée en douce, donc aucune requête paresseuse cachée. |
| Databases | PostgreSQL, MySQL, MariaDB, SQLite, Oracle | partial | PostgreSQL, MySQL 8 et SQLite depuis un seul modèle. MariaDB avec l'ancien moteur de migrations seulement. Pas d'Oracle (not planned). |
| Migrations: autodetect, rollback, squash | `makemigrations`, migrations inverses, `squashmigrations` | done | Compare les modèles, comme Django. Un rollback est planifié et ses données vérifiées avant de s'exécuter. Voir [rollback](migrations-v2-rollback.md). |
| Zero-downtime migrations | Pas dans le cœur (paquets tiers) | done | En avance : découpage expand/contract, étapes de données par lots qui reprennent après un crash, flottes de locataires. Voir [migrations v2](migrations-v2.md). |
| Admin | `django.contrib.admin` | done | Construit depuis chaque modèle : inlines, actions, filtres, recherche, autocomplétion, journal d'audit, connexion TOTP et SSO. Moins de thèmes et d'extensions que l'admin de Django. |
| Forms and generic views | Form, ModelForm, formsets, vues basées sur des classes | done | Form, ModelForm, formsets, CSRF et vues List/Detail/Create/Update/Delete. Voir [vues HTML](html-views.md). |
| Sessions and users | `django.contrib.auth`, sessions | done | Plus une liste d'appareils avec révocation, la limitation des connexions et le verrouillage de compte. |
| Permissions | Permissions de modèle et groupes ; permissions d'objet via django-guardian | done | Rôles, permissions de modèle et permissions d'objet intégrés. Les tables de rôles viennent avec la fonctionnalité `tenancy`. |
| Password reset | Vues et templates prêts à l'emploi | partial | Jetons signés pour la réinitialisation, la vérification d'e-mail et le lien magique. Tu écris les routes et les templates. Voir [flux d'auth](auth-flows.md). |
| Social login and SSO | django-allauth | done | Fournisseurs OIDC et OAuth2 (Google, GitHub, Microsoft, Apple, GitLab, Discord, Facebook). Voir [SSO](sso.md). |
| Two-factor auth | django-allauth MFA, django-otp | partial | TOTP et passkeys. Pas encore de codes de récupération (planned, 1.1.0). |
| API tokens | Jetons DRF, SimpleJWT | done | Clés d'API, JWT (HS256, RS256, ES256 avec JWKS) et HMAC. |
| REST framework | Django REST framework | done | ViewSets, sérialiseurs, filtres, pagination, limitation, versionnage, JSON:API. Pas d'API HTML navigable ; Swagger UI sert à explorer. |
| OpenAPI | drf-spectacular | done | Généré depuis les ViewSets. Voir [OpenAPI](openapi.md). |
| GraphQL | Graphene, Strawberry | planned (1.5.0) | En attendant, utilise async-graphql avec axum. |
| Multi-tenancy | django-tenants (schémas PostgreSQL) | done | En avance : un schéma par locataire sur PostgreSQL ou une base par locataire sur les trois backends, avec une console d'opérateur. Voir [multi-locataire](tenancy.md). |
| Background jobs and scheduling | Framework Tasks ; Celery et Celery beat pour les workers et le cron | partial | Files en mémoire et en base avec reprises, délais, jobs uniques et un gestionnaire de lettres mortes, plus un planificateur à intervalles fixes. Pas de chaînes ni de groupes, pas d'expressions cron (planned, 1.3.0), pas de moniteur comme Flower. |
| Caching | Par vue, fragment, bas niveau ; Redis, Memcached, base, fichier | done | Mémoire, Redis et base ; cache de page et de fragment. Pas de Memcached. |
| Storage | `FileSystemStorage`, django-storages | done | Disque local, compatible S3 et Azure Blob, plus une médiathèque. |
| Email | Backends SMTP, console, fichier et en mémoire | done | Les mêmes quatre. Voir [e-mail](email.md). |
| i18n | Fichiers gettext `.po`, `makemessages`, fuseaux horaires | done | Catalogues JSON avec pluriels, surcharges modifiables à l'exécution, fuseaux horaires. Pas de fichiers `.po`. |
| Templates | Templates Django, Jinja2, partials de template | done | Tera. Pas d'aide pour rendre un seul bloc d'un template. |
| Signals and events | Signaux | done | Signaux de modèle et un bus d'événements typé. |
| Testing | TestCase, client de test, fixtures, serveur live Selenium | partial | Client de test, rollback par test, factories, une suite sur trois backends. Pas de pilote de navigateur. Tests navigateur : planned (1.6.0). |
| CLI | `manage.py`, `shell` | done | Commandes manage, générateurs `make:*`, `check --deploy`. Pas de shell interactif. Voir [manage](manage.md). Shell interactif : planned (1.6.0). |
| Real time | Channels (paquet) | partial | WebSockets et SSE intégrés. Le bus entre processus est PostgreSQL seulement ; pas de présence. |
| Compile-time checks | Les erreurs apparaissent à l'exécution | done | En avance : modèles, requêtes et noms de champs sont vérifiés par le compilateur. |
| Ecosystem | Des milliers de paquets, environ 20 ans d'usage | partial | Bien plus petit. Tout crate axum ou tower fonctionne, mais peu de paquets sont faits pour ce framework. |

## Parité avec Laravel

| Fonctionnalité | Laravel a | Statut | Note |
|---|---|---|---|
| Performance (même benchmark de blog) | Octane : 1 098 req/s index sans cache, 5 884 avec cache, 241 Mio ; php-fpm : 518 / 3 326, 89 Mio | done | En avance : Rustango a servi 6 341 / 200 167 req/s à environ 7 Mio dans la même série (0.60.6), puis 17 401 req/s sans cache après le tour 2. Voir [benchmarks](benchmarks.md). |
| Model relations | Eloquent : one-to-one, one-to-many, many-to-many, polymorphes | done | Clés étrangères, one-to-one, many-to-many, many-to-many polymorphe et relations génériques. |
| Query builder | Builder fluide, sous-requêtes, unions, expressions brutes | done | Typé et vérifié à la compilation dans la variante stricte. |
| Window functions | Expressions brutes seulement | done | En avance : une API typée sur les trois backends. |
| Casts, scopes, soft delete | Casts, accessors, scopes locaux et globaux, `SoftDeletes` | done | Casts, raccourcis de requête, scopes globaux et suppression douce (masquée des requêtes par défaut). |
| Eager loading | `with()`, `preventLazyLoading` | done | `select_related` et prefetch. Les clés étrangères ne se chargent jamais paresseusement. |
| Full-text search | `whereFullText` (MySQL, PostgreSQL), Scout | partial | PostgreSQL seulement. MySQL et SQLite : planned (1.4.0). |
| Migrations | up/down écrits à la main, rollback, `schema:dump` ; pas d'outil zéro interruption dans le cœur | done | En avance : générées depuis les modèles, rollback vérifié avant de s'exécuter, squash, découpage expand/contract et étapes de données par lots qui reprennent. |
| Admin panel | Nova (payant), Filament (tiers) | done | Intégré et généré depuis les modèles. Pas de widgets ni de graphiques de tableau de bord. |
| Validation | Règles de validation, form requests | done | Validateurs de champ, formulaires et validation dans les sérialiseurs. |
| Auth scaffolding | Starter kits et Fortify : pages de connexion, d'inscription, de réinitialisation et de vérification | partial | Sessions, limitation des connexions et jetons signés pour la réinitialisation, la vérification et le lien magique. Les pages de connexion existent pour l'admin et les consoles de locataire ; tu écris les pages d'inscription et de réinitialisation. |
| Gates and policies | Gates, policies | done | Permissions de rôle et d'objet, appliquées de la même façon par l'admin, les ViewSets et les vues HTML. |
| Two-factor auth | Fortify : TOTP et codes de récupération | partial | TOTP et passkeys. Pas encore de codes de récupération (planned, 1.1.0). |
| Social login | Socialite | done | Fournisseurs OIDC et OAuth2 intégrés. |
| API tokens and SPA auth | Sanctum | done | Clés d'API, JWT, HMAC et cookies de session. |
| OAuth2 server | Passport | planned (1.5.0) | Seulement le côté client aujourd'hui. |
| API resources | API resources Eloquent, ressources JSON:API | done | Sérialiseurs et JSON:API. Voir [sérialiseurs](serializers.md). |
| OpenAPI | Paquets comme Scramble | done | Généré depuis les ViewSets. |
| Multi-tenancy | Paquets ; équipes dans les starter kits | done | En avance : un schéma ou une base par locataire, intégré. |
| Queues and dashboard | Pilotes Redis, SQS, base et Beanstalkd ; chaînes et lots ; Horizon | partial | Files en mémoire et en base. Pas de pilote Redis ni SQS, pas de chaînes ni de lots, pas de tableau de bord (planned, 1.3.0). Changements de l'API des jobs : planned (0.97.0). |
| Task scheduling | Scheduler avec expressions cron et `onOneServer` | partial | Intervalles fixes et une aide pour verrou distribué. Pas d'expressions cron (planned, 1.3.0). |
| Cache | Fichier, Redis, Memcached, base, DynamoDB ; verrous atomiques | done | Mémoire, Redis et base ; verrous distribués ; feature flags comme Pennant. |
| Storage | Local, S3, FTP, SFTP | done | Disque local, compatible S3 et Azure Blob. Pas de FTP ni SFTP. |
| Mail and notifications | Mailables ; canaux mail, base, broadcast, Slack et SMS | partial | Canaux mail, base et Slack. Pas de canal SMS ni broadcast. |
| Broadcasting | Reverb, Echo, canaux privés et de présence | partial | WebSockets, SSE et événements par utilisateur. Pas de présence, pas de protocole de canaux privés, pas de client JavaScript. |
| Events and observers | Événements, listeners, observers de modèle | done | Un bus d'événements typé et des signaux de modèle. |
| Front end | Blade, Livewire, starter kits Inertia | partial | Vues Tera rendues côté serveur. Pas de couche à la Livewire ou Inertia. |
| Testing | Pest, tests HTTP, fakes, tests navigateur Dusk | partial | Client de test, un mailer en mémoire, factories, une suite sur trois backends. Pas de tests navigateur. Tests navigateur : planned (1.6.0). |
| CLI | Artisan, `make:*`, Tinker | done | Commandes manage et générateurs `make:*`. Pas de REPL comme Tinker. Shell interactif : planned (1.6.0). |
| Monitoring | Telescope, Pulse, Nightwatch | partial | Un panneau de débogage pour le développement, des métriques Prometheus et des ids de requête. Pas de tableau de bord en production. Export OpenTelemetry et une page de supervision en production : planned (1.2.0). |
| AI tooling | AI SDK, Boost (MCP) | partial | Un serveur MCP intégré qui connaît les locataires. Pas de SDK LLM (not planned : utilise un crate Rust). |
| Deployment | Forge, Vapor, Cloud, Octane | partial | Un seul binaire et un Dockerfile généré. Pas de produit d'hébergement (not planned). |
| Ecosystem | Grand ensemble de paquets officiels et communautaires | partial | Bien plus petit. |

## Parité avec Cot

Cot est le framework Rust à la forme la plus proche : lui aussi « piles incluses », avec un ORM, des migrations et un admin. Les deux sont jeunes, en 0.x, et ont de petites communautés.

| Fonctionnalité | Cot a | Statut | Note |
|---|---|---|---|
| Performance (même benchmark de blog) | 2 018 req/s index sans cache, 9 282 détail, 190 245 avec cache ; 22,6 Mio | done | En avance : Rustango (actix) a servi 17 401 / 27 292 / 231 975 req/s à 6,3 Mio dans le même tour. Cot faisait plus de requêtes par page avec un pool de 10 connexions (non réglable). Voir [benchmarks](benchmarks.md). |
| Databases | SQLite, PostgreSQL, MySQL | done | Les mêmes trois. MariaDB tourne seulement avec l'ancien moteur de migrations. |
| Model relations | `ForeignKey` avec `on_delete` et `on_update` | done | Clés étrangères, one-to-one, many-to-many et relations génériques. |
| Queries | Filtres, tri, recherche par motif, expressions | done | Aussi agrégats, fonctions de fenêtre, sous-requêtes, CASE et unions. |
| Raw SQL | Une échappatoire SELECT brut | done | Les deux en ont une. |
| Transactions | Transactions | done | Les deux les ont. Voir [transactions](transactions.md). |
| Bulk writes and upsert | Insertion en masse, insert-or-update | done | Insertion, mise à jour et suppression en masse, plus upsert. |
| Migrations: autodetect | Générées en fichiers source Rust | done | Les deux génèrent les migrations depuis les modèles. |
| Migrations: rollback | Rollback avec essai à blanc | done | Un rollback est planifié et ses données vérifiées avant de s'exécuter. |
| Migrations: squash and zero downtime | Opérations personnalisées | done | En avance : squash, découpage expand/contract, étapes de données qui reprennent, flottes de locataires. |
| Admin | Intégré ; chaque modèle a besoin des derives `AdminModel` et `Form` et d'un enregistrement | done | En avance : chaque modèle est dans l'admin sans code en plus ; inlines, actions en masse, journal d'audit. |
| Forms | `#[derive(Form)]`, CSRF | done | Les deux. |
| Templates | Askama, vérifié à la compilation | done | Tera, chargé à l'exécution. Cot est en avance ici : une faute dans un template est une erreur de compilation avec Cot. |
| Sessions and login | Sessions (mémoire, base, fichier, Redis), utilisateurs en base | done | Sessions en mémoire ou Redis, utilisateurs, limitation des connexions. |
| Permissions | Absent du guide | done | En avance : rôles, permissions de modèle et d'objet. |
| 2FA, SSO, JWT, API keys | Absent du guide | done | En avance : TOTP, passkeys, OIDC, JWT, clés d'API, HMAC. |
| REST layer | Réponses JSON | done | En avance : ViewSets, sérialiseurs, filtres, pagination. |
| OpenAPI | Généré (aide), avec Swagger UI | done | Les deux, avec Swagger UI. |
| Cache | Mémoire, Redis | done | Mémoire, Redis et base. |
| Email | Console, SMTP | done | Console, SMTP, en mémoire et fichier. |
| Static files | Intégré | done | Les deux. Ici avec des noms hachés et SRI. |
| Multi-tenancy | Aucun | done | En avance. |
| Jobs and scheduling | Aucun | done | En avance : files et un planificateur. |
| i18n | Aucun | done | En avance. |
| Real time | Aucun | done | En avance : WebSockets et SSE. |
| Testing | Client de test, builder de requêtes, base de test, données factices | done | Client de test, factories, rollback par test, une suite sur trois backends. |
| CLI | `cot new`, commandes de migration, commandes de projet | done | `cargo rustango new`, commandes manage, générateurs `make:*`. |
| Routing | Routeur propre sur hyper, résolution inverse d'URL | done | Routage axum avec URL nommées et `reverse`. Voir [URL](urls.md). |
| Speed and memory | Voir le benchmark | done | Mesurés côte à côte sur la [page des benchmarks](benchmarks.md). |

## Contribuer

Les issues et retours sont les bienvenus dans le [dépôt GitHub](https://github.com/ujeenet/rustango/issues). Une fonctionnalité manquante, une ligne erronée du tableau ci-dessus ou un guide qui ne correspond pas au code méritent un signalement.
