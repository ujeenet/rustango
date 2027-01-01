//! `add_skill_tools`, `update_skill` and `upsert_skill`: change only what
//! differs, all or nothing, and tell open streams after the commit. Every dialect and both tenant modes.

#![cfg(all(feature = "mcp", feature = "testkit"))]

use rustango::core::tenant::TenantSlug;
use rustango::core::Column as _;
use rustango::mcp::notifications::subscribe;
use rustango::sql::{atomic, ExecError, FetcherPool as _, Pool};
use rustango::tenancy::{
    add_skill_tools, create_agent, create_skill, create_user_key, grant_skill, list_user_keys,
    resolve_agent_grants, update_skill, upsert_skill, AgentError, AgentSkill, AgentSkillTool,
    SkillChanges, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;
use tokio::task::JoinSet;

fn names(tools: &[&str]) -> Vec<String> {
    tools.iter().map(|t| (*t).to_owned()).collect()
}

/// The tool rows of skill `codename`, sorted, doubles kept.
async fn tools_of(pool: &Pool, codename: &str) -> Vec<String> {
    let skill = AgentSkill::objects()
        .where_(AgentSkill::codename.eq(codename))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let mut tools: Vec<String> = AgentSkillTool::objects()
        .where_(AgentSkillTool::skill_id.eq(skill.id.get().copied().unwrap()))
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.tool_name)
        .collect();
    tools.sort();
    tools
}

async fn with_skill<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> (Pool, TenantSlug) {
    let pool = tt.pool(side).await.unwrap();
    create_skill(&pool, "reader", "Reader", "", "", &names(&["a"]))
        .await
        .unwrap();
    (pool, tt.tenant_slug(side))
}

async fn adds_only_what_is_missing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let (other, other_tenant) = with_skill(tt, Side::B).await;
    let mut frames = subscribe(&tenant);
    let mut other_frames = subscribe(&other_tenant);

    // `A` is another tool than `a`; `b` twice is one row.
    let wanted = names(&["a", "b", "A", "b"]);
    let n = add_skill_tools(&pool, &tenant, "reader", &wanted).await;
    assert_eq!(n.unwrap(), 2);
    assert_eq!(tools_of(&pool, "reader").await, ["A", "a", "b"]);
    let frame = frames.try_recv().expect("one notification");
    assert!(frame.body.contains("notifications/tools/list_changed"));
    assert_eq!(frame.agent_id, None, "every agent of the tenant");

    // Again: nothing new, so nobody is told.
    let n = add_skill_tools(&pool, &tenant, "reader", &wanted).await;
    assert_eq!(n.unwrap(), 0);
    assert_eq!(tools_of(&pool, "reader").await, ["A", "a", "b"]);
    assert!(frames.try_recv().is_err(), "told about no change");

    assert_eq!(tools_of(&other, "reader").await, ["a"]);
    assert!(other_frames.try_recv().is_err(), "told the other tenant");

    // Codenames are exact, on MySQL too.
    for missing in ["nope", "Reader"] {
        let e = add_skill_tools(&pool, &tenant, missing, &wanted).await;
        assert!(matches!(e, Err(AgentError::NotFound(_))), "{e:?}");
    }
}

/// In the caller's block it commits, rolls back and notifies with the block.
async fn follows_the_callers_block<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let mut frames = subscribe(&tenant);
    for commit in [false, true] {
        let (p, t) = (pool.clone(), tenant.clone());
        let r: Result<(), ExecError> = atomic(&pool, |_tx| {
            Box::pin(async move {
                let n = add_skill_tools(&p, &t, "reader", &names(&["b"])).await;
                assert_eq!(n.unwrap(), 1);
                if commit {
                    Ok(())
                } else {
                    Err(ExecError::AtomicAborted)
                }
            })
        })
        .await;
        assert_eq!(r.is_ok(), commit);
        assert_eq!(frames.try_recv().is_ok(), commit, "commit: {commit}");
        let want: &[&str] = if commit { &["a", "b"] } else { &["a"] };
        assert_eq!(tools_of(&pool, "reader").await, want);
    }
}

/// One bad name adds none of the others.
async fn all_or_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let mut frames = subscribe(&tenant);
    let mut wanted = names(&["b"]);
    wanted.push("x".repeat(151));
    let r = add_skill_tools(&pool, &tenant, "reader", &wanted).await;
    assert!(r.is_err(), "a name past the column is refused: {r:?}");
    assert_eq!(tools_of(&pool, "reader").await, ["a"]);
    assert!(frames.try_recv().is_err());
}

/// The one skill called `codename`.
async fn skill_of(pool: &Pool, codename: &str) -> AgentSkill {
    let mut found = AgentSkill::objects()
        .where_(AgentSkill::codename.eq(codename))
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    found.remove(0)
}

/// An update sets what it names, keeps the rest and the grants, and tells once.
async fn an_update_changes_only_what_it_names<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let (other, _) = with_skill(tt, Side::B).await;
    let agent = create_agent(&pool, "bot").await.unwrap().agent;
    grant_skill(&pool, &tenant, "bot", "reader").await.unwrap();
    // A double row, as two processes of an old release could leave it.
    let id = skill_of(&pool, "reader").await.id.get().copied().unwrap();
    AgentSkillTool::new(id, "a").insert(&pool).await.unwrap();
    let mut frames = subscribe(&tenant);

    let tools = SkillChanges::new().tools(["a", "b", "b"]);
    let r = update_skill(&pool, &tenant, "reader", tools.clone()).await;
    assert!(r.unwrap());
    assert_eq!(tools_of(&pool, "reader").await, ["a", "b"]);
    let frame = frames.try_recv().expect("one notification");
    assert!(frame.body.contains("notifications/tools/list_changed"));
    assert!(frames.try_recv().is_err(), "the texts did not change");
    let r = update_skill(&pool, &tenant, "reader", tools).await;
    assert!(!r.unwrap(), "the same again is no change");
    assert!(frames.try_recv().is_err(), "told about no change");

    let changes = SkillChanges::new().instructions("Read.").tools(["c"]);
    let r = update_skill(&pool, &tenant, "reader", changes).await;
    assert!(r.unwrap());
    let skill = skill_of(&pool, "reader").await;
    assert_eq!((&*skill.name, &*skill.instructions), ("Reader", "Read."));
    let mut told: Vec<String> = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        told.push(frame.body.to_string());
    }
    assert!(told.iter().any(|b| b.contains("prompts/list_changed")));
    let agent_id = agent.id.get().copied().unwrap();
    let (_, tools) = resolve_agent_grants(&pool, agent_id).await.unwrap();
    assert_eq!(tools, ["c"], "the grant stays and gives the new tools");

    assert_eq!(tools_of(&other, "reader").await, ["a"], "the other tenant");
    for missing in ["nope", "Reader"] {
        let changes = SkillChanges::new().name("x");
        let e = update_skill(&pool, &tenant, missing, changes).await;
        assert!(matches!(e, Err(AgentError::NotFound(_))), "{e:?}");
    }
}

/// One bad tool name changes nothing, the texts and the taken-away tools included.
async fn a_failed_update_changes_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let mut frames = subscribe(&tenant);
    let changes = SkillChanges::new().name("New").tools(["x".repeat(151)]);
    for r in [
        update_skill(&pool, &tenant, "reader", changes.clone()).await,
        upsert_skill(&pool, &tenant, "reader", changes).await,
    ] {
        assert!(r.is_err(), "{r:?}");
    }
    assert_eq!(skill_of(&pool, "reader").await.name, "Reader");
    assert_eq!(tools_of(&pool, "reader").await, ["a"]);
    assert!(frames.try_recv().is_err());
}

/// Processes that start together create the skill once; later starts update it.
async fn an_upsert_creates_then_updates<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = tt.pool(Side::A).await.unwrap();
    let tenant = tt.tenant_slug(Side::A);
    let first = SkillChanges::new().tools(["a", "b"]);
    let mut calls = JoinSet::new();
    for _ in 0..4 {
        let (p, t, c) = (pool.clone(), tenant.clone(), first.clone());
        calls.spawn(async move { upsert_skill(&p, &t, "writer", c).await.unwrap() });
    }
    let changed = calls.join_all().await.into_iter().filter(|c| *c).count();
    assert_eq!(changed, 1, "one created it, the others found it as wanted");
    assert_eq!(skill_of(&pool, "writer").await.name, "writer");
    assert_eq!(tools_of(&pool, "writer").await, ["a", "b"]);

    let next = SkillChanges::new().name("Writer").tools(["b", "c"]);
    let r = upsert_skill(&pool, &tenant, "writer", next).await;
    assert!(r.unwrap());
    assert_eq!(skill_of(&pool, "writer").await.name, "Writer");
    assert_eq!(tools_of(&pool, "writer").await, ["b", "c"]);
}

/// Callers that race for the same names add each one once.
async fn racing_callers_add_no_doubles<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let mut calls = JoinSet::new();
    for _ in 0..6 {
        let (p, t) = (pool.clone(), tenant.clone());
        calls.spawn(async move {
            add_skill_tools(&p, &t, "reader", &names(&["b", "c", "d"]))
                .await
                .unwrap()
        });
    }
    let total: usize = calls.join_all().await.into_iter().sum();
    assert_eq!(tools_of(&pool, "reader").await, ["a", "b", "c", "d"]);
    assert_eq!(total, 3);
}

/// `create_skill` adds the skill with each tool once, or nothing at all.
async fn a_new_skill_is_all_or_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = tt.pool(Side::A).await.unwrap();
    let mut wanted = names(&["a"]);
    wanted.push("x".repeat(151));
    let r = create_skill(&pool, "writer", "Writer", "", "", &wanted).await;
    assert!(r.is_err(), "a name past the column is refused");
    let left = AgentSkill::objects().fetch(&pool).await.unwrap();
    assert!(left.is_empty(), "the failed skill stayed");

    let wanted = names(&["a", "b", "a"]);
    create_skill(&pool, "writer", "Writer", "", "", &wanted)
        .await
        .expect("the corrected retry");
    assert_eq!(tools_of(&pool, "writer").await, ["a", "b"]);
}

/// A user key whose grants fail leaves no key row.
async fn a_new_user_key_is_all_or_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, _) = with_skill(tt, Side::A).await;
    let mut owner = rustango::testkit::user();
    owner.is_superuser = true;
    owner.insert(&pool).await.unwrap();
    let id = owner.id.get().copied().unwrap();
    // Test-only DDL: the grant table goes away, like a write that fails.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    let sql = "ALTER TABLE rustango_agent_grants RENAME TO grants_away";
    rustango::sql::raw_execute_pool(sql, Vec::new(), &ddl)
        .await
        .unwrap();
    let r = create_user_key(&pool, id, "laptop", &names(&["reader"])).await;
    assert!(r.is_err());
    assert!(list_user_keys(&pool, id).await.unwrap().is_empty());
}

/// Callers that race for one name: one gets it, the others hear it is taken.
async fn a_taken_agent_name_is_a_duplicate<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = tt.pool(Side::A).await.unwrap();
    let mut calls = JoinSet::new();
    for _ in 0..3 {
        let p = pool.clone();
        calls.spawn(async move { create_agent(&p, "bot").await.map(|_| ()) });
    }
    let (made, refused): (Vec<_>, Vec<_>) =
        calls.join_all().await.into_iter().partition(Result::is_ok);
    assert_eq!(made.len(), 1);
    for r in refused {
        assert!(
            matches!(&r, Err(AgentError::Duplicate(n)) if n == "bot"),
            "{r:?}"
        );
    }
}

two_tenants_test! {
    scenarios: [
        adds_only_what_is_missing,
        follows_the_callers_block,
        all_or_nothing,
        an_update_changes_only_what_it_names,
        a_failed_update_changes_nothing,
        an_upsert_creates_then_updates,
        racing_callers_add_no_doubles,
        a_new_skill_is_all_or_nothing,
        a_new_user_key_is_all_or_nothing,
        a_taken_agent_name_is_a_duplicate,
    ],
}
