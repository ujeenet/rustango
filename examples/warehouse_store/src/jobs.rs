//! The background jobs. Each works in the tenant that queued it.

use std::time::Duration;

use chrono::{Days, NaiveTime, Utc};
use rust_decimal::Decimal;
use rustango::auth::User;
use rustango::email::{BoxedMailer, Email};
use rustango::jobs::{
    Job, JobCtx, JobError, JobRegistry as _, JobTenant, RunHistory, TenantJobs, UniqueKey,
};
use rustango::prelude::*;
use rustango::sql::{atomic, atomic_retry, ExecError, Pool};
use rustango_dynmodels::DynModelError;
use rustango_schedules::{Schedule, Schedules};
use serde::{Deserialize, Serialize};

use crate::models::{DailySales, LowStock, Order, OrderLine, OrderStatus};
use crate::tables::{stock_block, Shelf, ShelfError};

/// A product with fewer pieces is in the report.
const LOW: i64 = 5;

/// Tells the shopper that we have the order.
#[derive(Serialize, Deserialize)]
pub struct ConfirmOrder {
    pub order: i64,
}

impl ConfirmOrder {
    /// One mail for each order, however often it is queued.
    ///
    /// # Errors
    /// Never for this name; the type asks for it.
    pub fn key(order: i64) -> Result<UniqueKey, JobError> {
        UniqueKey::new(format!("confirm:{order}"))
    }
}

/// Lists the products that run out.
#[derive(Serialize, Deserialize)]
pub struct CheckStock {}

/// Adds up what was sold yesterday and today.
#[derive(Serialize, Deserialize)]
pub struct SumSales {}

/// Puts the pieces of cancelled orders back on the shelf.
#[derive(Serialize, Deserialize)]
pub struct ReturnStock {}

macro_rules! tenant_job {
    ($($job:ident $name:literal => $work:expr;)*) => { $(
        impl Job for $job {
            const NAME: &'static str = $name;

            async fn run(&self) -> Result<(), JobError> {
                Err(JobError::Fatal("it needs a tenant".into()))
            }

            async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
                $work(tenant(ctx)?.pool()).await
            }
        }
    )* };
}
tenant_job!(
    CheckStock "check_stock" => check_stock;
    SumSales "sum_sales" => sum_sales;
    ReturnStock "return_stock" => return_stock;
);

impl Job for ConfirmOrder {
    const NAME: &'static str = "confirm_order";

    /// The registered handler runs instead: it has the mailer.
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("it needs a mailer".into()))
    }
}

/// The queue of every shop, and what it does on a clock.
///
/// # Errors
/// A schedule the crate refuses.
pub async fn workers(mailer: BoxedMailer) -> Result<TenantJobs, rustango_schedules::Error> {
    let jobs = TenantJobs::new()
        .run_history(RunHistory::new())
        // The job of a killed process starts again after a minute.
        .reclaim_stuck_after(Duration::from_secs(60));
    jobs.register_with(move |job: ConfirmOrder, ctx: JobCtx| {
        let mailer = mailer.clone();
        async move { confirm(job.order, tenant(&ctx)?, &mailer).await }
    })
    .await;
    jobs.register::<CheckStock>().await;
    jobs.register::<SumSales>().await;
    jobs.register::<ReturnStock>().await;
    let at = |cron| Schedule::cron(cron).spread(Duration::from_secs(600));
    Schedules::new()
        .task::<CheckStock>()
        .task::<SumSales>()
        .task::<ReturnStock>()
        .seed("low-stock", at("0 5 * * *"), &CheckStock {})
        .seed("daily-sales", at("30 0 * * *"), &SumSales {})
        .seed(
            "return-stock",
            Schedule::cron("* * * * *"),
            &ReturnStock {},
        )
        .install_tenant(&jobs)
        .await?;
    Ok(jobs)
}

fn tenant(ctx: &JobCtx) -> Result<&JobTenant, JobError> {
    ctx.tenant()
        .ok_or_else(|| JobError::Fatal("not a tenant job".into()))
}

/// Sends, then notes it. Killed in between, it sends a second time: better
/// than never.
async fn confirm(id: i64, shop: &JobTenant, mailer: &BoxedMailer) -> Result<(), JobError> {
    let pool = shop.pool();
    let order = Order::objects().where_(Order::id.eq(id));
    let order = order.first(pool).await.map_err(JobError::Store)?;
    let Some(order) = order.filter(|o| o.confirmed_at.is_none()) else {
        return Ok(());
    };
    let user = User::objects().where_(User::id.eq(*order.user.key()));
    let user = user.first(pool).await.map_err(JobError::Store)?;
    if let Some(address) = user.and_then(|u| u.email) {
        let lines = OrderLine::objects().where_(OrderLine::order.eq(id));
        let lines = lines.order_by(&[("id", false)]).fetch(pool).await;
        let list: String = lines
            .map_err(JobError::Store)?
            .iter()
            .map(|l| {
                format!(
                    "{} x {}: {} EUR\n",
                    l.quantity, l.product_name, l.line_total
                )
            })
            .collect();
        let mail = Email::new()
            .to(&address)
            .from("shop@example.com")
            .subject(format!("Your order {id} at {}", shop.slug().slug))
            .body(format!(
                "Hello {},\n\nwe have your order.\n\n{list}\nTotal: {} EUR\n",
                order.name, order.total
            ));
        mailer
            .send(&mail)
            .await
            .map_err(|e| JobError::Retryable(e.to_string()))?;
    }
    // Only this column: the owner may be changing the status.
    let sent = Order::objects().where_(Order::id.eq(id)).update();
    sent.set_typed(Order::confirmed_at.set(Utc::now()))
        .execute(pool)
        .await
        .map_err(JobError::Store)?;
    Ok(())
}

async fn shelf(pool: &Pool) -> Result<Shelf, JobError> {
    Shelf::open(pool).await.map_err(|e| match e {
        ShelfError::Closed(why) => JobError::Fatal(why),
        ShelfError::Table(e) => JobError::Retryable(e.to_string()),
    })
}

/// Every cancelled order whose pieces are still away. The owner cancels in
/// the admin, so this looks for them instead of waiting for a call.
async fn return_stock(pool: &Pool) -> Result<(), JobError> {
    let waiting = Order::objects()
        .where_(Order::status.eq(OrderStatus::Cancelled))
        .where_(Order::returned_at.is_null())
        .values_list_flat("id");
    let waiting = waiting.fetch::<i64>(pool).await.map_err(JobError::Store)?;
    if waiting.is_empty() {
        return Ok(());
    }
    let shelf = shelf(pool).await?;
    for id in waiting {
        let (shelf, p) = (shelf.clone(), pool.clone());
        let done = atomic_retry(pool, stock_block(), move |_tx| {
            let (shelf, p) = (shelf.clone(), p.clone());
            Box::pin(async move { return_order(id, &shelf, &p).await })
        });
        done.await
            .map_err(|e: DynModelError| JobError::Retryable(e.to_string()))?;
    }
    Ok(())
}

/// The pieces and the note are one change, so they go back once.
async fn return_order(id: i64, shelf: &Shelf, pool: &Pool) -> Result<(), DynModelError> {
    let order = Order::objects().where_(Order::id.eq(id));
    let order = order.select_for_update().first(pool).await?;
    if !order.is_some_and(|o| o.returned_at.is_none()) {
        return Ok(());
    }
    // In the order of a sale, so the two never wait for each other.
    let lines = OrderLine::objects().where_(OrderLine::order.eq(id));
    for line in lines
        .order_by(&[("product", false)])
        .fetch(pool)
        .await?
    {
        shelf.put_back(line.product, line.quantity, pool).await?;
    }
    let noted = Order::objects().where_(Order::id.eq(id)).update();
    noted
        .set_typed(Order::returned_at.set(Utc::now()))
        .execute(pool)
        .await?;
    Ok(())
}

async fn check_stock(pool: &Pool) -> Result<(), JobError> {
    let shelf = shelf(pool).await?;
    let rows = shelf.model().objects().filter("stock__lt", LOW);
    let rows = rows.order_by_asc("stock").limit(200).fetch(pool).await;
    let checked_at = Utc::now();
    let mut lines: Vec<LowStock> = rows
        .map_err(|e| JobError::Retryable(e.to_string()))?
        .iter()
        .filter_map(|r| shelf.product(r))
        .filter(|p| p.on_sale)
        .map(|p| LowStock {
            id: Auto::Unset,
            product_name: p.name,
            stock: p.stock,
            checked_at,
        })
        .collect();
    let p = pool.clone();
    atomic(pool, move |_tx| {
        Box::pin(async move {
            LowStock::objects().delete_on(&p).await?;
            LowStock::bulk_insert(&mut lines, &p).await?;
            Ok::<_, ExecError>(())
        })
    })
    .await
    .map_err(JobError::Store)
}

/// Yesterday is final after midnight; today is so far. Both are written
/// anew, so a second run changes nothing.
async fn sum_sales(pool: &Pool) -> Result<(), JobError> {
    let today = Utc::now().date_naive();
    for day in [today - Days::new(1), today] {
        sum_day(day, pool).await.map_err(JobError::Store)?;
    }
    Ok(())
}

async fn sum_day(day: chrono::NaiveDate, pool: &Pool) -> Result<(), ExecError> {
    let start = day.and_time(NaiveTime::MIN).and_utc();
    let sold = Order::objects()
        .where_(Order::status.ne(OrderStatus::Cancelled))
        .where_(Order::placed_at.gte(start))
        .where_(Order::placed_at.lt(start + Days::new(1)));
    let keys: Vec<i64> = sold
        .clone()
        .values_list_flat("id")
        .fetch::<i64>(pool)
        .await?;
    let lines = OrderLine::objects().where_(OrderLine::order.is_in(keys));
    let row = DailySales {
        id: Auto::Unset,
        day,
        orders: sold.clone().count(pool).await?,
        items: lines.sum::<i64>("quantity", pool).await?.unwrap_or(0),
        revenue: sold
            .sum::<Decimal>("total", pool)
            .await?
            .unwrap_or_default(),
        built_at: Utc::now(),
    };
    let new = ["orders", "items", "revenue", "built_at"];
    DailySales::bulk_upsert(&[row], &["day"], &new, pool).await?;
    Ok(())
}
