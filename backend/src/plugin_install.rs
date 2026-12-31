//! The console's plugin installation as a background job. `POST
//! /plugins/install` reads and unpacks the package — a malformed package is
//! still refused at once — and answers `202` with the job; validating the
//! module, the `plugin.migrate` hook of an enabled replacement, storing the
//! record and reloading the runtime run off the request.
//!
//! There is no cancellation: a WASM migration cannot be interrupted safely,
//! and a half-stored plugin is worse than a finished one. A failed migration
//! stores nothing — the record is inserted only after the migration
//! succeeded, so the previously installed version stays active.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::{plugin::Package, server::AppState, store::PluginRecord};

/// The installed package the console showed alongside the candidate.
pub enum InstalledReview {
    Unreviewed,
    Absent,
    Present { sha256: String, enabled: bool },
}

impl InstalledReview {
    fn matches(&self, existing: Option<&PluginRecord>) -> bool {
        match self {
            Self::Unreviewed => true,
            Self::Absent => existing.is_none(),
            Self::Present { sha256, enabled } => existing.is_some_and(|record| {
                record.sha256 == *sha256
                    && record.enabled == *enabled
                    && record.status != "uninstalling"
            }),
        }
    }
}

/// Why a package was refused before its installation started.
#[derive(Debug)]
pub enum InstallRefusal {
    /// Another installation of this plugin is running in this process; the
    /// package is checked again once that one has stored its outcome.
    Busy,
    /// The installed package or its enabled state changed after review.
    ReviewChanged,
    /// The package does not fit the plugin as installed (a downgrade).
    Rejected(String),
    /// The installed plugin could not be read.
    Unavailable(String),
}

/// The plugin installation job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct PluginInstallSnapshot {
    pub started_at: String,
    pub plugin_id: String,
    pub version: String,
    /// The version the package replaces; `null` for a fresh install.
    pub from_version: Option<String>,
    /// `validating`, `migrating`, `storing`, `reloading`, `done` or `failed`.
    pub phase: &'static str,
    /// Why nothing was stored, when the job ended failed.
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    outcome: Option<Result<(), String>>,
}

pub struct PluginInstallJob {
    plugin_id: String,
    version: String,
    from_version: Option<String>,
    started_at: String,
    progress: Mutex<Progress>,
}

impl PluginInstallJob {
    pub fn snapshot(&self) -> PluginInstallSnapshot {
        let progress = self.progress.lock().unwrap();
        PluginInstallSnapshot {
            started_at: self.started_at.clone(),
            plugin_id: self.plugin_id.clone(),
            version: self.version.clone(),
            from_version: self.from_version.clone(),
            phase: progress.phase,
            error: progress
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.clone().err()),
        }
    }

    fn set_phase(&self, phase: &'static str) {
        self.progress.lock().unwrap().phase = phase;
    }

    fn end(&self, phase: &'static str, outcome: Result<(), String>) {
        let mut progress = self.progress.lock().unwrap();
        progress.phase = phase;
        progress.outcome = Some(outcome);
    }
}

/// The plugin installations of this process: the one started last overall,
/// the one started last per plugin, and the plugins with one running now.
/// Progress lives here only — the stored record is the outcome.
#[derive(Clone, Default)]
pub struct PluginInstallJobs {
    latest: Arc<Mutex<Option<Arc<PluginInstallJob>>>>,
    by_plugin: Arc<Mutex<HashMap<String, Arc<PluginInstallJob>>>>,
    running: Arc<Mutex<HashSet<String>>>,
}

impl PluginInstallJobs {
    fn set(&self, job: Arc<PluginInstallJob>) {
        *self.latest.lock().unwrap() = Some(job.clone());
        self.by_plugin
            .lock()
            .unwrap()
            .insert(job.plugin_id.clone(), job);
    }

    /// The installation started last in this process, if any.
    pub fn get(&self) -> Option<Arc<PluginInstallJob>> {
        self.latest.lock().unwrap().clone()
    }

    /// The installation started last for this plugin in this process, if any.
    pub fn get_for(&self, plugin_id: &str) -> Option<Arc<PluginInstallJob>> {
        self.by_plugin.lock().unwrap().get(plugin_id).cloned()
    }

    /// Claims the plugin's installation slot; `false` when one is running.
    fn claim(&self, plugin_id: &str) -> bool {
        self.running.lock().unwrap().insert(plugin_id.to_owned())
    }

    fn release(&self, plugin_id: &str) {
        self.running.lock().unwrap().remove(plugin_id);
    }
}

/// The record an install stores: an upgrade keeps the installed plugin's
/// config and enabled state; a fresh install starts disabled. The one
/// refusal is a downgrade.
fn install_record(
    existing: Option<PluginRecord>,
    parsed: &Package,
) -> Result<(PluginRecord, bool), String> {
    let mut ui_bundle = serde_json::Map::new();
    for (path, bytes) in &parsed.ui {
        use base64::Engine;
        ui_bundle.insert(
            path.clone(),
            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
        );
    }
    let now = chrono::Utc::now().to_rfc3339();
    let Some(mut record) = existing else {
        return Ok((
            PluginRecord {
                id: parsed.manifest.id.clone(),
                name: parsed.manifest.name.clone(),
                version: parsed.manifest.version.clone(),
                enabled: false,
                status: "disabled".into(),
                manifest: parsed.manifest.clone(),
                config: serde_json::json!({}),
                wasm: parsed.wasm.clone(),
                ui_bundle: serde_json::Value::Object(ui_bundle),
                sha256: parsed.sha256.clone(),
                installed_at: now.clone(),
                updated_at: now,
            },
            false,
        ));
    };
    let old = semver::Version::parse(&record.version).ok();
    let new = semver::Version::parse(&parsed.manifest.version).ok();
    if let (Some(old), Some(new)) = (old, new)
        && new < old
    {
        return Err("downgrade not allowed".into());
    }
    record.name = parsed.manifest.name.clone();
    record.version = parsed.manifest.version.clone();
    record.manifest = parsed.manifest.clone();
    record.wasm = parsed.wasm.clone();
    record.ui_bundle = serde_json::Value::Object(ui_bundle);
    record.sha256 = parsed.sha256.clone();
    record.updated_at = now;
    record.status = if record.enabled {
        "enabled"
    } else {
        "disabled"
    }
    .into();
    Ok((record, true))
}

/// Starts the installation of the unpacked package and returns at once. The
/// job publishes `plugins` when it stored the plugin: the install request
/// already answered `202` before anything existed, so this later publish is
/// the one other consoles need.
///
/// One installation of a plugin runs at a time. The installed record is read
/// once the slot is claimed. Check the review against the very same record
/// that determines whether the replacement will run a migration.
pub async fn start_install(
    state: &AppState,
    parsed: Package,
    review: InstalledReview,
) -> Result<Arc<PluginInstallJob>, InstallRefusal> {
    let plugin_id = parsed.manifest.id.clone();
    if !state.plugin_install_jobs.claim(&plugin_id) {
        return Err(InstallRefusal::Busy);
    }
    let prepared = match state.store.plugin(&plugin_id).await {
        Ok(existing) if !review.matches(existing.as_ref()) => Err(InstallRefusal::ReviewChanged),
        Ok(existing) => {
            let previous_version = existing.as_ref().map(|record| record.version.clone());
            match install_record(existing, &parsed) {
                Ok((record, replace)) => Ok((record, replace, previous_version)),
                Err(message) => Err(InstallRefusal::Rejected(message)),
            }
        }
        Err(message) => Err(InstallRefusal::Unavailable(message)),
    };
    let (record, replace, previous_version) = match prepared {
        Ok(prepared) => prepared,
        Err(refusal) => {
            state.plugin_install_jobs.release(&plugin_id);
            return Err(refusal);
        }
    };
    let job = Arc::new(PluginInstallJob {
        plugin_id,
        version: parsed.manifest.version.clone(),
        from_version: previous_version,
        started_at: chrono::Utc::now().to_rfc3339(),
        progress: Progress {
            phase: "validating",
            ..Default::default()
        }
        .into(),
    });
    state.plugin_install_jobs.set(job.clone());
    let (task_state, task_job) = (state.clone(), job.clone());
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let outcome = run(
            &task_state,
            &task_job,
            &parsed.wasm,
            &record,
            replace,
            &review,
        )
        .await;
        let done = outcome.is_ok();
        task_job.end(if done { "done" } else { "failed" }, outcome);
        task_state.plugin_install_jobs.release(&task_job.plugin_id);
        if done {
            // Plugins are mirrored to replicas: they learn of the newer
            // configuration here, since the install request's own bump
            // happened before the plugin existed.
            if let Err(error) = task_state.store.bump_config_version().await {
                eprintln!("config version bump failed: {error}");
            }
            task_state.events.publish(&["plugins"]);
        }
    });
    Ok(job)
}

async fn run(
    state: &AppState,
    job: &PluginInstallJob,
    wasm: &[u8],
    record: &PluginRecord,
    replace: bool,
    review: &InstalledReview,
) -> Result<(), String> {
    let reviewed_sha256 = match review {
        InstalledReview::Present { sha256, .. } => Some(sha256.as_str()),
        _ => None,
    };
    job.set_phase("validating");
    state
        .plugins
        .validate_module(&record.manifest, wasm)
        .await?;
    // Migration always runs against the replacement, but preserves the
    // installed enabled state when the new record is stored.
    if replace {
        let runtime = state.plugins.read().await;
        let selection = crate::plugin::host_http_client(state).await;
        if let Some(sha256) = reviewed_sha256
            && !state
                .store
                .reviewed_plugin_matches(&record.id, sha256, record.enabled)
                .await?
        {
            return Err(
                "plugin changed during installation before migration, review it again".into(),
            );
        }
        let mut migration_record = record.clone();
        migration_record.enabled = true;
        migration_record.status = "enabled".into();
        job.set_phase("migrating");
        runtime
            .invoke_module(
                &state.store,
                &state.keys,
                &selection.client,
                &migration_record,
                wasm,
                "plugin.migrate",
                serde_json::json!({"from_version": job.from_version.as_deref().unwrap_or_default()}),
                None,
            )
            .await
            .map_err(|message| format!("plugin migration failed: {message}"))?;
    }
    job.set_phase("storing");
    let changes = state.plugins.change_guard().await;
    let latest = state.store.plugin(&record.id).await?;
    if !review.matches(latest.as_ref()) {
        return Err("plugin changed during installation before storing, review it again".into());
    }
    state
        .store
        .insert_plugin_checked(record, replace, reviewed_sha256)
        .await?;
    job.set_phase("reloading");
    let retired = state
        .plugins
        .reload_under_guard(&state.store, &changes)
        .await?;
    drop(changes);
    crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
    Ok(())
}
