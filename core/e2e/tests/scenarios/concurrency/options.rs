//! Load dimensions and the case-local limits needed to reach them.

use std::env::{self, VarError};
use std::num::NonZeroUsize;
use std::time::Duration;

use core_e2e::{CaseDefinitionError, TestConfigOverride};

const CONCURRENCY: &str = "VELA_E2E_LOAD_CONCURRENCY";
const SESSIONS: &str = "VELA_E2E_LOAD_SESSIONS";
const TIMEOUT: &str = "VELA_E2E_LOAD_TIMEOUT_SECS";

#[derive(Clone, Copy)]
pub(super) struct Load {
    pub(super) concurrency: u32,
    pub(super) sessions: u32,
    pub(super) timeout: Duration,
}

impl Load {
    pub(super) fn read() -> Result<Self, CaseDefinitionError> {
        let concurrency = setting(CONCURRENCY, 8, 2)?;
        let sessions = setting(SESSIONS, concurrency, concurrency)?;
        let default_timeout = if sessions <= 8 { 30 } else { 240 };
        let timeout = Duration::from_secs(u64::from(setting(TIMEOUT, default_timeout, 1)?));
        Ok(Self {
            concurrency,
            sessions,
            timeout,
        })
    }

    pub(super) fn config(self) -> Result<TestConfigOverride, CaseDefinitionError> {
        let concurrency = self.concurrency;
        let timeout = self.timeout.as_secs();
        let gateway_queue = self.queue_capacity(16, 256)?;
        TestConfigOverride::from_toml(&format!(
            "[core]\nmax_active_runs = {concurrency}\n\
             [providers.mock]\nmax_concurrent_requests = {concurrency}\n\
             max_queued_requests = {concurrency}\nmax_retries = 0\ntimeout_secs = {timeout}\n\
             [gateway]\nconnection_queue_capacity = {gateway_queue}"
        ))
    }

    pub(super) fn waves(self) -> impl Iterator<Item = (u32, std::ops::Range<u32>)> {
        let width = self.concurrency;
        (0..self.sessions)
            .step_by(width as usize)
            .map(move |start| {
                let end = start.saturating_add(width).min(self.sessions);
                (start / width + 1, start..end)
            })
    }

    pub(super) fn queue_capacity(
        self,
        per_session: usize,
        minimum: usize,
    ) -> Result<NonZeroUsize, CaseDefinitionError> {
        (self.concurrency as usize)
            .checked_mul(per_session)
            .and_then(|capacity| NonZeroUsize::new(capacity.max(minimum)))
            .ok_or_else(|| CaseDefinitionError {
                location: CONCURRENCY.into(),
                message: "concurrency exceeds the queue capacity range".into(),
            })
    }
}

fn setting(name: &str, default: u32, minimum: u32) -> Result<u32, CaseDefinitionError> {
    match env::var(name) {
        Ok(value) => value.parse().ok().filter(|value| *value >= minimum),
        Err(VarError::NotPresent) => Some(default),
        Err(VarError::NotUnicode(_)) => None,
    }
    .ok_or_else(|| CaseDefinitionError {
        location: name.into(),
        message: format!("expected an integer between {minimum} and {}", u32::MAX),
    })
}
