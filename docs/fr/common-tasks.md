# Tâches courantes

Des réponses courtes à « comment faire … ? ». Chaque réponse tient en une ligne
et renvoie à la page qui contient le code. Les pages partent de l'application de
[Bien démarrer](getting-started.md).

## Table des matières

- [Tâches](#tâches)
- [Plus de recettes : le livre de recettes](#plus-de-recettes--le-livre-de-recettes)

## Tâches

| Tâche | Réponse | À lire |
|---|---|---|
| Inscrire un utilisateur | Vérifiez le mot de passe avec `passwords::strength_score`, hachez-le avec `passwords::hash` et stockez le hash sur la ligne de l'utilisateur. | [Bien démarrer, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt) · [Hachage à l'inscription](auth-passwords.md#hachage-à-linscription) |
| Se connecter | Vérifiez le mot de passe avec `passwords::verify`, puis ouvrez une session ou émettez un JWT. | [Bien démarrer, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt) · [Vérification à la connexion](auth-passwords.md#vérification-à-la-connexion) · [Sessions](auth-sessions.md) |
| Réinitialiser un mot de passe | `PasswordReset::issue` crée un lien signé à envoyer par e-mail. `confirm_password_reset_single_use_into` le vérifie une seule fois et stocke le nouveau hash dans votre table d'utilisateurs. | [Réinitialisation du mot de passe](auth-flows.md#réinitialisation-du-mot-de-passe) · [Exemple complet](auth-flows.md#exemple-complet--une-seule-base-de-données) |
| Vérifier une adresse e-mail | `EmailVerification::issue` crée un lien signé. Au clic, `verify_single_use` rend l'id de l'utilisateur et l'adresse ; vous posez vous-même la colonne « vérifié ». | [Vérification de l'e-mail](auth-flows.md#vérification-de-le-mail) · [Exemple complet](auth-flows.md#exemple-complet--une-seule-base-de-données) |
| Se connecter avec un code à usage unique | Pour le code à 6 chiffres d'une application d'authentification, vérifiez-le avec `totp::verify`. Pour un lien à un clic envoyé par e-mail, utilisez `MagicLink` et `verify_single_use`. | [Authentification à deux facteurs (TOTP)](security.md#ajouter-lauthentification-à-deux-facteurs-totp) · [Connexion par lien magique](auth-flows.md#connexion-par-lien-magique) |
| Téléverser vers S3 depuis le navigateur | `MediaManager::begin_upload` rend un PUT présigné. Le navigateur envoie le fichier directement au bucket avec tous les en-têtes de `ticket.headers` ; la règle CORS du bucket doit les autoriser. | [La médiathèque](files.md#la-médiathèque) · [Stockage compatible S3](files.md#production--stockage-compatible-s3) |
| Téléverser un fichier | `save_uploads` vérifie le fichier et l'écrit dans un `Storage` ; vous enregistrez la clé renvoyée sur un modèle. | [Téléverser un avatar de bout en bout](files.md#téléverser-un-avatar-de-bout-en-bout) |
| Envoyer un e-mail | Construisez un `Email`, choisissez un mailer et appelez `email.send(&mailer)`. | [Envoyer des e-mails](email.md#étape-1--construire-un-e-mail) |
| Lancer une tâche d'arrière-plan | Implémentez `Job`, enregistrez-la sur une file, démarrez la file et appelez `dispatch` depuis un handler. | [Tâches d'arrière-plan](jobs.md#étape-1--définir-une-tâche) |
| Tester une vue | Enveloppez votre routeur dans un `TestClient` et envoyez des requêtes dans le processus, sans serveur. | [Tests](testing.md#étape-1--pilotez-votre-application-avec-testclient) |
| Rendre l'application plus rapide | Gardez mimalloc activé, dimensionnez le pool selon la base, et mesurez avec `oha` avant et après. | [Rendre Rustango rapide sur axum](speed-tuning.md) · [Réglage de la base de données](database-tuning.md) |
| Utiliser l'ORM depuis actix-web | Coupez les features par défaut, appelez `configure_pools` avant `Pool::connect`, et partagez un seul `Pool` via `web::Data`. | [Rustango avec actix-web](actix-web.md) |
| Déployer | Définissez `RUSTANGO_ENV=prod`, lancez `dbmigrate apply` et `check --deploy`, puis compilez avec `cargo build --release`. | [Bien démarrer, étape 18](getting-started.md#étape-18--déployer-en-production) · [Auditer avant de déployer](security.md#auditer-avant-de-déployer) · [Déployer sur Kubernetes](deploying-kubernetes.md) |

## Plus de recettes : le livre de recettes

Le [livre de recettes](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)
(en anglais) est une application de blog exécutable avec des recettes pour les
modèles, l'ORM, les migrations, l'admin, les API REST, le multi-tenancy et plus.
Les recettes sont couvertes par des tests. Pour le multi-tenancy lui-même,
commencez par [Multi-tenancy](tenancy.md).
