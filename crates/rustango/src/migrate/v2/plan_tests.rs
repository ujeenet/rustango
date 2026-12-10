//! Reverse-from-tip == forward replay on random applied sets, and the
//! 4.4 budget: 1,000 tenants at 1,000 distinct applied sets plan in < 5 s
//! (release builds; a debug build checks a sample).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use super::super::load::{load_project, Project};
use super::super::perf_tests::{write_fixture_sized, Rng};
use super::super::render::render_file;
use super::super::state::{Backend, HashMemo, Target};
use super::*;

const FLEET_BUDGET: Duration = Duration::from_secs(5);

/// Each app's chain cut at `keep[a]` files: a set the DAG allows when app
/// 0 keeps at least its first file (the others depend on it).
fn set_of(project: &Project, keep: &[usize]) -> BTreeSet<usize> {
    project
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            let a: usize = f.file.app[1..].parse().unwrap();
            let n: usize = f.file.id[..4].parse().unwrap();
            n <= keep[a]
        })
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn reverse_from_tip_matches_forward_replay() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_sized(tmp.path(), 3, 60, 8);
    let project = load_project(&tmp.path().join("migrations")).unwrap();
    let planner = TipPlanner::new(&project, Target::Tenant).unwrap();
    let mut rng = Rng(11);
    let mut memo = HashMemo::default();
    for _ in 0..60 {
        let mut keep: Vec<usize> = (0..3).map(|_| rng.next(61)).collect();
        if keep[1..].iter().any(|&k| k > 0) {
            keep[0] = keep[0].max(1);
        }
        let set = set_of(&project, &keep);
        let rev = planner.reverse(&project, &set).expect("every op inverts");
        let fwd = planner.forward(&project, &set).unwrap();
        assert_eq!(rev.hash(&mut memo), fwd.hash(&mut memo), "{keep:?}");
    }
}

#[test]
fn a_thousand_tenants_at_distinct_sets_plan_within_budget() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_sized(tmp.path(), 4, 500, 40);
    let project = load_project(&tmp.path().join("migrations")).unwrap();
    // 1,000 distinct sets: each app 0..=5 files short of its tip.
    let mut sets: Vec<Vec<usize>> = Vec::new();
    'all: for a in 0..6 {
        for b in 0..6 {
            for c in 0..6 {
                for d in 0..6 {
                    if sets.len() == 1000 {
                        break 'all;
                    }
                    sets.push(vec![500 - a, 500 - b, 500 - c, 500 - d]);
                }
            }
        }
    }
    let n = if cfg!(debug_assertions) {
        40
    } else {
        sets.len()
    };
    let started = Instant::now();
    let planner = TipPlanner::new(&project, Target::Tenant).unwrap();
    let order = project.order[&Target::Tenant].clone();
    let mut statements = 0;
    for keep in &sets[..n] {
        let set = set_of(&project, keep);
        let mut state = (*planner.state_at(&project, &set).unwrap()).clone();
        for &i in order.iter().filter(|i| !set.contains(i)) {
            let f = &project.files[i];
            let ctx = Ctx {
                target: Target::Tenant,
                registry: None,
            };
            let (units, after) = render_file(
                &state,
                &f.file,
                &f.at,
                &ctx,
                Backend::Postgres,
                super::super::render::Place::Logical,
            )
            .unwrap();
            statements += units.iter().map(|u| u.sql.len()).sum::<usize>();
            state = after;
        }
    }
    let took = started.elapsed();
    eprintln!("planned {n} distinct applied sets ({statements} statements) in {took:?}");
    if !cfg!(debug_assertions) {
        assert!(took < FLEET_BUDGET, "{n} sets took {took:?}");
    }
}

/// Undoing a drop_table keeps the names forward replay gave the table: a
/// renamed table's pkey keeps its old name, so re-creating must not rename it.
#[test]
fn reverse_keeps_a_dropped_tables_pg_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let id = serde_json::json!({"column": "id", "ty": "i64", "primary_key": true, "auto": true,
        "nullable": false});
    let files = [
        (
            "0001_c",
            serde_json::json!([{"op": "create_table", "v": 1,
            "table": {"name": "customer", "scope": "tenant", "fields": [id]}}]),
        ),
        (
            "0002_r",
            serde_json::json!([{"op": "rename_table", "v": 1, "from": "customer",
            "to": "client"}]),
        ),
        (
            "0003_d",
            serde_json::json!([{"op": "drop_table", "v": 1, "table": "client",
            "was": {"name": "client", "scope": "tenant", "columns": [id],
                    "pg_pkey": "customer_pkey", "pg_sequence": "client_id_seq"}}]),
        ),
    ];
    let mut parents: Vec<&str> = Vec::new();
    for (id, ops) in files {
        let f = serde_json::json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "parents": parents, "target": "tenant", "operations": ops});
        std::fs::write(dir.join(format!("{id}.json")), f.to_string()).unwrap();
        parents = vec![id];
    }
    let project = load_project(&dir).unwrap();
    let planner = TipPlanner::new(&project, Target::Tenant).unwrap();
    let set: BTreeSet<usize> = project
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.file.id != "0003_d")
        .map(|(i, _)| i)
        .collect();
    let rev = planner.reverse(&project, &set).expect("drop_table inverts");
    let fwd = planner.forward(&project, &set).unwrap();
    assert_eq!(
        rev.tables["client"].pg_pkey.as_deref(),
        Some("customer_pkey")
    );
    let mut memo = HashMemo::default();
    assert_eq!(rev.hash(&mut memo), fwd.hash(&mut memo));
}
