//! `reseal-jobs`.

use super::*;

/// `manage reseal-jobs [--apply]`: seal again under `RUSTANGO_SECRET_KEY`
/// the job payloads only `RUSTANGO_SECRET_KEY_PREVIOUS` opens. Dry run by default.
pub(super) async fn reseal_jobs_cmd<W: Write>(
    pool: &Pool,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let apply = reseal_apply_flag(args).map_err(MigrateError::Validation)?;
    let rows = crate::jobs::pg::reseal_rows(pool, None, apply)
        .await
        .map_err(|e| MigrateError::Validation(e.to_string()))?;
    let dry = if apply {
        ""
    } else {
        " (dry run; pass --apply)"
    };
    writeln!(w, "reseal-jobs: {}{dry}", rows.summary(apply))?;
    Ok(())
}

/// `--apply` or nothing; refused without a key to seal under.
pub(crate) fn reseal_apply_flag(args: &[String]) -> Result<bool, String> {
    let apply = match args {
        [] => false,
        [flag] if flag == "--apply" => true,
        _ => return Err("usage: reseal-jobs [--apply]".into()),
    };
    if crate::crypto::aead::key_status() == crate::crypto::aead::KeyStatus::Missing {
        return Err(format!(
            "{} is not set or blank, so nothing can be sealed",
            crate::crypto::aead::KEY_VAR
        ));
    }
    Ok(apply)
}
