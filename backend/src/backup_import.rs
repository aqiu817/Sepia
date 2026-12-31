//! The console's backup import (`POST /backups/import/finish`) as a
//! background job. The request still refuses an unknown caller, upload or
//! staged file at once; decrypting the whole archive to validate it — and,
//! for a recovery-mode import, the restore that follows — run off the
//! request while the console follows the job by its upload id.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::Serialize;
use tokio::sync::Notify;

use crate::{backup::DecryptWatch, server::AppState};

/// How many finished imports stay readable; the newest and every running
/// import always do.
const KEPT_FINISHED_IMPORTS: usize = 32;

/// The archive the import registered, once it did.
#[derive(Debug, Clone, Serialize)]
pub struct ImportedBackup {
    pub id: String,
}

/// The import job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct ImportSnapshot {
    /// The upload id the import finishes.
    pub import_id: String,
    pub started_at: String,
    /// `importing`, `restoring`, `done` or `failed`.
    pub phase: &'static str,
    /// Archive bytes decrypted so far.
    pub bytes_done: u64,
    /// The archive's size.
    pub bytes_total: u64,
    pub backup: Option<ImportedBackup>,
    /// Set the moment the restore started: it restarts the gateway, so this
    /// process may never observe the job's own `done` — the console follows
    /// the restore record from here.
    pub restore_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    bytes_done: u64,
    bytes_total: u64,
    backup: Option<ImportedBackup>,
    restore_id: Option<String>,
    /// `None` while the job runs.
    outcome: Option<Result<(), String>>,
}

pub struct ImportJob {
    import_id: String,
    started_at: String,
    progress: Mutex<Progress>,
}

impl ImportJob {
    pub fn snapshot(&self) -> ImportSnapshot {
        let progress = self.progress.lock().unwrap();
        ImportSnapshot {
            import_id: self.import_id.clone(),
            started_at: self.started_at.clone(),
            phase: progress.phase,
            bytes_done: progress.bytes_done,
            bytes_total: progress.bytes_total,
            backup: progress.backup.clone(),
            restore_id: progress.restore_id.clone(),
            error: progress
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.clone().err()),
        }
    }

    fn is_running(&self) -> bool {
        self.progress.lock().unwrap().outcome.is_none()
    }

    fn set_phase(&self, phase: &'static str) {
        self.progress.lock().unwrap().phase = phase;
    }
}

/// The import job follows the validating decrypt's bytes; unlike a check it
/// cannot be cancelled — the console only reads.
impl DecryptWatch for ImportJob {
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64) {
        let mut progress = self.progress.lock().unwrap();
        progress.bytes_done = bytes_done;
        if bytes_total > 0 {
            progress.bytes_total = bytes_total;
        }
    }
}

#[derive(Default)]
struct Registry {
    // One writer per upload, from offset validation through closing the file.
    writers: HashMap<String, Arc<Notify>>,
    sealing: HashSet<String>,
    jobs: HashMap<String, Arc<ImportJob>>,
    /// Oldest completion first. Running jobs never take a history slot.
    finished: VecDeque<String>,
}

impl Registry {
    fn insert(&mut self, job: Arc<ImportJob>) {
        if self.jobs.contains_key(&job.import_id) {
            self.finished.retain(|id| id != &job.import_id);
        }
        self.jobs.insert(job.import_id.clone(), job);
    }
}

/// The import jobs started in this process, by upload id. Progress lives
/// here only — the registered backup (or the restore record) is the outcome.
#[derive(Clone, Default)]
pub struct BackupImportJobs(Arc<Mutex<Registry>>);

pub(crate) struct ChunkWriter<'a> {
    jobs: &'a BackupImportJobs,
    id: &'a str,
}

impl Drop for ChunkWriter<'_> {
    fn drop(&mut self) {
        let closed = self.jobs.0.lock().unwrap().writers.remove(self.id).unwrap();
        // notify_one retains the permit even if finish has yet to start waiting.
        closed.notify_one();
    }
}

// A cancelled finish or a failed rename must leave the upload retryable.
struct Seal<'a> {
    jobs: &'a BackupImportJobs,
    id: &'a str,
}

impl Drop for Seal<'_> {
    fn drop(&mut self) {
        self.jobs.0.lock().unwrap().sealing.remove(self.id);
    }
}

impl BackupImportJobs {
    /// The import of the upload, if this process started it.
    pub fn get(&self, import_id: &str) -> Option<Arc<ImportJob>> {
        self.0.lock().unwrap().jobs.get(import_id).cloned()
    }

    pub(crate) fn try_writer<'a>(&'a self, id: &'a str) -> Option<ChunkWriter<'a>> {
        let mut registry = self.0.lock().unwrap();
        if registry.jobs.contains_key(id)
            || registry.sealing.contains(id)
            || registry.writers.contains_key(id)
        {
            return None;
        }
        registry
            .writers
            .insert(id.to_owned(), Arc::new(Notify::new()));
        Some(ChunkWriter { jobs: self, id })
    }

    /// Close admission before waiting for the last open descriptor. The
    /// registry mutex is never held while waiting or touching the filesystem.
    async fn claim(&self, import_id: &str, part: &Path) -> io::Result<(Arc<ImportJob>, PathBuf)> {
        let writer = {
            let mut registry = self.0.lock().unwrap();
            if registry
                .jobs
                .get(import_id)
                .is_some_and(|job| job.is_running())
                || !registry.sealing.insert(import_id.to_owned())
            {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            registry.writers.get(import_id).cloned()
        };
        let _seal = Seal {
            jobs: self,
            id: import_id,
        };
        if let Some(closed) = writer {
            closed.notified().await;
        }
        let metadata = std::fs::symlink_metadata(part)?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let claimed = part.with_file_name(format!(".import-{}.part", uuid::Uuid::new_v4()));
        std::fs::rename(part, &claimed)?;
        let job = Arc::new(ImportJob {
            import_id: import_id.to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            progress: Progress {
                phase: "importing",
                bytes_total: metadata.len(),
                ..Default::default()
            }
            .into(),
        });
        self.0.lock().unwrap().insert(job.clone());
        Ok((job, claimed))
    }

    fn finish(&self, job: &Arc<ImportJob>, outcome: Result<(), String>) {
        // Serialize completion and eviction under the registry lock. Always
        // acquire it before the individual job lock, never across an await.
        let mut registry = self.0.lock().unwrap();
        if !registry
            .jobs
            .get(&job.import_id)
            .is_some_and(|current| Arc::ptr_eq(current, job))
        {
            return;
        }
        let mut progress = job.progress.lock().unwrap();
        if progress.outcome.is_some() {
            return;
        }
        progress.phase = if outcome.is_ok() { "done" } else { "failed" };
        progress.outcome = Some(outcome);
        registry.finished.push_back(job.import_id.clone());
        if registry.finished.len() > KEPT_FINISHED_IMPORTS {
            let oldest = registry.finished.pop_front().unwrap();
            registry.jobs.remove(&oldest);
        }
    }
}

/// Waits only for a current chunk writer, then starts the import. `part` is
/// the staged upload file. The archive is decrypted once to validate it
/// before publication (`importing`); a failed validation removes the staged
/// file, so nothing is left behind. `restore` marks the recovery caller,
/// whose import continues into the restore (`restoring`) that replaces this
/// gateway's data and restarts it.
pub async fn start_import(
    state: &AppState,
    import_id: &str,
    part: PathBuf,
    recovery_password: &str,
    restore: bool,
) -> io::Result<Arc<ImportJob>> {
    let (job, part) = state.backup_import_jobs.claim(import_id, &part).await?;
    let (task_state, task_job) = (state.clone(), job.clone());
    let phrase = recovery_password.to_string();
    tokio::spawn(async move {
        let outcome = run(&task_state, &task_job, &part, &phrase, restore).await;
        task_state.backup_import_jobs.finish(&task_job, outcome);
    });
    Ok(job)
}

async fn run(
    state: &AppState,
    job: &Arc<ImportJob>,
    part: &Path,
    phrase: &str,
    restore: bool,
) -> Result<(), String> {
    let record =
        match crate::backup::import_archive(&state.data_directory, part, phrase, Some(job.clone()))
            .await
        {
            Ok(record) => record,
            Err(message) => {
                let _ = std::fs::remove_file(part);
                return Err(message);
            }
        };
    job.progress.lock().unwrap().backup = Some(ImportedBackup {
        id: record.id.clone(),
    });
    if !restore {
        return Ok(());
    }
    job.set_phase("restoring");
    let backup_id = record.id.as_str();
    match crate::admin::start_restore(state.clone(), backup_id, phrase).await {
        Ok(restore_id) => {
            job.progress.lock().unwrap().restore_id = Some(restore_id);
            Ok(())
        }
        Err((_status, message)) => Err(message),
    }
}

#[cfg(test)]
#[path = "../tests/support/private_tempdir.rs"]
mod private_tempdir;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chunk_and_abort_share_the_upload_writer_with_finish() {
        let directory = private_tempdir::private_tempdir();
        let state = crate::job_test::state(directory.path()).await;
        let id = "0123456789abcdef0123456789abcdef";
        let part = directory.path().join(format!("backups/.upload-{id}.part"));
        std::fs::create_dir(part.parent().unwrap()).unwrap();
        std::fs::write(&part, b"first").unwrap();
        let app = crate::admin::router(state.clone()).with_state(state.clone());
        let request = |method, action: &str, body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/backups/import/{action}?upload_id={id}&offset=5"))
                    .header("x-sepia-bootstrap-token", &state.bootstrap_token)
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let abort = || request("DELETE", "abort", "");
        let chunk = |body| request("POST", "chunk", body);
        let jobs = &state.backup_import_jobs;
        let writer = jobs.try_writer(id).unwrap();
        assert_eq!(chunk("late").await.unwrap().status(), 409);
        assert_eq!(abort().await.unwrap().status(), 409);
        assert_eq!(std::fs::read(&part).unwrap(), b"first");
        drop(writer);

        let (a, b) = tokio::try_join!(tokio::spawn(chunk("A")), tokio::spawn(chunk("B"))).unwrap();
        let (a, b) = (a.unwrap(), b.unwrap());
        let (winner, loser, expected) = if a.status() == 200 {
            (a, b, b"firstA")
        } else {
            (b, a, b"firstB")
        };
        assert_eq!(winner.status(), 200);
        assert_eq!(loser.status(), 409);
        assert_eq!(std::fs::read(&part).unwrap(), expected);
        let body = axum::body::to_bytes(winner.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["bytes"],
            6
        );

        // Finish has shut admission, but has not yet resumed to rename the file.
        let writer = jobs.try_writer(id).unwrap();
        let claim = jobs.claim(id, &part);
        tokio::pin!(claim);
        assert!(futures_util::poll!(&mut claim).is_pending());
        drop(writer);
        assert_eq!(abort().await.unwrap().status(), 409);
        let (_, claimed) = crate::job_test::bounded(claim).await.unwrap();
        assert_eq!(abort().await.unwrap().status(), 409);
        assert_eq!(chunk("late").await.unwrap().status(), 409);
        assert_eq!(std::fs::read(claimed).unwrap(), expected);
    }

    #[tokio::test]
    async fn begin_only_reaps_idle_uploads_without_a_writer() {
        let directory = private_tempdir::private_tempdir();
        let state = crate::job_test::state(directory.path()).await;
        let backups = directory.path().join("backups");
        crate::private_file::ensure_directory(&backups).unwrap();
        let stale = |id: &str| {
            let path = backups.join(format!(".upload-{id}.part"));
            std::fs::File::create(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(90_000))
                .unwrap();
            path
        };
        let id = "a".repeat(32);
        let active = stale(&id);
        let abandoned = stale(&"b".repeat(32));
        let _writer = state.backup_import_jobs.try_writer(&id).unwrap();
        let response = crate::admin::router(state.clone())
            .with_state(state.clone())
            .oneshot(
                Request::post("/backups/import/begin")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"total_bytes": 1, "token": state.bootstrap_token})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(!abandoned.exists());
        assert!(active.exists());
    }

    #[tokio::test]
    async fn finish_drains_the_open_writer_and_refuses_late_chunks() {
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let jobs = BackupImportJobs::default();
        let id = "0123456789abcdef0123456789abcdef";
        let part = directory.path().join(format!(".upload-{id}.part"));
        std::fs::write(&part, b"first").unwrap();
        let writer = jobs.try_writer(id).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&part)
            .unwrap();
        assert!(jobs.try_writer(id).is_none());
        let claim = jobs.claim(id, &part);
        tokio::pin!(claim);
        assert!(futures_util::poll!(&mut claim).is_pending());
        assert!(part.exists());
        assert!(jobs.get(id).is_none());
        assert!(jobs.try_writer("other").is_some());
        assert!(
            matches!(jobs.claim(id, &part).await, Err(e) if e.kind() == io::ErrorKind::AlreadyExists)
        );

        file.write_all(b"last").unwrap();
        drop(file);
        drop(writer);
        // The writer has gone, but finish has not resumed to rename yet.
        assert!(jobs.try_writer(id).is_none());
        let (job, claimed) = crate::job_test::bounded(claim).await.unwrap();
        assert_eq!(job.snapshot().bytes_total, 9);
        assert_eq!(std::fs::read(&claimed).unwrap(), b"firstlast");
        assert!(!part.exists());
        assert!(jobs.try_writer(id).is_none());
        jobs.finish(&job, Ok(()));
        assert!(jobs.try_writer(id).is_none());
    }

    #[tokio::test]
    async fn cancelled_or_failed_seal_allows_retry() {
        let directory = tempfile::tempdir().unwrap();
        let jobs = BackupImportJobs::default();
        let part = directory.path().join(".upload-test.part");
        let writer = jobs.try_writer("test").unwrap();
        {
            let claim = jobs.claim("test", &part);
            tokio::pin!(claim);
            assert!(futures_util::poll!(&mut claim).is_pending());
        }
        drop(writer);
        assert!(jobs.try_writer("test").is_some());
        assert!(
            matches!(jobs.claim("test", &part).await, Err(e) if e.kind() == io::ErrorKind::NotFound)
        );
        assert!(jobs.try_writer("test").is_some());
        std::fs::write(&part, b"retry").unwrap();
        assert!(jobs.claim("test", &part).await.is_ok());
    }

    #[tokio::test]
    async fn duplicate_finish_cannot_replace_the_job_or_remove_a_later_upload() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("import.db"))
            .await
            .unwrap();
        let mut state = AppState::for_testing(store).await;
        state.data_directory = directory.path().to_owned();
        let backups = directory.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let part = backups.join(format!(".upload-{id}.part"));
        std::fs::write(&part, b"bad").unwrap();
        let finish = || start_import(&state, id, part.clone(), "", false);

        // No yield on this runtime until both finish calls have returned.
        let first = finish().await.unwrap();
        assert!(!part.exists());
        std::fs::write(&part, b"next").unwrap();
        assert!(matches!(finish().await, Err(e) if e.kind() == io::ErrorKind::AlreadyExists));
        assert!(Arc::ptr_eq(
            &first,
            &state.backup_import_jobs.get(id).unwrap()
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while first.is_running() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(first.snapshot().phase, "failed");
        assert_eq!(std::fs::read(&part).unwrap(), b"next");
        assert_eq!(std::fs::read_dir(backups).unwrap().count(), 1);
    }

    fn register(jobs: &BackupImportJobs, n: usize) -> Arc<ImportJob> {
        let job = Arc::new(ImportJob {
            import_id: n.to_string(),
            started_at: String::new(),
            progress: Progress {
                phase: "importing",
                ..Default::default()
            }
            .into(),
        });
        jobs.0.lock().unwrap().insert(job.clone());
        job
    }

    #[test]
    fn insert_33_keeps_recent_completions() {
        let jobs = BackupImportJobs::default();
        for n in 1..=32 {
            jobs.finish(&register(&jobs, n), Ok(()));
        }
        let next = register(&jobs, 33);
        for n in 1..=33 {
            assert!(jobs.get(&n.to_string()).is_some(), "missing {n} on insert");
        }
        jobs.finish(&next, Ok(()));
        assert!(jobs.get("1").is_none());
        for n in 2..=33 {
            assert_eq!(jobs.get(&n.to_string()).unwrap().snapshot().phase, "done");
        }
    }

    #[test]
    fn finish_order_bounds_history_independent_of_running() {
        for order in [
            (0..40).rev().collect::<Vec<_>>(),
            (0..40).map(|i| i * 13 % 40).collect(),
        ] {
            let jobs = BackupImportJobs::default();
            let all: Vec<_> = (0..42).map(|n| register(&jobs, n)).collect();
            all[41].set_phase("restoring");
            for (index, &n) in order.iter().enumerate() {
                let outcome = if index % 2 == 0 {
                    Ok(())
                } else {
                    Err("failed".into())
                };
                jobs.finish(&all[n], outcome.clone());
                jobs.finish(&all[n], Err("duplicate".into()));
                let snapshot = all[n].snapshot();
                assert_eq!(
                    snapshot.phase,
                    if outcome.is_ok() { "done" } else { "failed" }
                );
                assert_eq!(snapshot.error, outcome.err());
                let evicted = (index + 1).saturating_sub(32);
                for (number, job) in all.iter().enumerate() {
                    let id = &job.import_id;
                    let expired = order[..evicted].contains(&number);
                    assert_eq!(jobs.get(id).is_some(), !expired, "step {index}, id {id}");
                }
            }
            assert_eq!(jobs.get("40").unwrap().snapshot().phase, "importing");
            assert_eq!(jobs.get("41").unwrap().snapshot().phase, "restoring");
        }
    }

    #[test]
    fn replacing_an_id_discards_its_old_queue_entry_and_ignores_late_callbacks() {
        let jobs = BackupImportJobs::default();
        let first = register(&jobs, 0);
        jobs.finish(&first, Ok(()));
        let stale = register(&jobs, 0);
        let current = register(&jobs, 0);
        jobs.finish(&stale, Err("late".into()));
        for i in 1..=32 {
            jobs.finish(&register(&jobs, i), Ok(()));
        }
        assert!(Arc::ptr_eq(&jobs.get("0").unwrap(), &current));
        assert_eq!(current.snapshot().phase, "importing");
        assert!(jobs.get("1").is_some());
        jobs.finish(&current, Ok(()));
        assert!(jobs.get("1").is_none());
        assert_eq!(jobs.get("0").unwrap().snapshot().phase, "done");
    }

    #[test]
    fn readers_observe_a_consistent_phase_and_outcome() {
        let jobs = BackupImportJobs::default();
        let job = register(&jobs, 1);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                let snapshot = jobs.get("1").unwrap().snapshot();
                assert!(matches!(
                    (snapshot.phase, snapshot.error.as_deref()),
                    ("importing", None) | ("failed", Some("invalid"))
                ));
            });
            barrier.wait();
            jobs.finish(&job, Err("invalid".into()));
        });
        assert_eq!(jobs.get("1").unwrap().snapshot().phase, "failed");
    }
}
