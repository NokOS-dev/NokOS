//! Audit records of changes made through the management API (ADR-011, #52
//! decision 10: in the nokd log until Phase 4). Every change is recorded,
//! including refused and failed ones.

use nok_telemetry::AUDIT;
use tonic::Status;

use crate::auth::{Caller, Role};

/// One change, from the check of its caller to its outcome.
#[derive(Debug)]
pub struct Audit {
    user: String,
    role: Role,
    remote: String,
    action: &'static str,
    /// What it acts on, such as a container ID. From the client: logged
    /// with escapes.
    object: String,
}

impl Audit {
    /// Checks that the caller has `role`; records a refusal.
    pub fn begin(
        caller: Result<(Caller, String), Status>,
        role: Role,
        action: &'static str,
        object: &str,
    ) -> Result<Self, Status> {
        let (caller, remote) = caller.inspect_err(|e| {
            tracing::warn!(
                target: AUDIT, action, object = ?object, outcome = "refused",
                reason = e.message(), "change"
            );
        })?;
        let audit = Self {
            user: caller.name.clone(),
            role: caller.role,
            remote,
            action,
            object: object.to_owned(),
        };
        caller
            .require(role)
            .inspect_err(|e| audit.record("refused", e.message()))?;
        Ok(audit)
    }

    pub fn record(&self, outcome: &str, reason: &str) {
        tracing::info!(
            target: AUDIT, user = self.user, role = ?self.role, remote = self.remote,
            action = self.action, object = ?self.object, outcome, reason, "change"
        );
    }

    /// A request that does not pass the checks: refused.
    pub fn check<T, E: std::fmt::Display + Into<Status>>(
        &self,
        checked: Result<T, E>,
    ) -> Result<T, Status> {
        checked.map_err(|e| {
            self.record("refused", &e.to_string());
            e.into()
        })
    }

    /// The outcome of a change that was carried out.
    pub fn finish<T, E: std::fmt::Display + Into<Status>>(
        &self,
        result: Result<T, E>,
    ) -> Result<T, Status> {
        match result {
            Ok(value) => {
                self.record("done", "");
                Ok(value)
            }
            Err(e) => {
                self.record("failed", &e.to_string());
                Err(e.into())
            }
        }
    }
}
