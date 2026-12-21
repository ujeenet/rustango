//! Schedules per tenant, on every backend and both storage modes: each
//! tenant's own clock through the workers, nothing in the registry.

#![cfg(all(
    feature = "tenancy",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

mod common;

use std::time::Duration;

use common::{at, clocks_of, epoch, jobs, make_clocks_due, row, until, Ping, CLOCK};
use rustango::core::Model as _;
use rustango::jobs::{DatabaseJobQueue, Job as _, JobRegistry as _, TenantJobs};
use rustango::sql::FetcherPool as _;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_schedules::{
    ClockRow, Draft, Home, Schedule, ScheduleRow, ScheduleRun, Schedules, Tick,
};

const HOUR: Duration = Duration::from_secs(3600);

async fn tables<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[ScheduleRow::SCHEMA, ClockRow::SCHEMA, ScheduleRun::SCHEMA])
        .await
        .unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        rustango::orm::audit::ensure_table(&ddl).await.unwrap();
    }
}

async fn workers(schedules: &Schedules) -> TenantJobs {
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(200));
    jobs.register::<Ping>().await;
    schedules.install_tenant(&jobs).await.unwrap();
    jobs
}

/// Each tenant gets its seed and its clock, and three periods run on both.
async fn each_tenant_runs_its_own_clock<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tables(tt).await;
    let s = Schedules::new()
        .task::<Ping>()
        .seed("hourly", Schedule::every(HOUR), &Ping { n: 1 });
    let jobs_of = workers(&s).await;
    let running = jobs_of.start(tt.pools().clone()).await.unwrap();
    for period in 1..=3 {
        for side in [Side::A, Side::B] {
            let pool = tt.pool(side).await.unwrap();
            until("the tenant's clock", || async {
                let clock: Vec<ClockRow> = ClockRow::objects().fetch(&pool).await.unwrap();
                match clock.first() {
                    Some(c) => clocks_of(&pool, c.epoch).await == 1,
                    None => false,
                }
            })
            .await;
            make_clocks_due(&pool).await;
            until("the next period", || async {
                row(&pool, "hourly").await.run_count == period
            })
            .await;
        }
    }
    running.shutdown().await;
    for side in [Side::A, Side::B] {
        let pool = tt.pool(side).await.unwrap();
        assert_eq!(jobs(&pool, CLOCK).await, 1, "one clock waits on {side:?}");
    }
    tt.assert_not_in_registry("sched_schedule").await;
    tt.assert_not_in_registry("sched_clock").await;
    tt.assert_not_in_registry("sched_run").await;
}

/// A change on one tenant leaves the other's rows and clock alone, and each
/// tenant has its own place in the spread.
async fn a_change_stays_in_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tables(tt).await;
    let s = Schedules::new().task::<Ping>();
    let jobs_of = workers(&s).await;
    let a = Home::from(jobs_of.for_org(tt.org(Side::A), tt.pools()).await.unwrap());
    let b = Home::from(jobs_of.for_org(tt.org(Side::B), tt.pools()).await.unwrap());
    let now = at("2026-01-01T00:30:00Z");
    let nightly = Schedule::cron("0 3 * * *").spread(HOUR);
    let mut next = Vec::new();
    for (home, side) in [(&a, Side::A), (&b, Side::B)] {
        s.sync(home, now).await.unwrap();
        let draft = Draft::new("nightly", Ping::NAME, r#"{"n":1}"#, nightly.clone());
        let r = s.create(home, draft, now).await.unwrap();
        let shift = nightly.shift_for(tt.tenant_slug(side).org_id);
        let due = at("2026-01-01T03:00:00Z") + chrono::Duration::from_std(shift).unwrap();
        assert_eq!(r.next_run_at, Some(due), "{side:?}");
        next.push(due);
    }
    assert_ne!(next[0], next[1], "both start at once");

    let before = epoch(b.pool()).await;
    let ran = s.clock(&a, epoch(a.pool()).await, next[0]).await.unwrap();
    assert!(matches!(ran, Tick::Ran { started: 1, .. }), "{ran:?}");
    assert_eq!(jobs(a.pool(), Ping::NAME).await, 1);
    assert_eq!(jobs(b.pool(), Ping::NAME).await, 0);
    assert_eq!(epoch(b.pool()).await, before);
    assert_eq!(row(b.pool(), "nightly").await.run_count, 0);
    for (home, n) in [(&a, 1), (&b, 0)] {
        let runs = ScheduleRun::objects().fetch(home.pool()).await.unwrap();
        assert_eq!(runs.len(), n, "another tenant's run");
    }
    tt.assert_not_in_registry("sched_schedule").await;
}

rustango::two_tenants_test! {
    scenarios: [
        each_tenant_runs_its_own_clock,
        a_change_stays_in_its_tenant,
    ],
}
