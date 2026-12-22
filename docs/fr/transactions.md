# Transactions

Un bloc `atomic` exécute un groupe d'instructions comme une seule unité : soit
toutes sont validées, soit aucune. Il fonctionne sur PostgreSQL, MySQL (et
MariaDB) et SQLite. Là où les backends diffèrent, cette page le dit.

Pour un simple handle de transaction (`transaction_pool`) et les verrous de
ligne, voir le [guide de l'ORM](orm.md).

> **Un terme vous est inconnu ?** *Transaction*, *rollback* — voir le
> [glossaire](glossary.md).

## Table des matières

- [Un premier bloc](#un-premier-bloc)
- [Votre propre erreur](#votre-propre-erreur)
- [Ce qui s'exécute dans le bloc](#ce-qui-sexécute-dans-le-bloc)
- [Blocs imbriqués](#blocs-imbriqués)
- [Après le commit](#après-le-commit)
- [Quand une instruction échoue](#quand-une-instruction-échoue)
- [Recommencer après un conflit](#recommencer-après-un-conflit)
- [SQLite prend le verrou d'écriture au BEGIN](#sqlite-prend-le-verrou-décriture-au-begin)
- [Niveaux d'isolation et paramètres](#niveaux-disolation-et-paramètres)
- [Ce code est-il dans un bloc ?](#ce-code-est-il-dans-un-bloc-)
- [Get or create dans une transaction](#get-or-create-dans-une-transaction)
- [Les formes `_on`](#les-formes-_on)
- [DDL dans un bloc](#ddl-dans-un-bloc)
- [Itérer dans un bloc](#itérer-dans-un-bloc)
- [Annulation](#annulation)
- [Une transaction par requête](#une-transaction-par-requête)
- [Erreurs](#erreurs)

## Un premier bloc

Les exemples utilisent ce modèle et un `pool: &Pool` :

```rust
use rustango::sql::Auto;
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "accounts")]
pub struct Account {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique, max_length = 64)]
    pub email: String,
    pub balance: i64,
}
```

`rustango::sql::atomic(&pool, closure)` ouvre une transaction, exécute la
closure et valide quand elle renvoie `Ok`. Un `Err` annule tout.

```rust
use rustango::sql::{atomic, ExecError, Pool};

async fn transfer(pool: &Pool, from: i64, to: i64, amount: i64) -> Result<(), ExecError> {
    let p = pool.clone(); // the closure must own what it uses
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let mut a = Account::find_or_fail(from, &p).await?;
            let mut b = Account::find_or_fail(to, &p).await?;
            a.balance -= amount;
            b.balance += amount;
            a.save(&p).await?;
            b.save(&p).await?;
            Ok(()) // Ok commits; an Err (or a failed `?`) rolls both saves back
        })
    })
    .await
}
```

La closure reçoit son propre clone du pool, pas un emprunt : le future du bloc
ne doit pas emprunter l'appelant. Un `Pool` se clone à peu de frais. La macro
`rustango::atomic!(&pool, |tx| { … })` écrit le `Box::pin` pour vous.

## Votre propre erreur

Un bloc peut finir avec n'importe quelle erreur à vous. Parfois la base va bien,
mais vos règles disent « non » : la boutique n'a plus rien à vendre. Renvoyez
votre propre erreur ; le bloc est annulé et vous rend cette même erreur.

Votre type a besoin d'une chose : pouvoir contenir une erreur de base de données
(`From<ExecError>`), car la base peut échouer aussi.

```rust
use rustango::sql::{atomic, ExecError, Pool};

#[derive(Debug)]
enum PayError {
    NotEnoughMoney,
    Db(ExecError),
}

impl From<ExecError> for PayError {
    fn from(e: ExecError) -> Self {
        Self::Db(e)
    }
}

async fn withdraw(pool: &Pool, id: i64, amount: i64) -> Result<(), PayError> {
    let p = pool.clone();
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let mut acc = Account::find_or_fail(id, &p).await?; // ExecError becomes PayError
            acc.balance -= amount;
            acc.save(&p).await?;
            if acc.balance < 0 {
                return Err(PayError::NotEnoughMoney); // undoes the save
            }
            Ok(())
        })
    })
    .await
}
```

`Box<dyn std::error::Error + Send + Sync>` convient aussi, tout comme un simple
`ExecError`.

**« type annotations needed ».** Le compilateur doit savoir avec quelle erreur
le bloc finit. Il le sait quand vous renvoyez le résultat du bloc, comme
ci-dessus. Avec `Ok(())` à l'intérieur et `.await?` à l'extérieur, il ne peut
pas deviner. Nommez l'erreur dans la dernière ligne du bloc :

```rust
let p = pool.clone();
atomic(pool, move |_tx| {
    Box::pin(async move {
        account("a@example.com", 0).insert(&p).await?;
        Ok::<_, ExecError>(()) // the block ends with an ExecError
    })
})
.await?;
```

## Ce qui s'exécute dans le bloc

Dans la closure, chaque appel de l'ORM qui reçoit le même pool (ou un clone)
s'exécute sur la transaction du bloc :

- lectures : `fetch`, `find`, `count`, `get_or_create`, …
- écritures : `insert`, `save`, `delete`, écritures en masse, mises à jour de queryset
- SQL brut : `raw_query_pool`, `raw_execute_pool`
- DDL (voir [DDL dans un bloc](#ddl-dans-un-bloc))
- écritures du framework : lignes d'audit, fixtures, écritures des ViewSet et
  de l'admin, médias, inscription et invitations SSO

Elles voient les lignes non validées du bloc, et son rollback les annule. Sur
SQLite, et sur MySQL à son niveau par défaut (repeatable read), toutes les
lectures du bloc voient un seul instantané.

Ceux-ci s'exécutent **hors** du bloc, sur leur propre connexion :
`pool.acquire()`, la prise de jobs, une tâche lancée avec `tokio::spawn`, et
un pool connecté à part (même vers la même base). Ils ne voient pas les
écritures du bloc et peuvent attendre des verrous qu'il détient.

`transaction_pool` et `write_transaction` sur le pool du bloc renvoient
`ExecError::InAtomic` : une seconde transaction ne verrait pas les lignes du
bloc et, sur un pool à une connexion, attendrait sans fin. Utilisez un `atomic`
imbriqué, ou `own_transaction(&pool)` pour un travail qui doit committer seul,
quoi que fasse le bloc. Il prend une seconde connexion.

Un `DatabaseCache` sur le pool du bloc lit dans le bloc et met ses écritures
en file jusqu'à la fin du bloc ; il y refuse `incr`, `add` et le DDL. Un
changement du registre de tenancy dans un bloc sur le pool du registre est
refusé.

L'argument de la closure est un `AtomicTx`. `tx.lock().await?` donne un
`TxGuard` qui se déréférence en `PoolTx`, pour les helpers `_tx` et les formes
`_on` : `acc.insert_tx(&mut *guard)`. Exécutez une instruction à la fois : tant
qu'un guard est tenu, ou quand deux instructions tournent en même temps
(`join!`), les appels sur le pool renvoient `ExecError::NestedAtomic`. Relâchez
le guard avant le prochain appel avec `&pool`.

**Coût.** Une lecture ou une instruction brute coûte un aller-retour. Une
écriture de l'ORM en coûte trois, car elle s'exécute dans son propre savepoint
(ainsi une écriture ratée laisse le bloc utilisable). Pour beaucoup de lignes,
écrivez via le guard (`insert_tx`) ou une écriture en masse.

## Blocs imbriqués

`atomic` sur le même pool dans un bloc ouvre un savepoint. Son `Err` n'annule
que ses propres écritures. Un `Err` du bloc externe annule tout, travail
imbriqué compris.

```rust
let p = pool.clone();
atomic(pool, move |_tx| {
    Box::pin(async move {
        account("a@example.com", 0).insert(&p).await?;
        let q = p.clone();
        let inner = atomic(&p, move |_sp| {
            Box::pin(async move {
                account("b@example.com", 0).insert(&q).await?;
                // Stands in for any failure inside the nested block.
                Err::<(), _>(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
            })
        })
        .await;
        assert!(inner.is_err_and(|e| e.is_not_found())); // b@ is rolled back, a@ is kept
        Ok::<_, ExecError>(())
    })
})
.await?;
```

(`account(email, balance)` construit un `Account` avec `id: Auto::Unset`.)

L'imbrication se fait par objet pool : transmettez le pool de la requête plutôt
que de vous reconnecter. Un bloc imbriqué abandonné ou qui panique est annulé.
Si une instruction de savepoint échoue elle-même, tout le bloc est annulé avec
`ExecError::AtomicAborted`. PostgreSQL ralentit au-delà de 64 savepoints dans
une transaction, et chaque écriture de l'ORM en est un : gardez courts les
blocs qui écrivent beaucoup.

## Après le commit

`rustango::sql::on_commit(callback)` met en file un callback qui s'exécute
après la validation du bloc le plus externe. Il ne s'exécute jamais en cas de
rollback, et un bloc imbriqué annulé abandonne ses callbacks. Les callbacks
s'exécutent dans l'ordre où ils ont été mis en file.

```rust
use rustango::sql::on_commit;

let p = pool.clone();
atomic(pool, move |_tx| {
    Box::pin(async move {
        let mut acc = account("new@example.com", 0);
        acc.insert(&p).await?;
        on_commit(move || {
            tokio::spawn(async move { /* send the welcome email */ });
        });
        Ok::<_, ExecError>(())
    })
})
.await?;
```

Le callback est synchrone : lancez le travail asynchrone depuis lui. Un
callback qui panique est journalisé et les autres s'exécutent quand même.
`on_commit` hors d'un bloc panique. Les callbacks s'exécutent sur la tâche du
commit, avec les task-locals du framework (source d'audit, fuseau horaire,
signaux coupés) qu'ils avaient à la mise en file.

## Quand une instruction échoue

| Backend | Une lecture ou instruction brute qui échoue | Une écriture de l'ORM qui échoue |
|---|---|---|
| PostgreSQL | Interrompt le bloc : les instructions suivantes et `atomic` renvoient `ExecError::AtomicAborted` | Annulée seule (son savepoint) ; le bloc continue |
| MySQL, MariaDB | Annulée seule ; le bloc continue | Annulée seule ; le bloc continue |
| SQLite | Annulée seule ; le bloc continue | Annulée seule ; le bloc continue |

Une closure qui ignore une erreur et renvoie `Ok` valide le reste du bloc (sur
PostgreSQL, après une lecture interrompue, `atomic` renvoie plutôt
`AtomicAborted`).

Certaines erreurs terminent toute la transaction côté serveur : un deadlock
MySQL (1213), un dépassement d'attente de verrou MySQL (1205) quand le serveur
annule dessus, un rollback automatique de SQLite, une connexion perdue. Chaque
instruction de l'ORM qui suit dans le bloc, et `atomic` lui-même, renvoient
alors `ExecError::AtomicAborted`. MariaDB signale un `nowait()` manqué comme
1205 ; avec la valeur par défaut `innodb_rollback_on_timeout = OFF`, il n'annule
que l'instruction.

**Continuer après une lecture ratée.** Pour tenter une étape qui peut échouer
(un verrou `nowait()`, une sonde sur une table qui n'existe peut-être pas),
placez-la dans un bloc imbriqué. Son échec n'annule alors que ce bloc, sur tous
les backends :

```rust
let p = pool.clone();
atomic(pool, move |_tx| {
    Box::pin(async move {
        let q = p.clone();
        // A failed read in a nested block undoes only that block, even on PG.
        let locked = atomic(&p, move |_sp| {
            Box::pin(async move {
                Account::objects()
                    .filter("email", "a@example.com")
                    .nowait()
                    .fetch(&q)
                    .await
            })
        })
        .await;
        match locked {
            Ok(_rows) => { /* got the lock */ }
            Err(_) => { /* row busy: the outer block goes on */ }
        }
        Ok::<_, ExecError>(())
    })
})
.await?;
```

Du SQL brut qui termine la transaction (`COMMIT`, `ROLLBACK`, ou une
instruction sur laquelle MySQL valide) fait renvoyer au bloc
`ExecError::AtomicEndedEarly`. Les instructions suivantes ont tourné sans
transaction : ne réessayez pas à l'aveugle.

## Recommencer après un conflit

Deux transactions peuvent se gêner. Dans un *interblocage* (deadlock), chacune
attend une ligne que l'autre détient, comme deux personnes dans une porte étroite
qui disent toutes les deux « après vous ». La base arrête alors l'une d'elles
avec une erreur. Votre code n'y est pour rien : relancez le bloc et ça marche.
`atomic_retry` le fait pour vous :

```rust
use rustango::sql::{atomic_retry, raw_execute_pool, RetryOptions};

atomic_retry(&pool, RetryOptions::new(3), |_tx| {
    let p = pool.clone();   // a fresh clone for each run
    Box::pin(async move {
        raw_execute_pool("UPDATE stock SET n = n - 1 WHERE id = 1", vec![], &p).await
    })
})
.await?;
```

- **Ce qui est relancé :** un interblocage, un échec de sérialisation, un délai
  de verrou MySQL, un fichier SQLite occupé, aucune connexion libre.
  `ExecError::is_transient()` répond à la même question dans votre propre code.
  Toute autre erreur revient aussitôt.
- **Votre propre erreur :** montrez à `atomic_retry` où se trouve l'erreur de
  base de données avec le trait `RetryError` (plus bas). Une erreur qui n'en
  contient pas n'est jamais relancée.
- **Combien de fois :** `RetryOptions::new(3)` veut dire trois passages au plus,
  le premier compris (20 est le maximum). Si le dernier perd aussi, vous recevez
  son erreur.
- **La pause :** environ 50 ms, doublée à chaque fois jusqu'à 2 s, avec une part
  de hasard, pour que deux blocs ne se croisent pas encore. Changez-la avec
  `.backoff(first, max)`.
- **Niveau d'isolation :** `.atomic(AtomicOptions::new().isolation(..))`.
- **Effets de bord :** la closure peut s'exécuter plusieurs fois, et la base
  annule les passages perdus. Elle ne peut pas annuler un e-mail : envoyez-le
  depuis `on_commit`, qui se déclenche une fois, pour le passage validé.
- **Dans un bloc ouvert**, sur n'importe quel pool, `atomic_retry` exécute son
  bloc une seule fois. La transaction perdue est celle de l'extérieur, et seul
  le bloc extérieur peut recommencer. Vous recevez l'erreur ; placez
  `atomic_retry` autour du bloc le plus externe.
- **MySQL :** gardez `CREATE TABLE` et tout autre DDL hors du bloc. Le DDL
  valide, donc un second passage répéterait un travail déjà enregistré.

`atomic_retry` ne peut pas regarder seul dans votre erreur. Vous lui montrez où
se trouve l'erreur de base de données. Avec `PayError` de
[Votre propre erreur](#votre-propre-erreur) :

```rust
use rustango::sql::RetryError;

impl RetryError for PayError {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::Db(e) => Some(e),       // a deadlock in here: run again
            Self::NotEnoughMoney => None, // our own "no": return at once
        }
    }
}
```

`ExecError` a déjà le trait, tout comme les erreurs du framework qui en
contiennent une, par exemple `TenancyError` et `MigrateError`.

Le trait a une seconde méthode, `is_transient` : « un autre essai peut-il
gagner ? » Vous l'avez sans rien faire. Elle regarde ce que `exec_error` a
renvoyé ; avec `PayError`, vous n'écrivez donc rien de plus. Écrivez-la vous-même
dans un seul cas : une variante contient une erreur de base de données qui n'est
**pas** un `ExecError`. C'est un `sqlx::Error` nu, ou une erreur du framework
comme `TenancyError`, qui peut en contenir un. Transmettez la question dans les
deux méthodes :

```rust
use rustango::tenancy::TenancyError;

enum SignupError {
    NameTaken,
    Tenant(TenancyError),
}

impl From<ExecError> for SignupError {
    fn from(e: ExecError) -> Self {
        Self::Tenant(e.into())
    }
}

impl RetryError for SignupError {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::Tenant(e) => e.exec_error(),
            Self::NameTaken => None,
        }
    }

    fn is_transient(&self) -> bool {
        match self {
            Self::Tenant(e) => e.is_transient(),
            Self::NameTaken => false,
        }
    }
}
```

`Box<dyn std::error::Error + Send + Sync>` n'a pas le trait. Une boîte peut
cacher l'erreur de base de données ; un interblocage ne serait alors pas relancé
et personne ne vous le dirait. Avec `atomic_retry`, prenez un enum comme
ci-dessus ; avec le simple `atomic`, la boîte convient.

## SQLite prend le verrou d'écriture au BEGIN

Sur SQLite, le bloc le plus externe commence par `BEGIN IMMEDIATE`. Un bloc qui
lit puis écrit n'échoue pas avec `SQLITE_BUSY` à sa première écriture ; c'est un
second écrivain qui attend à son propre `BEGIN`. Les autres connexions qui
écrivent attendent `busy_timeout` (5 secondes par défaut) puis échouent avec
`SQLITE_BUSY` ; sur une base en mémoire, elles attendent sans délai maximal.
Gardez les blocs SQLite courts.

`AtomicOptions::deferred()` commence par un simple `BEGIN` : un bloc qui ne fait
que lire ne prend pas de verrou d'écriture, et sa première écriture après une
lecture échoue tout de suite avec `SQLITE_BUSY` si une autre connexion a écrit
entre-temps. Sans effet sur PostgreSQL et MySQL, dont le `BEGIN` ne verrouille
jamais.

## Niveaux d'isolation et paramètres

`atomic_with(&pool, options, closure)` ouvre le bloc le plus externe avec un
niveau d'isolation, des paramètres PostgreSQL, ou les deux :

```rust
use rustango::sql::{atomic_with, raw_query_pool, AtomicOptions, Isolation, TxSetting};

let opts = AtomicOptions::new()
    .isolation(Isolation::RepeatableRead)
    .setting(TxSetting::new("app.account_id", "42")?); // PostgreSQL only
let p = pool.clone();
let seen: Vec<(Option<String>,)> = atomic_with(pool, opts, move |_tx| {
    Box::pin(async move {
        raw_query_pool("SELECT current_setting('app.account_id', true)", vec![], &p).await
    })
})
.await?;
```

- **Niveaux :** `Isolation::ReadCommitted`, `RepeatableRead`, `Serializable`.
  PostgreSQL commence par `BEGIN ISOLATION LEVEL …`. MySQL fixe le niveau pour
  cette transaction seulement ; le bloc suivant sur la connexion revient à la
  valeur par défaut du serveur. SQLite accepte tout niveau : il est toujours
  sérialisable. Sans niveau, le bloc utilise la valeur par défaut du serveur
  (PostgreSQL : read committed ; MySQL : repeatable read).
- **Les paramètres** (`TxSetting`) sont propres à PostgreSQL, par exemple
  `app.account_id` pour les politiques de sécurité de ligne. Tous sont fixés en
  une seule instruction après `BEGIN`, avec `set_config(name, value, true)`, et
  disparaissent à la fin du bloc. Un même nom donné deux fois garde la dernière
  valeur. La valeur
  est liée. Le nom doit contenir un point (`prefix.name`), chaque partie étant un
  identifiant simple ; `search_path` ou `role` renvoient donc
  `ExecError::InvalidTxSetting`. Sur MySQL et SQLite, les paramètres renvoient
  `ExecError::Sql(SqlError::FeatureNotSupportedInDialect)` avant que le bloc ne
  commence.
- **Les blocs imbriqués** ne peuvent pas les changer : `atomic_with` avec des
  options dans un bloc sur le même pool renvoie `ExecError::InAtomic`.

## Ce code est-il dans un bloc ?

`rustango::sql::in_atomic(&pool)` vaut `true` tant que la tâche courante est
dans un bloc sur `pool` (ou un clone), si bien que les appels de l'ORM qui
reçoivent `pool` s'exécutent sur sa transaction. Il vaut `false` hors d'un bloc
et pour tout autre pool. Il reste `true` dans un bloc qui a échoué ou s'est
terminé tôt. Une requête d'écriture sous `atomic_requests` compte comme un
bloc ; une tâche lancée avec `tokio::spawn` et le travail `outside_atomic` non.

## Get or create dans une transaction

`get_or_create_tx` et `update_or_create_tx` prennent un `PoolTx` ouvert. Dans un
bloc, verrouillez le guard et passez-le :

```rust
use rustango::sql::get_or_create_tx;

let email = "a@example.com".to_owned();
let (acc, created) = atomic(pool, move |tx| {
    Box::pin(async move {
        let mut g = tx.lock().await?;
        let filter = Account::objects().filter("email", email.clone());
        get_or_create_tx(
            filter,
            move |t| {
                Box::pin(async move {
                    let mut acc = Account { id: Auto::Unset, email, balance: 0 };
                    acc.insert_tx(t).await?;
                    Ok(acc)
                })
            },
            &mut *g,
        )
        .await
    })
})
.await?;
```

```rust
use rustango::sql::update_or_create_tx;

let (acc, created) = atomic(pool, move |tx| {
    Box::pin(async move {
        let mut g = tx.lock().await?;
        update_or_create_tx(
            Account::objects().filter("email", "b@example.com"),
            |t, mut acc: Account| {
                Box::pin(async move {
                    acc.balance += 10;
                    acc.save_tx(t).await?;
                    Ok(acc)
                })
            },
            |t| {
                Box::pin(async move {
                    let mut acc = Account {
                        id: Auto::Unset,
                        email: "b@example.com".into(),
                        balance: 10,
                    };
                    acc.insert_tx(t).await?;
                    Ok(acc)
                })
            },
            &mut *g,
        )
        .await
    })
})
.await?;
```

**Courses.** La closure de création s'exécute dans un savepoint. Quand deux
transactions créent la même ligne en même temps, l'insert du perdant heurte la
contrainte d'unicité : son savepoint est annulé et il lit la ligne du gagnant
(`created == false` ; `update_or_create_tx` la met alors à jour). La
transaction reste utilisable. Il faut une contrainte `UNIQUE` sur les colonnes
filtrées. Un `get_or_create_tx` dans la closure de création d'un autre (une
ligne parente, puis l'enfant) fonctionne de la même façon.

| Backend et niveau | Le perdant reçoit |
|---|---|
| PostgreSQL read committed (par défaut) | La ligne du gagnant |
| PostgreSQL repeatable read | L'erreur de violation d'unicité |
| PostgreSQL serializable | Un échec de sérialisation (40001) |
| MySQL, MariaDB | La ligne du gagnant (relue avec une lecture verrouillante) |
| SQLite | Pas de course : les blocs s'exécutent un par un |

En repeatable read ou serializable sur PostgreSQL, réessayez tout le bloc.

Les formes pool `get_or_create` et `update_or_create` se comportent de même dans
un bloc : leurs lectures le rejoignent et la closure de création s'exécute dans
un savepoint. Ne tenez pas le guard pendant leur appel.

## Les formes `_on`

Les méthodes `_on` prennent n'importe quel exécuteur : un `&Pool`, une
connexion tenue (`&mut PoolConn` issu de `pool.acquire()`), ou une transaction
ouverte (`&mut PoolTx` issu de `transaction_pool`, ou `&mut *guard` dans un
bloc). L'instruction s'exécute sur ce que vous passez.

- `fetch_on`, `insert_on`, `save_on`, `delete_on`, `upsert_on`
- `Model::bulk_insert_on`, `Model::bulk_upsert_on`, `Model::bulk_insert_or_ignore_on`
- `rustango::sql::bulk_update_on`
- `rustango::sql::fetch_dates_on`, `rustango::sql::fetch_datetimes_on`
- `rustango::sql::fetch_with_prefetch_on`
- `rustango::sql::model_shortcuts::increment_one_on`
- mises à jour et suppressions de queryset : `.update().execute_on(..)`, `.delete_on(..)`
- SQL brut : `rustango::sql::raw_query_on` et `raw_execute_on` ; avec une `PoolConn` détenue, les instructions partagent une session sans transaction (verrous consultatifs, variables `SET`, tables temporaires)

```rust
use rustango::core::{BulkUpdateQuery, Model as _, SqlValue}; // `Model` brings `Account::SCHEMA` into scope
use rustango::sql::model_shortcuts::increment_one_on;
use rustango::sql::{bulk_update_on, transaction_pool};

let mut tx = transaction_pool(pool).await?;
let mut rows = vec![
    Account { id: Auto::Unset, email: "a@example.com".into(), balance: 0 },
    Account { id: Auto::Unset, email: "b@example.com".into(), balance: 0 },
];
Account::bulk_insert_on(&mut rows, &mut tx).await?;
// MySQL leaves `Auto` ids unset after a bulk insert: read them back.
let ids: Vec<i64> = Account::objects()
    .order_by(&[("id", false)])
    .fetch_on(&mut tx)
    .await?
    .iter()
    .filter_map(|a| a.id.get().copied())
    .collect();
let set_100 = BulkUpdateQuery::new(
    Account::SCHEMA,
    vec!["balance"],
    ids.iter()
        .map(|id| vec![SqlValue::from(*id), SqlValue::from(100_i64)])
        .collect(),
);
bulk_update_on(&set_100, &mut tx).await?;
increment_one_on::<Account, _>("id", SqlValue::from(ids[0]), "balance", 5, &mut tx).await?;
tx.commit().await?; // or drop `tx` to roll it all back
```

Sur un modèle audité, les écritures `_on` dérivées et `increment_one_on`
renvoient `ExecError::AuditUnsupported` : elles ne peuvent pas écrire les lignes
d'audit. Utilisez-y les formes pool.

## DDL dans un bloc

- **PostgreSQL et SQLite :** le DDL s'exécute dans la transaction du bloc et
  est annulé avec elle.
- **MySQL :** le DDL valide la transaction. `run_ddl_idempotent` (et les helpers
  `ensure_table` construits dessus) refuse dans un bloc avec une
  `ExecError::InAtomic` dont le message commence par `DDL on MySQL is refused
  inside an atomic block on its pool`. Du DDL brut via `raw_execute_pool`
  s'exécute, valide le travail fait jusque-là, et le bloc renvoie
  `ExecError::AtomicEndedEarly`.
- **Tout backend :** une migration avec `"atomic": false` renvoie
  `MigrateError::Exec(ExecError::InAtomic { .. })`.

Exécutez le DDL et les migrations avant ou après le bloc.

## Itérer dans un bloc

Dans un bloc sur le même pool, `.iterator(n)` exécute chaque chunk sur la
transaction du bloc. Il voit les écritures du bloc, garde les verrous de ligne
de `select_for_update()`, et pagine par clé primaire (`WHERE pk > last`) au lieu
d'`OFFSET`. Les lignes que la boucle fait sortir du filtre ne sont pas sautées :

```rust
let p = pool.clone();
atomic(pool, move |_tx| {
    Box::pin(async move {
        let mut it = Account::objects()
            .filter("balance", 0_i64)
            .order_by(&[("id", false)]) // primary key only, or no order
            .iterator(500)?;
        while let Some(chunk) = it.next_chunk(&p).await? {
            for mut acc in chunk {
                acc.balance = 1; // leaves the filter; paging by key still reaches every row
                acc.save(&p).await?;
            }
        }
        Ok::<_, ExecError>(())
    })
})
.await?;
```

Le queryset doit être trié par la clé primaire (dans un sens ou l'autre) ou pas
du tout, sélectionner la clé primaire, et ne pas être un `union` /
`intersection` / `difference`. Sinon `next_chunk` renvoie
`ExecError::InAtomic`.

## Annulation

Abandonner le future d'un bloc (un `tokio::time::timeout`, un client qui s'en
va) annule le bloc, et ses callbacks `on_commit` ne s'exécutent jamais :

```rust
use std::time::Duration;

let p = pool.clone();
let slow = atomic(pool, move |_tx| {
    Box::pin(async move {
        Account { id: Auto::Unset, email: "late@example.com".into(), balance: 0 }
            .insert(&p)
            .await?;
        tokio::time::sleep(Duration::from_secs(5)).await; // stands in for slow work
        Ok::<_, ExecError>(())
    })
});
// Dropping the block (here on timeout) rolls it back.
assert!(tokio::time::timeout(Duration::from_millis(100), slow).await.is_err());
```

Si une instruction tournait quand le bloc a été abandonné, le serveur ne
l'arrête pas. La connexion reste occupée jusqu'à ce que le serveur finisse
cette instruction ; ensuite le rollback s'exécute et la connexion retourne au
pool. Entre-temps, un petit pool peut manquer de connexions. Un bloc imbriqué
abandonné est annulé à la prochaine utilisation du bloc.

## Une transaction par requête

`atomic_requests` exécute chaque requête d'écriture vers les routes de votre
application dans un bloc `atomic` sur le pool de la requête. Une réponse qui
n'est pas 2xx ni 3xx, ou un panic, annule toutes les écritures que le handler y
a faites.

```rust
use rustango::middleware::atomic_request::AtomicRequests;
use rustango::sql::{AtomicOptions, Isolation};

// Tenancy: each block runs on the request's tenant pool.
let app = rustango::server::Builder::from_env().await?
    .api(routes)
    .atomic_requests(AtomicRequests::new())
    .into_router()
    .await?;

// One database: each block runs on the builder's pool.
rustango::server::AppBuilder::from_env().await?
    .api(other_routes)
    .atomic_requests(AtomicRequests::new().options(
        AtomicOptions::new().isolation(Isolation::ReadCommitted),
    ))
    .serve("0.0.0.0:8080")
    .await?;
```

- Seulement POST, PUT, PATCH, DELETE et les autres méthodes non sûres. GET,
  HEAD, OPTIONS, TRACE et QUERY s'exécutent sans transaction : une route GET
  qui écrit (un callback SSO) reste en autocommit.
- Seulement les routes de votre application : l'admin du tenant, la
  connexion, le SSO et la console opérateur ne sont pas enveloppés, ni les
  routes passées à `.auth_routes(..)`. Montez `JwtAuth::router()` là plutôt
  que de le fusionner dans `.api()`.
- Chaque extracteur de tenant de la requête (`TenantScope`, `Tenant`) sert le
  pool du bloc, même si le cache de pools l'évince entre-temps. Une requête
  sans tenant passe telle quelle ; un tenant dont le pool est introuvable
  reçoit 500, jamais le pool du registre.
- Chaque requête d'écriture garde une connexion du début à la fin de son
  handler : au plus `max_connections` requêtes d'écriture tournent à la fois
  par pool. Dimensionnez le pool pour vos écritures simultanées en pointe plus
  les lectures, et sortez les appels sortants lents (HTTP, e-mail) des
  handlers d'écriture ou passez-les à `on_commit`. Le démarrage refuse
  `max_cached_scoped_pools = 0` ou `max_cached_database_pools = 0`, et
  avertit quand `scoped_pool_max_connections` est sous 8.

**Ordre.** Le builder place le bloc à l'intérieur de ses propres couches
(garde de panic, journal d'accès, tracing, aiguillage des tenants) et autour
de votre routeur. Les couches de votre routeur (sessions, CSRF, auth,
idempotence) s'exécutent dans le bloc : ce qu'elles écrivent sur le pool est
validé ou annulé avec la requête. Un `IdempotencyLayer` dans le bloc ne stocke
une réponse qu'après le `COMMIT` : un statut non 2xx qu'il doit stocker n'y est
donc pas stocké, cette réponse étant annulée. Sur un routeur fait main, ajoutez
`AtomicRequestLayer::new(pool)` ou `AtomicRequestLayer::tenant()` avant les
couches qui doivent voir la réponse finale.

**Un commit qui échoue.** La réponse du handler est abandonnée, avec ses
cookies et sa redirection, et une nouvelle est envoyée. Rien n'est réessayé :
les handlers ont des effets de bord.

| Cause | Réponse |
|---|---|
| Échec de sérialisation (40001), interblocage, délai de verrou MySQL (1205), `SQLITE_BUSY`, aucune connexion libre | 503 avec `Retry-After: 1` |
| `AtomicAborted`, `AtomicEndedEarly`, toute autre erreur | 500, journalisé avec l'id de la requête |

Le même 503 remplace une réponse annulée après qu'une instruction du bloc a
perdu un tel conflit : une écriture SQLite après une lecture, un interblocage
MySQL. Une écriture de ViewSet qui en perd un répond 503 d'elle-même.

**Ce qui échappe au bloc.**

- Une tâche lancée par `tokio::spawn` valide seule ; lancez-la depuis
  `on_commit(|| ..)`.
- Un corps en streaming s'exécute après le `COMMIT`.
- Deux instructions à la fois dans un handler (`join!`) renvoient
  `NestedAtomic`.
- `outside_atomic(work)` met `work` en file jusqu'à la fin du bloc et
  l'exécute après le `COMMIT` ou le `ROLLBACK`, sur sa propre connexion : il
  survit à une annulation et n'attend jamais les verrous du bloc. Il renvoie
  `Ok(None)` quand il met en file ; un échec en file est journalisé. Le
  framework écrit ainsi les lignes d'audit de sécurité, les marques de
  déconnexion et les rapports du limiteur de connexion. Une écriture dont le
  résultat est attendu tout de suite ne peut pas attendre : un
  `DatabaseCache` sur le pool de la requête y refuse `incr` et `add`, et le
  limiteur de connexion compte alors en mémoire.

**`Tenant::conn`.** Dans un bloc sur le pool du tenant, `t.conn()` prête la
connexion du bloc : ses instructions sont validées ou annulées avec la
requête. Les appels ORM sur le pool renvoient `NestedAtomic` pendant le prêt ;
`t.pool()` la rend. `t.pool_conn()` et `t.into_conn()` y renvoient
`InAtomic`.

**Selon le backend.** PostgreSQL : une erreur d'instruction ignorée par le
handler fait échouer le bloc, et la requête répond 500. MySQL :
`REPEATABLE READ` garde un seul instantané pour toute la requête, donc
`Isolation::ReadCommitted` convient en général mieux ; un DDL valide le bloc
trop tôt (500). SQLite : les blocs commencent en différé, donc un POST qui ne
fait que lire ne prend pas de verrou d'écriture ; une écriture après une
lecture échoue tout de suite avec `SQLITE_BUSY` (503) si une autre connexion a
écrit entre-temps.

**Coût.** `BEGIN` et `COMMIT` par requête d'écriture, une vérification avant
le commit, et un savepoint autour de chaque écriture ORM. Sur un PostgreSQL
local, un POST à une écriture ajoute environ 1 ms au p99 seul, davantage sous
charge.

## Erreurs

Un bloc renvoie votre propre erreur telle quelle. Ce que le bloc signale lui-même
est un `ExecError`, converti dans votre type avec `From` :

| Erreur | Sens |
|---|---|
| `ExecError::NestedAtomic` | Une instruction a tourné pendant qu'un `TxGuard` était tenu, ou deux ont tourné en même temps (`join!`) |
| `ExecError::AtomicAborted` | La transaction a été annulée après une instruction ou un savepoint en échec |
| `ExecError::AtomicEndedEarly` | Du SQL brut a validé ou terminé la transaction ; certaines écritures sont peut-être validées |
| `ExecError::InAtomic` | L'opération est refusée dans un bloc sur son pool |
| `ExecError::InvalidTxSetting` | Un nom de `TxSetting` n'est pas un `prefix.name` avec point |
