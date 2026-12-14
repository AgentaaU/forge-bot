//! Host pressure gates new child workers and automatic parent reassessments.
use super::*;
use crate::load::{self, Decision, Readings};
use crate::session::LoadRecheck;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub(super) enum Eligibility {
    Ready,
    Held,
    Sampling,
}

pub(super) struct Gate {
    sampler: Arc<dyn Fn() -> Readings + Send + Sync>,
    sample: JoinSet<(Readings, std::time::Instant)>,
    retry_at: Instant,
}

impl Gate {
    pub(super) fn new(sampler: impl Fn() -> Readings + Send + Sync + 'static) -> Self {
        Self {
            sampler: Arc::new(sampler),
            sample: JoinSet::new(),
            retry_at: Instant::now(),
        }
    }

    pub(super) fn sampling(&self) -> bool {
        !self.sample.is_empty()
    }

    pub(super) fn eligibility(
        &mut self,
        inner: &Inner,
        key: &str,
        job: &Job,
        clear: bool,
    ) -> Eligibility {
        let now = Instant::now();
        if let Some(check) = &job.load_recheck {
            if now < check.due || inner.admissions.lock().unwrap().contains_key(key) {
                return Eligibility::Held;
            }
        } else if !inner
            .user_for(job.user_id.as_deref())
            .is_ok_and(|user| inner.child_dispatch(&job.message, user.role))
        {
            return Eligibility::Ready;
        }
        if clear {
            return Eligibility::Ready;
        }
        if now < self.retry_at {
            return Eligibility::Held;
        }
        if !self.sampling() {
            let sample = self.sampler.clone();
            self.sample
                .spawn_blocking(move || (sample(), std::time::Instant::now()));
        }
        Eligibility::Sampling
    }

    pub(super) async fn result(&mut self) -> bool {
        // A slow live follow-up can delay the scheduler while sampling
        // finishes. Never launch on a result older than the retry interval.
        let report = match self.sample.join_next().await {
            Some(Ok((_, at))) if at.elapsed() >= load::RETRY => return false,
            Some(Ok((readings, _))) => readings.evaluate(),
            _ => Readings::default().evaluate(),
        };
        if !report.warnings.is_empty() {
            tracing::warn!(warnings = ?report.warnings, "missing or invalid host load readings");
        }
        if report.decision == Decision::Hold {
            tracing::info!(reasons = ?report.reasons, "waiting for host capacity");
            self.retry_at = Instant::now() + load::RETRY;
            return false;
        }
        true
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Deferral {
    defer: String,
}

fn requests_recheck(role: UserRole, outcome: &AgentOutcome) -> bool {
    let answer = outcome
        .final_answer
        .as_deref()
        .unwrap_or(&outcome.summary)
        .trim();
    role == UserRole::Orchestrator
        && outcome.success
        && answer.starts_with('{')
        && serde_json::from_str::<Deferral>(answer).is_ok_and(|result| result.defer == "host_load")
}

impl Inner {
    pub(super) fn child_dispatch(&self, message: &ForgeMessage, role: UserRole) -> bool {
        role == UserRole::Default && self.requester_role(message) == Some(UserRole::Orchestrator)
    }

    pub(super) fn discard_recheck(&self, job: &Job) {
        if let Err(error) = self.sessions.remove_job(job.pending_id()) {
            tracing::warn!(%error, "could not remove superseded load recheck");
        }
    }

    pub(super) fn defer_for_load(&self, job: &Job, outcome: &AgentOutcome) -> bool {
        if !self
            .user_for(job.user_id.as_deref())
            .is_ok_and(|user| requests_recheck(user.role, outcome))
        {
            return false;
        }
        let mut next = job.clone();
        next.load_recheck = Some(LoadRecheck {
            checkpoint: job.pending_id(),
            due: Instant::now() + load::RETRY,
        });
        next.id = Uuid::new_v4();
        next.status_comment = None;
        next.waiting = false;
        next.mention.message = "Resume after a host load hold. Reassess the parent checklist and current child issues before dispatching remaining work.".into();
        if let Err(error) = self.sessions.save_job(&next) {
            // Keep the original pending record for restart and still schedule
            // the recheck in memory if atomic replacement failed.
            tracing::error!(%error, "could not checkpoint load recheck");
        }
        self.deferred
            .lock()
            .unwrap()
            .insert(job.session_key(), next);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_successful_orchestrator_final_answer_can_defer() {
        let marker = r#"{"defer":"host_load"}"#;
        let mut outcome = AgentOutcome::success(marker, Duration::ZERO);
        assert!(!requests_recheck(UserRole::Default, &outcome));
        assert!(requests_recheck(UserRole::Orchestrator, &outcome));
        for answer in [
            "",
            "done",
            r#"["host_load"]"#,
            r#"{"defer":"host_load","other":true}"#,
            r#"{"defer":"merge"}"#,
        ] {
            outcome.final_answer = Some(answer.into());
            assert!(!requests_recheck(UserRole::Orchestrator, &outcome));
        }
        outcome.final_answer = Some(marker.into());
        outcome.summary = "Progress followed by a hold".into();
        assert!(requests_recheck(UserRole::Orchestrator, &outcome));
        outcome.success = false;
        assert!(!requests_recheck(UserRole::Orchestrator, &outcome));
    }
}
