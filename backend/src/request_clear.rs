//! The console's clear-request-history as a background job. `DELETE
//! /api/v1/requests` starts the job and answers at once; the console follows
//! the deleted row count and re-reads the emptied log once the job ended.

use std::sync::{Arc, Mutex};

use serde::Serialize;

/// The clear job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct RequestClearSnapshot {
    pub started_at: String,
    /// `deleting`, `done` or `failed`.
    pub phase: &'static str,
    /// Request rows deleted so far (attempts and bodies cascade with them).
    pub deleted_rows: u64,
    /// Why the clear stopped, when the job ended failed.
    pub error: Option<String>,
    /// Whether the clear keeps the hourly usage statistics (issue #34): the
    /// details of the open current hour stay too.
    pub keep_stats: bool,
}

struct Progress {
    phase: &'static str,
    deleted_rows: u64,
    error: Option<String>,
}

pub struct RequestClearJob {
    started_at: String,
    keep_stats: bool,
    progress: Mutex<Progress>,
}

impl RequestClearJob {
    fn new(keep_stats: bool) -> Arc<Self> {
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            keep_stats,
            progress: Progress {
                phase: "deleting",
                deleted_rows: 0,
                error: None,
            }
            .into(),
        })
    }

    pub fn snapshot(&self) -> RequestClearSnapshot {
        let progress = self.progress.lock().unwrap();
        RequestClearSnapshot {
            started_at: self.started_at.clone(),
            phase: progress.phase,
            deleted_rows: progress.deleted_rows,
            error: progress.error.clone(),
            keep_stats: self.keep_stats,
        }
    }

    /// Counts a deleted batch; the pause that follows it in `clear_requests`
    /// is what keeps concurrent inserts alive.
    pub fn add_deleted(&self, rows: u64) {
        self.progress.lock().unwrap().deleted_rows += rows;
    }

    /// Ends the job, with the reason when the clear stopped early.
    pub fn end(&self, phase: &'static str, error: Option<String>) {
        let mut progress = self.progress.lock().unwrap();
        progress.phase = phase;
        progress.error = error;
    }

    pub fn is_running(&self) -> bool {
        self.progress.lock().unwrap().phase == "deleting"
    }
}

/// The clear job started in this process, running or finished. Progress
/// lives here only — the durable outcome is the emptied request table.
#[derive(Clone, Default)]
pub struct RequestClearJobs(Arc<Mutex<Option<Arc<RequestClearJob>>>>);

impl RequestClearJobs {
    /// The job still running, if any.
    pub fn running(&self) -> Option<Arc<RequestClearJob>> {
        self.get().filter(|job| job.is_running())
    }

    /// The newest job of this process, running or finished.
    pub fn get(&self) -> Option<Arc<RequestClearJob>> {
        self.0.lock().unwrap().clone()
    }

    fn insert(&self, job: Arc<RequestClearJob>) -> Arc<RequestClearJob> {
        *self.0.lock().unwrap() = Some(job.clone());
        job
    }
}

/// Starts (or joins) the clear and returns at once: the rows go in the
/// background. The job publishes `requests` and `analytics` when it ended
/// done, so every open console re-reads the emptied log; a failed clear
/// publishes nothing and keeps its reason.
pub fn start_clear(state: &crate::server::AppState, keep_stats: bool) -> Arc<RequestClearJob> {
    if let Some(job) = state.request_clear_jobs.running() {
        return job;
    }
    let job = state
        .request_clear_jobs
        .insert(RequestClearJob::new(keep_stats));
    let task_state = state.clone();
    let task_job = job.clone();
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let outcome = task_state
            .store
            .clear_requests(Some(&task_job), keep_stats)
            .await;
        match outcome {
            Ok(()) => {
                task_job.end("done", None);
                task_state.events.publish(&["requests", "analytics"]);
            }
            Err(message) => task_job.end("failed", Some(message)),
        }
    });
    job
}

#[cfg(test)]
mod tests {
    use super::{RequestClearJob, RequestClearJobs};

    #[test]
    fn a_job_counts_the_deleted_rows_until_it_ends() {
        let jobs = RequestClearJobs::default();
        assert!(jobs.running().is_none());
        let job = jobs.insert(RequestClearJob::new(false));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "deleting");
        assert_eq!(snapshot.deleted_rows, 0);
        assert!(snapshot.error.is_none());
        assert!(!snapshot.keep_stats);
        assert!(jobs.running().is_some());

        job.add_deleted(100);
        job.add_deleted(50);
        assert_eq!(job.snapshot().deleted_rows, 150);

        job.end("done", None);
        let snapshot = job.snapshot();
        assert_eq!((snapshot.phase, snapshot.deleted_rows), ("done", 150));
        assert!(!job.is_running());
        assert!(jobs.running().is_none());
        assert!(jobs.get().is_some());

        let failed = jobs.insert(RequestClearJob::new(true));
        failed.add_deleted(100);
        failed.end("failed", Some("database is locked".into()));
        let snapshot = jobs.get().unwrap().snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.deleted_rows, 100);
        assert_eq!(snapshot.error.as_deref(), Some("database is locked"));
        assert!(snapshot.keep_stats);
    }
}
