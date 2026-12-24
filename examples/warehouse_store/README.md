# Warehouse store

Three online shops in one app: a garden shop, a coffee shop and a book shop. Each shop is a **tenant**: it has its own
products, shoppers, orders and jobs, and it never sees the others. The owner runs the shop in the rustango admin.

This is a demo. The payment is a test: there are no card fields, and no money moves.

It shows [runtime tables](../../docs/runtime-models.md), [tenants](../../docs/tenancy.md),
[transactions](../../docs/transactions.md), [background jobs](../../docs/jobs.md) and
[schedules](../../docs/schedules.md) working together.

## Start

You need Rust and Docker.

```bash
cd examples/warehouse_store
cp .env.example .env
docker compose up -d
cargo run -- dbmigrate apply   # makes the app's tables
cargo run -- setup             # makes the shops, the users and the products
cargo run                      # starts the site and the job workers
```

| Shop | Address | Where its data is |
|---|---|---|
| Acme Garden | <http://acme.store.localhost:8100> | A schema in the shared database |
| Globex Coffee | <http://globex.store.localhost:8100> | A database of its own |
| Initech Books | <http://initech.store.localhost:8100> | A schema in the shared database |

The admin of each shop is at `/admin`.

| User | What they can do |
|---|---|
| `anna`, `ben` | Buy. They cannot open the admin |
| `admin` | Everything |
| `editor` | Change products and categories, add columns, ship orders |
| `viewer` | Only look |
| `nobody` | Open the admin, and see nothing |

The password of all of them is `password`. It is in `.env`, for this local demo only.

## What to click

1. Put something in the cart, log in as `anna`, and buy it. The mail that confirms the order is in the log of the server.
2. Open the admin as `admin`, then **Tables**, then **Products**. Add a column with the name `colour`. Open a product and
   give it a colour. The shop shows it at once, without a restart.
3. Take a product off sale. It is gone from the shop and from the API. Old orders keep its name and its price.
4. **Orders**: open one and set it to "Shipped". The shopper sees it under "My orders".
5. **Schedules**: start "low-stock" or "daily-sales" by hand. They run every night too. The results are in **Low stock**
   and **Daily sales**.

The API:

```bash
curl http://acme.store.localhost:8100/api/shop/ud_products?search=pot      # for everybody
curl -u anna http://acme.store.localhost:8100/api/orders                   # your own orders
curl -u anna http://acme.store.localhost:8100/api/orders/1/lines
```

## How it works

- **Two kinds of tables.** Products and categories are runtime tables, because their owner may add columns. Carts,
  orders and reviews are normal models: the code needs their columns, they point at users, and nobody should drop a
  column of an order by hand.
- **Every column of a product is public**, in the shop and in the API. Keep the price you paid in another table.
- **Checkout** is one transaction (`src/shop/checkout.rs`). It takes the stock, writes the order and queues the mail, or
  does none of it. When two people buy the last piece, the second one starts again and sees that it is sold out.
- **The price comes from the database.** The form only says which total the shopper saw. If it is another one now, the
  shop asks again.
- **A double click makes one order.** The page carries the key of the next order, and a key is used once.
- **Cancelling an order** puts the pieces back on the shelf within a minute: the schedule "return-stock" looks for
  cancelled orders and notes on each when it was done. A cancelled order stays cancelled.
- **Changing a product while people buy** is safe. The admin saves only the fields you changed, so a new text does not
  bring the old stock back. If you change the stock itself, your number wins.
- Without the columns `name`, `price` and `stock` the shop says that it is being changed, until they are back.
