//! Black-box integration tests for `vela-core` ergonomics, `prelude`, direct `vela-protocol`
//! interfaces, cross-platform default `SQLite` persistence, and two-phase graceful shutdown.

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::timeout;
use vela_core::prelude::*;
use vela_protocol::contracts::skill::SkillControl;

// Libtest runs these cases in one process, so serialize their core lifecycles.
static CORE_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn write_test_config(path: &Path, base_url: &str) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let toml = r#"
[core]
default_profile = "assistant"

[profiles.assistant]
model_id = "mock-gpt:mock"
system_prompt = "You are a helpful assistant."
policy_mode = "interactive"
max_steps = 4
"#;
    std::fs::write(path, toml)?;
    std::fs::write(
        path.with_file_name("providers.toml"),
        format!(
            r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "{base_url}"
models = ["mock-gpt"]
"#
        ),
    )?;
    Ok(())
}

async fn spawn_sse_mock_server() -> Result<(String, tokio::task::JoinHandle<String>), Box<dyn Error>>
{
    mock_model(vec![]).await
}

async fn mock_model(
    turns: Vec<serde_json::Value>,
) -> Result<(String, tokio::task::JoinHandle<String>), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}/v1");

    let handle = tokio::spawn(async move {
        let mut requests = String::new();
        for calls in turns.into_iter().map(Some).chain([None]) {
            let Ok((mut stream, _)) = listener.accept().await else {
                return String::new();
            };
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let length = String::from_utf8_lossy(&request[..end])
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }

            let sse = if let Some(calls) = calls {
                let delta = serde_json::json!({"id":"cmpl-1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":calls},"finish_reason":"tool_calls"}]});
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\ndata: [DONE]\n\n"
                )
            } else {
                concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Cache-Control: no-cache\r\n",
            "Connection: close\r\n\r\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"vela\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
            "data: [DONE]\n\n"
        ).to_owned()
            };
            let _ = stream.write_all(sse.as_bytes()).await;
            let _ = stream.shutdown().await;
            requests.push_str(&String::from_utf8_lossy(&request));
        }
        requests
    });

    Ok((base_url, handle))
}

async fn recv_next(client: &mut VelaClient) -> Result<VelaInbound, Box<dyn Error>> {
    timeout(Duration::from_secs(5), client.recv())
        .await?
        .ok_or_else(|| "session client channel closed unexpectedly".into())
}

async fn create_session_and_wait(
    client: &mut VelaClient,
    title: &str,
) -> Result<SessionId, Box<dyn Error>> {
    let expected_req_id = client.create_session(Some(title))?;
    match recv_next(client).await? {
        VelaInbound::Response {
            request_id,
            outcome: Ok(VelaReply::SessionCreated(meta)),
        } => {
            assert_eq!(request_id, expected_req_id);
            Ok(meta.session_id)
        }
        other => Err(format!("unexpected create response: {other:?}").into()),
    }
}

async fn drive_streaming_message(
    client: &mut VelaClient,
    session_id: SessionId,
    text: &str,
) -> Result<String, Box<dyn Error>> {
    let expected_req_id = client.send_message(session_id, text)?;

    let mut collected = String::new();
    let mut finished = false;
    while !finished {
        match recv_next(client).await? {
            VelaInbound::Response {
                request_id,
                outcome: Ok(VelaReply::RunStarted(_)),
            } => assert_eq!(request_id, expected_req_id),
            VelaInbound::Event(evt) => match evt.kind {
                VelaEventKind::ModelTextDelta(delta) => collected.push_str(&delta.delta),
                VelaEventKind::RunFinished(_) => finished = true,
                VelaEventKind::RunFailed(fail) => {
                    return Err(format!("run failed unexpectedly: {:?}", fail.outcome).into());
                }
                _ => {}
            },
            other @ VelaInbound::Response { .. } => {
                return Err(format!("unexpected frame during run: {other:?}").into());
            }
        }
    }
    Ok(collected)
}

#[test]
fn boot_fails_explicitly_when_sqlite_env_cannot_be_resolved() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.blocking_lock();
    let tmp = tempfile::tempdir()?;
    let options = VelaOptions::new()
        .with_working_directory(tmp.path())
        .with_session_backend(SessionBackend::Sqlite)
        .with_env(Arc::new(MapEnv::new()));

    let err = VelaCore::boot(options)
        .err()
        .ok_or("expected startup error when sqlite data dir cannot be resolved")?;
    assert!(matches!(err, VelaError::Startup { .. }));
    Ok(())
}

#[test]
fn boot_can_retry_after_module_startup_fails() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.blocking_lock();
    let tmp = tempfile::tempdir()?;
    let blocked_dir = tmp.path().join("blocked");
    std::fs::write(&blocked_dir, "file in place of SQLite parent directory")?;
    let options = VelaOptions::new()
        .with_working_directory(tmp.path())
        .with_session_backend(SessionBackend::Sqlite)
        .with_env(Arc::new(MapEnv::new()));

    assert!(matches!(
        VelaCore::boot(
            options
                .clone()
                .with_session_db_path(blocked_dir.join("sessions.db"))
        ),
        Err(VelaError::System(
            vela_core::protocol::SystemError::StorageError(_)
        ))
    ));

    let core = VelaCore::boot(options.with_session_db_path(tmp.path().join("sessions.db")))?;
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[test]
fn concurrent_boot_allows_one_core_and_drop_allows_restart() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.blocking_lock();
    let tmp = tempfile::tempdir()?;
    let options = VelaOptions::new()
        .with_working_directory(tmp.path())
        .with_session_backend(SessionBackend::InMemory)
        .with_env(Arc::new(MapEnv::new()));
    let start = Barrier::new(2);

    let (first, second) = std::thread::scope(|scope| {
        let thread = scope.spawn(|| {
            start.wait();
            VelaCore::boot(options.clone())
        });
        start.wait();
        let second = VelaCore::boot(options.clone());
        (thread.join(), second)
    });

    let first = first.map_err(|_| "concurrent core boot panicked")?;
    let core = match (first, second) {
        (Ok(core), Err(VelaError::CoreAlreadyRunning))
        | (Err(VelaError::CoreAlreadyRunning), Ok(core)) => core,
        pair => return Err(format!("unexpected concurrent boot results: {pair:?}").into()),
    };
    drop(core);

    assert_eq!(VelaCore::boot(options)?.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn default_sqlite_persists_across_reboot_and_supports_management_apis()
-> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().join("workspace");
    let data_dir = tmp.path().join("data");
    let data_dir_var = if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "XDG_DATA_HOME"
    };
    std::fs::create_dir_all(&workspace)?;

    let cfg_path = tmp.path().join("core.toml");
    write_test_config(&cfg_path, "http://127.0.0.1:9/v1")?;

    let env = Arc::new(MapEnv::new().with_var(data_dir_var, data_dir.to_string_lossy().as_ref()));

    let session_id = {
        let core = VelaCore::boot(
            VelaOptions::new()
                .with_working_directory(&workspace)
                .with_user_config_path(&cfg_path)
                .with_env(Arc::clone(&env) as Arc<dyn EnvSource>),
        )?;
        assert!(
            core.request(ToolList::default(), Duration::from_secs(2))??
                .iter()
                .any(|tool| tool.schema.name == "shell")
        );
        let configured = core.request(ConfigGetModels, Duration::from_secs(2))??;
        assert_eq!(configured.providers.keys().collect::<Vec<_>>(), ["mock"]);
        assert!(
            configured
                .presets
                .providers
                .iter()
                .any(|p| p.id == "openai")
        );
        let profiles = core.list_profiles().await?;
        assert!(
            profiles
                .iter()
                .any(|p| p.profile_id.as_str() == "assistant" && p.is_default)
        );

        let mut client = core.open_client()?;
        let sid = create_session_and_wait(&mut client, "Persisted Session").await?;
        let _draft_id = create_session_and_wait(&mut client, "Abandoned Draft").await?;
        assert_eq!(core.list_sessions().await?.len(), 0);
        client.send_message(sid.clone(), "Persist me")?;
        loop {
            match recv_next(&mut client).await? {
                VelaInbound::Response { outcome, .. } => {
                    assert!(matches!(outcome, Ok(VelaReply::RunStarted(_))));
                }
                VelaInbound::Event(event)
                    if matches!(event.kind, VelaEventKind::StepStarted(_)) =>
                {
                    break;
                }
                VelaInbound::Event(_) => {}
            }
        }
        client.close();

        let report = core.shutdown();
        assert_eq!(report.timed_out.len(), 0);
        assert_eq!(report.active_stopped.len(), 8);
        assert!(
            report
                .active_stopped
                .iter()
                .any(|id| id.as_str() == "plugin.mcp")
        );
        assert_eq!(report.passive_stopped.len(), 2);
        assert!(
            report
                .passive_stopped
                .iter()
                .all(|id| id.as_str() != "catalog")
        );
        sid
    };

    assert!(data_dir.join("vela").join("sessions.db").is_file());

    let core2 = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(&workspace)
            .with_user_config_path(&cfg_path)
            .with_env(env),
    )?;
    let listed = core2.list_sessions().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, session_id);
    let loaded = core2
        .request_async(
            vela_core::protocol::contracts::session::SessionLoad {
                session_id: session_id.clone(),
                view: vela_core::protocol::contracts::session::LoadView::Full,
                include_trashed: false,
            },
            Duration::from_secs(2),
        )
        .await??;
    assert!(loaded.entries.iter().any(|entry| matches!(
        &entry.item,
        vela_core::protocol::contracts::session::HistoryItem::UserMessage { message, .. }
            if message.plain_text() == "Persist me"
    )));

    core2.trash_session(session_id).await?;
    assert_eq!(core2.list_sessions().await?.len(), 0);

    assert_eq!(core2.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_run_and_cancel_work_through_vela_client() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace)?;

    let (base_url, server_handle) = spawn_sse_mock_server().await?;
    let cfg_path = tmp.path().join("core.toml");
    write_test_config(&cfg_path, &base_url)?;

    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(&workspace)
            .with_user_config_path(&cfg_path)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;

    let mut client = core.open_client()?;
    let session_id = create_session_and_wait(&mut client, "Chat").await?;
    let collected = drive_streaming_message(&mut client, session_id.clone(), "hi").await?;
    assert_eq!(collected, "hello vela");

    // Verify full `*_with` variant supports custom request_id and profile override.
    client.start_run_with(
        "r-missing-profile",
        RunStart {
            session_id: session_id.clone(),
            input: ConversationMessage::user_text("hi again"),
            profile_id: Some(ProfileId::new("does-not-exist")?),
            policy_mode: None,
            root_session_id: None,
            parent_run_id: None,
        },
    )?;
    let missing_err = loop {
        match recv_next(&mut client).await? {
            VelaInbound::Response {
                request_id,
                outcome: Err(err),
            } if request_id == "r-missing-profile" => break err,
            VelaInbound::Event(_) => {}
            other @ VelaInbound::Response { .. } => {
                return Err(format!("unexpected response: {other:?}").into());
            }
        }
    };
    assert_eq!(missing_err.code, VelaCallErrorCode::ProfileNotFound);

    let cancel_req_id = client.cancel_run(RunId::new("run-nonexistent")?)?;
    match recv_next(&mut client).await? {
        VelaInbound::Response {
            request_id,
            outcome: Ok(VelaReply::RunCancelled(ack)),
        } => {
            assert_eq!(request_id, cancel_req_id);
            assert!(!ack.accepted);
        }
        other => return Err(format!("unexpected cancel response: {other:?}").into()),
    }

    let load_req_id = client.load_session(session_id)?;
    match recv_next(&mut client).await? {
        VelaInbound::Response {
            request_id,
            outcome: Ok(VelaReply::SessionLoaded(snap)),
        } => {
            assert_eq!(request_id, load_req_id);
            assert_eq!(snap.session.entries.len(), 2);
        }
        other => return Err(format!("unexpected load_session response: {other:?}").into()),
    }

    let metrics = core.metrics();
    assert_eq!(metrics.gateway.ws_connections, 0);
    assert_eq!(metrics.gateway.cli_connections, 1);

    client.close();
    server_handle.await?;
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

fn write_skill(root: &Path, name: &str, body: &str) -> std::io::Result<()> {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Test {name}\n---\n{body}"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_skills_are_loaded_once_before_inference() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join(".agents/skills");
    std::fs::create_dir_all(dir.join("review"))?;
    std::fs::write(
        dir.join("review/SKILL.md"),
        format!(
            "---\nname: review\ndescription: Test review{}\n---\n{}END_OF_REVIEW",
            "b".repeat(1013),
            "line\n".repeat(410)
        ),
    )?;
    write_skill(&dir, "other", "HIDDEN_INSTRUCTIONS")?;
    write_skill(&dir, "check", "CHECK_ONCE")?;
    // Force "review" beyond the automatic system catalog budget.
    for i in 0..18 {
        let name = format!("q-{i}");
        std::fs::create_dir_all(dir.join(&name))?;
        std::fs::write(
            dir.join(&name).join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: {}\n---\nNOT_SELECTED",
                "a".repeat(1024)
            ),
        )?;
    }
    let (url, server) = spawn_sse_mock_server().await?;
    let config = tmp.path().join("core.toml");
    write_test_config(&config, &url)?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    core.request_async(SkillControl::TrustProject(true), Duration::from_secs(2))
        .await??;
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "Skills").await?;
    let catalog = core.extension_catalog(None).await?;
    assert_eq!(catalog.skills.len(), 21);
    let text =
        drive_streaming_message(&mut client, id.clone(), "$check $review $check please").await?;
    client.load_session(id)?;
    loop {
        if let VelaInbound::Response {
            outcome: Ok(VelaReply::SessionLoaded(snapshot)),
            ..
        } = recv_next(&mut client).await?
        {
            assert_eq!(snapshot.session.entries.len(), 2);
            assert!(!format!("{:?}", snapshot.session.entries).contains("CHECK_ONCE"));
            break;
        }
    }
    assert_eq!(text, "hello vela");
    let request = server.await?;
    assert_eq!(request.matches("CHECK_ONCE").count(), 1);
    assert_eq!(request.matches("END_OF_REVIEW").count(), 1);
    assert!(request.find("CHECK_ONCE") < request.find("END_OF_REVIEW"));
    assert!(!request.contains("Test other"));
    assert!(!request.contains("Test review"));
    assert!(request.contains("discover_skills"));
    assert!(!request.contains("NOT_SELECTED"));
    assert!(!request.contains("HIDDEN_INSTRUCTIONS"));
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_skill_read_fails_before_model_call() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("user");
    write_skill(&home.join(".agents/skills"), "review", "PRIVATE_BODY")?;
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws)?;
    let config = tmp.path().join("core.toml");
    write_test_config(&config, "http://127.0.0.1:1/v1")?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(&ws)
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(
                MapEnv::new().with_var("HOME", home.to_string_lossy()),
            )),
    )?;
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "Skills").await?;
    client.send_message(id, "$review")?;
    let mut asked = false;
    loop {
        let VelaInbound::Event(event) = recv_next(&mut client).await? else {
            continue;
        };
        match event.kind {
            VelaEventKind::ApprovalRequired(req) => {
                assert_eq!(
                    req.tool_name,
                    vela_protocol::contracts::tool::READ_SKILL_PAGE
                );
                client.submit_approval(req.approval_id, ApprovalDecision::Deny { reason: None })?;
                asked = true;
            }
            VelaEventKind::RunFailed(fail) => {
                assert!(asked);
                let RunOutcome::Failed {
                    error: vela_protocol::SystemError::SkillActivation(reason),
                    ..
                } = fail.outcome
                else {
                    return Err("expected skill failure".into());
                };
                assert!(reason.contains("$review"));
                break;
            }
            VelaEventKind::ToolStarted(_) | VelaEventKind::RunFinished(_) => {
                return Err("read proceeded without approval".into());
            }
            _ => {}
        }
    }
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_reload_is_independent_from_core_configuration() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let extra = tmp.path().join("custom");
    write_skill(&extra, "custom", "custom body")?;
    let config = tmp.path().join("core.toml");
    std::fs::write(
        &config,
        format!("[extensions]\nskill_dirs = ['{}']", extra.display()),
    )?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    let snapshot = core.extension_catalog(None).await?;
    assert_eq!(snapshot.skills[0].name, "custom");
    std::fs::write(&config, "[invalid")?;
    let project = tmp.path().join(".agents/skills");
    write_skill(&project, "custom", "duplicate")?;
    write_skill(&project, "new", "new body")?;
    core.reload_skills().await?;
    let snapshot = core.extension_catalog(None).await?;
    assert_eq!(snapshot.skills.len(), 2);
    assert_eq!(snapshot.skill_diagnostics.len(), 1);
    assert!(snapshot.skill_diagnostics[0].reason.contains("shadowed"));
    assert!(core.reload_config().await.is_err());
    std::fs::write(&config, "")?;
    core.reload_config().await?;
    let snapshot = core.extension_catalog(None).await?;
    assert_eq!(snapshot.skill_diagnostics.len(), 0);
    assert_eq!(
        snapshot.skills[0].path,
        project.join("custom/SKILL.md").canonicalize()?
    );
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_approval_tracks_mode_switch_across_pages() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("user");
    write_skill(
        &home.join(".agents/skills"),
        "review",
        &format!("{}FINAL_PAGE", "line\n".repeat(420)),
    )?;
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws)?;
    let config = tmp.path().join("core.toml");
    let (url, server) = spawn_sse_mock_server().await?;
    write_test_config(&config, &url)?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(&ws)
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(
                MapEnv::new().with_var("HOME", home.to_string_lossy()),
            )),
    )?;
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "Skills").await?;
    client.send_message(id.clone(), "$review")?;
    let mut asked = false;
    loop {
        let VelaInbound::Event(event) = recv_next(&mut client).await? else {
            continue;
        };
        match event.kind {
            VelaEventKind::ApprovalRequired(_) => {
                assert!(!asked, "mode change did not affect next page");
                client.set_policy_mode_with(
                    "switch",
                    SetPolicyMode {
                        session_id: Some(id.clone()),
                        policy_mode: PolicyMode::FullAuto,
                    },
                )?;
                asked = true;
            }
            VelaEventKind::RunFinished(_) => break,
            VelaEventKind::RunFailed(f) => {
                return Err(format!("unexpected error {:?}", f.outcome).into());
            }
            _ => {}
        }
    }
    assert!(asked);
    assert!(server.await?.contains("FINAL_PAGE"));
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_is_unavailable_when_profile_disables_read_skill_page() -> Result<(), Box<dyn Error>>
{
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    write_skill(&tmp.path().join(".agents/skills"), "review", "PRIVATE")?;
    let config = tmp.path().join("core.toml");
    write_test_config(&config, "http://127.0.0.1:1/v1")?;
    let mut toml = std::fs::read_to_string(&config)?;
    toml.push_str("\ntool_allowlist = {deny = ['read_skill_page']}\n");
    std::fs::write(&config, toml)?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    assert_eq!(core.extension_catalog(None).await?.skills.len(), 0);
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "Skills").await?;
    client.send_message(id, "$review")?;
    loop {
        let VelaInbound::Event(event) = recv_next(&mut client).await? else {
            continue;
        };
        match event.kind {
            VelaEventKind::RunFailed(f) => {
                assert!(matches!(f.outcome, RunOutcome::Failed{
                    error:vela_protocol::SystemError::SkillActivation(reason), ..
                } if reason.contains("disabled by profile")));
                break;
            }
            VelaEventKind::ApprovalRequired(_)
            | VelaEventKind::ToolStarted(_)
            | VelaEventKind::RunFinished(_) => return Err("forbidden read".into()),
            _ => {}
        }
    }
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_activates_only_once_without_persisting_body() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join(".agents/skills");
    write_skill(&dir, "review", "RUN_ONLY_BODY")?;
    let call = |i, name| {
        serde_json::json!({"index":i,"type":"function","id":format!("call{i}"),
        "function":{"name":"activate_skill","arguments":serde_json::json!({"name":name}).to_string()}})
    };
    let search = serde_json::json!([{"index":0,"type":"function","id":"find",
        "function":{"name":"discover_skills","arguments":serde_json::json!({"query":"review"}).to_string()}}]);
    let (url, server) = mock_model(vec![
        search,
        serde_json::json!([call(0, "review"), call(1, "review"), call(2, "missing")]),
    ])
    .await?;
    let config = tmp.path().join("core.toml");
    write_test_config(&config, &url)?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    core.request_async(SkillControl::TrustProject(true), Duration::from_secs(2))
        .await??;
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "model skill").await?;
    drive_streaming_message(&mut client, id.clone(), "review please").await?;
    let requests = server.await?;
    assert!(requests.contains("next_offset"));
    assert_eq!(requests.matches("RUN_ONLY_BODY").count(), 1, "{requests}");
    assert_eq!(requests.matches("Skill active for this run.").count(), 2);
    assert!(requests.contains("unknown skill"));
    client.load_session(id)?;
    loop {
        if let VelaInbound::Response {
            outcome: Ok(VelaReply::SessionLoaded(snapshot)),
            ..
        } = recv_next(&mut client).await?
        {
            assert!(!format!("{:?}", snapshot.session.entries).contains("RUN_ONLY_BODY"));
            break;
        }
    }
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_controls_filter_search_and_explicit_requests() -> Result<(), Box<dyn Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join(".agents/skills");
    for name in ["hidden", "local", "blocked"] {
        write_skill(&dir, name, "LOCAL_INSTRUCTIONS")?;
    }
    let (url, server) = spawn_sse_mock_server().await?;
    let config = tmp.path().join("core.toml");
    write_test_config(&config, &url)?;
    std::fs::write(
        &config,
        format!(
            "{}\ntool_allowlist={{deny=['skill:blocked']}}",
            std::fs::read_to_string(&config)?
        ),
    )?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    let control = |cmd| core.request_async(cmd, Duration::from_secs(2));
    control(SkillControl::Enabled("hidden".into(), false)).await??;
    core.reload_skills().await?;
    let snapshot = core.extension_catalog(None).await?;
    assert_eq!(snapshot.skills.len(), 1);
    assert_eq!(snapshot.skills[0].name, "local");
    assert!(
        snapshot
            .skill_details
            .iter()
            .any(|s| s.reason.contains("disabled"))
    );
    let mut client = core.open_client()?;
    let id = create_session_and_wait(&mut client, "controls").await?;
    drive_streaming_message(&mut client, id, "$local").await?;
    let request = server.await?;
    assert!(request.contains("LOCAL_INSTRUCTIONS"));
    assert!(!request.contains("Test local"));
    assert!(request.contains("activate_skill"));
    control(SkillControl::Enabled("hidden".into(), true)).await??;
    assert_eq!(core.extension_catalog(None).await?.skills.len(), 2);
    client.close();
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignore_and_rebuild_config_options_boot_when_toml_is_invalid() -> Result<(), Box<dyn Error>>
{
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    let project_cfg_dir = tmp.path().join(".vela");
    std::fs::create_dir_all(&project_cfg_dir)?;
    let project_cfg = project_cfg_dir.join("core.toml");
    std::fs::write(&config, "[core]\ninvalid_setting = true\n")?;
    std::fs::write(&project_cfg, "invalid = [")?;

    // Normal boot fails with detailed config error.
    let err = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )
    .err()
    .ok_or("expected invalid config boot failure")?;
    assert!(err.to_string().contains("invalid_setting"), "{err}");

    // Boot with ignore_config succeeds without modifying disk.
    let core_ignored = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_ignore_config(true)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    assert_eq!(core_ignored.shutdown().timed_out.len(), 0);
    assert!(std::fs::read_to_string(&config)?.contains("invalid_setting"));

    // Boot with rebuild_config backs up broken core.toml, writes clean default, and boots.
    let core_rebuilt = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_rebuild_config(true)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    assert_eq!(core_rebuilt.shutdown().timed_out.len(), 0);
    assert!(tmp.path().join("core.toml.bak").exists());
    assert!(!std::fs::read_to_string(&config)?.contains("invalid_setting"));
    Ok(())
}

#[test]
fn resolve_paths_and_check_config_work_without_booting_kernel() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    std::fs::write(&config, "")?;
    std::fs::write(
        config.with_file_name("providers.toml"),
        r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "https://example.invalid/v1"
api_key = "sk-super-secret"
models = ["mock-gpt"]
"#,
    )?;
    let opts = VelaOptions::new()
        .with_working_directory(tmp.path())
        .with_user_config_path(&config)
        .with_session_backend(SessionBackend::InMemory)
        .with_env(Arc::new(MapEnv::new()));

    let paths = VelaCore::resolve_paths(opts.clone())?;
    assert_eq!(paths.user_core_config, Some(config.clone()));
    assert_eq!(paths.session_backend, SessionBackend::InMemory);

    let report = VelaCore::check_config(opts)?;
    assert_eq!(report.diagnostic.providers.len(), 1);
    assert_eq!(report.diagnostic.providers[0].credential_display, "***");

    std::fs::write(
        tmp.path().join("providers.toml"),
        "[providers.broken]\nunknown_key = 1\n",
    )?;
    let paths_broken = VelaCore::resolve_paths(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    assert_eq!(paths_broken.user_core_config, Some(config));
    Ok(())
}
