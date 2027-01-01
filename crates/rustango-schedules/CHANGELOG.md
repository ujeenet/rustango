# Changelog

All notable changes to `rustango-schedules`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

## [0.2.1] — 2026-12-31

It needs rustango 0.99.5.

### Fixed

- The page says "Not recorded" for a job that was cancelled or removed, not "Finished".
- Enter in a text field saves the form. Before, it pressed the first button.
- A busy or lost database answers `503` with `Retry-After`, not `500`.

## [0.2.0] — 2026-12-24

It needs rustango 0.99.

### Changed

- Admin: the side menu lists the pages under "Schedules".

### Fixed

- Jobs: a run whose job the database fails to store is retried by the next clock (needs rustango 0.99).
- Admin: pages work when the app wraps its queue, such as in `traced_queue`.
- Jobs: with a wrapped queue, workers take "Run now" at next poll, and jobs without handlers are stored and wait.
- Admin: with a wrapped queue, the admin needs the same database address as the queue.

## [0.1.0] — 2026-12-22

The first version; it needs rustango 0.98.

### Added

- Interval and cron schedules in the database, with time zones; each period starts one job across all servers.
- `Schedules::task` lists the jobs a schedule may start.
- `seed` declares schedules in code; a hand edit wins until reset.
- `install` serves one database; `install_tenant` serves every tenant, with `spread` to stagger starts.
- Runs more than one period late are skipped, or run once with `catch_up`.
- `manage schedules sync` writes the crate's engine v2 migrations into the project.
- MariaDB: `manage schedules sync` names the engine v1 commands instead; leaving MariaDB later keeps schedules on v2.
- `create`, `update`, `set_enabled`, `reset`, `delete` and `run_now`, each with one audit row.
- Admin: feature `admin` adds pages to view, add, edit, switch, run and reset schedules, with per-action permissions.
- Admin: feature `admin-staff` adds staff logins.
