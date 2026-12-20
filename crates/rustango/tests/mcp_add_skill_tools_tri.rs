//! `add_skill_tools`: adds only what is missing, all or nothing, and tells
//! open streams after the commit. Every dialect and both tenant modes.

#![cfg(all(feature = "mcp", feature = "testkit"))]

use rustango::core::tenant::TenantSlug;
use rustango::core::Column as _;
use rustango::mcp::notifications::subscribe;
use rustango::sql::{atomic, ExecError, FetcherPool as _, Pool};
use rustango::tenancy::{
    add_skill_tools, create_skill, AgentError, AgentSkill, AgentSkillTool, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;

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

/// Callers that race for the same names add each one once.
async fn racing_callers_add_no_doubles<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, tenant) = with_skill(tt, Side::A).await;
    let mut calls = tokio::task::JoinSet::new();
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

two_tenants_test! {
    scenarios: [
        adds_only_what_is_missing,
        follows_the_callers_block,
        all_or_nothing,
        racing_callers_add_no_doubles,
    ],
}
