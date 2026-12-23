//! Opt-in live coverage of the provider, event stream, SQLite and TUI together.

use super::*;
use std::{error::Error, sync::Arc};
use vela_core::{MapEnv, VelaClient, VelaCore, VelaInbound, VelaOptions};
use vela_protocol::{WebSearchAction, WebSearchStatus};

// Keep workspace functions visible to the model but deny their execution. No
// delegation, retries or third model step, even if it chooses a local function.
const CONFIG: &str = r#"
[core]
default_profile = "test"
[profiles.test]
model_id = "deepseek-flash:deepseek"
model_options = { max_tokens = 4096, thinking_effort = "high" }
max_steps = 2
tool_allowlist = { allow = ["files", "edit", "shell", "web_search"] }
[policy]
deny = ["tool:files", "tool:edit", "tool:shell"]
"#;

const PROVIDERS: &str = r#"
[providers.deepseek]
default_protocol = "chat_completions"
dialect = "deepseek"
preset = "deepseek"
base_url = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
models = ["deepseek-flash"]
max_retries = 0
"#;

async fn next(client: &mut VelaClient) -> Result<VelaInbound, Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(90), client.recv())
        .await?
        .ok_or_else(|| "client closed".into())
}

#[tokio::test]
#[ignore = "billable DeepSeek API test, requires DEEPSEEK_API_KEY"]
async fn deepseek_web_search_with_working_directory_tools() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("core.toml");
    std::fs::write(&config, CONFIG)?;
    std::fs::write(root.path().join("providers.toml"), PROVIDERS)?;
    let env = MapEnv::new().with_var("DEEPSEEK_API_KEY", std::env::var("DEEPSEEK_API_KEY")?);
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(root.path())
            .with_user_config_path(config)
            .with_session_db_path(root.path().join("sessions.db"))
            .with_env(Arc::new(env)),
    )?;
    let mut client = core.open_client()?;
    client.create_session(Some("Hosted search"))?;
    let VelaInbound::Response {
        outcome: Ok(VelaReply::SessionCreated(meta)),
        ..
    } = next(&mut client).await?
    else {
        return Err("failed to create session".into());
    };
    let sid = meta.session_id.clone();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    store.ui_view.scene = SceneState::Workspace;
    store.sessions.active_session_id = Some(sid.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    let handler = StateHandler::new();
    let now = Instant::now();
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let mut render =
        |store: &AppStore| buffer_all_text(&render_to_buffer(180, 250, store, &mut visual, now).0);

    client.send_message(
        sid.clone(),
        "请联网搜索最近一条值得关注的新闻，简短概述并引用来源。",
    )?;
    let mut saw_search = false;
    let mut citations = Vec::new();
    loop {
        match next(&mut client).await? {
            VelaInbound::Event(event) => {
                let finished = matches!(event.kind, VelaEventKind::RunFinished(_));
                let searching = matches!(&event.kind, VelaEventKind::ModelWebSearch(e)
                    if matches!(e.call.action, WebSearchAction::Search(_)) && e.call.status == WebSearchStatus::Running);
                match &event.kind {
                    VelaEventKind::ModelCitations(e) => citations.clone_from(&e.citations),
                    VelaEventKind::ModelToolCallDelta(e) => {
                        if let Some(run_id) = &event.trace.run_id {
                            client.cancel_run(run_id.clone())?;
                        }
                        return Err(format!("unexpected local tool: {:?}", e.tool_name).into());
                    }
                    VelaEventKind::ToolStarted(_) => {
                        return Err("unexpected local tool".into());
                    }
                    VelaEventKind::RunFailed(e) => {
                        return Err(format!("run failed: {:?}", e.outcome).into());
                    }
                    _ => {}
                }
                let _ = handler.handle_at(&mut store, StateEvent::CoreEvent(Box::new(event)), now);
                if searching {
                    saw_search |= render(&store).contains("联网搜索 · 进行中");
                }
                if finished {
                    break;
                }
            }
            VelaInbound::Response { outcome, .. } => {
                outcome?;
            }
        }
    }
    let rendered_sources = render(&store).contains("引用来源");
    client.load_session(sid)?;
    let VelaInbound::Response {
        request_id,
        outcome: Ok(VelaReply::SessionLoaded(snapshot)),
    } = next(&mut client).await?
    else {
        return Err("missing session".into());
    };
    let Some(HistoryItem::Step(step)) = snapshot.session.entries.last().map(|entry| &entry.item)
    else {
        return Err("missing persisted step".into());
    };
    let msg = &step.assistant_message;
    eprintln!(
        "Search actions: {}, sources: {}, spans: {}, local calls: {}",
        msg.web_searches.len(),
        msg.citations.len(),
        msg.citations.iter().map(|s| s.spans.len()).sum::<usize>(),
        msg.tool_calls.len()
    );
    assert!(saw_search);
    assert!(rendered_sources);
    assert_ne!(citations, []);
    assert_eq!(msg.tool_calls, []);
    assert!(
        msg.web_searches
            .iter()
            .any(|c| matches!(c.action, WebSearchAction::Search(_))
                && c.status == WebSearchStatus::Completed)
    );
    assert_eq!(msg.citations, citations);
    let expected_calls = msg.web_searches.clone();
    let _ = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id,
            pending: None,
            outcome: Box::new(Ok(VelaReply::SessionLoaded(snapshot))),
        },
        now,
    );
    let history = render(&store);
    assert!(history.contains("引用来源"));
    // The search card can scroll out of the viewport for a long answer.
    let timeline = &store
        .sessions
        .active_session_state()
        .ok_or("workspace")?
        .timeline;
    assert!(timeline.iter().any(|item| matches!(item,
        TimelineItem::WebSearch { calls, .. } if *calls == expected_calls)));
    Ok(())
}
