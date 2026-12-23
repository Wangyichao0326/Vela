//! Lossless `SQLite` JSON serialization for [`RunOutcome`] and [`SystemError`].

use serde::{Deserialize, Serialize};
use vela_protocol::{
    BusError, CancelReason, FinishReason, ProfileId, RunOutcome, RunStatus, SessionId, SystemError,
    TokenUsage,
};

#[derive(Serialize, Deserialize)]
enum PersistedBusError {
    NoHandler { opcode_name: String },
    OpcodeConflict { opcode_name: String },
    MailboxClosed { target: String },
    BackpressureTimeout { target: String },
    ReplyDropped { opcode_name: String },
}

#[derive(Serialize, Deserialize)]
enum PersistedSystemError {
    SessionBusy(String),
    SessionNotFound(SessionId),
    ProfileNotFound(ProfileId),
    ModelProviderError {
        provider: Option<String>,
        message: String,
    },
    SkillActivation(String),
    ContextOverflow(String),
    StorageError(String),
    BusError(PersistedBusError),
    MaxStepsExceeded {
        max_steps: u32,
    },
    RunTimeout(String),
}

#[derive(Serialize, Deserialize)]
enum PersistedRunOutcome {
    Completed {
        total_steps: u32,
        total_usage: TokenUsage,
        finish_reason: FinishReason,
        truncated: bool,
    },
    Failed {
        error: PersistedSystemError,
        total_steps: u32,
    },
    Cancelled {
        reason: CancelReason,
        total_steps: u32,
    },
}

pub(super) const fn encode_run_status(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "Running",
        RunStatus::Completed => "Completed",
        RunStatus::Failed => "Failed",
        RunStatus::Cancelled => "Cancelled",
    }
}

pub(super) fn decode_run_status(raw: &str) -> rusqlite::Result<RunStatus> {
    match raw {
        "Running" => Ok(RunStatus::Running),
        "Completed" => Ok(RunStatus::Completed),
        "Failed" => Ok(RunStatus::Failed),
        "Cancelled" => Ok(RunStatus::Cancelled),
        other => {
            let err = std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown run status: {other}"),
            );
            Err(rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(err),
            ))
        }
    }
}

pub(super) fn encode_run_outcome(outcome: &RunOutcome) -> Result<String, SystemError> {
    let persisted = match outcome {
        RunOutcome::Completed {
            total_steps,
            total_usage,
            finish_reason,
            truncated,
        } => PersistedRunOutcome::Completed {
            total_steps: *total_steps,
            total_usage: *total_usage,
            finish_reason: finish_reason.clone(),
            truncated: *truncated,
        },
        RunOutcome::Failed { error, total_steps } => PersistedRunOutcome::Failed {
            error: to_persisted_sys_err(error),
            total_steps: *total_steps,
        },
        RunOutcome::Cancelled {
            reason,
            total_steps,
        } => PersistedRunOutcome::Cancelled {
            reason: *reason,
            total_steps: *total_steps,
        },
    };
    serde_json::to_string(&persisted).map_err(|err| SystemError::StorageError(err.to_string()))
}

pub(super) fn decode_run_outcome(json: &str) -> rusqlite::Result<RunOutcome> {
    let persisted: PersistedRunOutcome = serde_json::from_str(json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(match persisted {
        PersistedRunOutcome::Completed {
            total_steps,
            total_usage,
            finish_reason,
            truncated,
        } => RunOutcome::Completed {
            total_steps,
            total_usage,
            finish_reason,
            truncated,
        },
        PersistedRunOutcome::Failed { error, total_steps } => RunOutcome::Failed {
            error: from_persisted_sys_err(error),
            total_steps,
        },
        PersistedRunOutcome::Cancelled {
            reason,
            total_steps,
        } => RunOutcome::Cancelled {
            reason,
            total_steps,
        },
    })
}

fn to_persisted_sys_err(err: &SystemError) -> PersistedSystemError {
    match err {
        SystemError::SessionBusy(msg) => PersistedSystemError::SessionBusy(msg.clone()),
        SystemError::SessionNotFound(id) => PersistedSystemError::SessionNotFound(id.clone()),
        SystemError::ProfileNotFound(id) => PersistedSystemError::ProfileNotFound(id.clone()),
        SystemError::ModelProviderError { provider, message } => {
            PersistedSystemError::ModelProviderError {
                provider: provider.clone(),
                message: message.clone(),
            }
        }
        SystemError::SkillActivation(msg) => PersistedSystemError::SkillActivation(msg.clone()),
        SystemError::ContextOverflow(msg) => PersistedSystemError::ContextOverflow(msg.clone()),
        SystemError::StorageError(msg) => PersistedSystemError::StorageError(msg.clone()),
        SystemError::BusError(bus_err) => {
            PersistedSystemError::BusError(to_persisted_bus_err(bus_err))
        }
        SystemError::MaxStepsExceeded { max_steps } => PersistedSystemError::MaxStepsExceeded {
            max_steps: *max_steps,
        },
        SystemError::RunTimeout(msg) => PersistedSystemError::RunTimeout(msg.clone()),
    }
}

fn to_persisted_bus_err(err: &BusError) -> PersistedBusError {
    match err {
        BusError::NoHandler { opcode_name } => PersistedBusError::NoHandler {
            opcode_name: opcode_name.clone(),
        },
        BusError::OpcodeConflict { opcode_name } => PersistedBusError::OpcodeConflict {
            opcode_name: opcode_name.clone(),
        },
        BusError::MailboxClosed { target } => PersistedBusError::MailboxClosed {
            target: target.clone(),
        },
        BusError::BackpressureTimeout { target } => PersistedBusError::BackpressureTimeout {
            target: target.clone(),
        },
        BusError::ReplyDropped { opcode_name } => PersistedBusError::ReplyDropped {
            opcode_name: opcode_name.clone(),
        },
    }
}

fn from_persisted_sys_err(err: PersistedSystemError) -> SystemError {
    match err {
        PersistedSystemError::SessionBusy(msg) => SystemError::SessionBusy(msg),
        PersistedSystemError::SessionNotFound(id) => SystemError::SessionNotFound(id),
        PersistedSystemError::ProfileNotFound(id) => SystemError::ProfileNotFound(id),
        PersistedSystemError::ModelProviderError { provider, message } => {
            SystemError::ModelProviderError { provider, message }
        }
        PersistedSystemError::SkillActivation(msg) => SystemError::SkillActivation(msg),
        PersistedSystemError::ContextOverflow(msg) => SystemError::ContextOverflow(msg),
        PersistedSystemError::StorageError(msg) => SystemError::StorageError(msg),
        PersistedSystemError::BusError(bus_err) => {
            SystemError::BusError(from_persisted_bus_err(bus_err))
        }
        PersistedSystemError::MaxStepsExceeded { max_steps } => {
            SystemError::MaxStepsExceeded { max_steps }
        }
        PersistedSystemError::RunTimeout(msg) => SystemError::RunTimeout(msg),
    }
}

fn from_persisted_bus_err(err: PersistedBusError) -> BusError {
    match err {
        PersistedBusError::NoHandler { opcode_name } => BusError::NoHandler { opcode_name },
        PersistedBusError::OpcodeConflict { opcode_name } => {
            BusError::OpcodeConflict { opcode_name }
        }
        PersistedBusError::MailboxClosed { target } => BusError::MailboxClosed { target },
        PersistedBusError::BackpressureTimeout { target } => {
            BusError::BackpressureTimeout { target }
        }
        PersistedBusError::ReplyDropped { opcode_name } => BusError::ReplyDropped { opcode_name },
    }
}
