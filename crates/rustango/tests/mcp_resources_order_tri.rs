//! A skill's resources come back in id order, so `resources/list` paging by
//! offset never skips or repeats one: an UPDATE moves a PostgreSQL row to the
//! end of a bare scan.

#![cfg(all(feature = "tenancy", feature = "mcp", feature = "testkit"))]

use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::{
    add_skill_resource_pool, create_skill_pool, resources_for_skills_pool, AgentGrant, AgentSkill,
    AgentSkillPermission, AgentSkillResource, AgentSkillTool,
};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;

async fn setup(pool: &Pool) {
    use rustango::core::Model as _;
    // Other suites' tables may reference the skills table.
    for t in [
        AgentSkillPermission::SCHEMA.table,
        AgentSkillTool::SCHEMA.table,
        AgentSkillResource::SCHEMA.table,
        AgentGrant::SCHEMA.table,
    ] {
        drop_table(pool, t).await;
    }
    fresh_table::<AgentSkill>(pool).await;
    fresh_table::<AgentSkillResource>(pool).await;
}

async fn resources_list_in_id_order(pool: &Pool) {
    create_skill_pool(pool, "docs", "Docs", "", "", &[])
        .await
        .unwrap();
    for n in 1..=3 {
        add_skill_resource_pool(pool, "docs", &format!("docs://r{n}"), "text/plain", "x")
            .await
            .unwrap();
    }
    // Touch the first row: on PostgreSQL it now scans last.
    let mut first = AgentSkillResource::objects()
        .filter("resource_uri", "docs://r1")
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    first.mime = "text/markdown".into();
    first.save(pool).await.unwrap();

    let rows = resources_for_skills_pool(pool, &["docs".to_owned()])
        .await
        .unwrap();
    let uris: Vec<&str> = rows.iter().map(|r| r.resource_uri.as_str()).collect();
    assert_eq!(uris, ["docs://r1", "docs://r2", "docs://r3"]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [resources_list_in_id_order],
}
