//! Exercise the real bus, cache and HTTP paths without touching the user's configuration.
mod updates;

use std::{
    error::Error,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

use crate::{ConfigLoader, ConfigOverrides, MapEnv, service};
use vela_bus::{BusHandle, BusRuntime};
use vela_protocol::contracts::config::{
    ConfigEditModels, ConfigGetModels, ConfigRefreshPresets, ConfigReload, ModelConfigEdit,
    PresetSource,
};
use vela_protocol::{Command, Envelope, ThinkingEffort, TraceContext};

fn parse_feed(bytes: &[u8]) -> Result<crate::models_dev::Feed> {
    let bundled = crate::pipeline::presets::bundled()?;
    Ok(crate::models_dev::parse(
        bytes,
        bundled.remote_ids.values().map(String::as_str),
    )?)
}

fn loader(dir: &std::path::Path) -> ConfigLoader {
    ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(dir.join("core.toml")),
            ..Default::default()
        },
        std::sync::Arc::new(MapEnv::new()),
    )
}

fn mount(
    runtime: &mut BusRuntime,
    dir: &std::path::Path,
    url: String,
) -> Result<crate::ConfigHandle> {
    let path = dir.join("core.toml");
    if !path.exists() {
        std::fs::write(&path, "")?;
    }
    let loader = loader(dir);
    let state = loader.load()?;
    Ok(service::mount(runtime, loader, state, url)?)
}

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn request<C: Command>(bus: &BusHandle, cmd: C) -> Result<C::Reply> {
    Ok(bus.send_command_wait(
        Envelope::new(TraceContext::new(), cmd),
        Duration::from_secs(100),
    )?)
}

const FEED: &str = r#"{
  "openai":{"api":"https://untrusted.invalid","env":["WRONG_KEY"],"models":{
    "gpt-6.3-astra":{"id":"gpt-6.3-astra","name":"Remote Astra","limit":{"context":2000000,"output":96000}},
    "new":{"id":"new","tool_call":true,"limit":{"context":100000},"reasoning":true,
      "reasoning_options":[{"type":"effort","values":["high","max"]}]},
    "retired":{"id":"retired","status":"deprecated","tool_call":true,"limit":{"context":100000}},
    "image":{"id":"image","tool_call":true,"limit":{"context":500},"modalities":{"output":["image"]}}
  }},
  "google":{"models":{"gemini-4-neon":{"id":"gemini-4-neon","status":"deprecated"}}},
  "zai":{"api":"https://untrusted.invalid","models":{"glm":{"id":"glm","tool_call":true,"limit":{"context":200000}}}}
}"#;

const OFFLINE: &str = "[models]\nauto_update = false";
const USER_PRESETS: &str = r#"
[[models.presets]]
id = "openai"
models = [
 { id = "gpt-6.3-astra", capabilities = { context_window = 3000000 } },
 { id = "gpt-6-luna", hidden = true },
]
[[models.presets]]
id = "qwen"
hidden = true
[[models.presets]]
id = "local"
name = "Local"
default_protocol = "chat_completions"
base_url = "http://localhost:8080/v1"
models = [{id = "local:7b", capabilities = {tool_calling = false}}]
"#;

fn serve(listener: &TcpListener, status: &str, body: &str) -> std::io::Result<String> {
    let (mut socket, _) = listener.accept()?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let headers: Vec<_> = BufReader::new(&socket)
        .lines()
        .map_while(std::result::Result::ok)
        .take_while(|s| !s.is_empty())
        .collect();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"tag\"\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(headers.join("\n").to_lowercase())
}

#[test]
fn model_edits_expire_on_change_of_default_profile_even_after_policy_saves() -> Result {
    use vela_protocol::PolicyMode;
    use vela_protocol::contracts::config::ConfigSetPolicyMode;
    let temp = tempfile::tempdir()?;
    let core = temp.path().join("core.toml");
    let body = "[core]\ndefault_profile='default'\n[profiles.work]\nmodel_id='glm-5.4:go'\n";
    std::fs::write(&core, format!("{body}{OFFLINE}"))?;
    std::fs::write(
        temp.path().join("providers.toml"),
        "[providers.go]\npreset='opencode-go'\nmodels=['glm-5.4']",
    )?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), String::new())?;
    let first = request(&bus, ConfigGetModels)??;
    let edit = |revision| ConfigEditModels {
        revision,
        edit: ModelConfigEdit::SetThinking {
            provider: "go".into(),
            model: "glm-5.4".into(),
            effort: Some(ThinkingEffort::High),
            make_default: true,
        },
    };
    std::fs::write(
        &core,
        format!("{}{OFFLINE}", body.replace("'default'", "'work'")),
    )?;
    let changed = request(&bus, ConfigReload)??;
    assert_eq!(
        changed.changed_sections,
        [vela_protocol::contracts::config::ConfigSection::Core]
    );
    let mode = request(
        &bus,
        ConfigSetPolicyMode {
            policy_mode: PolicyMode::Interactive,
        },
    )??;
    assert!(mode.revision > changed.revision);
    for rev in [first.revision, mode.revision + 1] {
        assert!(request(&bus, edit(rev))?.is_err());
    }
    assert!(!temp.path().join("state.toml").exists());
    let saved = request(&bus, edit(changed.revision))??;
    assert_eq!(saved.policy_mode, Some(PolicyMode::Interactive));
    assert!(saved.revision > mode.revision);
    assert!(request(&bus, edit(mode.revision))?.is_err());
    Ok(())
}

#[test]
fn merged_directory_preserves_local_bindings_and_capabilities() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), OFFLINE)?;
    std::fs::write(temp.path().join("presets.toml"), USER_PRESETS)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || serve(&listener, "200 OK", FEED));
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = mount(&mut runtime, temp.path(), url)?;
    let status = request(&bus, ConfigGetModels)??.sync_status;
    assert!(!status.auto_update);
    assert!(status.last_error.is_none(), "{status:?}");
    let status = request(&bus, ConfigRefreshPresets)??;
    assert!(!status.refreshing);
    assert!(
        !server
            .join()
            .map_err(|_| "server panicked")??
            .contains("authorization")
    );
    let snapshot = request(&bus, ConfigGetModels)??.presets;
    assert_eq!(snapshot.revision, 2);
    check_openai(&snapshot)?;
    assert!(snapshot.metadata["gemini"]["gemini-4-neon"].deprecated);
    assert!(!snapshot.providers.iter().any(|p| p.id == "qwen"));
    assert!(
        snapshot
            .providers
            .iter()
            .any(|p| p.id == "local" && !p.models[0].capabilities.tool_calling)
    );
    assert!(
        snapshot
            .providers
            .iter()
            .any(|p| p.id == "zai" && p.base_url == "https://api.z.ai/api/paas/v4")
    );
    let loader = loader(temp.path());
    let (_, restarted) = crate::worker::PresetInputs::open(&loader, loader.load()?);
    assert_eq!(snapshot.providers, restarted.templates.providers);
    assert_eq!(snapshot.metadata, restarted.templates.metadata);
    Ok(())
}

fn check_openai(snapshot: &vela_protocol::contracts::config::ModelPresets) -> Result {
    let openai = &snapshot.providers[0];
    assert_eq!(openai.base_url, "https://api.openai.com/v1");
    assert_eq!(openai.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    let first = &openai.models[0];
    assert_eq!(first.display_name.as_deref(), Some("Remote Astra"));
    assert_eq!(first.capabilities.context_window, Some(3_000_000));
    assert_eq!(first.capabilities.max_output_tokens, Some(96_000));
    assert!(first.capabilities.thinking.supported);
    assert_eq!(
        snapshot.metadata["openai"][&first.id].source,
        PresetSource::User
    );
    assert!(
        !openai
            .models
            .iter()
            .any(|m| matches!(m.id.as_str(), "retired" | "image" | "gpt-6-luna"))
    );
    let new = openai
        .models
        .iter()
        .find(|m| m.id == "new")
        .ok_or("missing new model")?;
    assert_eq!(
        new.capabilities.thinking.supported_efforts,
        [ThinkingEffort::High, ThinkingEffort::Max]
    );
    assert_eq!(
        snapshot.metadata["openai"]["new"].source,
        PresetSource::Remote
    );
    Ok(())
}

#[test]
fn not_modified_and_failures_keep_last_good_data() -> Result {
    let temp = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || -> std::io::Result<_> {
        serve(&listener, "200 OK", FEED)?;
        let second = serve(&listener, "304 Not Modified", "")?;
        serve(&listener, "200 OK", "{")?;
        serve(&listener, "503 Unavailable", "")?;
        Ok(second)
    });
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), url)?;
    request(&bus, ConfigRefreshPresets)??;
    let first = request(&bus, ConfigGetModels)??;
    request(&bus, ConfigRefreshPresets)??;
    assert_eq!(first.presets, request(&bus, ConfigGetModels)??.presets);
    let path = &temp.path().join("cache/models.dev.json");
    let bytes = std::fs::read(path)?;
    for _ in 0..2 {
        assert!(request(&bus, ConfigRefreshPresets)?.is_err());
        assert_eq!(
            request(&bus, ConfigGetModels)??.presets.revision,
            first.presets.revision
        );
        assert_eq!(std::fs::read(path)?, bytes);
    }
    assert!(
        server
            .join()
            .map_err(|_| "server panicked")??
            .contains("if-none-match: \"tag\"")
    );
    let user = temp.path().join("core.toml");
    std::fs::write(&user, "[models]\nrefresh_interval_hours = 0")?;
    assert!(request(&bus, ConfigReload)?.is_err());
    assert_eq!(request(&bus, ConfigGetModels)??.presets, first.presets);
    std::fs::write(&user, OFFLINE)?;
    std::fs::write(temp.path().join("presets.toml"), USER_PRESETS)?;
    assert_eq!(request(&bus, ConfigReload)??.revision, first.revision);
    assert_eq!(
        request(&bus, ConfigGetModels)??.presets.revision,
        first.presets.revision + 1
    );
    std::fs::write(path, "bad cache")?;
    request(&bus, ConfigReload)??;
    let current = request(&bus, ConfigGetModels)??;
    assert!(current.sync_status.last_error.is_some());
    assert!(current.presets.providers.iter().any(|p| p.id == "local"));
    assert!(current.presets.providers.iter().any(|p| p.id == "zai"));
    Ok(())
}

#[test]
fn truncated_response_reports_the_cause() -> Result {
    let temp = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || -> std::io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let _ = BufReader::new(&socket)
            .lines()
            .map_while(std::result::Result::ok)
            .take_while(|s| !s.is_empty())
            .count();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{\"openai\":{{\"models\":{{",
            FEED.len()
        )?;
        Ok(())
    });
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), url)?;
    let err = request(&bus, ConfigRefreshPresets)?
        .err()
        .ok_or("truncated response was accepted")?;
    let message = err.to_string();
    server.join().map_err(|_| "server panicked")??;
    assert!(message.contains("models.dev: transfer: "), "{message}");
    assert!(
        message.contains("end of file before message length reached"),
        "{message}"
    );
    assert!(
        !message.contains("error decoding response body"),
        "{message}"
    );
    Ok(())
}

#[test]
fn concurrent_refreshes_share_one_http_request_and_one_event() -> Result {
    use vela_bus::{ModuleId, ModuleSpec};
    use vela_protocol::contracts::control::ShutdownPhase;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let temp = tempfile::tempdir()?;
    let handle = mount(&mut runtime, temp.path(), url)?;
    let mut changes = handle.watch_preset_changes();
    let (results, replies) = mpsc::channel();
    let id = ModuleId::new("preset-observer")?;
    let mailbox = runtime.spawn_module(
        ModuleSpec::new(id.clone(), ShutdownPhase::Active),
        move |bus, _mailbox, table| {
            let reply = bus.registry().reply_opcode::<ConfigRefreshPresets>();
            table.on_reply::<ConfigRefreshPresets>(reply, move |_, env| {
                let _ = results.send(env.payload);
            });
        },
    )?;
    let timeout = Duration::from_secs(3);
    bus.send_command(
        &mailbox,
        Envelope::new(TraceContext::new(), ConfigRefreshPresets),
    )?;
    assert!(request(&bus, ConfigGetModels)??.sync_status.refreshing);
    assert!(changes.has_changed()?);
    changes.borrow_and_update();
    bus.send_command(
        &mailbox,
        Envelope::new(TraceContext::new(), ConfigRefreshPresets),
    )?;
    // A query on the same mailbox confirms both requests are queued before we respond.
    assert!(request(&bus, ConfigGetModels)??.sync_status.refreshing);
    serve(&listener, "200 OK", FEED)?;
    drop(listener);
    for _ in 0..2 {
        assert!(!replies.recv_timeout(timeout)???.refreshing);
    }
    assert!(changes.has_changed()?);
    assert_eq!(request(&bus, ConfigGetModels)??.presets.revision, 2);
    Ok(())
}

#[test]
fn automatic_refresh_keeps_reads_live_and_shutdown_cancels_io() -> Result {
    let temp = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let (tx, rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let accepted = listener.accept();
        let _ = tx.send(accepted);
    });
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), url)?;
    let _socket = rx.recv_timeout(Duration::from_secs(10))??;
    assert!(request(&bus, ConfigGetModels)??.sync_status.refreshing);
    assert_eq!(request(&bus, ConfigGetModels)??.presets.revision, 1);
    // A stalled transfer must not block the serial configuration writer.
    std::fs::write(temp.path().join("core.toml"), "[core]\nlog_level='debug'")?;
    assert_eq!(request(&bus, ConfigReload)??.revision, 2);
    let start = std::time::Instant::now();
    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    assert!(start.elapsed() < Duration::from_secs(2));
    server.join().map_err(|_| "server panicked")?;
    Ok(())
}

#[test]
#[ignore = "explicit live check of the public models.dev feed"]
fn live_presets() -> Result {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), crate::remote::SOURCE.to_owned())?;
    let offline = request(&bus, ConfigGetModels)??.sync_status;
    let status = request(&bus, ConfigRefreshPresets)??;
    println!("{status:?}");
    assert!(status.models > offline.models);
    Ok(())
}

const ROUTE_DEFAULTS: &str = r#"
[core]
default_model="router/anthropic/claude-sonnet-5.5"
[models]
auto_update=false
"#;
const ROUTES: &str = r#"
[providers.router]
preset="openrouter"
models=["anthropic/claude-sonnet-5.5"]
[providers.work]
preset="openai"
models=["gpt-6.3-astra"]
[providers.custom]
default_protocol="responses"
base_url="https://example.org"
models=["gpt-6.3-astra"]
"#;

#[test]
fn enabled_models_follow_metadata_without_copying_it_to_user_files() -> Result {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("core.toml");
    std::fs::write(&path, ROUTE_DEFAULTS)?;
    let accounts = temp.path().join("providers.toml");
    std::fs::write(&accounts, ROUTES)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || serve(&listener, "200 OK", FEED));
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), url)?;
    let before = request(&bus, ConfigGetModels)??;
    assert_eq!(
        before.profiles[0].model_id,
        "anthropic/claude-sonnet-5.5:router"
    );
    let refresh = request(&bus, ConfigRefreshPresets)??;
    assert!(!refresh.auto_update);
    server.join().map_err(|_| "server")??;
    let after = request(&bus, ConfigGetModels)??;
    assert_eq!(after.models.len(), before.models.len());
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(
        after
            .models
            .iter()
            .find(|m| m.provider == "work")
            .ok_or("work")?
            .capabilities
            .context_window,
        Some(2_000_000)
    );
    assert_eq!(
        after
            .models
            .iter()
            .find(|m| m.provider == "custom")
            .ok_or("custom")?
            .capabilities
            .context_window,
        None
    );
    let add = |preset_revision| ConfigEditModels {
        revision: after.revision,
        edit: ModelConfigEdit::AddPresetModels {
            provider: "work".into(),
            ids: vec!["new".into()],
            preset_revision,
        },
    };
    assert!(request(&bus, add(before.presets.revision))?.is_err());
    assert_eq!(std::fs::read_to_string(&accounts)?, ROUTES);
    let saved = request(&bus, add(after.presets.revision))??;
    assert_eq!(saved.revision, after.revision + 1);
    let text = std::fs::read_to_string(&accounts)?;
    assert!(!text.contains("context_window") && !text.contains("capabilities"));
    assert_eq!(std::fs::read_to_string(path)?, ROUTE_DEFAULTS);
    let state = loader(temp.path()).load()?;
    assert_eq!(
        state.providers["work"].models[1]
            .capabilities
            .context_window,
        Some(100_000)
    );
    assert_eq!(
        state.providers["work"].base_url,
        "https://api.openai.com/v1"
    );
    Ok(())
}

#[test]
fn project_cannot_change_network_settings_or_model_templates() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir(root.join(".vela"))?;
    let loader = ConfigLoader::new(
        ConfigOverrides {
            working_directory: Some(root.to_owned()),
            ..Default::default()
        },
        std::sync::Arc::new(MapEnv::new()),
    );
    let project = root.join(".vela").join("core.toml");
    std::fs::write(&project, "[models]\nauto_update=true")?;
    let err = loader.load().err().ok_or("accepted project settings")?;
    assert_eq!(err.location, "models");
    std::fs::write(&project, "[[models.presets]]\nid='openai'\nhidden=true")?;
    let err = loader.load().err().ok_or("accepted project presets")?;
    assert_eq!(err.location, project.display().to_string());
    assert!(err.message.contains("unknown field `presets`"), "{err}");
    Ok(())
}

#[test]
fn automatic_checks_follow_reloaded_settings() -> Result {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), String::new())?;
    let before = request(&bus, ConfigGetModels)??;
    assert!(before.sync_status.auto_update);
    for enabled in [false, true] {
        std::fs::write(
            temp.path().join("core.toml"),
            format!("[models]\nauto_update = {enabled}"),
        )?;
        assert_eq!(request(&bus, ConfigReload)??.revision, before.revision);
        let view = request(&bus, ConfigGetModels)??;
        assert_eq!(view.sync_status.auto_update, enabled);
        assert!(view.sync_status.last_error.is_none());
        assert_eq!(view.presets.revision, before.presets.revision);
    }
    Ok(())
}

#[test]
fn preset_schema_errors_do_not_echo_credentials() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    std::fs::write(
        temp.path().join("presets.toml"),
        "[[models.presets]]\nid='openai'\napi_key='private-value'",
    )?;
    let err = loader(temp.path())
        .load()
        .err()
        .ok_or("accepted credential")?;
    assert!(!err.message.contains("private-value"));
    assert!(err.message.contains("line 3"), "{err}");
    Ok(())
}

#[test]
fn local_models_can_extend_remote_only_providers_offline() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    std::fs::write(
        temp.path().join("presets.toml"),
        r#"
[[models.presets]]
id = "remote-only"
remote_id = "zai"
default_protocol = "chat_completions"
base_url = "https://example.org/v1"
models = [{id = "local"}]
"#,
    )?;
    let loader = loader(temp.path());
    let (_, data) = crate::worker::PresetInputs::open(&loader, loader.load()?);
    let provider = data
        .templates
        .providers
        .iter()
        .find(|p| p.id == "remote-only")
        .ok_or("missing provider")?;
    assert_eq!(provider.base_url, "https://example.org/v1");
    assert_eq!(provider.models[0].id, "local");
    Ok(())
}

#[test]
fn removing_default_provider_rebinds_or_clears_the_default_route() -> Result {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("core.toml");
    std::fs::write(
        &path,
        r#"
[core]
default_model="one/model"
"#,
    )?;
    std::fs::write(
        temp.path().join("providers.toml"),
        r#"
[providers.one]
preset="openai"
models=["model"]
[providers.two]
preset="openrouter"
models=["a/b:7b"]
"#,
    )?;
    let loader = loader(temp.path());
    let remove = |provider: &str, replacement| {
        crate::model_edit::apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: provider.to_owned(),
                replacement,
            },
        )
    };
    assert!(remove("one", None).is_err());
    let state = remove("one", Some(("two".into(), "a/b:7b".into())))?;
    assert_eq!(
        state.profiles[&state.core.default_profile].model_id,
        "a/b:7b:two"
    );
    assert!(std::fs::read_to_string(&path)?.contains("two/a/b:7b"));
    let state = remove("two", None)?;
    assert!(state.providers.is_empty());
    assert!(!std::fs::read_to_string(&path)?.contains("default_model"));
    Ok(())
}

#[test]
fn model_declarations_share_defaults_and_respect_explicit_overrides() -> Result {
    use vela_protocol::contracts::config::ModelProtocol;
    use vela_protocol::{Modality, ThinkingCapability};
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    std::fs::write(
        temp.path().join("providers.toml"),
        r#"
[providers.short]
preset = "deepseek"
models = ["deepseek-flash", "deepseek-v4-pro"]
[providers.table]
preset = "deepseek"
models = [
 { id = "deepseek-flash", capabilities = { preserve_thinking = false, input_modalities = ["tEXt"], thinking = { supported_efforts = ["hIGh"] } } },
 { id = "deepseek-v4-pro", capabilities = { hosted_web_search = false, thinking = { supported = false } } },
 { id = "future", protocol = "responses", capabilities = { hosted_web_search = true } },
]
[providers.custom]
default_protocol = "chat_completions"
dialect = "deepseek"
base_url = "https://api.deepseek.com"
models = ["deepseek-flash"]
[providers.other]
preset = "deepseek"
default_protocol = "chat_completions"
models = ["deepseek-flash"]
[providers.router]
preset = "openrouter"
models = ["deepseek/deepseek-v4-pro"]
"#,
    )?;
    let providers = loader(temp.path()).load()?.providers;
    let short = &providers["short"].models;
    let table = &providers["table"].models;
    assert!(short[0].capabilities.hosted_web_search);
    assert_eq!(short[0].protocol, ModelProtocol::ChatCompletions);
    assert!(short[1].capabilities.hosted_web_search);
    assert_eq!(short[1].protocol, ModelProtocol::Responses);
    let mut expected = short[0].clone();
    assert!(expected.capabilities.preserve_thinking);
    expected.capabilities.preserve_thinking = false;
    expected.capabilities.input_modalities = vec![Modality::Text];
    expected.capabilities.thinking.supported_efforts = vec![ThinkingEffort::High];
    assert_eq!(table[0], expected);
    assert_eq!(
        table[1].capabilities.thinking,
        ThinkingCapability::default()
    );
    assert!(!table[1].capabilities.hosted_web_search);
    assert_eq!(table[1].protocol, ModelProtocol::Responses);
    assert!(table[2].capabilities.hosted_web_search);
    assert_eq!(table[2].protocol, ModelProtocol::Responses);
    assert!(providers["custom"].models[0].capabilities.preserve_thinking);
    for name in ["other", "custom", "router"] {
        assert!(!providers[name].models[0].capabilities.hosted_web_search);
    }
    Ok(())
}

#[test]
fn protocol_overrides_are_validated_separately_from_search() -> Result {
    use vela_protocol::contracts::config::ModelProtocol;
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    let path = temp.path().join("providers.toml");
    std::fs::write(
        &path,
        r#"
[providers.work]
preset = "openai"
models = [
 "gpt-5.4-mini",
 {id="future", capabilities={hosted_web_search=true}},
 {id="local", protocol="chat_completions"},
]
"#,
    )?;
    let state = loader(temp.path()).load()?;
    let models = &state.providers["work"].models;
    for model in &models[..2] {
        assert_eq!(model.protocol, ModelProtocol::Responses);
        assert!(model.capabilities.hosted_web_search);
    }
    assert_eq!(models[2].protocol, ModelProtocol::ChatCompletions);
    assert!(!models[2].capabilities.hosted_web_search);
    std::fs::write(
        &path,
        "[providers.work]\npreset='anthropic'\nmodels=[{id='bad',protocol='responses'}]",
    )?;
    let err = loader(temp.path())
        .load()
        .err()
        .ok_or("invalid protocol accepted")?;
    assert_eq!(err.location, "providers.work.models[0].protocol");
    Ok(())
}

#[test]
fn invalid_capabilities_report_the_offending_field() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    for (patch, field) in [
        ("unknown = true", "unknown"),
        ("hosted_web_search = 'invalid'", "hosted_web_search"),
        ("context_window = 0", "context_window"),
        ("max_output_tokens = 0", "max_output_tokens"),
        ("context_window = 4096", "max_output_tokens"),
        ("input_modalities = ['image']", "input_modalities"),
        ("output_modalities = ['image']", "output_modalities"),
        (
            "thinking = {supported = false, default_effort = 'low'}",
            "thinking.default_effort",
        ),
        (
            "thinking = {supported = false, supported_efforts = ['low']}",
            "thinking.supported_efforts",
        ),
        (
            "thinking = {default_effort = 'medium'}",
            "thinking.default_effort",
        ),
        ("thinking = {typo = true}", "thinking"),
    ] {
        std::fs::write(
            temp.path().join("providers.toml"),
            format!(
                "[providers.work]\npreset='deepseek'\nmodels=[{{id='deepseek-flash', capabilities={{ {patch} }} }}]"
            ),
        )?;
        let err = loader(temp.path())
            .load()
            .err()
            .ok_or("accepted invalid capability")?;
        assert_eq!(
            err.location,
            format!("providers.work.models[0].capabilities.{field}"),
            "{patch}"
        );
    }
    std::fs::write(
        temp.path().join("providers.toml"),
        "[providers.work]\npreset='openai'\nmodels=[{id='new', protocol='chat_completions', capabilities={hosted_web_search=true}}]",
    )?;
    let err = loader(temp.path())
        .load()
        .err()
        .ok_or("accepted unsupported provider")?;
    assert!(err.location.ends_with("hosted_web_search"));
    assert!(err.message.contains("Responses"));
    Ok(())
}

#[test]
fn selected_models_persist_only_differences_and_rebuild_without_picker_data() -> Result {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("providers.toml");
    std::fs::write(
        &path,
        r#"
[providers.work]
preset = "deepseek"
"#,
    )?;
    let presets = temp.path().join("presets.toml");
    std::fs::write(
        &presets,
        r#"
[[models.presets]]
id = "deepseek"
models = [
 {id="deepseek-v4-pro", capabilities={hosted_web_search=false, preserve_thinking=false, thinking={supported=false}}},
 {id="future", protocol="responses", capabilities={hosted_web_search=true, context_window=18000}},
]
"#,
    )?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, temp.path(), String::new())?;
    let view = request(&bus, ConfigGetModels)??;
    let saved = request(
        &bus,
        ConfigEditModels {
            revision: view.revision,
            edit: ModelConfigEdit::AddPresetModels {
                provider: "work".into(),
                ids: vec![
                    "deepseek-flash".into(),
                    "deepseek-v4-pro".into(),
                    "future".into(),
                ],
                preset_revision: view.presets.revision,
            },
        },
    )??;
    let doc: toml::Table = toml::from_str(&std::fs::read_to_string(&path)?)?;
    let models = &doc["providers"]["work"]["models"];
    assert_eq!(models[0].as_str(), Some("deepseek-flash"));
    let expected: toml::Table = toml::from_str(
        r"
hosted_web_search = false
preserve_thinking = false
thinking = { supported = false }
",
    )?;
    assert_eq!(models[1]["capabilities"].as_table(), Some(&expected));
    assert_eq!(
        models[2]["capabilities"].as_table().map(toml::Table::len),
        Some(2)
    );
    std::fs::remove_file(presets)?;
    let state = loader(temp.path()).load()?;
    let configured = &state.providers["work"].models;
    assert!(!configured[1].capabilities.hosted_web_search);
    assert_eq!(
        configured[1].protocol,
        vela_protocol::contracts::config::ModelProtocol::Responses
    );
    assert!(configured[2].capabilities.hosted_web_search);
    assert_eq!(
        configured[2].protocol,
        vela_protocol::contracts::config::ModelProtocol::Responses
    );
    for model in configured {
        let original = saved
            .models
            .iter()
            .find(|m| m.model_id == model.id)
            .ok_or("missing saved model")?;
        assert_eq!(model.capabilities, original.capabilities);
    }
    Ok(())
}

#[test]
fn remote_metadata_cannot_grant_or_remove_hosted_search() -> Result {
    let feed = parse_feed(br#"{"deepseek":{"models":{
        "deepseek-flash":{"id":"deepseek-flash","hosted_web_search":false},
        "new":{"id":"new","tool_call":true,"limit":{"context":42000},"hosted_web_search":true,"protocol":"responses"}
    }}}"#)?;
    let view = crate::pipeline::presets::compose(
        Some(&feed),
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let models = &view
        .providers
        .iter()
        .find(|p| p.id == "deepseek")
        .ok_or("provider")?
        .models;
    for (id, mode) in [("deepseek-flash", true), ("new", false)] {
        let model = models.iter().find(|m| m.id == id).ok_or("model")?;
        assert_eq!(model.capabilities.hosted_web_search, mode);
        assert_eq!(
            model.protocol,
            vela_protocol::contracts::config::ModelProtocol::ChatCompletions
        );
        assert!(model.capabilities.preserve_thinking);
    }
    Ok(())
}

#[test]
fn native_search_presets_allow_individual_overrides() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    std::fs::write(
        temp.path().join("providers.toml"),
        r#"
[providers.claude]
preset = "anthropic"
models = ["claude-sonnet-4-6", {id = "future", capabilities = {hosted_web_search = true}}]
[providers.google]
preset = "gemini"
models = ["gemini-4-neon", {id = "gemini-4-carbon", capabilities = {hosted_web_search = false}}]
"#,
    )?;
    let providers = loader(temp.path()).load()?.providers;
    assert!(
        providers["claude"]
            .models
            .iter()
            .all(|m| m.capabilities.hosted_web_search)
    );
    assert!(providers["google"].models[0].capabilities.hosted_web_search);
    assert!(!providers["google"].models[1].capabilities.hosted_web_search);
    Ok(())
}

#[test]
fn thinking_off_follows_toggles_none_and_local_capabilities() -> Result {
    use vela_protocol::ThinkingEffort::{High, Low, Minimal, Off};
    use vela_protocol::ThinkingMode;

    let feed = parse_feed(br#"{
        "opencode-go":{"models":{
            "deepseek-v4.1-flash":{"id":"deepseek-v4.1-flash","tool_call":true,"reasoning":true,
                "limit":{"context":1000000},"reasoning_options":[{"type":"effort","values":["low","high"]}]},
            "qwen-new":{"id":"qwen-new","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"toggle"}]},
            "basic":{"id":"basic","tool_call":true,"reasoning":true,"limit":{"context":8000}},
            "deepseek-v4-pro":{"id":"deepseek-v4-pro","reasoning":false}
        }},
        "openai":{"models":{
            "new":{"id":"new","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"effort","values":["none","low"]}]}
        }},
        "zai":{"models":{
            "glm-switch":{"id":"glm-switch","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"toggle"},{"type":"effort","values":["high","none"]}]}
        }},
        "google":{"models":{
            "gemini-2.5-flash":{"id":"gemini-2.5-flash","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"toggle"},{"type":"budget_tokens"}]},
            "gemini-2.5-pro":{"id":"gemini-2.5-pro","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"budget_tokens"}]},
            "level":{"id":"level","tool_call":true,"reasoning":true,"limit":{"context":8000},
                "reasoning_options":[{"type":"effort","values":["minimal","low"]}]}
        }}
    }"#)?;
    let presets = crate::pipeline::presets::compose(
        Some(&feed),
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let caps = |provider: &str, model: &str| {
        presets
            .providers
            .iter()
            .find(|p| p.id == provider)
            .and_then(|p| p.models.iter().find(|m| m.id == model))
            .map(|m| &m.capabilities)
            .ok_or("missing model")
    };
    for (provider, model, expected) in [
        ("opencode-go", "deepseek-v4.1-flash", vec![Off, Low, High]),
        ("opencode-go", "deepseek-v4-pro", vec![]),
        ("opencode-go", "qwen-new", vec![Off]),
        ("opencode-go", "basic", vec![]),
        ("openai", "new", vec![Off, Low]),
        ("zai", "glm-switch", vec![Off, High]),
        ("gemini", "gemini-2.5-flash", vec![Off]),
        ("gemini", "gemini-2.5-pro", vec![]),
        ("gemini", "level", vec![Minimal, Low]),
    ] {
        assert_eq!(
            caps(provider, model)?.thinking.supported_efforts,
            expected,
            "{model}"
        );
    }
    assert_eq!(
        caps("opencode-go", "qwen-new")?.thinking_mode,
        ThinkingMode::EnableThinking
    );
    assert_eq!(
        caps("zai", "glm-switch")?.thinking_mode,
        ThinkingMode::ThinkingType
    );
    assert_eq!(
        caps("gemini", "gemini-2.5-flash")?.thinking_mode,
        ThinkingMode::Budget
    );
    assert_eq!(
        caps("openrouter", "qwen/qwen4-max")?.thinking_mode,
        ThinkingMode::ReasoningEnabled
    );
    Ok(())
}

#[test]
fn remote_effort_names_are_interpreted_by_the_selected_protocol() -> Result {
    let feed = parse_feed(
        br#"{"google":{"models":{"sample":{
        "id":"sample","tool_call":true,"reasoning":true,"limit":{"context":8000},
        "reasoning_options":[{"type":"effort","values":["high","xhigh"]}]
    }}}}"#,
    )?;
    let patch = toml::from_str(
        r#"
id = "gateway"
remote_id = "google"
base_url = "https://example.org"
default_protocol = "messages"
"#,
    )?;
    let settings = crate::pipeline::models::ModelSettings {
        presets: vec![patch],
        ..Default::default()
    };
    let presets = crate::pipeline::presets::compose(Some(&feed), &settings)?;
    for (id, expected) in [
        ("gemini", vec![ThinkingEffort::High, ThinkingEffort::XHigh]),
        ("gateway", vec![ThinkingEffort::High, ThinkingEffort::XHigh]),
    ] {
        let model = presets
            .providers
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.models.iter().find(|m| m.id == "sample"))
            .ok_or("missing sample")?;
        assert_eq!(model.capabilities.thinking.supported_efforts, expected);
    }
    Ok(())
}

#[test]
fn feed_pricing_reaches_templates_and_local_overrides_replace_it_wholesale() -> Result {
    use vela_protocol::ModelPricing;
    let feed = parse_feed(
        br#"{"openai":{"models":{
        "priced":{"id":"priced","tool_call":true,"limit":{"context":8000},
          "cost":{"input":3.0,"output":15.0,"cache_read":0.3,"cache_write":3.75}},
        "malformed":{"id":"malformed","tool_call":true,"limit":{"context":8000},
          "cost":{"input":"3.0","output":15.0}}
    }}}"#,
    )?;
    let patch = toml::from_str(
        r#"
id = "openai"
models = [{ id = "priced", capabilities = { pricing = { input = 1.0, output = 2.0 } } }]
"#,
    )?;
    let settings = crate::pipeline::models::ModelSettings {
        presets: vec![patch],
        ..Default::default()
    };
    let presets = crate::pipeline::presets::compose(Some(&feed), &settings)?;
    let openai = presets
        .providers
        .iter()
        .find(|p| p.id == "openai")
        .ok_or("missing openai")?;
    let priced = openai
        .models
        .iter()
        .find(|m| m.id == "priced")
        .ok_or("missing priced")?;
    // Local `pricing` replaces the whole record: inherited cache rates do not leak in.
    assert_eq!(
        priced.capabilities.pricing,
        Some(ModelPricing {
            input_per_mtok_micros: 1_000_000,
            output_per_mtok_micros: 2_000_000,
            cache_read_per_mtok_micros: None,
            cache_write_per_mtok_micros: None,
        })
    );
    // Malformed remote cost keeps the model and only drops pricing.
    let malformed = openai
        .models
        .iter()
        .find(|m| m.id == "malformed")
        .ok_or("dropped malformed")?;
    assert_eq!(malformed.capabilities.pricing, None);
    assert_eq!(malformed.capabilities.context_window, Some(8000));
    Ok(())
}

#[test]
fn openai_feed_keeps_xhigh_distinct_from_max() -> Result {
    use vela_protocol::ThinkingEffort::{High, Low, Max, Medium, Off, XHigh};

    let feed = parse_feed(br#"{
        "openai":{"models":{
            "gpt-6.2-sol":{"id":"gpt-6.2-sol","tool_call":true,"reasoning":true,"limit":{"context":1050000},
                "reasoning_options":[{"type":"effort","values":["low","medium","high","xhigh","max"]}]},
            "gpt-5.4":{"id":"gpt-5.4","tool_call":true,"reasoning":true,"limit":{"context":400000},
                "reasoning_options":[{"type":"effort","values":["none","low","medium","high","xhigh"]}]}
        }}
    }"#)?;
    let presets = crate::pipeline::presets::compose(
        Some(&feed),
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let efforts = |id: &str| -> Result<Vec<ThinkingEffort>> {
        Ok(presets
            .providers
            .iter()
            .find(|p| p.id == "openai")
            .and_then(|p| p.models.iter().find(|m| m.id == id))
            .ok_or("missing openai model")?
            .capabilities
            .thinking
            .supported_efforts
            .clone())
    };
    assert_eq!(efforts("gpt-6.2-sol")?, vec![Low, Medium, High, XHigh, Max]);
    assert_eq!(efforts("gpt-5.4")?, vec![Off, Low, Medium, High, XHigh]);
    Ok(())
}

#[test]
fn opencode_go_preset_preserves_endpoint_and_protocol() -> Result {
    use vela_protocol::contracts::config::ModelProtocol;

    let feed = parse_feed(
        br#"{"opencode-go":{"models":{
  "claude-future":{"id":"claude-future","name":"New Claude","tool_call":true,"reasoning":true,"reasoning_options":[{"type":"effort","values":["low","high","max"]}],"limit":{"context":1000000,"output":128000},"provider":{"npm":"@ai-sdk/anthropic"}}
}}}"#,
    )?;
    let composed = crate::pipeline::presets::compose(
        Some(&feed),
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let opencode_go = composed
        .providers
        .iter()
        .find(|p| p.id == "opencode-go")
        .ok_or("missing opencode-go preset")?;
    assert!(opencode_go.available);
    assert_eq!(
        opencode_go.protocols.default_protocol,
        ModelProtocol::ChatCompletions
    );
    assert_eq!(
        opencode_go.base_url,
        "https://opencode.ai/inference/go/openai/v1"
    );
    assert_eq!(opencode_go.api_key_env.as_deref(), Some("OPENCODE_API_KEY"));
    let go_new = opencode_go
        .models
        .iter()
        .find(|m| m.id == "claude-future")
        .ok_or("missing opencode-go remote model")?;
    assert_eq!(go_new.protocol, ModelProtocol::ChatCompletions);
    assert!(
        go_new
            .capabilities
            .thinking
            .supported_efforts
            .contains(&ThinkingEffort::Max)
    );
    Ok(())
}

#[test]
fn commandcode_preset_preserves_endpoint_and_protocols() -> Result {
    use vela_protocol::contracts::config::ModelProtocol;

    let feed = parse_feed(
        br#"{"commandcode":{"models":{
  "claude-sonnet-5-5":{"id":"claude-sonnet-5-5","tool_call":true,"reasoning":true,"reasoning_options":[{"type":"effort","values":["low","medium","high","max"]}],"limit":{"context":1000000,"output":128000},"provider":{"npm":"@ai-sdk/anthropic"}},
  "claude-opus-4-7":{"id":"claude-opus-4-7","name":"Claude Opus 4.7","tool_call":true,"reasoning":true,"reasoning_options":[{"type":"effort","values":["low","medium","high","max"]}],"limit":{"context":1000000,"output":128000},"provider":{"api":"https://ignored.invalid"}},
  "new-open":{"id":"new-open","provider":{"npm":"@ai-sdk/anthropic"},"name":"New Open","tool_call":true,"reasoning":true,"reasoning_options":[{"type":"effort","values":["low","high","max"]}],"limit":{"context":500000,"output":128000}}
}}}"#,
    )?;
    let composed = crate::pipeline::presets::compose(
        Some(&feed),
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let commandcode = composed
        .providers
        .iter()
        .find(|p| p.id == "commandcode")
        .ok_or("missing commandcode preset")?;
    assert!(commandcode.available);
    assert_eq!(
        commandcode.protocols.default_protocol,
        ModelProtocol::ChatCompletions
    );
    assert_eq!(
        commandcode.base_url,
        "https://api.commandcode.ai/provider/v1"
    );
    assert_eq!(commandcode.api_key_env.as_deref(), Some("CMD_API_KEY"));
    for claude_id in ["claude-sonnet-5-5", "claude-opus-4-7"] {
        let model = commandcode
            .models
            .iter()
            .find(|m| m.id == claude_id)
            .ok_or("missing commandcode claude model")?;
        assert_eq!(model.protocol, ModelProtocol::Messages, "{claude_id}");
        assert!(model.capabilities.preserve_thinking, "{claude_id}");
        assert!(
            model
                .capabilities
                .thinking
                .supported_efforts
                .contains(&ThinkingEffort::Max),
            "{claude_id}"
        );
    }
    let cc_open = commandcode
        .models
        .iter()
        .find(|m| m.id == "new-open")
        .ok_or("missing commandcode open model")?;
    assert_eq!(cc_open.protocol, ModelProtocol::ChatCompletions);
    assert!(
        cc_open
            .capabilities
            .thinking
            .supported_efforts
            .contains(&ThinkingEffort::Max)
    );
    Ok(())
}

#[test]
fn gateway_preset_edits_preserve_model_protocols_on_reload() -> Result {
    use vela_protocol::contracts::config::ModelProtocol::{ChatCompletions, Messages, Responses};

    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    let presets = crate::pipeline::presets::compose(
        None,
        &crate::pipeline::models::ModelSettings::default(),
    )?;
    let loader = loader(temp.path());
    let cases = [
        (
            "opencode",
            "https://opencode.ai/inference/openai/v1",
            "OPENCODE_API_KEY",
            [
                ("gpt-5.4-mini", Responses),
                ("kimi-k3.1-pro", ChatCompletions),
            ],
        ),
        (
            "opencode-go",
            "https://opencode.ai/inference/go/openai/v1",
            "OPENCODE_API_KEY",
            [
                ("glm-5.4", ChatCompletions),
                ("deepseek-v4.1-flash", ChatCompletions),
            ],
        ),
        (
            "commandcode",
            "https://api.commandcode.ai/provider/v1",
            "CMD_API_KEY",
            [
                ("claude-sonnet-5-5", Messages),
                ("gpt-6.1-terra", ChatCompletions),
            ],
        ),
        (
            "vercel",
            "https://ai-gateway.vercel.sh/v1",
            "AI_GATEWAY_API_KEY",
            [
                ("openai/gpt-6.3-astra", Responses),
                ("google/gemini-4-neon", ChatCompletions),
            ],
        ),
    ];
    for (id, base_url, env, models) in cases {
        let preset = presets
            .providers
            .iter()
            .find(|p| p.id == id)
            .ok_or("provider")?;
        assert_eq!(preset.base_url, base_url);
        assert_eq!(preset.api_key_env.as_deref(), Some(env));
        save_preset(
            &loader,
            &presets,
            preset,
            id,
            models
                .into_iter()
                .map(|(model, _)| model.to_owned())
                .collect(),
        )?;
    }

    let state = loader.load()?;
    for (id, _, _, models) in cases {
        let saved = &state.providers[id].models;
        assert_eq!(saved.len(), models.len());
        for (model, (expected, protocol)) in saved.iter().zip(models) {
            assert_eq!(model.id, expected);
            assert_eq!(model.protocol, protocol);
            assert_eq!(model.capabilities.preserve_thinking, protocol == Messages);
        }
    }
    Ok(())
}

#[test]
fn local_rules_follow_the_longest_prefix_and_explicit_model_wins() -> Result {
    use vela_protocol::contracts::config::ModelProtocol::{ChatCompletions, Messages, Responses};
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    std::fs::write(
        temp.path().join("providers.toml"),
        r#"
[providers.local]
default_protocol = "chat_completions"
supported_protocols = ["chat_completions", "messages", "responses"]
base_url = "https://example.org/v1"
model_rules = [
    { id_prefix = "lab/small-", protocol = "responses" },
    { id_prefix = "lab/", protocol = "messages" },
]
models = [
    "basic", "lab/model", "lab/small-model",
    { id = "lab/except", protocol = "chat_completions" },
    { id = "custom", protocol = "messages" },
    { id = "lab/opt-out", capabilities = { preserve_thinking = false } },
]
[providers.go]
preset = "opencode-go"
models = ["claude-future"]
[providers.cc]
preset = "commandcode"
models = ["claude-future", { id = "claude-haiku-5-5", protocol = "chat_completions" }]
"#,
    )?;
    let providers = loader(temp.path()).load()?.providers;
    let models = &providers["local"].models;
    assert_eq!(
        models
            .iter()
            .map(|m| (m.protocol, m.capabilities.preserve_thinking))
            .collect::<Vec<_>>(),
        [
            (ChatCompletions, false),
            (Messages, true),
            (Responses, false),
            (ChatCompletions, false),
            (Messages, true),
            (Messages, false)
        ]
    );
    assert_eq!(providers["go"].models[0].protocol, ChatCompletions);
    assert_eq!(providers["cc"].models[0].protocol, Messages);
    let switched = &providers["cc"].models[1];
    assert!(!switched.capabilities.preserve_thinking);
    assert!(
        switched
            .capabilities
            .thinking
            .supported_efforts
            .contains(&ThinkingEffort::Max)
    );
    Ok(())
}

#[test]
fn invalid_local_protocol_policies_fail_before_use() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    let file = temp.path().join("providers.toml");
    for (entry, field) in [
        ("supported_protocols = ['responses']", "supported_protocols"),
        (
            "supported_protocols = ['chat_completions','chat_completions']",
            "supported_protocols[1]",
        ),
        (
            "supported_protocols = ['chat_completions','messages']\ndialect = 'deepseek'",
            "dialect",
        ),
        (
            "models = [{id='m',protocol='messages'}]",
            "models[0].protocol",
        ),
        (
            "model_rules = [{id_prefix='m',protocol='messages'}]",
            "model_rules[0].protocol",
        ),
        (
            "model_rules = [{id_prefix='',protocol='chat_completions'}]",
            "model_rules[0].id_prefix",
        ),
        (
            "model_rules = [{id_prefix='m',protocol='chat_completions'}, {id_prefix='m',protocol='chat_completions'}]",
            "model_rules[1].id_prefix",
        ),
    ] {
        std::fs::write(
            &file,
            format!(
                "[providers.test]\nbase_url='https://example.org'\ndefault_protocol='chat_completions'\n{entry}"
            ),
        )?;
        let err = loader(temp.path())
            .load()
            .err()
            .ok_or("invalid policy accepted")?;
        assert_eq!(err.location, format!("providers.test.{field}"), "{entry}");
    }
    std::fs::write(
        &file,
        "[providers.test]\nkind='openai_chat'\nbase_url='https://example.org'",
    )?;
    let error = loader(temp.path())
        .load()
        .err()
        .ok_or("unknown key accepted")?;
    assert!(error.message.contains("unknown field `kind`"));
    Ok(())
}

#[test]
fn custom_remote_policy_survives_removing_the_picker_and_cache() -> Result {
    use vela_protocol::contracts::config::ModelProtocol;
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("core.toml");
    std::fs::write(&file, "[models]\nauto_update=false")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || {
        serve(&listener, "200 OK", FEED)?;
        serve(
            &listener,
            "200 OK",
            r#"{"external":{"models":{
          "family/m":{"id":"family/m","tool_call":true,"limit":{"context":8192}},
          "other":{"id":"other","tool_call":true,"reasoning":true,
            "reasoning_options":[{"type":"effort","values":["high","max"]}],"limit":{"context":4096}}
        }}}"#,
        )
    });
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = mount(&mut runtime, temp.path(), url)?;
    request(&bus, ConfigRefreshPresets)??;
    std::fs::write(
        temp.path().join("presets.toml"),
        r#"
[[models.presets]]
id = "company"
remote_id = "external"
base_url = "https://example.org/v1"
default_protocol = "chat_completions"
supported_protocols = ["chat_completions", "messages"]
model_rules = [{ id_prefix = "family/", protocol = "messages" }]
models = [{id="other", protocol="messages", capabilities={preserve_thinking=false}}]
"#,
    )?;
    request(&bus, ConfigReload)??;
    request(&bus, ConfigRefreshPresets)??;
    assert!(
        !server
            .join()
            .map_err(|_| "server")??
            .contains("if-none-match")
    );
    let view = request(&bus, ConfigGetModels)??;
    let template = view
        .presets
        .providers
        .iter()
        .find(|p| p.id == "company")
        .ok_or("preset")?;
    assert_eq!(template.models.len(), 2);
    let loader = loader(temp.path());
    save_preset(
        &loader,
        &view.presets,
        template,
        "work",
        template.models.iter().map(|m| m.id.clone()).collect(),
    )?;
    std::fs::remove_file(temp.path().join("presets.toml"))?;
    std::fs::remove_file(temp.path().join("cache/models.dev.json"))?;
    let config = loader.load()?;
    let provider = &config.providers["work"];
    assert_eq!(provider.protocols, template.protocols);
    assert_eq!(provider.models, template.models);
    assert_eq!(provider.models[0].protocol, ModelProtocol::Messages);
    assert!(provider.models[0].capabilities.preserve_thinking);
    let other = &provider.models[1];
    assert!(!other.capabilities.preserve_thinking);
    assert!(
        other
            .capabilities
            .thinking
            .supported_efforts
            .contains(&ThinkingEffort::Max)
    );
    Ok(())
}

fn save_preset(
    loader: &ConfigLoader,
    presets: &vela_protocol::contracts::config::ModelPresets,
    template: &vela_protocol::contracts::config::ProviderPreset,
    name: &str,
    ids: Vec<String>,
) -> Result {
    use vela_protocol::contracts::config::ProviderCredential;
    crate::model_edit::apply(
        loader,
        &ModelConfigEdit::AddProvider {
            name: name.into(),
            protocols: template.protocols.clone(),
            base_url: template.base_url.clone(),
            credential: template
                .api_key_env
                .clone()
                .map_or(ProviderCredential::None, ProviderCredential::Environment),
            preset_id: Some(template.id.clone()),
        },
    )?;
    crate::model_edit::apply_with_presets(
        loader,
        &ModelConfigEdit::AddPresetModels {
            provider: name.into(),
            ids,
            preset_revision: presets.revision,
        },
        presets,
    )?;
    Ok(())
}

#[test]
fn model_thinking_encoding_is_local_and_protocol_specific() -> Result {
    use vela_protocol::ThinkingMode;
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), "")?;
    let file = temp.path().join("providers.toml");
    std::fs::write(
        &file,
        r#"
[providers.a]
preset = "anthropic"
models = ["claude-sonnet-4-5", "claude-opus-5-5"]
[providers.g]
preset = "gemini"
models = [
    "gemini-2.5-pro", "gemini-4-neon", "models/gemini-2.5-flash",
    { id = "future", capabilities = { thinking_mode = "budget" } },
]
[providers.gateway]
preset = "commandcode"
models = ["claude-sonnet-4-5"]
"#,
    )?;
    let state = loader(temp.path()).load()?;
    let mode = |provider: &str, index: usize| {
        state.providers[provider].models[index]
            .capabilities
            .thinking_mode
    };
    assert_eq!(mode("a", 0), ThinkingMode::InterleavedBudget);
    assert_eq!(mode("a", 1), ThinkingMode::Default);
    assert_eq!(mode("g", 0), ThinkingMode::Budget);
    assert_eq!(mode("g", 1), ThinkingMode::Default);
    assert_eq!(mode("g", 2), ThinkingMode::Budget);
    assert_eq!(mode("g", 3), ThinkingMode::Budget);
    assert_eq!(mode("gateway", 0), ThinkingMode::Default);
    std::fs::write(
        &file,
        "[providers.p]\npreset='openai'\nmodels=[{id='bad',capabilities={thinking_mode='budget'}}]",
    )?;
    let err = loader(temp.path())
        .load()
        .err()
        .ok_or("invalid mode accepted")?;
    assert_eq!(
        err.location,
        "providers.p.models[0].capabilities.thinking_mode"
    );
    Ok(())
}

#[test]
fn two_open_instances_reuse_one_catalog_refresh() -> Result {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("core.toml"), OFFLINE)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let a = BusHandle::new();
    let b = BusHandle::new();
    let mut first = BusRuntime::new(a.clone());
    let mut second = BusRuntime::new(b.clone());
    let _handle_a = mount(&mut first, temp.path(), url.clone())?;
    let _handle_b = mount(&mut second, temp.path(), url)?;
    let server = thread::spawn(move || serve(&listener, "200 OK", FEED));
    let first_update = request(&a, ConfigRefreshPresets)??;
    server.join().map_err(|_| "server panicked")??;
    // The server is now gone. The second instance must revalidate the shared cache.
    let other = request(&b, ConfigRefreshPresets)??;
    assert!(first_update.checked_at.is_some());
    assert_eq!(first_update.checked_at, other.checked_at);
    assert_eq!(other.models, first_update.models);
    Ok(())
}
