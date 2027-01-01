//! `edit-tenant` — change a tenant's routing and display config.
//!
//! The console edits these, and without a CLI verb, moving
//! a tenant to a new hostname or rotating its credential would need a browser.
//!
//! The work is in [`crate::tenancy::org_edit`], which both surfaces call:
//! the write has to be followed by dropping the cached `Org` and, only on
//! a real URL change, evicting this process's pool. Leaving out the cache drop is
//! invisible in testing and reports success while the next request still
//! uses the old row.

use std::io::Write;

use crate::tenancy::error::TenancyError;
use crate::tenancy::org_edit::{apply_with_secrets, OrgPatch};
use crate::tenancy::pools::TenantPools;
use crate::tenancy::registry_audit;
use crate::tenancy::TenantDb;

use super::args::{parse, positional_or_ask, usage_error, Spec};

const USAGE: &str = "edit-tenant <slug> [--display-name <s>] [--host-pattern <s>] \
     [--path-prefix <s>] [--port <n>] [--database-url <url>] \
     [--activate | --deactivate] [--clear host-pattern|path-prefix|port]";

/// The slug and the patch, from argv.
fn parse_args(args: &[String]) -> Result<(Option<String>, OrgPatch), TenancyError> {
    let parsed = parse(
        args,
        &Spec {
            verb: "edit-tenant",
            usage: USAGE,
            switches: &["--activate", "--deactivate"],
            valued: &[
                "--display-name",
                "--host-pattern",
                "--path-prefix",
                "--port",
                "--database-url",
                "--clear",
            ],
            max_positionals: 1,
        },
    )?;
    let given = |flag| Ok::<_, TenancyError>(parsed.value(flag)?.map(str::to_owned));
    let mut patch = OrgPatch::default();
    patch.display_name = given("--display-name")?;
    patch.host_pattern = given("--host-pattern")?;
    patch.path_prefix = given("--path-prefix")?;
    patch.port = given("--port")?;
    patch.database_url = given("--database-url")?;
    // Refused rather than last-wins: `--activate --deactivate` would
    // take the tenant offline and report success.
    let pair = ("--activate", "--deactivate");
    for (flag, on) in [(pair.0, true), (pair.1, false)] {
        if parsed.has(flag) {
            super::hosts::set_direction(&mut patch.active, on, pair)?;
        }
    }
    // `--clear <field>` says it without relying on `--x ""`, which some
    // shells and CI runners eat.
    for field in parsed.values("--clear") {
        let slot = match field {
            "host-pattern" => &mut patch.host_pattern,
            "path-prefix" => &mut patch.path_prefix,
            "port" => &mut patch.port,
            // `display_name` is NOT NULL, so it has no "cleared" state.
            other => {
                return Err(usage_error(format!(
                    "cannot clear `{other}` — the clearable fields are host-pattern, \
                     path-prefix, port"
                )))
            }
        };
        if slot
            .replace(String::new())
            .is_some_and(|value| !value.is_empty())
        {
            return Err(usage_error(format!(
                "`--clear {field}` and another value for it contradict each other — pass one"
            )));
        }
    }
    Ok((parsed.positional(0).cloned(), patch))
}

pub(super) async fn edit_tenant<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let (slug, patch) = parse_args(args)?;

    let slug = positional_or_ask(
        slug.as_ref(),
        "Tenant slug: ",
        "edit-tenant requires a slug",
    )?;

    let registry = pools.registry_pool();
    let applied = apply_with_secrets(&registry, pools.secrets(), &slug, &patch).await?;

    // Only on a real change — evicting for a display name throws away warm
    // connections for nothing.
    if applied.database_url_rotated {
        pools.invalidate(&slug).await;
    }
    registry_audit::tenant_cli(&registry, &slug, "edit", applied.audit_detail()).await?;

    writeln!(w, "updated `{slug}`: {}", applied.touched.join(", "))?;
    if applied.database_url_rotated {
        // This process holds no server's pools.
        writeln!(
            w,
            "  running servers switch to the new URL within {} s (their tenant cache TTL); \
             a secret rotated behind the same reference needs a restart",
            crate::tenancy::resolver::CACHE_TTL.as_secs()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Result<(Option<String>, OrgPatch), TenancyError> {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        parse_args(&args)
    }

    fn patch(argv: &[&str]) -> OrgPatch {
        parse(argv).expect("parse").1
    }

    /// "Leave alone" and "clear it" are different instructions, and a patch
    /// that cannot tell them apart would wipe fields on every edit.
    #[test]
    fn unmentioned_is_not_the_same_as_cleared() {
        let only_name = patch(&["acme", "--display-name", "Acme"]);
        assert!(only_name.host_pattern.is_none(), "not mentioned");

        let cleared = patch(&["acme", "--clear", "host-pattern"]);
        assert_eq!(cleared.host_pattern.as_deref(), Some(""), "cleared");
        assert!(cleared.display_name.is_none());
    }

    #[test]
    fn activate_and_deactivate_are_opposite_flags() {
        assert_eq!(patch(&["acme", "--activate"]).active, Some(true));
        assert_eq!(patch(&["acme", "--deactivate"]).active, Some(false));
        assert_eq!(patch(&["acme", "--display-name", "x"]).active, None);
    }

    #[test]
    fn the_slug_is_the_only_positional() {
        let (slug, _) = parse(&["acme", "--activate"]).expect("parse");
        assert_eq!(slug.as_deref(), Some("acme"));

        // Flags before the slug still work.
        let (slug, _) = parse(&["--activate", "acme"]).expect("parse");
        assert_eq!(slug.as_deref(), Some("acme"));

        let err = parse(&["acme", "globex"]).expect_err("two slugs");
        assert!(err.to_string().contains("globex"), "{err}");
    }

    /// `--display-name --deactivate` once renamed the tenant to the flag.
    #[test]
    fn a_flag_is_not_a_value() {
        parse(&["acme", "--display-name", "--deactivate"]).expect_err("no name given");
        let named = patch(&["acme", "--display-name=--deactivate"]);
        assert_eq!(named.display_name.as_deref(), Some("--deactivate"));
        assert_eq!(named.active, None);
        parse(&["acme", "--port", "1", "--clear", "port"]).expect_err("both ways");
    }

    #[test]
    fn an_unknown_flag_or_clear_target_is_named() {
        let err = parse(&["acme", "--nope"]).expect_err("unknown flag");
        assert!(err.to_string().contains("--nope"), "{err}");

        let err = parse(&["acme", "--clear", "slug"]).expect_err("not clearable");
        assert!(err.to_string().contains("slug"), "{err}");
        assert!(
            err.to_string().contains("host-pattern"),
            "should list what is: {err}"
        );
    }
}
