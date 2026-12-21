# Déployer sur Kubernetes

Cette page explique comment faire tourner une app rustango sur Kubernetes avec le moteur de migrations v2 : qui
migre, ce que voient les sondes, et comment un Job lit les codes de sortie. Le comportement décrit ici est couvert par
une suite de tests qui lance de vraies répliques contre PostgreSQL, MySQL et SQLite : plusieurs répliques qui démarrent
ensemble, celle qui migre tuée ou arrêtée au milieu d'un batch, le mode `wait`, et une flotte de 20 tenants dont le
démarrage est tué en cours de route.

## Qui lance les migrations

Il y a trois façons. Choisissez-en une par déploiement.

| Façon | Comment | Convient à |
|---|---|---|
| Migration au démarrage | `[migrate] boot = "migrate"` (par défaut). Chaque pod lance `runserver` ; l'un prend le verrou de migration et migre, les autres attendent. | Petites apps, un seul Deployment, migrations qui finissent bien avant le délai du déploiement. |
| Job | Un Job avant le déploiement (un hook Helm `pre-upgrade`, un hook Argo CD `PreSync` ou une étape de pipeline) lance `manage dbmigrate apply`. Les pods tournent avec `boot = "wait"`. | La plupart des apps en production. Longues étapes de données, flotte de tenants, ou login de migration différent de celui de l'app. |
| initContainer | Chaque pod lance `manage dbmigrate apply` dans un initContainer, puis l'app avec `boot = "wait"` ou `"off"`. | Quand vous n'avez pas de hook. Chaque nouveau pod refait l'exécution ; tous sauf un n'ont rien à faire. |

Le Job a besoin d'une session à lui : réglez [`[migrate] database_url`](migrations-v2.md#réglages-migrate) quand l'app se connecte par un pooler en mode transaction. Un projet moteur v1 bascule d'abord : voir
[Passer du moteur v1 au v2](migrations-v2-switch.md).

Avec la migration au démarrage, un pod qui perd la course au verrou attend tant que le battement de cœur du détenteur
est récent. Si le détenteur est tué, un pod en attente reprend l'exécution à l'unité où elle s'était arrêtée. Aucun
batch ne tourne deux fois.

## Modes de démarrage

`[migrate] boot` dans `config/default.toml` (ou `RUSTANGO__MIGRATE__BOOT`) dit à `runserver` quoi faire :

| Mode | Ce que fait le démarrage |
|---|---|
| `"migrate"` | Applique les migrations en attente, puis ouvre. |
| `"wait"` | Ne migre jamais. Répond 200 sur `/health` et 503 sur `/ready` jusqu'à ce que la base ait toutes les migrations de ce binaire, puis ouvre. Il attend aussi chaque base configurée qu'un fichier `database` vise et, sous tenancy, le registre et chaque tenant. |
| `"off"` | Ne migre pas et n'attend pas. |

```toml
[migrate]
engine = "v2"                # un dossier de migrations manquant refuse le démarrage au lieu de lancer le moteur v1
boot = "wait"
boot_stale_after_secs = 120  # une attente abandonne un détenteur au battement plus ancien
fleet_parallel = 4           # tenancy : tenants migrés à la fois au démarrage
```

Les détails sont dans [manage.md](manage.md#runserver--run-server), le côté moteur dans
[migrations-v2.md](migrations-v2.md#modes-de-démarrage).

## Sondes

Un serveur moteur v2 écoute avant de migrer. Tant que le démarrage n'est pas fini, `/health` répond 200, et `/ready` et
toute autre route répondent 503 avec `Retry-After`. `Cli::with_health()` monte les deux.

- **Liveness :** `/health`. Il reste à 200 pendant que le pod migre ou attend, donc une longue migration n'est jamais redémarrée.
- **Readiness :** `/ready`. Le Service n'envoie aucun trafic à un pod qui migre ou attend encore.
- **Startup :** inutile pour les migrations, puisque `/health` répond dès le début.

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8080 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8080 }
  periodSeconds: 5
```

Un pod qui lance seulement `run-workers` n'a pas de port web. Démarrez-le avec `--probe-addr 0.0.0.0:8081` et
sondez ce port de la même façon : voir [Sondes pour `run-workers`](jobs.md#sondes-pour-run-workers).

Un déploiement attend `/ready`. Si les migrations peuvent durer plus que `progressDeadlineSeconds` du Deployment
(600 s par défaut), augmentez-le, sinon Kubernetes marque le déploiement en échec alors que le pod travaille encore.
`helm upgrade --wait` a son propre `--timeout` (5 min par défaut). Un Job en hook pre-upgrade tourne avant que ce
chronomètre démarre : une raison de plus de placer les longues migrations dans un Job.

Sur SIGTERM, le serveur n'accepte plus rien, laisse `[server] shutdown_timeout_secs` (20 s) aux requêtes ouvertes et
s'arrête. Gardez cette valeur sous `terminationGracePeriodSeconds` (30 s).

## Expand, puis contract

Un déploiement progressif fait tourner anciens et nouveaux pods côte à côte. Une version qui change une colonne livre
donc deux fichiers : un fichier `expand` avec lequel l'ancien code peut vivre (ajouter la nouvelle colonne, la remplir),
et un fichier `contract` qui retire ce que seul l'ancien code utilisait. Livrez le fichier contract une version plus tard,
quand il ne reste aucun ancien pod.

La migration au démarrage ne sait pas quelle version tournent vos anciens pods. Le premier nouveau pod applique tous les
fichiers en attente, fichiers contract compris, pendant que les anciens pods servent encore. Si les deux fichiers sont
dans la même version, les anciens pods cassent.

- Avec la migration au démarrage, ne livrez jamais le fichier contract dans la version qui a besoin de son fichier expand.
- Avec un Job sur une base unique, lancez `dbmigrate apply <expand id>` avant le déploiement et `dbmigrate apply` après.
- Sous tenancy, `dbmigrate apply --phase expand` s'arrête avant le premier fichier contract ; un `apply` simple ne lance
  les fichiers contract qu'une fois que chaque tenant a atteint sa tête expand.

Voir [migrations-v2.md](migrations-v2.md#base-unique--dabord-expand-puis-contract).

## Codes de sortie

`manage dbmigrate apply`, `down`, la flotte et un démarrage en échec sortent avec un code par résultat. Votre `main`
doit renvoyer `rustango::manage::exit_code(&*e)`, comme le fait un projet généré ; un `main` qui renvoie
`ExitCode::FAILURE` sort toujours avec 1.

| Code | Sens | Job |
|---|---|---|
| 0 | Tout est appliqué. | Terminé. |
| 1 | Une autre erreur : une étape de données en échec, une connexion perdue. | Réessayer quelques fois, puis alerter. |
| 65 | Refusé ou entrée invalide : un fichier appliqué modifié, une dérive, un dossier de migrations manquant. Relancer ne change rien. | Ne pas réessayer. Corriger et redéployer. |
| 69 | Le verrou de migration a été perdu, l'attente a expiré, ou son détenteur est bloqué. | Réessayer. |
| 75 | Arrêté avec du travail en attente : SIGTERM, `--max-duration`, `max_batches_per_run`. La prochaine exécution reprend. | Réessayer. |

Les classes sont des valeurs de `rustango::migrate::MigrateExit` ; voir [Codes de sortie](migrations-v2.md#codes-de-sortie). Après la mise à niveau vers 0.95.0, le Job applique aussi l'étape système `rustango_tenancy_role_managed` ; lancez ensuite `manage adopt-role <tenant> <name>` pour chaque rôle que vos seeds nomment.

Le `backoffLimit` d'un Job compte chaque échec de la même façon. Utilisez une `podFailurePolicy` pour qu'un refus fasse
échouer le Job tout de suite et que les autres codes utilisent les nouvelles tentatives :

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: migrate
  annotations:
    helm.sh/hook: pre-upgrade,pre-install
spec:
  backoffLimit: 6
  podFailurePolicy:
    rules:
      - action: FailJob
        onExitCodes: { operator: In, values: [65] }
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: migrate
          image: registry.example.com/shop:1.4.0
          args: ["dbmigrate", "apply", "--max-duration", "900"]
          env:
            - name: DATABASE_URL
              valueFrom: { secretKeyRef: { name: shop-db-direct, key: url } }
```

`--max-duration` fait s'arrêter proprement un long backfill entre deux batches avec 75, et la tentative suivante le
reprend.

## PgBouncer

Le verrou de migration est un verrou de session (advisory lock PostgreSQL, `GET_LOCK` MySQL), et une exécution garde des
réglages de session comme `statement_timeout`. PgBouncer en mode transaction ou statement donne chaque transaction à une
autre connexion serveur, donc ni l'un ni l'autre ne tient. Pointez le migrateur directement sur la base :

- Donnez au Job sa propre `DATABASE_URL` qui contourne PgBouncer, et lancez les pods avec `boot = "wait"`.
- Avec la migration au démarrage, les pods migrent par leur propre URL : elle doit être directe ou passer par PgBouncer
  en mode session.

## Keepalive TCP

Un migrateur dont la connexion meurt sans bruit (un nœud disparu, une entrée NAT expirée) garde son verrou sur le
serveur jusqu'à ce que le serveur remarque la socket morte. Les attentes continuent tant que son battement de cœur est
récent, puis abandonnent après `boot_stale_after_secs`. Faites-le remarquer plus tôt au serveur :

- PostgreSQL : `tcp_keepalives_idle = 60`, `tcp_keepalives_interval = 10`, `tcp_keepalives_count = 6`.
- MySQL : un `wait_timeout` plus bas pour le login de migration, ou des sysctls keepalive sur l'hôte de la base.
- Les load balancers et proxys entre le pod et la base coupent souvent les connexions inactives après quelques minutes :
  réglez leur délai d'inactivité au-dessus de la plus longue unité que vous lancez.

## Timeouts des requêtes

Une unité de schéma tourne sans timeout de requête (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
pour qu'une valeur par défaut du rôle ou de la base ne tue pas la construction d'un long index. La requête d'une étape
de données tourne au plus 300 s ; découpez-la en batches si elle a besoin de plus. Chaque unité attend au plus
`[migrate] table_lock_timeout_secs` (5 s) un verrou de table, puis l'exécution s'arrête et la suivante reprend.
Voir [migrations-v2.md](migrations-v2.md#timeouts-des-requêtes).

## Déployer sur une flotte

Sous tenancy, une exécution migre le registre, puis chaque tenant, sous un seul verrou de flotte.

- `dbmigrate apply --parallel K` migre K tenants à la fois ; au démarrage, `[migrate] fleet_parallel`. Chaque tenant en
  cours tient environ trois connexions : dimensionnez la base en conséquence.
- `--canary a,b` (au démarrage : `fleet_canaries`) migre ces tenants d'abord ; un échec chez eux arrête la flotte.
- `--max-failures N` et `--fail-fast` limitent la propagation d'une mauvaise version.
- Un tenant en échec répond 503 jusqu'à ce qu'une exécution l'applique ; les autres servent.
- Une exécution tuée laisse son enregistrement de flotte en `running`. La prochaine exécution du même plan la reprend ;
  les tenants terminés le restent.

Une flotte de nombreux tenants tient rarement dans le délai d'un déploiement. Lancez-la dans un Job et les pods avec
`boot = "wait"`.

## Systèmes de fichiers en lecture seule

Le démarrage ne crée aucun dossier et n'écrit rien à côté du binaire, donc `readOnlyRootFilesystem: true` fonctionne.
Livrez les fichiers de migration dans l'image, ou intégrez-les avec `embed_migrations!` et lancez-les avec
`migrate_embedded_v2` ([migrations-v2.md](migrations-v2.md#embarquer)). Si le dossier de migrations manque alors que la
base a un ledger moteur v2, le démarrage refuse avec 65 au lieu de lancer le moteur v1. SQLite a besoin d'un volume en
écriture pour la base, ses fichiers de verrou et son fichier de battement.
