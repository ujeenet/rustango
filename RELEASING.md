# Releasing rustango

Four crates ship to crates.io from this workspace, and they have to go
out in dependency order. Everything else here exists because it has
gone wrong at least once.

## Semver

Public signature changes ship only in a minor release (`0.X.0`). The
`Semver` workflow checks `rustango` against the newest crates.io release:
it blocks a break on `main` and on `release/**` PRs, and labels any other
PR `semver:breaking` so it waits for the next minor.

## MSRV

The minimum Rust version (`rust-version` in the root `Cargo.toml`, and
`rust-toolchain.toml`) is raised only in a minor release, and never to a
version newer than N-2 stable. A bump is listed in UPGRADING.md and CHANGELOG.md.

## Stored formats

Data one release writes and a later (or, mid-deploy, an older) one reads:
migration files, the migration ledger, job rows, session data, cookies and
signed tokens. Each such type's doc comment names its rule:

- **additive** — no `deny_unknown_fields`, so an older reader skips a field
  it does not know. A new field reads as `#[serde(default)]`. Never rename,
  retype or remove one. An unknown enum variant fails the decode; the type's
  doc says what that costs (a dropped cookie, a job run as `system`).
- **versioned** — engine v2 migration files. A new top-level key or op kind
  bumps `FORMAT`, a new op field bumps `OP_VERSION`; strict keys stay, so
  typos fail. A newer reader takes every older file; an older one says
  "upgrade rustango". Writers stamp the lowest `format` / `v` the content
  needs (`format::stamp`), so a file without the new key stays readable.
- **frozen** — engine v1 files (`Migration`, `Operation`, `SchemaChange`,
  the snapshots) and other legacy shapes: no new fields or variants.
  0.95.0 added `TableSnapshot.schema` (additive). A pre-0.95.0 reader ignores
  it; such files come only from models with `schema = "…"`, which older
  releases cannot compile.

`crates/rustango/tests/stored_formats.rs` loads files written by older
releases from `tests/fixtures/formats/<tag>/`. Add a tag's fixtures with the
generator next to them when a release changes a stored format; never
hand-write them.

## 1. The bump PR — `release/vX.Y.Z` → `develop`

Use the script — it does every step below and verifies the result:

```bash
bin/bump-version.sh 0.58.0 --dry-run   # list every site it would touch
bin/bump-version.sh 0.58.0             # apply, after you have read the list
```

One version string is authoritative — `[workspace.package]` in the root
`Cargo.toml` — but it is repeated in places cargo will not fix for you,
and a release where they disagree is a recurring failure here. The
script covers three categories:

| category | what moves |
|---|---|
| manifests | `[workspace.package] version`, the three `[workspace.dependencies]` pins, the `rustango-macros` pin in `crates/rustango`, the `orm = { package = "rustango", … }` pin in `rustango-renamed-smoke`, the `rgo = { package = "rustango", … }` pin in `rustango-rgo-smoke` |
| prose | the `manage version` / `manage about` transcripts, the MCP `serverInfo`, and the `cargo install cargo-rustango --version …` line — in all four doc languages |
| lockfiles | every `Cargo.lock` in the tree, **regenerated with `cargo metadata`**, never hand-edited |

`Cargo.lock` **is committed** — this workspace ships binaries, and the
example crates commit theirs too. Stage the lockfile changes; do not
assume they are ignored.

Two things the script deliberately leaves alone:

- **`CHANGELOG.md`.** Its older sections are history — `## [0.57.1] — …`
  must keep saying 0.57.1 forever. Close the changelog by hand: rename
  `## [Unreleased]` to `## [X.Y.Z] — YYYY-MM-DD`, matching the sections
  below it, and leave a fresh `## [Unreleased]` above.
- **Any version that is not this workspace's.** Its verification step
  checks the workspace's own packages by name inside each lockfile
  rather than grepping for the number, because a third-party crate can
  sit at the same version by coincidence — `wit-bindgen` really was at
  0.57.1 while rustango was.

The script finishes by running `docs_versions` itself. If you bump by
hand anyway, run it:

```bash
cargo metadata --no-deps >/dev/null   # the manifests still resolve
cargo test -p rustango --no-default-features --features sqlite,tenancy --test docs_versions
```

That second one is the point of `docs_versions`: sample output in the
guides claims a version, and for thirteen releases it claimed the wrong
one. It fails until the docs agree with the manifests.

## 2. The release PR — `develop` → `main`

Merge it as a **merge commit** (`gh pr merge <n> --merge`), never a
squash — a squash would flatten develop's history onto main. Then tag
the merge commit and push the tag:

```bash
git tag -a vX.Y.Z <sha> -m "rustango X.Y.Z"
git push origin vX.Y.Z
```

### The stale-`main` trap

`origin/main` is a **develop-lineage** branch. Local `main` goes stale
and can sit hundreds of commits behind, or on the old hotfix lineage
that the `main-backup-pre-*` tag preserves.

**Always `git fetch` and base the promote on `origin/main`.** Merging
develop into a stale local `main` produces a large bogus conflict set;
merging into the real `origin/main` is small and clean.

Develop is canonical: **main must never hold content develop lacks.**
If main has diverged — it happened in 0.48.0, where a change had gone
straight to main and never through develop — stop and confirm with a
human before discarding anything. The main-only content may be a wanted
feature that simply got stranded, and it needs a follow-up issue to
reintroduce it on develop rather than a silent deletion.

## 3. Publish, in this order

```bash
cargo publish -p rustango-macros
cargo publish -p rustango
cargo publish -p cargo-rustango
```

The order:

- `rustango` normal-depends on `rustango-macros`.
- `cargo-rustango` depends on none of them, but `new --telemetry` writes
  the version of `rustango-telemetry` it was built for. So publish it
  last, after `rustango-telemetry`.

`rustango-renamed-smoke` is `publish = false` and never ships.

`rustango-schedules`, `rustango-dynmodels` and `rustango-telemetry` have their
own versions and changelogs. Publish them after `rustango`, and `schedules`
before `dynmodels`, which can use it. Each rustango minor needs a new release of
all three. The bump script moves only their `rustango` pin.

`rustango-dynmodels` stands on the hidden module `rustango::__dynmodels`. That
module changes only in a minor release, so a published `rustango-dynmodels`
builds with every patch of its minor.

Before a patch release, check this by hand: build the last published
`rustango-dynmodels` against the patch. Do it until 0.1.0 is published and a CI
job does the check.

`cargo publish` waits for the index to catch up before it returns, so
these can be run back to back. The token lives in
`~/.cargo/credentials.toml`.

### Publishing while the worktree is dirty

`cargo publish` refuses when the working directory has uncommitted
changes — which happens when someone else is working in the same tree.
Do **not** reach for `--allow-dirty` (it ships unreleased code) and do
not reset (it destroys their work). Publish from an isolated checkout
of the tag instead:

```bash
git worktree add --detach /tmp/rustango-publish-vX.Y.Z vX.Y.Z
cd /tmp/rustango-publish-vX.Y.Z
cargo publish -p <crate>            # path-deps resolve to the published versions
git worktree remove --force /tmp/rustango-publish-vX.Y.Z
```

## What maintains itself

Do not add these to a checklist; they are already handled:

- **Scaffolded projects** pin `rustango = "X.Y"` derived from
  `env!("CARGO_PKG_VERSION")` at compile time (`mm_version()` in
  `crates/cargo-rustango/src/main.rs`). Generated projects follow the
  release automatically.
- **`cargo install cargo-rustango`** is unpinned everywhere it appears
  in the docs, so it always resolves to the newest published version.
- **Doc transcripts** are guarded by
  `crates/rustango/tests/docs_versions.rs`, in all four locales.
- **Version-labelled doc headings** cannot go stale unnoticed: a heading
  like `## What's new (v0.41 / v0.42)` fails
  `docs_links::no_standing_heading_pins_itself_to_a_release`. It sat
  fourteen releases out of date before anyone noticed (#1304). Headings
  that are genuinely *about* one release, like `## Upgrading to 0.51.2`,
  are deliberately not matched.
- **The release-notes page** (`docs/release-notes.md`) links to the
  changelog and to GitHub Releases rather than restating them, so it does
  not need touching per release.
- **Repo links in docs** are checked against the tree by
  `docs_links::every_repo_link_names_a_path_that_exists`, so a renamed or
  deleted file fails before a reader finds the 404 (#1305).

## `gh pr checks` lags

It reports jobs as pending long after they have finished — `mysql_live`
and the CodeQL analysis are the usual offenders. For the real state use
`gh run view <run-id> --json jobs`, or watch
`gh pr view <n> --json mergeStateStatus` flip `BLOCKED` → `UNSTABLE` →
`CLEAN`. Do not burn a watcher loop trusting `gh pr checks` alone.
