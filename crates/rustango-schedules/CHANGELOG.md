# Changelog

All notable changes to `rustango-schedules`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

### Changed

- The admin pages find the queue that `install` got, not one by its type. "Run now" stores the job, and a worker takes it at
  its next poll. A job without a handler is stored too, and waits.

### Fixed

- The pages work when the app wraps its queue in a type of its own, such as `traced_queue`. They said that the server runs
  no schedules.

## [0.1.0] — 2026-12-22

The first version. It needs rustango 0.98.

### Added

- Interval and cron schedules in the database, with time zones. Each period starts one job, however many servers run.
- `Schedules::task` lists the jobs a schedule may start; `seed` declares schedules in code, and an edit by hand wins over
  them until it is reset.
- `install` for an app's one database, `install_tenant` for every tenant, with `spread` so tenants do not all start at once.
- Runs that are more than one period late are skipped, or started once with `catch_up`.
- `manage schedules sync` writes the crate's engine v2 migrations into the project. On MariaDB it writes none and names
  the engine v1 commands that make the tables. A project that leaves MariaDB later can switch to engine v2 and keep its
  schedules.
- `create`, `update`, `set_enabled`, `reset`, `delete` and `run_now`, each with one audit row.
- With the `admin` feature: pages to see, add, edit, switch, run and reset schedules, each action by its own permission.
  `admin-staff` adds logins for staff.
