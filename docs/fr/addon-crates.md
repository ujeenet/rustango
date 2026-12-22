# Crates complémentaires recommandées

Rustango contient déjà beaucoup de choses. Certaines sont mieux dans une crate à part : toutes les applis n'en ont pas
besoin, et un correctif peut sortir le jour même. Une **crate** est un paquet Rust. Vous ajoutez une ligne à `Cargo.toml`,
et Cargo la récupère sur [crates.io](https://crates.io), la boutique publique des paquets Rust (tout est gratuit, donc une
très bonne boutique).

Voyez rustango comme une cuisine. Le four et le frigo sont intégrés. Un gaufrier est un complément : parfait si vous faites
des gaufres, encombrant sinon.

## La liste

| Crate | Ce qu'elle apporte | Version | Fonctionne avec rustango |
|---|---|---|---|
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | « Se connecter avec *Votre App* » : d'autres applis utilisent les comptes de la vôtre | 0.1 | 0.97 |
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Des tâches à heures fixes, gardées dans la base de données, avec des pages d'admin pour les voir et les modifier | 0.1 | 0.98 |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Modèles dynamiques : interroger, écrire et servir des tables que votre code ne connaît pas à la compilation | 0.1 | 0.99 |
| [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry) | Traces, métriques et logs, envoyés à un collecteur OpenTelemetry | 0.1, pas encore publiée | 0.98 |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | Un éditeur de pages pour sites de contenu : arbre de pages, aperçu en direct, API headless | 0.5 | 0.69 |

**Regardez d'abord la dernière colonne.** Un complément doit être fait pour la version de rustango de votre appli. Si les
versions diffèrent, Cargo télécharge les deux copies de rustango, et vos modèles ne vont pas avec celle du complément : la
compilation s'arrête sur des erreurs de types.

## rustango-oidc-provider

**Utilisez-la quand** vous avez une appli avec des utilisateurs et voulez que d'autres applis partagent ces comptes, par
exemple un tableau de bord, une appli mobile ou un outil comme Grafana. Votre appli devient l'endroit où l'on se connecte,
comme le bouton « Se connecter avec Google », mais à votre nom.

Elle parle OpenID Connect (OIDC), le standard habituel, donc les autres applis n'ont besoin de rien de spécial. Chaque
tenant a ses propres réglages de connexion, sa propre liste d'applis et ses propres clés.

```toml
[dependencies]
rustango-oidc-provider = { version = "0.1", features = ["postgres"] }
```

Choisissez la même base de données que votre appli : `postgres`, `mysql` ou `sqlite`. Suivez ensuite le
[guide pas à pas](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md) de la crate (en anglais).

**Vous voulez l'autre sens**, que vos utilisateurs se connectent *avec* Google ou Microsoft ? Aucun complément n'est
nécessaire : voir [Authentification unique](sso.md).

## rustango-schedules

**Utilisez-le quand** une tâche doit revenir sans cesse : un rapport chaque matin, un nettoyage toutes les 15 minutes.
Votre code dit quelles tâches peuvent être lancées. Les heures se changent dans l'admin, sans nouvelle version. Chaque
exécution démarre une seule fois, même avec dix serveurs.

```toml
[dependencies]
rustango-schedules = { version = "0.1", features = ["postgres", "admin-staff"] }
```

Suivez le guide : [Planifications](schedules.md). **Une tâche à lancer une seule fois**, maintenant ou demain ? Aucun
complément nécessaire : voir [Tâches d'arrière-plan](jobs.md).

## rustango-dynmodels

**Utilisez-la quand** vos clients créent leurs propres tables ou champs (« objets personnalisés »), ou quand votre appli
doit travailler avec la table d'un autre programme. Elle lit les colonnes dans la base de données pendant que l'appli
tourne. Ensuite vous filtrez, écrivez et servez la table en JSON, sans struct et sans SQL.

```toml
[dependencies]
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

Suivez le guide : [Modèles à l'exécution](runtime-models.md). **Vous connaissez les colonnes en écrivant le code ?** Aucun
complément nécessaire : écrivez un [modèle](models.md) normal.

## rustango-telemetry

**Utilisez-la quand** vous voulez voir où passe le temps d'une requête lente, ou suivre une requête à travers plusieurs
services. Elle envoie un enregistrement par requête, avec vos propres étapes dedans, et compte les requêtes et leur durée.
Elle marche avec tout service de supervision qui parle OpenTelemetry, le langage commun pour cela.

```toml
[dependencies]
rustango-telemetry = "0.1"
```

Suivez le guide : [Telemetry](https://rustango.com/docs/guides/telemetry) (en anglais). **Vous voulez seulement lire ce qui s'est passé ?** Aucun complément
nécessaire : voir [Logging](logging.md).

## rustango-cms

**Utilisez-la quand** ce sont des rédacteurs, et non des développeurs, qui écrivent les pages. Elle ajoute un arbre de
pages, des blocs typés, un aperçu en direct et une API pour des frontends séparés. Voir
[cms.rustango.com](https://cms.rustango.com).

La version publiée demande rustango 0.69 : commencez un site de contenu avec cette version, ou attendez la prochaine version
du CMS.

## Avant d'ajouter une crate

1. Regardez avec quelle version de rustango elle fonctionne.
2. Lisez son changelog et ses issues ouvertes.
3. Lancez [`cargo audit`](https://crates.io/crates/cargo-audit). Il signale les problèmes de sécurité connus dans vos
   dépendances.

Toute crate faite pour [axum](https://docs.rs/axum) ou [tower](https://docs.rs/tower) convient aussi, car une appli rustango
est une appli axum.

Vous avez créé un complément ? Ouvrez une issue sur [GitHub](https://github.com/ujeenet/rustango/issues) et nous
l'étudierons pour cette liste.
