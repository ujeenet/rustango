//! Work on an existing tenant, a purge or a password rotation, reported
//! step by step and recorded like a provisioning run, so the console's
//! run page and stream show it and `manage` prints it live.

use super::error::TenancyError;
use super::provision::StepStatus;
use super::provision_store::{self as store, RunLog, RunState, RunText};

/// One step of a purge or a password rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationStep {
    /// Every refusal, before anything changes.
    Check,
    /// `active = false`, so the tenant stops serving first.
    Deactivate,
    /// Write down the tenant's media files, before the rows naming them go.
    ListMedia,
    /// Delete the listed media files from storage.
    PurgeMedia,
    DropSchema,
    DropDatabase,
    DropLogin,
    /// Delete the `rustango_tenant_databases` record.
    DeleteRecord,
    /// Delete the `rustango_orgs` row.
    RemoveOrg,
    /// Give the login a new password on the server.
    AlterPassword,
    /// Seal the new URL and store it over the old one.
    StorePassword,
    /// Drop cached pools so new connections use the new password.
    InvalidatePools,
    /// Forget the retained old password (MySQL 8.0.14+).
    DiscardOldPassword,
    /// Put the old password back after a failed store.
    Revert,
    /// Create the tenant's derived login and grant its plan.
    EnsureLogin,
    /// Recreate objects that run as another login, under the derived one.
    RebuildDefiners,
    /// Store the URL (and record) on the derived login.
    SwitchLogin,
    /// Wait until every pod has read the switch.
    Settle,
    /// Hand the old login's objects over and take its grants back.
    HandOver,
    /// Store the raised `login_generation`.
    StoreGeneration,
    /// The app's [`on_tenant_purged`](super::TenantPools::on_tenant_purged) hooks.
    AppCleanup,
    /// Drop the databases an app's setup hook made, and their records.
    DropAppDatabases,
    /// Copy the tenant's data to its new storage and switch the row to it.
    MoveData,
}

impl OperationStep {
    /// Stable wire name, stored in `rustango_provisioning_events.step`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Deactivate => "deactivate",
            Self::ListMedia => "list_media",
            Self::PurgeMedia => "purge_media",
            Self::DropSchema => "drop_schema",
            Self::DropDatabase => "drop_database",
            Self::DropLogin => "drop_login",
            Self::DeleteRecord => "delete_record",
            Self::RemoveOrg => "remove_org",
            Self::AlterPassword => "alter_password",
            Self::StorePassword => "store_password",
            Self::InvalidatePools => "invalidate_pools",
            Self::DiscardOldPassword => "discard_old_password",
            Self::Revert => "revert",
            Self::EnsureLogin => "ensure_login",
            Self::RebuildDefiners => "rebuild_definers",
            Self::SwitchLogin => "switch_login",
            Self::Settle => "settle",
            Self::HandOver => "hand_over",
            Self::StoreGeneration => "store_generation",
            Self::AppCleanup => "app_cleanup",
            Self::DropAppDatabases => "drop_app_databases",
            Self::MoveData => "move_data",
        }
    }
}

/// A step transition, for a watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperationEvent {
    pub step: OperationStep,
    pub status: StepStatus,
}

/// Receives [`OperationEvent`]s as they happen. Must not block.
pub trait OperationObserver: Send + Sync {
    fn on_event(&self, event: OperationEvent);
}

impl<F> OperationObserver for F
where
    F: Fn(OperationEvent) + Send + Sync,
{
    fn on_event(&self, event: OperationEvent) {
        self(event);
    }
}

/// Reports steps to an observer and, when persisting, to a run. Stored
/// text is fixed, validated names, or an operator-facing error: failure
/// causes are logged under a reference, never stored.
pub(crate) struct OpReporter<'a> {
    observer: Option<&'a dyn OperationObserver>,
    store: Option<Store<'a>>,
}

struct Store<'a> {
    registry: &'a crate::sql::Pool,
    run_id: i64,
    slug: String,
    log: RunLog,
    seq: std::sync::atomic::AtomicI64,
    failure: std::sync::Mutex<Option<RunText>>,
}

impl<'a> OpReporter<'a> {
    pub(crate) fn new(observer: Option<&'a dyn OperationObserver>) -> Self {
        Self {
            observer,
            store: None,
        }
    }

    /// Also record into run `run_id`.
    pub(crate) fn persisting(
        mut self,
        registry: &'a crate::sql::Pool,
        run_id: i64,
        slug: &str,
    ) -> Self {
        self.store = Some(Store {
            registry,
            run_id,
            slug: slug.to_owned(),
            log: RunLog::new(run_id),
            seq: std::sync::atomic::AtomicI64::new(1),
            failure: std::sync::Mutex::new(None),
        });
        self
    }

    async fn emit(&self, step: OperationStep, status: StepStatus, text: &RunText) {
        if let Err(e) = self.emit_kept(step, status, text).await {
            let run_id = self.store.as_ref().map(|s| s.run_id);
            tracing::warn!(target: "rustango::tenancy::operation", ?run_id, error = %e, "could not record a step; the run continues");
        }
    }

    async fn emit_kept(
        &self,
        step: OperationStep,
        status: StepStatus,
        text: &RunText,
    ) -> Result<(), TenancyError> {
        if let Some(s) = &self.store {
            let seq = s.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            store::append_event_text(
                s.registry,
                s.run_id,
                seq,
                step.as_str(),
                status.as_str(),
                text,
            )
            .await?;
        }
        if let Some(o) = self.observer {
            o.on_event(OperationEvent { step, status });
        }
        Ok(())
    }

    /// [`Self::done`], refused unless the run holds it: a re-run reads it back.
    pub(crate) async fn kept(
        &self,
        step: OperationStep,
        text: RunText,
    ) -> Result<(), TenancyError> {
        self.emit_kept(step, StepStatus::Ok, &text).await
    }

    /// The run, when recording.
    #[cfg(feature = "media")]
    pub(crate) fn run_id(&self) -> Option<i64> {
        self.store.as_ref().map(|s| s.run_id)
    }

    /// Keep `list` in the run, for this purge or a later one to delete; its
    /// event's id. An operation without a run holds no list, so it is refused.
    #[cfg(feature = "media")]
    pub(crate) async fn media_list(&self, list: &store::MediaList) -> Result<i64, TenancyError> {
        let Some(s) = &self.store else {
            return Err(TenancyError::Validation(
                "a purge needs a run to keep its media list in".to_owned(),
            ));
        };
        let seq = s.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        store::append_media_list(s.registry, s.run_id, seq, list).await
    }

    /// `step` is still running and this far; also shows that the run lives.
    pub(crate) async fn progress(&self, step: OperationStep, text: RunText) {
        self.emit(step, StepStatus::Started, &text).await;
    }

    /// The tenant's main storage is gone, though drop `step` goes on: a
    /// later purge may delete the media files this one listed.
    pub(crate) async fn storage_gone(&self, step: OperationStep) {
        let Some(s) = &self.store else {
            return;
        };
        let seq = s.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let text = RunText::fixed("the tenant's own storage is gone");
        let kept = store::append_event_text(
            s.registry,
            s.run_id,
            seq,
            step.as_str(),
            store::STORAGE_GONE,
            &text,
        );
        if let Err(e) = kept.await {
            tracing::warn!(target: "rustango::tenancy::operation", run_id = s.run_id, error = %e, "could not record a step; the run continues");
        }
    }

    pub(crate) async fn started(&self, step: OperationStep) {
        self.emit(step, StepStatus::Started, &RunText::default())
            .await;
    }

    /// [`Self::started`] for a step of a purge, which a test can stop here.
    pub(crate) async fn begin(&self, step: OperationStep) -> Result<(), TenancyError> {
        self.started(step).await;
        self.stop_before(step, 0).await
    }

    /// Fail before item `n` of `step`, so tests can stop a purge anywhere
    /// (`RUSTANGO_PURGE_FAIL_AT=<step>:<n>`).
    pub(crate) async fn stop_before(
        &self,
        step: OperationStep,
        n: usize,
    ) -> Result<(), TenancyError> {
        #[cfg(feature = "testkit")]
        {
            let here = format!("{}:{n}", step.as_str());
            if std::env::var("RUSTANGO_PURGE_FAIL_AT").is_ok_and(|s| s == here) {
                let e = TenancyError::Validation(format!("injected failure at {here}"));
                return self.fail(step, e).await;
            }
        }
        #[cfg(not(feature = "testkit"))]
        let _ = (step, n);
        Ok(())
    }

    pub(crate) async fn ok(&self, step: OperationStep) {
        self.emit(step, StepStatus::Ok, &RunText::default()).await;
    }

    /// `Ok`, with what was done.
    pub(crate) async fn done(&self, step: OperationStep, text: RunText) {
        self.emit(step, StepStatus::Ok, &text).await;
    }

    pub(crate) async fn skipped(&self, step: OperationStep, why: &'static str) {
        self.emit(
            step,
            StepStatus::Skipped(why.to_owned()),
            &RunText::fixed(why),
        )
        .await;
    }

    /// Report `e` as `step`'s failure and hand it back. The observer gets
    /// the full text; the run gets the operator-safe one.
    pub(crate) async fn fail<T>(
        &self,
        step: OperationStep,
        e: TenancyError,
    ) -> Result<T, TenancyError> {
        let text = match &self.store {
            Some(s) => {
                let text = s.log.failure(&s.slug, "Step failed", &e);
                if let Ok(mut last) = s.failure.lock() {
                    *last = Some(text.clone());
                }
                text
            }
            None => RunText::default(),
        };
        self.emit(step, StepStatus::Failed(e.to_string()), &text)
            .await;
        Err(e)
    }

    /// Close the run, if recording, as succeeded or failed with `e`.
    pub(crate) async fn finish(&self, e: Option<&TenancyError>) {
        let Some(s) = &self.store else {
            return;
        };
        let (state, error) = match e {
            None => (RunState::Succeeded, None),
            Some(e) => {
                let last = s.failure.lock().ok().and_then(|f| f.clone());
                let text = RunText::user_facing(e)
                    .or(last)
                    .unwrap_or_else(|| s.log.failure(&s.slug, "Failed", e));
                (RunState::Failed, Some(text.with_gone(e)))
            }
        };
        if let Err(e) = store::finish_run_text(s.registry, s.run_id, state, error.as_ref()).await {
            tracing::warn!(target: "rustango::tenancy::operation", run_id = s.run_id, error = %e, "could not close the run");
        }
    }
}
