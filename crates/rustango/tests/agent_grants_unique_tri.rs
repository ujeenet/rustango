//! A skill grant and a skill-to-permission mapping are unique, so racing
//! grants leave one row, on every backend.

#![cfg(all(feature = "tenancy", feature = "mcp", feature = "testkit"))]

use rustango::auth::permissions::set_user_perm;
use rustango::sql::{CounterPool as _, FetcherPool as _, Pool};
use rustango::tenancy::{
    create_agent, create_skill, create_user_key, grant_skill, map_skill_to_permission,
    resolve_user_agent_grants, Agent, AgentGrant, AgentSkill, AgentSkillPermission,
    AgentSkillResource, AgentSkillTool,
};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;

async fn setup(pool: &Pool) {
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    use rustango::core::Model as _;
    for t in [
        AgentSkillPermission::SCHEMA.table,
        AgentSkillTool::SCHEMA.table,
        AgentSkillResource::SCHEMA.table,
        AgentGrant::SCHEMA.table,
    ] {
        drop_table(pool, t).await;
    }
    fresh_table::<AgentSkill>(pool).await;
    fresh_table::<Agent>(pool).await;
    fresh_table::<AgentSkillTool>(pool).await;
    fresh_table::<AgentGrant>(pool).await;
    fresh_table::<AgentSkillPermission>(pool).await;
}

async fn concurrent_grants_leave_one_row(pool: &Pool) {
    create_agent(pool, "bot").await.unwrap();
    create_skill(pool, "s1", "S1", "", "", &[]).await.unwrap();
    let tenant = rustango::core::tenant::TenantSlug::new(1, "t");
    let runs = (0..8).map(|_| grant_skill(pool, &tenant, "bot", "s1"));
    for r in futures_util::future::join_all(runs).await {
        r.unwrap();
    }
    assert_eq!(AgentGrant::objects().count(pool).await.unwrap(), 1);

    let maps = (0..8).map(|_| map_skill_to_permission(pool, "s1", "post.change"));
    for r in futures_util::future::join_all(maps).await {
        r.unwrap();
    }
    assert_eq!(
        AgentSkillPermission::objects().count(pool).await.unwrap(),
        1
    );
}

/// The key is in the schema, not just checked before the insert.
async fn a_duplicate_grant_row_is_refused(pool: &Pool) {
    let agent = create_agent(pool, "bot2").await.unwrap();
    create_skill(pool, "s2", "S2", "", "", &[]).await.unwrap();
    let skill_id = AgentSkill::objects()
        .filter("codename", "s2")
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .id
        .get()
        .copied()
        .unwrap();
    let agent_id = agent.agent.id.get().copied().unwrap();
    let row = || AgentGrant::new(agent_id, skill_id);
    row().insert(pool).await.unwrap();
    assert!(row().insert(pool).await.is_err());
    let perm = || AgentSkillPermission::new(skill_id, "post.view");
    perm().insert(pool).await.unwrap();
    assert!(perm().insert(pool).await.is_err());
}

/// A permission or skill codename that differs only in case grants nothing.
async fn skill_codenames_match_exactly(pool: &Pool) {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut u = rustango::testkit::user();
    u.username = format!("sk{n}");
    u.insert(pool).await.unwrap();
    let uid = u.user_id().unwrap();
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "post.view",
        true,
        pool,
    )
    .await
    .unwrap();
    for (skill, perm) in [
        ("k_ok", "post.view"),
        ("k_upper", "POST.VIEW"),
        ("k_mixed", "Post.Delete"),
    ] {
        create_skill(pool, skill, skill, "", "", &[]).await.unwrap();
        map_skill_to_permission(pool, skill, perm).await.unwrap();
    }
    let key = create_user_key(pool, uid.get(), "k", &[]).await.unwrap();
    let id = key.agent.id.get().copied().unwrap();
    let (skills, _) = resolve_user_agent_grants(pool, id, uid.get())
        .await
        .unwrap();
    assert_eq!(skills, vec!["k_ok".to_owned()]);

    // A skill name in another case is no skill.
    assert!(map_skill_to_permission(pool, "K_OK", "x.y").await.is_err());
    assert!(create_user_key(pool, uid.get(), "k2", &["K_OK".to_owned()])
        .await
        .is_err());
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        concurrent_grants_leave_one_row,
        a_duplicate_grant_row_is_refused,
        skill_codenames_match_exactly
    ]
);
