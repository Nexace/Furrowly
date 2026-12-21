//! Orchestration methods on [`Engine`] that keep front ends from reaching into core internals
//! (`fetch::Fetcher`, `jobs::runner`, `monitor::runner`, `semantic::try_vectors_lock`, `backup`,
//! `doctor`, and `store::Store::open_with_progress`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::backup::{
    self, BackupError, Manifest as BackupManifest, RestoreOptions, RestoreOutcome,
};
use crate::config::ProviderConfig;
use crate::doctor::{self, ProbeOutcome};
use crate::engine::{Engine, EngineError};
use crate::fetch::{FetchLimits, Fetcher};
use crate::jobs::JobsError;
use crate::jobs::runner::JobRunner;
pub use crate::jobs::runner::RunnerActivity;
use crate::models::{self, ModelError, ModelManifest};
use crate::monitor::MonitorError;
use crate::monitor::runner::{CheckReport, MonitorRunner, check_due_once};
use crate::schema::MigrationProgress;
use crate::semantic::try_vectors_lock;
use crate::store::{Store, StoreError};

/// Running job and monitor loops started together by [`Engine::start_runners`].
pub struct BackgroundRunners {
    jobs: Option<JobRunner>,
    monitors: Option<MonitorRunner>,
    job_already_running: bool,
    monitors_already_running: bool,
}

impl BackgroundRunners {
    /// Activity probe for the job runner when this process started one.
    pub fn job_activity(&self) -> Option<RunnerActivity> {
        self.jobs.as_ref().map(JobRunner::activity)
    }

    /// Flag reporting whether any enabled monitor exists, when this process started the runner.
    pub fn monitor_active(&self) -> Option<Arc<AtomicBool>> {
        self.monitors.as_ref().map(MonitorRunner::active)
    }

    /// True when another process already held the job runner lock.
    pub fn job_already_running(&self) -> bool {
        self.job_already_running
    }

    /// True when another process already held the monitor runner lock.
    pub fn monitors_already_running(&self) -> bool {
        self.monitors_already_running
    }

    /// Waits for every runner started here to stop and release its lock.
    pub async fn join(self) {
        if let Some(runner) = self.jobs {
            runner.join().await;
        }
        if let Some(monitors) = self.monitors {
            monitors.join().await;
        }
    }
}

/// Errors returned by [`Engine::start_runners`].
#[derive(Debug, thiserror::Error)]
pub enum RunnerStartError {
    #[error(transparent)]
    Expire(#[from] EngineError),
    #[error(transparent)]
    Jobs(#[from] JobsError),
    #[error(transparent)]
    Monitors(#[from] MonitorError),
}

/// Result of a manual semantic-index build when this process acquired `vectors.lock`.
pub struct VectorBuildOutcome {
    pub embedded: usize,
    pub stopped_by: Option<EngineError>,
}

impl Engine {
    /// Drops expired job rows, then starts the job and monitor runners.
    ///
    /// A lock held by another process is not an error: the corresponding runner is omitted and
    /// its `*_already_running()` flag is set so callers can print a notice and keep serving.
    /// If starting the monitor runner fails, any job runner started here is stopped and joined
    /// before returning.
    pub async fn start_runners(
        self: &Arc<Self>,
        jobs_notify: Arc<Notify>,
        shutdown: CancellationToken,
    ) -> Result<BackgroundRunners, RunnerStartError> {
        self.expire_jobs().await?;
        let (jobs, job_already_running) =
            match JobRunner::start(Arc::clone(self), jobs_notify, shutdown.clone()) {
                Ok(runner) => (Some(runner), false),
                Err(JobsError::Invalid(message)) if message.contains("already running") => {
                    (None, true)
                }
                Err(error) => return Err(error.into()),
            };
        let (monitors, monitors_already_running) =
            match MonitorRunner::start(Arc::clone(self), shutdown.clone()) {
                Ok(runner) => (Some(runner), false),
                Err(MonitorError::AlreadyRunning) => (None, true),
                Err(error) => {
                    shutdown.cancel();
                    if let Some(runner) = jobs {
                        runner.join().await;
                    }
                    return Err(error.into());
                }
            };
        Ok(BackgroundRunners {
            jobs,
            monitors,
            job_already_running,
            monitors_already_running,
        })
    }

    /// Downloads and verifies `m` for `arch` using core's guarded HTTP client.
    pub async fn install_model_for(
        models_dir: &Path,
        m: &ModelManifest,
        arch: &str,
        timeout: Duration,
        progress: &mut (dyn FnMut(u64, u64) + Send),
    ) -> Result<PathBuf, ModelError> {
        let client = Fetcher::new(FetchLimits {
            timeout,
            ..Default::default()
        })
        .map_err(|e| ModelError::Network(e.to_string()))?
        .client()
        .clone();
        models::install_model(models_dir, m, arch, &client, progress).await
    }

    /// Runs every due monitor check once and returns the per-monitor reports.
    pub async fn check_due_monitors(&self) -> Result<Vec<CheckReport>, MonitorError> {
        check_due_once(self).await
    }

    /// Deletes stored vectors for the configured model while holding `vectors.lock`.
    /// Returns `Ok(None)` if another process holds the lock.
    pub async fn clear_vectors_locked(&self) -> Result<Option<u64>, EngineError> {
        let Some(_lock) = try_vectors_lock(&self.config.data_dir)? else {
            return Ok(None);
        };
        Ok(Some(self.clear_vectors().await?))
    }

    /// Embeds backlog documents while holding `vectors.lock`.
    /// Returns `Ok(None)` if another process holds the lock.
    pub async fn build_vectors_manual(
        &self,
        max_docs: Option<usize>,
        on_progress: &mut (dyn FnMut(usize, usize) + Send),
    ) -> Result<Option<VectorBuildOutcome>, EngineError> {
        let Some(_lock) = try_vectors_lock(&self.config.data_dir)? else {
            return Ok(None);
        };
        let limit = max_docs.unwrap_or(usize::MAX);
        let backlog = self
            .status()
            .await?
            .vectors
            .map_or(0, |v| usize::try_from(v.backlog).unwrap_or(usize::MAX));
        let total = backlog.min(limit);
        let per_tick = self.config.semantic.backlog_docs_per_tick.max(1);
        let mut embedded = 0;
        let mut stopped_by = None;
        while embedded < limit {
            match self
                .embed_backlog_manual(per_tick.min(limit - embedded))
                .await
            {
                Ok(0) => break,
                Ok(n) => {
                    embedded += n;
                    on_progress(embedded, total.max(embedded));
                }
                Err(error) => {
                    stopped_by = Some(error);
                    break;
                }
            }
        }
        Ok(Some(VectorBuildOutcome {
            embedded,
            stopped_by,
        }))
    }

    /// Runs doctor's optional network probe using core's guarded no-redirect client.
    pub async fn doctor_probe_providers(
        providers: &[ProviderConfig],
    ) -> Result<Vec<ProbeOutcome>, String> {
        let fetcher = Fetcher::new(FetchLimits::default()).map_err(|e| e.to_string())?;
        Ok(doctor::probe_providers(providers, &fetcher).await)
    }

    /// Creates a consistent backup of `db` at `dest` without opening an [`Engine`].
    pub fn backup_create(db: &Path, dest: &Path) -> Result<BackupManifest, BackupError> {
        backup::create(db, dest)
    }

    /// Verifies a backup snapshot and its manifest without opening an [`Engine`].
    pub fn backup_verify(file: &Path) -> Result<BackupManifest, BackupError> {
        backup::verify(file)
    }

    /// Restores a backup snapshot to `db` without opening an [`Engine`].
    pub fn backup_restore(
        file: &Path,
        db: &Path,
        options: RestoreOptions,
    ) -> Result<RestoreOutcome, BackupError> {
        backup::restore(file, db, options)
    }

    /// Opens `path` solely to run any pending schema migrations while reporting progress.
    pub fn migrate_store(
        path: &Path,
        on_progress: &mut dyn FnMut(&MigrationProgress),
    ) -> Result<(), StoreError> {
        Store::open_with_progress(path, on_progress).map(|_| ())
    }
}
