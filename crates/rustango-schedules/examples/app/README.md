# The example app of rustango-schedules

Two jobs, two schedules, their pages in the admin. The guide in `docs/schedules.md` quotes `main.rs`.

Run it from `crates/rustango-schedules`. It makes `schedules-demo.db` in that folder and needs no database server.

```bash
cargo run --example app --features sqlite,admin-staff -- dbmigrate apply
cargo run --example app --features sqlite,admin-staff -- create-admin root --superuser
cargo run --example app --features sqlite,admin-staff -- runserver
```

Open <http://localhost:8080/admin> and click **Schedules**.

`create-admin` asks for the password in a terminal. In a script, set `RUSTANGO_PASSWORD` instead.

Add a user who may look and press **Run now**, and nothing else:

```bash
cargo run --example app --features sqlite,admin-staff -- create-admin-role operators \
  --perm auth.access_admin --perm sched_schedule.view --perm sched_schedule.run
cargo run --example app --features sqlite,admin-staff -- create-admin alice --role operators
```

For PostgreSQL or MySQL, change `sqlite` to `postgres` or `mysql` and set `DATABASE_URL` to an empty database.

`sched/migrations` is what `schedules sync` writes. After a change to the crate's migrations, write it again:

```bash
cargo run --example app --features sqlite,admin-staff -- schedules sync examples/app/migrations
```
