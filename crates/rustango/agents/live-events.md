# Live events across servers

A `ClusterEventBus` carries small events between all processes of your app: a worker or another server publishes, and the browser connected here gets it. Cargo feature: `sse`; other names: pub/sub, fan-out, cross-pod events, broadcast, `LISTEN`/`NOTIFY`, `PgEventBus`.

## When to use

- Use it when the sender and the open SSE or WebSocket stream may be in two processes.
- In one process use `KeyedEventBus` or `EventBus` ([events](events.md)): no database.
- For work that must not be lost use a [job](jobs.md). An event nobody hears is gone.

## Cargo feature

`sse` (in `batteries`), and a database. The tenant scope needs `tenancy`.

## Example

```rust,no_run
use rustango::auth::signed_cookie::SessionSecret;
use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope, Recv};
use rustango::sql::Pool;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    // The same scope, name and secret in every process.
    let secret = SessionSecret::require_from_env()?;
    let orders = EventChannel::new(EventScope::global("shop"), "orders", &secret).capacity(100);
    // Key: the user's id. Event: the order's id.
    let bus: ClusterEventBus<i64, i64> = ClusterEventBus::table(&pool, orders)?;

    let mut ada = bus.subscribe(7);
    bus.publish(&7, &4711).await?;
    match ada.recv().await {
        Some(Recv::Event(order)) => println!("order {order} changed"),
        Some(_) => println!("events were missed: load the orders again"),
        None => println!("the bus is gone"),
    }
    Ok(())
}
```

## Options

- `table(&pool, channel)`: any database, up to one second late, one small query a second while somebody listens. `migrate` makes the table; without it run `cargo run -- createeventstable`.
- `connect_postgres(&pool, channel).await`: PostgreSQL only, almost no delay, one open connection per bus.
- `EventScope::tenant("shop", &tenant)`: one tenant's events, with the tenant's own pool.
- `EventChannel`: `.capacity(n)` (default 64), `.previous_secret(&old)` while you change the secret.
- `publish` in an `atomic` block goes out at the commit, and not at all after a rollback.
- MCP streams have this built in: `Cli::mcp_events(McpEvents::new())`, see [MCP](mcp.md).

## Errors

- `Recv::Resync`: events were missed. Load what the page shows again.
- `BusError::Db`: often the table is missing. `BusError::TooLarge`: over 7999 bytes, send an id.
- `BusError::InRegistry`: `run-workers` never writes the tenant registry. Use a tenant's pool.

## Traps

- Send ids, not secrets: who can read the table can read the events.
- Build the bus once per process and clone it. Do not build one per request.
- Check the login before `subscribe`, and use the user as the key.
- `connect` is the old form. It does not hear `connect_postgres`.
- Events can come twice after a `Resync` and out of order. Reload, do not count.

## Full guide

[Across processes](https://github.com/ujeenet/rustango/blob/main/docs/websockets.md#across-processes)
