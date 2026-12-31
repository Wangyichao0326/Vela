//! Integration tests for `vela-protocol` primitives, validation, and contracts.

use std::error::Error;

use vela_protocol::contracts::config::ConfigUpdated;
use vela_protocol::contracts::model::{ModelStreamReset, ModelTextDelta};
use vela_protocol::contracts::tool::{DELEGATE_TASK, ToolFinished, WORKER_TOOL};
use vela_protocol::{
    ContentPart, ConversationMessage, Event, EventDeliveryClass, MessageRole, ModelErrorCode,
    ModelFacingError, PolicyMode, ProfileId, RunId, SecretString, SessionId, StepIndex, StepRecord,
    StepStatus, StepValidationError, TokenUsage, ToolArguments, ToolCall, ToolCallId, ToolFilter,
    ToolOutcome, ToolResult, TraceContext,
};

#[test]
fn id_validation_and_serde_reject_invalid_values() -> Result<(), Box<dyn Error>> {
    assert!(SessionId::new("").is_err());
    assert!(SessionId::new("   ").is_err());
    assert!(StepIndex::new(0).is_err());

    let step1 = StepIndex::FIRST;
    assert_eq!(step1.as_u32(), 1);
    let step2 = step1.next().ok_or("expected next step")?;
    assert_eq!(step2.as_u32(), 2);

    let session = SessionId::new("sess-1")?;
    let json = serde_json::to_string(&session)?;
    assert_eq!(json, "\"sess-1\"");
    let decoded: SessionId = serde_json::from_str(&json)?;
    assert_eq!(decoded, session);

    assert!(serde_json::from_str::<ProfileId>("\"  \"").is_err());
    assert!(serde_json::from_str::<StepIndex>("0").is_err());
    Ok(())
}

#[test]
fn secret_string_redacts_debug_output() {
    let secret = SecretString::new("sk-live-very-secret-token");
    let debug_str = format!("{secret:?}");
    assert!(!debug_str.contains("sk-live"));
    assert!(debug_str.contains("***"));
    assert_eq!(secret.expose(), "sk-live-very-secret-token");
}

#[test]
fn trace_context_effective_root_session_fallback() -> Result<(), Box<dyn Error>> {
    let sess = SessionId::new("child-sess")?;
    let root = SessionId::new("root-sess")?;

    let without_root = TraceContext::new().with_session_id(sess.clone());
    assert_eq!(without_root.effective_root_session_id(), Some(&sess));

    let with_root = without_root.with_root_session_id(root.clone());
    assert_eq!(with_root.effective_root_session_id(), Some(&root));
    Ok(())
}

#[test]
fn step_record_pairing_validation() -> Result<(), Box<dyn Error>> {
    let run_id = RunId::new("run-1")?;
    let call_a = ToolCallId::new("call-a")?;
    let call_b = ToolCallId::new("call-b")?;

    let valid_step = StepRecord {
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        assistant_message: ConversationMessage::assistant(
            vec![ContentPart::Text("checking".to_owned())],
            vec![ToolCall {
                id: call_a.clone(),
                name: "shell".to_owned(),
                arguments: ToolArguments::Valid(serde_json::json!({"command": "cat a.rs"})),
            }],
        ),
        tool_results: vec![ToolResult::success(
            call_a.clone(),
            "shell",
            "fn main() {}",
            None,
        )],
        usage: TokenUsage::default(),
        status: StepStatus::Complete,
    };
    valid_step.validate_pairing()?;

    let mut wrong_role = valid_step.clone();
    wrong_role.assistant_message.role = MessageRole::User;
    assert_eq!(
        wrong_role.validate_pairing(),
        Err(StepValidationError::InvalidAssistantRole)
    );

    let mut missing_result = valid_step.clone();
    missing_result.tool_results.clear();
    assert_eq!(
        missing_result.validate_pairing(),
        Err(StepValidationError::ToolCountMismatch {
            expected: 1,
            actual: 0
        })
    );

    let mut mismatched_id = valid_step;
    mismatched_id.tool_results = vec![ToolResult::from_error(
        call_b,
        "shell",
        ModelFacingError::tool_exec_failed("not found", false),
    )];
    assert_eq!(
        mismatched_id.validate_pairing(),
        Err(StepValidationError::ToolCallIdMismatch { index: 0 })
    );

    let err_res = ToolResult::from_error(
        call_a,
        "shell",
        ModelFacingError::new(ModelErrorCode::PolicyDenied, "denied by rule", false),
    );
    assert!(err_res.is_error());
    Ok(())
}

#[test]
fn tool_filter_tighten_and_policy_mode_strictness() {
    let allow_ab = ToolFilter::Allow(vec!["files".into(), "edit".into(), "web_search".into()]);
    let deny_edit = ToolFilter::Deny(vec!["edit".into()]);
    let tightened = allow_ab.tighten(&deny_edit);
    assert!(tightened.allows("files"));
    assert!(tightened.allows("web_search"));
    assert!(!tightened.allows("edit"));
    assert!(!tightened.allows("shell"));

    let deny_shell = ToolFilter::Deny(vec!["shell".into()]);
    let both_denied = deny_edit.tighten(&deny_shell);
    assert!(!both_denied.allows("edit"));
    assert!(!both_denied.allows("shell"));
    assert!(both_denied.allows("files"));

    assert_eq!(
        PolicyMode::FullAuto.strictest(PolicyMode::WorkspaceAuto),
        PolicyMode::WorkspaceAuto
    );
    assert_eq!(
        PolicyMode::WorkspaceAuto.strictest(PolicyMode::Interactive),
        PolicyMode::Interactive
    );
}

#[test]
fn token_usage_accumulate_and_event_delivery_classes() {
    let mut total = TokenUsage {
        input_tokens: 100,
        output_tokens: 20,
        cached_tokens: Some(40),
        cache_write_tokens: None,
        reasoning_tokens: Some(5),
    };
    total.accumulate(&TokenUsage {
        input_tokens: 50,
        output_tokens: 10,
        cached_tokens: None,
        cache_write_tokens: Some(15),
        reasoning_tokens: Some(7),
    });
    assert_eq!(total.input_tokens, 150);
    assert_eq!(total.output_tokens, 30);
    assert_eq!(total.cached_tokens, Some(40));
    assert_eq!(total.cache_write_tokens, Some(15));
    assert_eq!(total.reasoning_tokens, Some(12));

    let delta = ModelTextDelta {
        delta: "hi".into(),
        attempt: 1,
    };
    assert_eq!(delta.delivery_class(), EventDeliveryClass::DroppableDelta);

    let reset = ModelStreamReset {
        failed_attempt: 1,
        next_attempt: 2,
        reason: "eof".into(),
    };
    assert_eq!(reset.delivery_class(), EventDeliveryClass::CriticalState);

    let cfg = ConfigUpdated {
        revision: 2,
        changed_sections: Vec::new(),
    };
    assert_eq!(cfg.delivery_class(), EventDeliveryClass::CriticalState);
}

#[test]
fn delegate_output_summary_keeps_the_full_child_report() -> Result<(), Box<dyn Error>> {
    let call_id = ToolCallId::new("call-1")?;
    let report = "r".repeat(300);
    let outcome = ToolOutcome::Success {
        report: None,
        content: report.clone(),
        metadata: None,
    };
    for name in [WORKER_TOOL, DELEGATE_TASK] {
        let finished = ToolFinished::from_outcome(&call_id, name, &outcome);
        assert_eq!(finished.output_summary, report, "{name}");
        assert!(!finished.output_summary.ends_with("..."), "{name}");
    }
    Ok(())
}

#[test]
fn ordinary_output_summary_stays_bounded() -> Result<(), Box<dyn Error>> {
    let call_id = ToolCallId::new("call-2")?;
    let outcome = ToolOutcome::Success {
        report: None,
        content: "x".repeat(300),
        metadata: None,
    };
    let finished = ToolFinished::from_outcome(&call_id, "shell", &outcome);
    assert_eq!(finished.output_summary, format!("{}...", "x".repeat(240)));
    Ok(())
}

#[test]
fn stale_filesystem_stays_generic_but_says_the_call_can_be_retried() {
    let error = vela_protocol::contracts::filesystem::stale_filesystem();
    assert_eq!(error.code, ModelErrorCode::ToolExecFailed);
    assert!(error.retryable);
    assert!(
        error.message.contains("stale_filesystem:")
            && error.message.contains("Retry the same call once")
            && error.message.contains("nothing was changed"),
        "{}",
        error.message
    );
}
