# Planifications

Certains travaux doivent se faire à heures fixes : un rapport chaque matin, un nettoyage toutes les 15 minutes, une facture le
premier du mois. Une **planification** est une ligne de votre base de données qui dit « lance cette tâche à ces heures ». La
crate complémentaire `rustango-schedules` lit ces lignes et lance les tâches. Elle ajoute aussi des pages dans l'admin pour les
voir et les modifier.

Pensez à un réveil. La **tâche** est ce que vous faites quand il sonne. Le **worker** est la personne qui se lève. La
**planification** est l'heure réglée. Cette crate est l'horloge. (Il n'y a pas de bouton « encore cinq minutes ». Nous avons
vérifié.)

> **Un terme vous est inconnu ?** *expression cron*, *fuseau horaire*, *payload*, *file de jobs*, *worker* — voir le
> [glossaire](glossary.md).

> **Source :** la crate [`rustango-schedules`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules)
> (`Schedules`, `Schedule`, `Draft`, `Error`).
>
> **Version exécutable :** le code ci-dessous vient de
> l'[application d'exemple](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules/examples/app). Elle n'a pas
> besoin d'un serveur de base de données : elle crée un fichier SQLite.

## Table des matières

- [D'abord, quatre mots](#dabord-quatre-mots)
- [Quand l'utiliser, et quand non](#quand-lutiliser-et-quand-non)
- [La mise en place](#la-mise-en-place)
- [Essayer l'application d'exemple](#essayer-lapplication-dexemple)
- [Choisir une heure](#choisir-une-heure)
- [Fuseaux horaires et changements d'heure](#fuseaux-horaires-et-changements-dheure)
- [Qui décide de quoi : le code et l'admin](#qui-décide-de-quoi--le-code-et-ladmin)
- [Les pages de l'admin](#les-pages-de-ladmin)
- [Quand a-t-elle tourné ?](#quand-a-t-elle-tourné-)
- [Lancer maintenant](#lancer-maintenant)
- [Exécutions manquées](#exécutions-manquées)
- [Droits](#droits)
- [Le journal d'audit](#le-journal-daudit)
- [Serveurs web et workers](#serveurs-web-et-workers)
- [Plusieurs tenants](#plusieurs-tenants)
- [Modifier des planifications depuis votre code](#modifier-des-planifications-depuis-votre-code)
- [Options](#options)
- [Les erreurs et que faire](#les-erreurs-et-que-faire)

---

## D'abord, quatre mots

- **Task** — une tâche qu'une planification peut lancer. C'est une [tâche](jobs.md) rustango normale. Votre code en fait la
  liste : personne ne peut donc lancer autre chose depuis l'admin.
- **Payload** — les données d'entrée de la tâche, écrites en JSON. Par exemple `{"to": "team@example.com", "top": 10}`.
- **Expression cron** — cinq petits champs qui décrivent une heure qui revient. `0 7 * * 1-5` veut dire « 07:00, du lundi au
  vendredi ». Inutile de l'apprendre : l'admin propose aussi des choix simples.
- **Fuseau horaire** — le nom d'un lieu dont vous suivez l'horloge, comme `Europe/Berlin`. « 07:00 » ne veut rien dire tant que
  vous ne dites pas où.

---

## Quand l'utiliser, et quand non

**Utilisez-la quand**

- une tâche doit revenir sans cesse : toutes les 15 minutes, chaque nuit, chaque lundi ;
- vous avez plusieurs serveurs et chaque exécution ne doit démarrer qu'une fois ;
- des personnes doivent voir, mettre en pause ou changer les heures sans nouvelle version.

**Prenez autre chose quand**

| Vous voulez | Prenez |
|---|---|
| Lancer une tâche une seule fois, maintenant ou plus tard | `dispatch` ou `dispatch_at` de la [file de tâches](jobs.md#tâches-différées-annulables-et-uniques) |
| Faire quelque chose plus d'une fois par minute | Votre propre boucle : la planification la plus courte est de 60 secondes |
| Un départ à la seconde exacte | Rien d'ici. Une tâche démarre quand un worker est libre, donc un peu après son heure |
| Une corvée dans chaque serveur, comme vider un cache en mémoire | `Cli::scheduler`, voir les [tâches](jobs.md#faire-tourner-les-workers-cli--production) |

Les planifications ont besoin de la file de tâches en base de données (`DatabaseJobQueue`). La file en mémoire ne convient pas.

---

## La mise en place

### 1. Ajouter la crate

```toml
[dependencies]
rustango-schedules = { version = "0.2", features = ["sqlite", "admin-staff"] }
```

Choisissez la base de données de votre application et les pages voulues :

| Feature | Ce qu'elle ajoute |
|---|---|
| `postgres`, `mysql`, `sqlite` | La base de données. Prenez la même que votre application |
| `admin` | Les pages dans l'admin |
| `admin-staff` | Les pages, et des accès pour le personnel qui n'est pas superutilisateur |
| `tenancy` | Des planifications pour chaque tenant |

Aucune feature n'est active par défaut.

### 2. Écrire les tâches

Une tâche est un struct avec les données d'entrée et une fonction `run` avec le travail :

```rust
#[derive(Serialize, Deserialize)]
struct SendDigest {
    to: String,
    top: u32,
}

impl Job for SendDigest {
    const NAME: &'static str = "send_digest";

    async fn run(&self) -> Result<(), JobError> {
        println!("digest: the top {} posts go to {}", self.top, self.to);
        Ok(())
    }
}
```

### 3. Dire ce qui peut être lancé, et quand

```rust
fn schedules() -> Schedules {
    Schedules::new()
        // What may run: the admin offers these two jobs and no others.
        .task::<SendDigest>()
        .task::<CleanUp>()
        // When it runs, until someone changes it in the admin.
        .seed(
            "morning-digest",
            Schedule::cron("0 7 * * 1-5").zone("Europe/Berlin"),
            &SendDigest {
                to: "team@example.com".into(),
                top: 10,
            },
        )
        .seed(
            "clean-up",
            Schedule::every(Duration::from_secs(15 * 60)),
            &CleanUp {
                older_than_days: 30,
            },
        )
}
```

`task` met une tâche sur la liste des tâches permises. `seed` déclare une planification : une **clé** (son nom fixe), une heure
et le payload. Les seeds ne sont pas obligatoires : vous pouvez seulement lister des tâches et créer toutes les planifications
dans l'admin.

### 4. Les installer sur la file

```rust
async fn queue(init: JobsInit) -> Result<DatabaseJobQueue, JobsInitError> {
    // Keeps when each job ran, so the schedule's page can show it.
    let queue = DatabaseJobQueue::new(init.pool().clone()).run_history(RunHistory::new());
    queue.register::<SendDigest>().await;
    queue.register::<CleanUp>().await;
    schedules()
        .install(&queue)
        .await
        .map_err(JobsInitError::other)?;
    Ok(queue)
}
```

Enregistrez chaque tâche sur la file **et** mettez-la sur la liste avec `task`. La file sait comment l'exécuter. La liste dit
qu'une planification peut la lancer.

### 5. Donner la fonction à votre application

```rust
Cli::new()
    .migrations_dir(MIGRATIONS)
    .jobs(queue)
    .nest_with("/admin", admin)
    .run()
    .await
```

Un projet normal n'a pas besoin de `migrations_dir` : le dossier par défaut est `migrations`. `admin` construit
l'[admin](admin.md#le-monter) comme d'habitude. Les pages des planifications y apparaissent toutes seules.

### 6. Créer les tables

```bash
cargo run -- schedules sync     # écrit les migrations de la crate dans sched/migrations
cargo run -- dbmigrate apply    # crée les tables
```

Commitez les nouveaux fichiers. Relancez `schedules sync` à chaque mise à jour de la crate. Si vos migrations ne sont pas dans
`migrations`, donnez le dossier : `schedules sync chemin/vers/migrations`.

Les tables demandent le [moteur de migrations v2](migrations-v2.md). Dans un projet sur le moteur v1, la commande vous dit de
lancer d'abord `dbmigrate adopt`.

---

## Essayer l'application d'exemple

Récupérez le code source de rustango, puis :

```bash
cd crates/rustango-schedules
cargo run --example app --features sqlite,admin-staff -- dbmigrate apply
cargo run --example app --features sqlite,admin-staff -- create-admin root --superuser
cargo run --example app --features sqlite,admin-staff -- runserver
```

Ouvrez <http://localhost:8080/admin>, connectez-vous comme `root` et cliquez sur **Schedules**. Appuyez sur **Run now** pour
`clean-up` et regardez le terminal : la tâche affiche une ligne.

Pour PostgreSQL ou MySQL, changez la feature et définissez `DATABASE_URL` :

```bash
export DATABASE_URL=postgres://user:password@localhost:5432/demo
cargo run --example app --features postgres,admin-staff -- dbmigrate apply
```

---

## Choisir une heure

Il y a deux sortes d'heures.

**Un intervalle** revient après une durée fixe : `Schedule::every(Duration::from_secs(15 * 60))`. Il suit une grille fixe, pas le
moment où vous avez démarré l'application. Toutes les 15 minutes veut dire :00, :15, :30 et :45. La grille commence le
1970-01-01 à 00:00 UTC, donc « toutes les 24 heures » veut dire minuit UTC. Un intervalle dure de 60 secondes à 366 jours.

**Une expression cron** nomme les heures : `Schedule::cron("0 7 * * 1-5")`. Lisez ses cinq champs de gauche à droite :

```text
┌───────── minute              0-59
│ ┌─────── heure               0-23
│ │ ┌───── jour du mois        1-31
│ │ │ ┌─── mois                1-12
│ │ │ │ ┌─ jour de la semaine  0-6, 0 est dimanche (7 aussi)
0 7 * * 1-5
```

`*` veut dire « chaque ». `1-5` est une plage, `1,15` est une liste, et `*/10` veut dire « tous les dix ».

| Expression | Quand |
|---|---|
| `0 3 * * *` | Chaque jour à 03:00 |
| `*/10 * * * *` | Toutes les 10 minutes |
| `0 7 * * 1-5` | Du lundi au vendredi à 07:00 |
| `30 9 1 * *` | Le premier jour de chaque mois à 09:30 |
| `0 0 1 1 *` | Le 1er janvier à minuit |
| `0 3 31 * *` | Le 31 à 03:00. Les mois sans 31 sont sautés |

**Un piège :** si vous donnez un jour du mois et aussi un jour de la semaine, la planification s'exécute quand **l'un des deux**
convient. `0 3 1 * 1` s'exécute le 1er et tous les lundis.

**Dans l'admin**, vous prenez un choix parmi cinq et remplissez le reste. La page écrit l'expression pour vous :

| Choix | Vous remplissez |
|---|---|
| Every so often (à intervalle régulier) | Un nombre, et des minutes, heures ou jours |
| Every day (chaque jour) | Heure, fuseau horaire |
| Every week (chaque semaine) | Jour, heure, fuseau horaire |
| Every month (chaque mois) | Jour 1 à 31, heure, fuseau horaire |
| Cron expression (expression cron) | Les cinq champs, fuseau horaire |

Le bouton **Preview** montre les cinq prochaines exécutions avant l'enregistrement. Servez-vous-en. C'est moins cher que
d'attendre jusqu'à 3 heures du matin.

---

## Fuseaux horaires et changements d'heure

Une expression cron est lue en UTC si vous ne nommez pas de fuseau : `.zone("Europe/Berlin")`. Utilisez des noms comme
`Europe/Berlin` ou `America/New_York`. L'admin montre chaque heure dans le fuseau de la planification, avec UTC à côté. Un
intervalle n'a pas de fuseau, car 15 minutes font 15 minutes partout.

Beaucoup de lieux changent l'heure deux fois par an. Une nuit, une heure manque. Une autre nuit, une heure existe deux fois.
Voici ce que fait votre planification, avec Berlin en 2026 comme exemple :

| Planification | L'heure qui manque (29 mars, de 02:00 à 03:00) | L'heure double (25 octobre, de 02:00 à 03:00) |
|---|---|---|
| Nomme ses heures : `30 2 * * *` | S'exécute à 03:00, la prochaine minute qui existe | S'exécute une fois, la première |
| `*` comme heure : `*/30 * * * *` | Suit le temps réel : toutes les 30 minutes, sans trou | Suit le temps réel : toutes les 30 minutes |
| Un intervalle | Suit le temps réel | Suit le temps réel |

Une tâche de nuit s'exécute donc une fois chaque nuit, ces deux nuits aussi.

---

## Qui décide de quoi : le code et l'admin

| | Code | Admin |
|---|---|---|
| Quelles tâches peuvent être lancées | oui | non, il choisit dans la liste |
| Ce que fait une tâche | oui | non |
| Heure, fuseau, nom, payload d'un seed | la première version | oui |
| Allumée ou éteinte | non, un seed commence allumé | oui |
| Planifications absentes du code | avec `Schedules::create` | oui |
| La clé | oui, pour un seed | seulement à la création, ensuite elle est fixe |

Un seed suit le code : modifiez-le, déployez, et sa ligne change aussi. Cela s'arrête quand quelqu'un modifie la planification
dans l'admin. À partir de là, l'admin gagne, et la page montre **Differs from code**. **Reset to code** rétablit la version du
code. Allumer ou éteindre n'est pas une modification : le prochain déploiement ne touche donc pas à l'interrupteur.

**Pour renommer une clé**, gardez l'ancienne à côté. Sinon vous aurez une deuxième planification :

```rust
let renamed = Schedules::new()
    .task::<SendDigest>()
    .seed("weekly-digest", Schedule::cron("0 7 * * 1"), &digest)
    .renamed_from("digest");
```

**Pour retirer un seed**, supprimez-le du code, déployez, puis supprimez la planification dans l'admin. Retirer seulement le code
ne l'arrête pas : la ligne reste et s'exécute encore. Tant que le code déclare une planification, l'admin refuse de la
supprimer, car le prochain démarrage la ramènerait.

---

## Les pages de l'admin

[![La liste des planifications : nom, état, fréquence, prochaine et dernière exécution](../img/schedules-list.png)](../img/schedules-list.png)

La liste montre chaque planification avec un état :

| État | Ce qu'il veut dire | Que faire |
|---|---|---|
| **On** (allumée) | Elle s'exécute comme prévu | Rien |
| **Off** (éteinte) | Quelqu'un l'a éteinte | Rallumez-la quand vous en avez besoin |
| **Late** (en retard) | Son heure est passée depuis plus de 5 minutes et rien ne l'a lancée | Vérifiez que les workers tournent |
| **Failed** (échouée) | Sa dernière tâche a échoué pour de bon, ou son payload ou son heure est illisible | Ouvrez-la et lisez l'erreur |
| **Task missing** (tâche absente) | Le code n'a pas sa tâche sur la liste | Ajoutez la tâche avec `task`, ou supprimez la planification |

Ouvrez une planification pour voir la raison de son état, ses cinq prochaines exécutions, sa dernière tâche, son payload et son
historique.

[![Une planification : son état, les cinq prochaines exécutions, la tâche avec son payload, et l'historique](../img/schedules-detail.png)](../img/schedules-detail.png)

---

## Quand a-t-elle tourné ?

Les dernières exécutions d'une planification ne sont décrites qu'en anglais pour
l'instant : [When did it run?](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md#when-did-it-run)

---

## Lancer maintenant

**Run now** lance la tâche une fois, tout de suite. Cela marche aussi quand la planification est éteinte. La prochaine exécution
prévue ne bouge pas.

Un double clic lance une seule tâche. La page retient combien de tâches elle a vues, et le deuxième clic est refusé avec « This
schedule started since you looked » (elle a démarré depuis votre dernier regard).

La nouvelle tâche attend dans la file comme les autres. Si aucun worker ne tourne, elle attend.

---

## Exécutions manquées

Vos serveurs étaient arrêtés un moment. Que deviennent les exécutions de cette période ?

- **En retard de moins d'une période :** la tâche démarre quand même, dès qu'un worker revient. Une tâche quotidienne de 03:00
  démarre à 03:40 si le serveur a manqué 40 minutes.
- **En retard de plus d'une période :** l'ancienne exécution est sautée. Après trois jours d'arrêt, le rapport d'hier n'aide
  personne. La prochaine a lieu à son heure normale.
- **Avec `catch_up(true)` :** elle démarre **une fois** dès que possible, puis continue normalement. Elle ne lance jamais une
  tâche par exécution manquée. Dans l'admin, c'est **Run once when late**.

**Encore deux choses :**

- Une planification n'attend pas la fin de sa dernière tâche. Si une tâche dure 20 minutes et démarre toutes les 15, deux
  tournent en même temps.
- Chaque période *lance* une tâche. La file peut l'exécuter encore après une erreur ou un crash, comme toute
  [tâche](jobs.md#nouvelles-tentatives-et-backoff). Écrivez vos tâches pour qu'une deuxième exécution ne fasse aucun mal.

---

## Droits

Un superutilisateur peut tout faire. Les autres personnes ont besoin de ces droits, que vous donnez par un rôle. Avant le point
se trouve la table :

| Droit | Ce qu'il permet |
|---|---|
| `sched_schedule.view` | Voir la liste et chaque planification. Nécessaire pour toutes les pages |
| `sched_schedule.view_payload` | Voir le payload, et le texte d'une erreur (il peut citer le payload) |
| `sched_schedule.change` | Changer le nom et l'heure, allumer et éteindre |
| `sched_schedule.edit_task` | Changer la tâche et son payload |
| `sched_schedule.run` | Lancer maintenant |
| `sched_schedule.delete` | Supprimer une planification que le code ne déclare pas |
| `sched_schedule.add` **et** `edit_task` | Ajouter une planification |
| `change` **et** `edit_task` | Revenir à la version du code |

`edit_task` est séparé exprès. Une personne qui peut déplacer un rapport de 7:00 à 8:00 ne devrait pas aussi décider qui le
reçoit.

Avec la feature `admin-staff`, vous créez un rôle ainsi :

```bash
cargo run -- create-admin-role operators --perm auth.access_admin \
  --perm sched_schedule.view --perm sched_schedule.run
cargo run -- create-admin alice --role operators
```

Un utilisateur sans `view` ne voit pas du tout les pages. Dans un admin en lecture seule, personne ne peut rien changer ni lancer
ici.

**Le payload est gardé en clair.** N'y mettez ni mot de passe ni clé secrète. Une
[tâche scellée](jobs.md#la-file-persistante-production) (avec un payload chiffré) ne peut pas être une task : votre application
ne compile pas.

---

## Le journal d'audit

Chaque action écrit une ligne dans la [piste d'audit](admin.md#piste-daudit), dans la même transaction que la modification. Il n'y
a donc pas de modification sans ligne, ni de ligne sans modification.

| Action | Ligne |
|---|---|
| Ajouter, supprimer | `create`, `delete`, avec les valeurs |
| Modifier, allumer ou éteindre | `update`, avec ce qui a changé |
| Revenir à la version du code | une action nommée `reset_to_code` |
| Lancer maintenant | une action nommée `run_now`, avec l'id de la tâche |

Le payload est caché dans le journal. Les seeds n'écrivent pas de ligne, car aucune personne n'a agi. La page de la planification
montre ses 10 dernières lignes aux personnes qui peuvent lire le journal d'audit.

Les lignes écrites par les *tâches* ont aussi une origine : `schedule:morning-digest` quand l'horloge a lancé la tâche, et la
personne quand quelqu'un a appuyé sur **Run now**.

---

## Serveurs web et workers

Il n'y a pas de processus en plus à lancer. `runserver` démarre les workers, et l'un d'eux porte l'horloge : une petite tâche en
attente qui lance ce qui est dû, puis met l'horloge suivante dans la file. La base de données veille à ce qu'une seule horloge
compte. Dix serveurs lancent donc chaque exécution une seule fois.

Vous pouvez aussi donner ce travail à un processus à part :

```bash
cargo run -- run-workers    # tâches et planifications, sans pages web
```

Voir [`run-workers`](jobs.md#run-workers-le-même-binaire-sans-http). Mettez tous les serveurs à jour à peu de temps d'écart. Si un
ancien serveur ne connaît pas encore une nouvelle tâche, cette exécution est perdue et la page montre **Task missing** jusqu'à la
suivante.

---

## Plusieurs tenants

Avec la [tenancy](tenancy.md), chaque tenant a ses propres planifications, sa propre horloge et ses propres pages dans son propre
admin. Rien n'est partagé, et rien n'est écrit dans le registry. Prenez `install_tenant` et activez la feature `tenancy` :

```rust
let jobs = TenantJobs::new();
jobs.register::<SendDigest>().await;
jobs.register::<CleanUp>().await;
schedules().install_tenant(&jobs).await?;

Cli::new().tenancy().tenant_jobs(jobs).run().await
```

Chaque tenant reçoit les seeds, même un tenant créé le mois prochain. Les droits viennent des
[rôles propres au tenant](auth-backends.md#permissions--require_perm).

**Mille tenants à 03:00**, ce sont mille tâches à 03:00. Étalez-les :

```rust
let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
```

Chaque tenant a maintenant son propre moment fixe entre 03:00 et 04:00. C'est le même chaque nuit.

Un tenant calme est consulté moins souvent. Une modification faite sur un autre serveur peut mettre jusqu'à 5 minutes à compter.
Voir [comment les workers trouvent les tenants](jobs.md#comment-les-workers-trouvent-les-tenants).

---

## Modifier des planifications depuis votre code

Les pages de l'admin utilisent des fonctions que vous pouvez appeler aussi. `Home` dit de quelle base de données vous parlez. Dans
un handler, prenez la file dans `Extension<Arc<DatabaseJobQueue>>` :

```rust
async fn pause_all(queue: Arc<DatabaseJobQueue>) -> Result<(), rustango_schedules::Error> {
    let home = Home::from(queue);
    let rows = ScheduleRow::objects().fetch(home.pool()).await?;
    for row in rows {
        let id = *row.id.get().expect("a stored row has an id");
        schedules()
            .set_enabled(&home, id, false, Utc::now())
            .await?;
    }
    Ok(())
}
```

Il y a `create`, `update`, `set_enabled`, `reset`, `delete` et `run_now`. Chacune écrit sa ligne d'audit. Elles ne vérifient pas
les droits : c'est à votre handler de le faire. N'écrivez pas vous-même dans la table, car l'horloge ne le verrait pas.

---

## Options

**Sur une planification :**

| Appel | Par défaut | Ce qu'il fait |
|---|---|---|
| `Schedule::every(duration)` | | Un intervalle, de 60 secondes à 366 jours, en secondes entières |
| `Schedule::cron(text)` | | Une expression cron à cinq champs |
| `.zone(name)` | `UTC` | Le fuseau horaire d'une expression cron |
| `.catch_up(true)` | `false` | Lancer une fois quand elle a plus d'une période de retard |
| `.spread(duration)` | rien | Chaque tenant démarre à son propre moment dans cette durée, 366 jours au plus. Sans effet sans tenants |

**Sur `Schedules` :**

| Appel | Ce qu'il fait |
|---|---|
| `.task::<T>()` | Une planification peut lancer la tâche `T` |
| `.seed(key, schedule, &payload)` | Déclarer une planification |
| `.renamed_from(old_key)` | Le dernier seed avait cette clé avant |
| `.install(&queue)` | Les utiliser sur la base unique de l'application |
| `.install_tenant(&jobs)` | Les utiliser pour chaque tenant. À appeler avant le démarrage des workers |

Une clé a de 1 à 100 caractères : `a-z`, `0-9`, `.`, `_` et `-`.

---

## Les erreurs et que faire

**Au démarrage de l'application, ou depuis votre code** (`rustango_schedules::Error`) :

| Erreur | Pourquoi | Que faire |
|---|---|---|
| `NoDatabase` | La file est celle en mémoire | Prenez `DatabaseJobQueue` |
| `Schedule(…)` | L'heure est fausse | Voir le tableau suivant |
| `UnknownTask` | La tâche n'est pas sur la liste | Ajoutez `.task::<YourJob>()` |
| `Payload` | Le JSON ne correspond pas au struct de la tâche | Corrigez le champ nommé dans le message |
| `Key` | La clé a d'autres caractères, ou est trop longue | Utilisez `a-z`, `0-9`, `.`, `_`, `-`, 100 au plus |
| `Taken` | Une autre planification a cette clé | Choisissez une autre clé |
| `NotFound` | La planification a été supprimée | Revenez à la liste |
| `Seeded` | Le code la déclare, elle ne peut donc pas être supprimée | Éteignez-la, ou retirez d'abord le seed |
| `NotSeeded` | « Reset to code », mais le code n'a pas ce seed | Modifiez la planification à la main |
| `AlreadyStarted` | Un autre départ est passé avant : un double clic, ou l'horloge | Regardez la page à nouveau, puis décidez |
| `Refused` | La file ne connaît pas la tâche | Ajoutez `queue.register::<YourJob>()` |
| `Setup` | Une faute dans les déclarations, comme deux seeds avec une clé ; ou les planifications ne sont pas installées dans cette base | Lisez le message : il nomme le seed ou l'étape qui manque |
| `Store` | La base de données a refusé. Souvent, les tables manquent | Lancez `schedules sync`, puis `dbmigrate apply` |

**Une heure fausse** (`ScheduleError`) :

| Erreur | Pourquoi | Que faire |
|---|---|---|
| `Interval` | Moins de 60 secondes ou plus de 366 jours | Choisissez une durée entre les deux |
| `Fraction` | Une partie de seconde, comme 90,5 secondes | Prenez des secondes entières |
| `Spread` | Plus de 366 jours, ou une partie de seconde | Prenez un nombre entier plus petit |
| `Cron` | L'expression est illisible | Vérifiez qu'elle a cinq champs ; le message dit le problème |
| `Zone` | Ce fuseau horaire n'existe pas | Prenez un nom comme `Europe/Berlin` |
| `Never` | La date n'existe pas, comme `0 0 30 2 *` (30 février) | Choisissez une vraie date |

**Sur les pages :**

| Vous voyez | Pourquoi | Que faire |
|---|---|---|
| « You need the permission … » (403) | Votre rôle n'a pas ce droit | Demandez à un admin le droit nommé |
| « This server runs no schedules for this database » (503) | L'application n'a jamais appelé `install`, ou `install_tenant` avec des tenants | Faites l'étape 4 de [La mise en place](#la-mise-en-place) |
| « The database refused this » (500) | Souvent, les tables manquent | Lisez le log ; lancez `schedules sync`, puis `dbmigrate apply` |
| « The stored payload does not fit … » | Le struct de la tâche a changé après l'enregistrement de la planification | Modifiez le payload, ou donnez au nouveau champ une valeur par défaut avec `#[serde(default)]` |
| Un cadre jaune, « 1 schedule is late » | Rien n'a lancé ce qui était dû | Démarrez les workers : `runserver` ou `run-workers` |

## Voir aussi

- [Tâches d'arrière-plan](jobs.md) : comment une tâche s'exécute, recommence et échoue
- [L'admin](admin.md) : connexions, personnel et journal d'audit
- [Crates complémentaires recommandées](addon-crates.md)
