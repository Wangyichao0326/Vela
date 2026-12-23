use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::spawn_blocking;
use tokio::time::timeout_at;
use vela_core::prelude::{
    MapEnv, PolicyMode, SessionBackend, VelaCore, VelaEventKind, VelaInbound, VelaOptions,
    VelaReply,
};
use vela_core::protocol::contracts::config::ConfigGetModels;
use vela_core::protocol::contracts::orchestrator::SetPolicyMode;

use super::{TestResult, deadline, exchange, reports};
use crate::adapters::CORE_SLOT;
use crate::{
    CaseReporter, EventFilter, EventKind, ModelExchange, ModelMock, ModelResponse, ModelStreamEnd,
    TestClient, ToolCallScript,
};

fn mode_exchanges() -> TestResult<[ModelExchange; 3]> {
    let write = |id: &str| {
        ToolCallScript::new(
            id,
            "edit",
            [r#"{"ops":[{"id":"create","path":"live-mode.txt","content":"written"}]}"#],
        )
    };
    Ok([
        exchange(
            "tool",
            "write the file",
            ModelResponse::tool_calls([write("write-live-mode")?]),
        ),
        exchange(
            "fresh-plan",
            "write the file",
            ModelResponse::tool_calls([write("retry-write")?]),
        ),
        exchange(
            "answer",
            "write the file",
            ModelResponse::text_sse(["Done"]),
        ),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_core_retries_disconnected_stream_and_closes_canceled_response() -> TestResult {
    let _exclusive_core = CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let (batch, events) = reports(directory.path())?;
    let mock = ModelMock::start(
        [
            exchange(
                "interrupted",
                "retry this",
                ModelResponse::disconnect_after(1),
            ),
            exchange("retry", "retry this", ModelResponse::text_sse(["retried"])),
            exchange(
                "paused",
                "pause this",
                ModelResponse::pause_after(["partial"], "release"),
            ),
        ],
        events.clone(),
    )
    .await?;
    let options = options(directory.path(), &mock)?;
    let core = spawn_blocking(move || VelaCore::boot(options)).await??;
    let exercised = exercise(&core, &mock, events).await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    let verification = mock.shutdown().await?;
    batch.shutdown().await?;
    exercised?;
    assert_eq!(shutdown.timed_out.len(), 0);
    assert!(verification.is_clean(), "{verification:?}");
    assert_eq!(
        verification
            .calls
            .iter()
            .map(|call| call.stream_end)
            .collect::<Vec<_>>(),
        [
            Some(ModelStreamEnd::Disconnected),
            Some(ModelStreamEnd::Completed),
            Some(ModelStreamEnd::PeerClosed)
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_core_changes_policy_while_waiting_for_approval() -> TestResult {
    let _exclusive_core = CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let (batch, events) = reports(directory.path())?;
    let file = directory.path().join("live-mode.txt");
    let mock = ModelMock::start(mode_exchanges()?, events).await?;
    let options = options(directory.path(), &mock)?;
    let core = spawn_blocking(move || VelaCore::boot(options)).await??;
    let exercised = timeout_at(deadline(), async {
        let mut client = core.open_client()?;
        client.create_session(None)?;
        let session_id = match client.recv().await {
            Some(VelaInbound::Response {
                outcome: Ok(VelaReply::SessionCreated(meta)),
                ..
            }) => meta.session_id,
            other => return Err(format!("expected session creation, got {other:?}").into()),
        };
        client.send_message(session_id.clone(), "write the file")?;
        let mut withdrawn = None;
        while let Some(frame) = client.recv().await {
            match frame {
                VelaInbound::Event(event) => match event.kind {
                    VelaEventKind::ApprovalRequired(required) => {
                        assert!(!file.exists());
                        withdrawn = Some(required.approval_id);
                        client.set_policy_mode_with(
                            "switch-mode",
                            SetPolicyMode {
                                session_id: Some(session_id.clone()),
                                policy_mode: PolicyMode::WorkspaceAuto,
                            },
                        )?;
                    }
                    VelaEventKind::ApprovalWithdrawn(event) => {
                        assert_eq!(withdrawn.take(), Some(event.approval_id));
                        assert!(!file.exists());
                    }
                    VelaEventKind::RunFinished(_) => {
                        assert!(withdrawn.is_none());
                        assert_eq!(fs::read_to_string(&file)?, "written");
                        return Ok(());
                    }
                    VelaEventKind::RunFailed(event) => return Err(format!("{event:?}").into()),
                    _ => {}
                },
                VelaInbound::Response { outcome, .. } => {
                    outcome?;
                }
            }
        }
        Err("client disconnected before run completion".into())
    })
    .await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    let verification = mock.shutdown().await?;
    batch.shutdown().await?;
    let result: TestResult = exercised?;
    result?;
    assert_eq!(shutdown.timed_out.len(), 0);
    assert!(verification.is_clean(), "{verification:?}");
    assert!(
        !fs::read_to_string(directory.path().join("model-mock.toml"))?.contains("workspace_auto")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_policy_updates_waiting_sessions_and_survives_core_restart() -> TestResult {
    let _exclusive_core = CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let (batch, events) = reports(directory.path())?;
    let mut script = Vec::new();
    for path in ["first.txt", "second.txt"] {
        let args = serde_json::json!({"ops":[{"id":"create","path":path,"content":"written"}]})
            .to_string();
        let tool = ToolCallScript::new(path, "edit", [args])?;
        script.push(exchange(path, path, ModelResponse::tool_calls([tool])));
    }
    for id in ["first-result", "second-result"] {
        script.push(ModelExchange::new(id, ModelResponse::text_sse(["Done"])));
    }

    let mock = ModelMock::start(script, events.clone()).await?;
    let options = options(directory.path(), &mock)?;
    let reopen_options = options.clone();
    let core = spawn_blocking(move || VelaCore::boot(options)).await??;
    let exercised: TestResult = async {
        let client = TestClient::start(core.open_client()?, events)?;
        let mut runs = Vec::new();
        for path in ["first.txt", "second.txt"] {
            let session = client
                .create_session(Some(path), deadline())
                .await?
                .reply
                .session_id;
            let run = client.send_message(session, path, deadline()).await?;
            let approval = EventFilter {
                kind: Some(EventKind::ApprovalRequired),
                run_id: Some(run.reply.run_id.clone()),
                ..EventFilter::default()
            };
            client
                .wait_for_event(run.cursor, &approval, deadline())
                .await?;
            assert!(!directory.path().join(path).exists());
            runs.push(run);
        }

        let setting = core
            .request_async(
                SetPolicyMode {
                    session_id: None,
                    policy_mode: PolicyMode::WorkspaceAuto,
                },
                Duration::from_secs(5),
            )
            .await??
            .ok_or("global save returned no setting")?;
        assert_eq!(setting.policy_mode, Some(PolicyMode::WorkspaceAuto));
        for run in runs {
            let output = client.collect_run_output(&run, deadline()).await?;
            assert!(matches!(
                output.terminal.event.kind,
                VelaEventKind::RunFinished(_)
            ));
        }
        for path in ["first.txt", "second.txt"] {
            // Pending plans are invalidated on a mode change, even when the new mode is more permissive.
            assert!(!directory.path().join(path).exists());
        }
        client.close().await?;
        Ok(())
    }
    .await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    let verification = mock.shutdown().await?;
    batch.shutdown().await?;
    exercised?;
    assert_eq!(shutdown.timed_out.len(), 0);
    assert!(verification.is_clean(), "{verification:?}");
    let core = spawn_blocking(move || VelaCore::boot(reopen_options)).await??;
    let configured = core
        .request_async(ConfigGetModels, Duration::from_secs(5))
        .await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    assert_eq!(configured??.policy_mode, Some(PolicyMode::WorkspaceAuto));
    assert_eq!(shutdown.timed_out.len(), 0);
    Ok(())
}

fn options(directory: &Path, mock: &ModelMock) -> TestResult<VelaOptions> {
    let config = directory.join("model-mock.toml");
    fs::write(
        &config,
        r#"
[core]
default_profile = "assistant"

[profiles.assistant]
model_id = "mock-gpt:mock"
policy_mode = "interactive"
"#,
    )?;
    fs::write(
        config.with_added_extension("providers.toml"),
        format!(
            r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "{}"
models = [{{ id = "mock-gpt", capabilities = {{ input_modalities = ["Text", "Image"] }} }}]
max_retries = 1
"#,
            mock.base_url()
        ),
    )?;
    Ok(VelaOptions::new()
        .with_working_directory(directory)
        .with_user_config_path(config)
        .with_session_backend(SessionBackend::InMemory)
        .with_env(Arc::new(MapEnv::new())))
}

async fn exercise(core: &VelaCore, mock: &ModelMock, reports: CaseReporter) -> TestResult {
    let client = TestClient::start(core.open_client()?, reports)?;
    let result = drive_runs(&client, mock).await;
    client.close().await?;
    result
}

async fn drive_runs(client: &TestClient, mock: &ModelMock) -> TestResult {
    let session = client
        .create_session(Some("local provider"), deadline())
        .await?
        .reply
        .session_id;
    let first = client
        .send_message(session.clone(), "retry this", deadline())
        .await?;
    let output = client.collect_run_output(&first, deadline()).await?;
    assert!(matches!(
        &output.terminal.event.kind,
        VelaEventKind::RunFinished(_)
    ));
    assert_eq!(output.text, "retried");
    let reset = EventFilter {
        kind: Some(EventKind::ModelStreamReset),
        run_id: Some(first.reply.run_id),
        ..EventFilter::default()
    };
    client
        .wait_for_event(first.cursor, &reset, deadline())
        .await?;

    let paused = client
        .send_message(session, "pause this", deadline())
        .await?;
    let run = paused.reply.run_id;
    let delta = EventFilter {
        kind: Some(EventKind::ModelTextDelta),
        run_id: Some(run.clone()),
        ..EventFilter::default()
    };
    let reached = client
        .wait_for_event(paused.cursor, &delta, deadline())
        .await?;
    assert!(
        client
            .cancel_run(run.clone(), deadline())
            .await?
            .reply
            .accepted
    );
    mock.wait_for_model_peer_close("paused", deadline()).await?;
    let canceled = EventFilter {
        kind: Some(EventKind::RunCancelled),
        run_id: Some(run),
        ..EventFilter::default()
    };
    client
        .wait_for_event(reached.cursor, &canceled, deadline())
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_only_turn_reaches_provider_and_replays_in_followup() -> TestResult {
    use crate::{FieldDifference, RequestMatcher};
    use vela_core::protocol::{
        ContentPart, ConversationMessage, ImageInput, contracts::orchestrator::RunStart,
    };

    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg==";
    let _exclusive_core = CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let (batch, events) = reports(directory.path())?;
    let script = ["image", "followup"].map(|id| {
        ModelExchange::new(id, ModelResponse::text_sse(["ok"])).request(RequestMatcher::json(
            "image in first user turn",
            |body| {
                let part = &body["messages"][1]["content"][0];
                if part["type"] == "image_url"
                    && part["image_url"]["url"] == format!("data:image/png;base64,{PIXEL}")
                {
                    Ok(())
                } else {
                    Err(FieldDifference {
                        path: "$.messages[1].content[0]".into(),
                        expected: "inline image".into(),
                        actual: "image missing".into(),
                    })
                }
            },
        ))
    });
    let mock = ModelMock::start(script, events.clone()).await?;
    let options = options(directory.path(), &mock)?;
    let core = spawn_blocking(move || VelaCore::boot(options)).await??;
    let exercised: TestResult = async {
        let client = TestClient::start(core.open_client()?, events)?;
        let session_id = client
            .create_session(None, deadline())
            .await?
            .reply
            .session_id;
        let input = ConversationMessage::user_parts(vec![ContentPart::Image(ImageInput {
            media_type: "image/png".into(),
            data: PIXEL.into(),
            width: 1,
            height: 1,
        })]);
        let first = client
            .start_run_with(
                "first",
                RunStart {
                    session_id: session_id.clone(),
                    input,
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
                deadline(),
            )
            .await?;
        client.collect_run_output(&first, deadline()).await?;
        let next = client.send_message(session_id, "again", deadline()).await?;
        client.collect_run_output(&next, deadline()).await?;
        client.close().await?;
        Ok(())
    }
    .await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    let verification = mock.shutdown().await?;
    batch.shutdown().await?;
    exercised?;
    assert_eq!(shutdown.timed_out.len(), 0);
    assert!(verification.is_clean(), "{verification:?}");
    Ok(())
}
