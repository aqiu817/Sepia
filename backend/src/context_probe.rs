//! The console's actual-context probe as a background job. Many relay
//! channels advertise a model's full context window but silently serve a
//! smaller one; this job measures the real input limit by sending oversized
//! filler prompts and binary-searching the upstream's overflow rejection.
//! Accepted probes bill their input tokens like ordinary requests (the
//! console discloses this and asks for confirmation); rejected probes usually
//! cost nothing. Probes never write request-log or quota records, and the job
//! publishes no SSE domain — the console polls its snapshot.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::watch;

pub const CANCELLED: &str = "context probe cancelled";

/// Smallest confirmed input size the binary search starts from.
const SEARCH_FLOOR: i64 = 1024;
/// Stop halving once the bracket is this narrow.
const SEARCH_PRECISION: i64 = 4096;
/// Hard cap on real upstream calls per job (the cost bound).
const MAX_PROBES: usize = 12;
/// Headroom below the advertised window for the chat template and the short
/// reply instruction. The management handler rejects synced windows that
/// leave no room for a probe.
pub const ADVERTISED_HEADROOM: i64 = 64;

/// Error-text markers of an upstream input-overflow rejection, matched
/// case-insensitively on the probe's error message.
const OVERFLOW_MARKERS: [&str; 12] = [
    "context_length_exceeded",
    "context length",
    "context window",
    "maximum context",
    "too many tokens",
    "input is too long",
    "prompt is too long",
    "reduce the length",
    "maximum allowed length",
    "exceeds the model",
    "max_model_len",
    "input length",
];

/// The filler prompt for one probe: `data ` repeated `tokens` times (about
/// one BPE token each) plus a short instruction, so the input is dominated by
/// measurable filler and the answer stays one token.
pub fn filler(tokens: i64) -> String {
    let count = tokens.max(0) as usize;
    let mut prompt = String::with_capacity(count * 5 + 9);
    for _ in 0..count {
        prompt.push_str("data ");
    }
    prompt.push_str("Reply OK.");
    prompt
}

/// Classifies one probe outcome: `accepted`, `rejected_overflow` or `error`.
/// A truncated but successful reply still counts as accepted — the input fit;
/// only the one-token output was cut. Overflow needs both a 400/413/422 status
/// and an overflow marker in the error text; anything else is a plain error.
pub fn verdict(outcome: &crate::probe::ProbeOutcome) -> &'static str {
    if outcome.ok {
        return "accepted";
    }
    let overflow = matches!(outcome.status_code, Some(400 | 413 | 422))
        && outcome.error.as_deref().is_some_and(|error| {
            let lower = error.to_lowercase();
            OVERFLOW_MARKERS.iter().any(|marker| lower.contains(marker))
        });
    if overflow {
        "rejected_overflow"
    } else {
        "error"
    }
}

/// One filler probe as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeStep {
    pub tokens: i64,
    /// `accepted`, `rejected_overflow` or `error`.
    pub outcome: &'static str,
    pub latency_ms: i64,
    pub error: Option<String>,
}

/// The measured window of a finished probe.
#[derive(Debug, Clone, Serialize)]
pub struct ContextProbeResult {
    pub fits_advertised: bool,
    /// Largest input size confirmed accepted; 0 when even the floor overflowed.
    pub lower_bound: i64,
    /// Smallest size confirmed rejected; null when the advertised window fit.
    pub upper_bound: Option<i64>,
}

/// The context probe job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct ContextProbeSnapshot {
    pub started_at: String,
    pub provider_id: i64,
    pub model: String,
    /// `probing`, `done`, `failed` or `cancelled`.
    pub phase: &'static str,
    pub advertised_tokens: i64,
    pub probes: Vec<ProbeStep>,
    pub result: Option<ContextProbeResult>,
    pub error: Option<String>,
}

struct Progress {
    phase: &'static str,
    probes: Vec<ProbeStep>,
    result: Option<ContextProbeResult>,
    error: Option<String>,
}

pub struct ContextProbeJob {
    started_at: String,
    provider_id: i64,
    model: String,
    advertised_tokens: i64,
    progress: Mutex<Progress>,
    /// Set when the operator cancels; the ladder stops before its next probe.
    cancel: watch::Sender<bool>,
}

impl ContextProbeJob {
    fn new(provider_id: i64, model: String, advertised_tokens: i64) -> Arc<Self> {
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            provider_id,
            model,
            advertised_tokens,
            progress: Mutex::new(Progress {
                phase: "probing",
                probes: Vec::new(),
                result: None,
                error: None,
            }),
            cancel: watch::channel(false).0,
        })
    }

    pub fn snapshot(&self) -> ContextProbeSnapshot {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        ContextProbeSnapshot {
            started_at: self.started_at.clone(),
            provider_id: self.provider_id,
            model: self.model.clone(),
            phase: progress.phase,
            advertised_tokens: self.advertised_tokens,
            probes: progress.probes.clone(),
            result: progress.result.clone(),
            error: progress.error.clone(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .phase
            == "probing"
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    /// A cancellation and the final outcome are mutually exclusive: both take
    /// the progress lock, so exactly one of them wins.
    pub fn try_cancel(&self) -> bool {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if progress.phase != "probing" {
            return false;
        }
        // `send_replace` records the flag even between probes.
        self.cancel.send_replace(true);
        true
    }

    fn record(&self, step: ProbeStep) {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .probes
            .push(step);
    }

    fn finish(&self, outcome: Result<ContextProbeResult, String>) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if progress.phase != "probing" {
            return;
        }
        match outcome {
            Ok(result) if !self.is_cancelled() => {
                progress.phase = "done";
                progress.result = Some(result);
            }
            // A cancellation accepted before the finish wins over both a
            // computed result and a late failure.
            Ok(_) => {
                progress.phase = "cancelled";
                progress.error = Some(CANCELLED.to_string());
            }
            Err(message) => {
                if self.is_cancelled() {
                    progress.phase = "cancelled";
                    progress.error = Some(CANCELLED.to_string());
                } else {
                    progress.phase = "failed";
                    progress.error = Some(message);
                }
            }
        }
    }
}

/// Owned by the worker future, even before its first poll. Only this job's
/// own finish releases its slot, so a dropped runtime cannot strand it.
struct ProbeWorker(Arc<ContextProbeJob>);

impl Drop for ProbeWorker {
    fn drop(&mut self) {
        self.0.finish(Err("context probe interrupted".into()));
    }
}

/// The context probe jobs of this process: one gateway-wide slot holding the
/// newest job, running or finished. Progress lives here only — nothing about
/// a probe is persisted.
#[derive(Clone, Default)]
pub struct ContextProbeJobs(Arc<Mutex<Option<Arc<ContextProbeJob>>>>);

impl ContextProbeJobs {
    /// The job still running, if any.
    pub fn running(&self) -> Option<Arc<ContextProbeJob>> {
        self.get().filter(|job| job.is_running())
    }

    /// The newest job of this process, running or finished.
    pub fn get(&self) -> Option<Arc<ContextProbeJob>> {
        self.0.lock().unwrap().clone()
    }

    fn claim(&self, job: Arc<ContextProbeJob>) -> (Arc<ContextProbeJob>, bool) {
        let mut slot = self.0.lock().unwrap();
        if let Some(running) = slot.as_ref().filter(|known| known.is_running()) {
            return (running.clone(), false);
        }
        *slot = Some(job.clone());
        (job, true)
    }
}

/// Starts (or joins) the gateway's single context probe job and returns at
/// once: the filler probes run in the background and the console follows them
/// through the job snapshot. Nothing is published over SSE.
pub fn start(
    state: &crate::server::AppState,
    provider: crate::Provider,
    model: String,
    advertised_tokens: i64,
    key_id: Option<i64>,
) -> Arc<ContextProbeJob> {
    let (job, created) =
        state
            .context_probe_jobs
            .claim(ContextProbeJob::new(provider.id, model, advertised_tokens));
    if !created {
        return job;
    }
    let worker = ProbeWorker(job.clone());
    let task_state = state.clone();
    tokio::spawn(async move {
        let outcome = run(&task_state, &provider, key_id, &worker.0).await;
        worker.0.finish(outcome);
    });
    job
}

/// The probe ladder: one probe just below the advertised window decides the
/// common case; an overflow there brackets the real limit between the floor
/// and that window and halves the bracket until it is narrow enough or the
/// probe cap is spent. Cancellation is honoured between probes.
async fn run(
    state: &crate::server::AppState,
    provider: &crate::Provider,
    key_id: Option<i64>,
    job: &ContextProbeJob,
) -> Result<ContextProbeResult, String> {
    let top = job.advertised_tokens - ADVERTISED_HEADROOM;
    let mut probes = 0usize;
    if probe(state, provider, key_id, job, top, &mut probes).await? == "accepted" {
        return Ok(ContextProbeResult {
            fits_advertised: true,
            lower_bound: top,
            upper_bound: None,
        });
    }
    // Overflow at the top. A window at or below the floor needs no search:
    // nothing above the floor can fit.
    if top <= SEARCH_FLOOR {
        return Ok(ContextProbeResult {
            fits_advertised: false,
            lower_bound: 0,
            upper_bound: Some(top),
        });
    }
    let mut lo = SEARCH_FLOOR;
    let mut hi = top;
    if probe(state, provider, key_id, job, lo, &mut probes).await? == "rejected_overflow" {
        // Even the floor overflows: the real window is below it.
        return Ok(ContextProbeResult {
            fits_advertised: false,
            lower_bound: 0,
            upper_bound: Some(lo),
        });
    }
    while hi - lo > SEARCH_PRECISION && probes < MAX_PROBES {
        let mid = lo + (hi - lo) / 2;
        if probe(state, provider, key_id, job, mid, &mut probes).await? == "accepted" {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(ContextProbeResult {
        fits_advertised: false,
        lower_bound: lo,
        upper_bound: Some(hi),
    })
}

/// Sends one filler probe and records its step. A plain error (selection
/// failure or a non-overflow upstream rejection) ends the ladder with that
/// error; a cancellation accepted before this call ends it with the sentinel.
async fn probe(
    state: &crate::server::AppState,
    provider: &crate::Provider,
    key_id: Option<i64>,
    job: &ContextProbeJob,
    tokens: i64,
    probes: &mut usize,
) -> Result<&'static str, String> {
    if job.is_cancelled() {
        return Err(CANCELLED.to_string());
    }
    *probes += 1;
    let outcome =
        match crate::probe::probe_context_for(state, provider, &job.model, &filler(tokens), key_id)
            .await
        {
            Ok(outcome) => outcome,
            Err(message) => {
                job.record(ProbeStep {
                    tokens,
                    outcome: "error",
                    latency_ms: 0,
                    error: Some(message.clone()),
                });
                return Err(message);
            }
        };
    let verdict = verdict(&outcome);
    job.record(ProbeStep {
        tokens,
        outcome: verdict,
        latency_ms: outcome.latency_ms,
        error: outcome.error.clone(),
    });
    if verdict == "error" {
        return Err(outcome
            .error
            .unwrap_or_else(|| "context probe failed".to_string()));
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::{
        CANCELLED, ContextProbeJob, ContextProbeJobs, ContextProbeResult, ProbeWorker, filler,
        verdict,
    };

    fn outcome(
        ok: bool,
        status_code: Option<u16>,
        error: Option<&str>,
        truncated: bool,
    ) -> crate::probe::ProbeOutcome {
        crate::probe::ProbeOutcome {
            ok,
            latency_ms: 1,
            endpoint: "chat",
            error: error.map(str::to_string),
            status_code,
            reply: None,
            full_reply: None,
            response_ms: None,
            truncated,
            effective_model: String::new(),
            headers: Vec::new(),
            proxy_health: None,
        }
    }

    #[test]
    fn filler_is_repeated_data_plus_the_reply_instruction() {
        assert_eq!(filler(0), "Reply OK.");
        assert_eq!(filler(3), "data data data Reply OK.");
        assert_eq!(filler(1024).matches("data ").count(), 1024);
        assert!(filler(1024).ends_with("Reply OK."));
    }

    #[test]
    fn verdict_accepts_success_even_when_the_output_was_truncated() {
        assert_eq!(verdict(&outcome(true, None, None, false)), "accepted");
        assert_eq!(verdict(&outcome(true, None, None, true)), "accepted");
    }

    #[test]
    fn verdict_needs_both_an_overflow_status_and_marker() {
        for status in [400, 413, 422] {
            for marker in [
                "context_length_exceeded",
                "This model's maximum context length is 8192 tokens",
                "the input exceeds the model limit",
                "Please reduce the length of the messages",
                "max_model_len is 4096",
                "INPUT IS TOO LONG",
            ] {
                assert_eq!(
                    verdict(&outcome(false, Some(status), Some(marker), false)),
                    "rejected_overflow",
                    "{status} {marker}"
                );
            }
        }
        // Right status, unrelated message: a plain error, not an overflow.
        assert_eq!(
            verdict(&outcome(
                false,
                Some(400),
                Some("unknown field `temperature`"),
                false
            )),
            "error"
        );
        // Overflow words on a server error are not an input rejection.
        assert_eq!(
            verdict(&outcome(
                false,
                Some(500),
                Some("context length exceeded"),
                false
            )),
            "error"
        );
        // Transport failures carry no status at all.
        assert_eq!(
            verdict(&outcome(false, None, Some("context length"), false)),
            "error"
        );
    }

    #[test]
    fn a_job_reports_its_ladder_and_result() {
        let job = ContextProbeJob::new(7, "gpt-a".into(), 128_000);
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "probing");
        assert_eq!(snapshot.provider_id, 7);
        assert_eq!(snapshot.model, "gpt-a");
        assert_eq!(snapshot.advertised_tokens, 128_000);
        assert!(snapshot.probes.is_empty());
        assert!(snapshot.result.is_none() && snapshot.error.is_none());
        assert!(job.is_running());
        assert!(ContextProbeJobs::default().running().is_none());
        assert!(ContextProbeJobs::default().get().is_none());

        job.record(super::ProbeStep {
            tokens: 127_936,
            outcome: "rejected_overflow",
            latency_ms: 12,
            error: Some("context_length_exceeded".into()),
        });
        let result = ContextProbeResult {
            fits_advertised: false,
            lower_bound: 32_000,
            upper_bound: Some(36_000),
        };
        job.finish(Ok(result));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "done");
        assert_eq!(snapshot.probes.len(), 1);
        assert_eq!(snapshot.probes[0].tokens, 127_936);
        assert_eq!(snapshot.result.unwrap().lower_bound, 32_000);
        assert!(snapshot.error.is_none());
        assert!(!job.is_running());
        // A finished job can neither be cancelled nor finished again.
        assert!(!job.try_cancel());
        job.finish(Err("late failure".into()));
        assert_eq!(job.snapshot().phase, "done");
    }

    #[test]
    fn cancellation_and_the_final_outcome_have_one_winner() {
        let cancelled = ContextProbeJob::new(1, "m".into(), 8_192);
        assert!(cancelled.try_cancel());
        assert!(cancelled.is_cancelled());
        // A result computed after the cancellation is reported as cancelled.
        cancelled.finish(Ok(ContextProbeResult {
            fits_advertised: true,
            lower_bound: 8_128,
            upper_bound: None,
        }));
        let snapshot = cancelled.snapshot();
        assert_eq!(snapshot.phase, "cancelled");
        assert_eq!(snapshot.error.as_deref(), Some(CANCELLED));
        assert!(snapshot.result.is_none());
        assert!(!cancelled.try_cancel());

        let failed = ContextProbeJob::new(1, "m".into(), 8_192);
        failed.finish(Err("upstream exploded".into()));
        assert!(!failed.try_cancel());
        let snapshot = failed.snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.error.as_deref(), Some("upstream exploded"));
        assert!(snapshot.result.is_none());
    }

    #[test]
    fn a_dropped_worker_releases_the_slot() {
        let job = ContextProbeJob::new(1, "m".into(), 8_192);
        {
            let _worker = ProbeWorker(job.clone());
        }
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.error.as_deref(), Some("context probe interrupted"));
        assert!(!job.is_running());
    }
}
