//! Core types for async job tracking.
//!
//! These types exist as a seam for Phase 4's HTTP endpoints (`POST /v1/documents/async`
//! and `GET /v1/jobs/{id}`). Nothing in the repo produces job state today; this module
//! establishes the vocabulary before the endpoints build on it so they are not
//! retrofitting a design onto a finished API surface.

use serde::{Deserialize, Serialize};

/// Lifecycle state of an async document-processing job.
///
/// The only legal progressions are `Queued → Running → Succeeded` and
/// `Queued → Running → Failed`. The `transition` method on [`super::store::JobStore`]
/// enforces this atomically: two workers racing to claim a `Queued` job will both call
/// `transition(id, Queued, Running)` and exactly one will succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Job has been accepted and is waiting for a worker to claim it.
    Queued,
    /// A worker has claimed the job and is processing it.
    Running,
    /// Processing completed successfully; `result_json` is populated.
    Succeeded,
    /// Processing failed; `error` carries the reason.
    Failed,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for JobStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(JobStatus::Queued),
            "running" => Ok(JobStatus::Running),
            "succeeded" => Ok(JobStatus::Succeeded),
            "failed" => Ok(JobStatus::Failed),
            other => Err(format!("unknown job status '{other}'")),
        }
    }
}

/// An async document-processing job.
///
/// Created by [`super::store::JobStore::create`] and updated atomically via
/// `transition`, `finish`, and `fail`. Callers that need to stream progress or
/// implement retries should poll `get` — no push notification mechanism is defined
/// here, because no consumer exists yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    /// Stable identifier — UUID v4, assigned on creation.
    pub id: String,
    /// Current lifecycle state.
    pub status: JobStatus,
    /// RFC 3339 timestamp when the job was created.
    pub created_at: String,
    /// RFC 3339 timestamp of the most recent status change.
    pub updated_at: String,
    /// Serialised result payload from the pipeline, populated on `Succeeded`.
    ///
    /// Stored as opaque JSON so the store layer does not depend on the pipeline's
    /// result type — a store that names `HaciendaResult` cannot be reused by any other
    /// pipeline, and `Arc<dyn JobStore>` cannot be generic. See plan D5.
    pub result_json: Option<String>,
    /// Human-readable failure reason, populated on `Failed`.
    pub error: Option<String>,
    /// Serialised, pipeline-defined progress payload, updated in place by
    /// `JobStore::update_progress` while the job is `Running`.
    ///
    /// Opaque JSON for the same reason as `result_json`: the store layer must
    /// not depend on any one pipeline's progress shape. `None` until the
    /// pipeline reports its first progress update; a job that never reports
    /// progress (e.g. `/v1/documents/async`) simply never sets this field.
    #[serde(default)]
    pub progress_json: Option<String>,
    /// Principal that created the job.
    ///
    /// `None` means the job was submitted by a trusted in-process caller (CLI,
    /// desktop app, test) — mirroring `Caller::Trusted` / `Caller::principal_id()`.
    /// The transport layer uses this to return 404 rather than 403 to a tenant who
    /// requests another tenant's job, preventing IDOR (OWASP A01). The store
    /// records the value; enforcement is the transport's responsibility.
    pub owner: Option<String>,
    /// The tenant this job belongs to (S1). Unlike `owner` (a principal *within* a
    /// tenant, optional for trusted callers), every job has exactly one tenant —
    /// `Caller::Trusted`'s `tenant_ctx()` resolves to the `default` tenant, the same
    /// one every pre-S1 job is attributed to.
    ///
    /// Defaulted on deserialize (mirroring `review::types::ReviewQueueItem::tenant_id`):
    /// `Job` is not currently persisted via `serde_json` in any production backend, but
    /// carrying the same default keeps the type safe to serialize/deserialize should a
    /// future store do so.
    #[serde(default = "Job::default_tenant_id")]
    pub tenant_id: String,
}

impl Job {
    /// Returns [`DEFAULT_TENANT`](crate::tenancy::DEFAULT_TENANT) for records written
    /// before `tenant_id` existed. Language bindings call this after deserialising a
    /// legacy job, so the fallback belongs on the public method rather than only on
    /// the field's `serde` attribute.
    pub fn default_tenant_id() -> String {
        crate::tenancy::DEFAULT_TENANT.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::Job;

    #[test]
    fn legacy_job_without_tenant_id_defaults_to_default_tenant() {
        let job: Job = serde_json::from_str(
            r#"{"id":"job-1","status":"queued","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}"#,
        )
        .expect("legacy job should deserialize");

        assert_eq!(job.tenant_id, crate::tenancy::DEFAULT_TENANT);
    }
}
