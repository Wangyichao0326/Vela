//! Simulated deployment server and public feed. No external network or keys.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::{fs, sync::Arc};
use vela_protocol::contracts::config::{ConfigGetProviders, ModelProtocol};

const ACCOUNTS: &str = r#"[providers.go]
preset="opencode-go"
api_key="private-test"
models=["glm-5.4"]
[providers.pinned]
preset="opencode-go"
base_url="https://proxy.invalid/v1"
models=[{id="glm-5.4", capabilities={context_window=800000}}]
[providers.cc]
preset="commandcode"
models=["claude-new", "other", {id="special-x", protocol="chat_completions"}]
"#;

const RELEASE: &str = r#"version = 1
revision = 5
[[providers]]
id = "opencode-go"
base_url = "https://opencode.ai/inference/go/v2"
models = [{id="glm-5.4", capabilities={context_window=1600000}}]

[[providers]]
id = "commandcode"
model_rules = [
    {id_prefix="claude-", protocol="messages"},
    {id_prefix="special-", protocol="messages"},
    {id_prefix="other", protocol="messages"},
]
"#;

fn signer() -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(&[42; 32]).map_err(|_| "test key".into())
}

fn sign(payload: &str) -> Result<crate::signed::Document> {
    Ok(crate::signed::Document {
        payload: payload.to_owned(),
        signature: STANDARD.encode(signer()?.sign(payload.as_bytes())),
    })
}

fn channel_env(url: &str) -> Result<MapEnv> {
    Ok(MapEnv::new().with_var("VELA_PRESET_URL", url).with_var(
        "VELA_PRESET_PUBLIC_KEY",
        STANDARD.encode(signer()?.public_key().as_ref()),
    ))
}

#[test]
fn deployment_rejects_invalid_keys_untrusted_origins_and_replays() -> Result {
    use crate::signed::Channel;
    for url in [
        "http://example.org/data",
        "https://user@host/file",
        "https://host/file?key=123",
    ] {
        assert!(Channel::from_env(&channel_env(url)?).is_err());
    }
    let env = channel_env("https://example.org/updates")?;
    let channel = Channel::from_env(&env)?.ok_or("missing channel")?;
    assert!(Channel::from_env(&env.with_var("VELA_PRESET_PUBLIC_KEY", "oops")).is_err());
    let current = sign(RELEASE)?;
    channel.verify(&current)?;
    channel.check_revision(&current, Some(&current))?;
    for forbidden in [
        RELEASE.replace("opencode.ai", "opencode.ai.invalid"),
        RELEASE.replace("opencode.ai", "opencode.ai:8888"),
        RELEASE.replace("https:", "http:"),
        RELEASE.replace("base_url =", "api_key_env ="),
        RELEASE.replace("base_url =", "api_key ="),
    ] {
        assert!(channel.verify(&sign(&forbidden)?).is_err());
    }
    let mut forged = current.clone();
    forged.payload.push(' ');
    assert!(channel.verify(&forged).is_err());
    let older = sign(&RELEASE.replace("revision = 5", "revision = 4"))?;
    assert!(channel.check_revision(&older, Some(&current)).is_err());
    assert!(
        channel
            .check_revision(&sign(&forged.payload)?, Some(&current))
            .is_err()
    );
    Ok(())
}

type Server = thread::JoinHandle<std::io::Result<Vec<String>>>;
fn host(responses: Vec<String>) -> Result<(String, Server)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || {
        responses
            .into_iter()
            .map(|body| serve(&listener, "200 OK", &body))
            .collect()
    });
    Ok((url, server))
}

fn check_accounts(after: &vela_protocol::contracts::config::ProviderSnapshot) {
    assert_eq!(
        after.providers["go"].base_url,
        "https://opencode.ai/inference/go/v2"
    );
    assert_eq!(
        after.providers["go"].models[0].capabilities.context_window,
        Some(1_600_000)
    );
    assert_eq!(
        after.providers["pinned"].base_url,
        "https://proxy.invalid/v1"
    );
    assert_eq!(
        after.providers["pinned"].models[0]
            .capabilities
            .context_window,
        Some(800_000)
    );
    let cc = &after.providers["cc"].models;
    assert_eq!(cc[0].protocol, ModelProtocol::Messages);
    assert_eq!(cc[1].protocol, ModelProtocol::Messages);
    assert_eq!(cc[2].protocol, ModelProtocol::ChatCompletions);
}

#[test]
fn signed_updates_rebind_running_accounts_without_touching_user_files() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let files = [
        ("core.toml", OFFLINE),
        ("providers.toml", ACCOUNTS),
        ("presets.toml", "[[models.presets]]\nid='qwen'\nhidden=true"),
        ("state.toml", "[selection]\nmodel='go/glm-5.4'"),
    ];
    for (name, value) in files {
        fs::write(root.join(name), value)?;
    }
    let mut forged = sign(RELEASE)?;
    forged.payload.push(' ');
    let (url, server) = host(vec![
        serde_json::to_string(&sign(RELEASE)?)?,
        serde_json::to_string(&forged)?,
        serde_json::to_string(&sign(&RELEASE.replace("revision = 5", "revision = 3"))?)?,
    ])?;
    let (feed, models) = host(vec![FEED.into(); 3])?;
    let loader = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(root.join("core.toml")),
            ..Default::default()
        },
        Arc::new(channel_env(&url)?),
    );
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    service::mount(&mut runtime, loader.clone(), loader.load()?, feed)?;
    let before = request(&bus, ConfigGetProviders)??;
    request(&bus, ConfigRefreshPresets)??;
    let after = request(&bus, ConfigGetProviders)??;
    assert_eq!(after.revision, before.revision + 1);
    check_accounts(&after);
    for _ in 0..2 {
        assert!(request(&bus, ConfigRefreshPresets)?.is_err());
        assert_eq!(request(&bus, ConfigGetProviders)??, after);
    }
    assert_eq!(request(&bus, ConfigReload)??.revision, after.revision);
    assert_eq!(loader.load()?.providers, after.providers);
    for (name, value) in files {
        assert_eq!(fs::read_to_string(root.join(name))?, value);
    }
    for handle in [server, models] {
        for headers in handle.join().map_err(|_| "server")?? {
            assert!(!headers.contains("authorization") && !headers.contains("private-test"));
        }
    }
    let cache = loader
        .cache_path(loader.channel()?.as_ref())
        .ok_or("cache path")?;
    let text = fs::read_to_string(&cache)?;
    assert!(!text.contains("private-test"));
    fs::write(cache, text.replace("go/v2", "go/modified"))?;
    assert_eq!(loader.load()?.providers, before.providers);
    Ok(())
}

#[test]
fn signed_release_works_without_a_public_feed_and_survives_restart() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("core.toml"), OFFLINE)?;
    fs::write(root.join("providers.toml"), ACCOUNTS)?;
    let (url, server) = host(vec![serde_json::to_string(&sign(RELEASE)?)?])?;
    let (feed, models) = host(vec!["invalid feed".into()])?;
    let loader = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(root.join("core.toml")),
            ..Default::default()
        },
        Arc::new(channel_env(&url)?),
    );
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    service::mount(&mut runtime, loader.clone(), loader.load()?, feed)?;
    let warning = request(&bus, ConfigRefreshPresets)?
        .err()
        .ok_or("missing warning")?;
    assert!(warning.0.contains("models.dev"), "{warning}");
    let after = request(&bus, ConfigGetProviders)??;
    check_accounts(&after);
    assert_eq!(loader.load()?.providers, after.providers);
    assert_eq!(fs::read_to_string(root.join("providers.toml"))?, ACCOUNTS);
    server.join().map_err(|_| "server")??;
    models.join().map_err(|_| "server")??;
    Ok(())
}

#[test]
fn automatic_update_retires_missing_models_and_preserves_explicit_overrides() -> Result {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("providers.toml"), ACCOUNTS)?;
    let feed = r#"{"opencode-go":{"api":"https://ignored.invalid","models":{
        "glm-5.4":{"id":"glm-5.4","tool_call":true,"limit":{"context":2000000,"output":96000}},
        "future":{"id":"future","tool_call":true,"limit":{"context":12000}}
    }}}"#;
    let (url, server) = host(vec![feed.into(), FEED.into()])?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, dir, url)?;
    let start = std::time::Instant::now();
    let view = loop {
        let view = request(&bus, ConfigGetModels)??;
        if view.sync_status.checked_at.is_some() {
            break view;
        }
        assert!(start.elapsed() < Duration::from_secs(12));
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(view.revision, 2);
    let current = request(&bus, ConfigGetProviders)??;
    assert_eq!(current.providers["go"].models.len(), 1);
    assert_eq!(
        current.providers["go"].models[0]
            .capabilities
            .context_window,
        Some(2_000_000)
    );
    assert_eq!(
        current.providers["pinned"].models[0]
            .capabilities
            .context_window,
        Some(800_000)
    );
    assert_eq!(
        current.providers["go"].base_url,
        "https://opencode.ai/inference/go/openai/v1"
    );
    assert!(view.presets.metadata["opencode-go"].contains_key("future"));
    fs::write(dir.join("core.toml"), "unfinished = [")?;
    request(&bus, ConfigRefreshPresets)??;
    let retired = request(&bus, ConfigGetModels)??;
    assert!(retired.presets.metadata["opencode-go"]["glm-5.4"].deprecated);
    assert_eq!(request(&bus, ConfigGetProviders)??, current);
    assert_eq!(fs::read_to_string(dir.join("providers.toml"))?, ACCOUNTS);
    assert_eq!(fs::read_to_string(dir.join("core.toml"))?, "unfinished = [");
    assert!(!dir.join("state.toml").exists());
    server.join().map_err(|_| "server")??;
    Ok(())
}

#[test]
fn a_conflicting_update_preserves_the_active_snapshot_and_last_good_cache() -> Result {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("core.toml"), OFFLINE)?;
    fs::write(dir.join("providers.toml"), ACCOUNTS)?;
    fs::write(
        dir.join("state.toml"),
        "[thinking_efforts.go]\n'glm-5.4'='high'",
    )?;
    let valid = r#"{"opencode-go":{"models":{
        "glm-5.4":{"id":"glm-5.4","tool_call":true,"reasoning":true,"limit":{"context":2000000}}
    }}}"#;
    let (url, server) = host(vec![
        valid.into(),
        valid.replace("\"reasoning\":true", "\"reasoning\":false"),
    ])?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, dir, url)?;
    request(&bus, ConfigRefreshPresets)??;
    let before = request(&bus, ConfigGetProviders)??;
    let cache = dir.join("cache/models.dev.json");
    let bytes = fs::read(&cache)?;
    let error = request(&bus, ConfigRefreshPresets)?
        .err()
        .ok_or("accepted incompatible update")?;
    assert!(error.0.contains("thinking_efforts.go"), "{error}");
    assert_eq!(request(&bus, ConfigGetProviders)??, before);
    assert_eq!(fs::read(cache)?, bytes);
    assert_eq!(loader(dir).load()?.providers, before.providers);
    server.join().map_err(|_| "server")??;
    Ok(())
}

#[test]
fn a_stale_process_cannot_overwrite_a_newer_release() -> Result {
    let temp = tempfile::tempdir()?;
    let env = channel_env("https://example.org/releases")?;
    let channel = crate::signed::Channel::from_env(&env)?.ok_or("channel")?;
    let path = temp.path().join(channel.cache_name());
    let mut cache = crate::cache::Cache::empty();
    cache.signed = Some(sign(RELEASE)?);
    cache.save(Some(&path), Some(&channel))?;
    let bytes = fs::read(&path)?;
    cache.signed = Some(sign(&RELEASE.replace("revision = 5", "revision = 4"))?);
    assert!(cache.save(Some(&path), Some(&channel)).is_err());
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

#[test]
fn stale_cache_without_cost_stays_usable_and_refreshes_unconditionally() -> Result {
    use vela_protocol::{ModelPricing, ThinkingEffort};
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("core.toml"), OFFLINE)?;
    fs::write(
        dir.join("providers.toml"),
        "[providers.go]\npreset='opencode-go'\nmodels=['glm-5.4','remote-only']\n",
    )?;
    fs::write(
        dir.join("state.toml"),
        "[thinking_efforts.go]\n'remote-only'='max'\n",
    )?;
    let cache = dir.join("cache/models.dev.json");
    fs::create_dir_all(cache.parent().ok_or("cache parent")?)?;
    // A v2 cache lacks `cost`, but startup still needs its remote-only model metadata
    // to validate saved thinking efforts before the unconditional refresh runs.
    fs::write(
        &cache,
        r#"{"version":2,"checked_at":{"secs_since_epoch":1,"nanos_since_epoch":0},
            "etag":"\"stale\"","modified":"Tue, 29 Dec 2026 00:00:00 GMT","remote_ids":["opencode-go"],
            "feed":{"opencode-go":[
                {"id":"glm-5.4","tool_call":true,"limit":{"context":2000000}},
                {"id":"remote-only","tool_call":true,"reasoning":true,
                 "reasoning_options":[{"type":"effort","values":["low","high","max"]}],
                 "limit":{"context":1048576,"output":1048576}}
            ]},
            "signed":null}"#,
    )?;
    let feed = r#"{"opencode-go":{"id":"opencode-go","models":{
        "glm-5.4":{"id":"glm-5.4","tool_call":true,"limit":{"context":2000000,"output":96000},
          "cost":{"input":1.4,"output":4.4,"cache_read":0.26}},
        "remote-only":{"id":"remote-only","tool_call":true,"reasoning":true,
          "reasoning_options":[{"type":"effort","values":["low","high","max"]}],
          "limit":{"context":1048576,"output":1048576}}
    }}}"#;
    let (url, server) = host(vec![feed.into()])?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    mount(&mut runtime, dir, url)?;
    let before = request(&bus, ConfigGetProviders)??;
    assert_eq!(before.providers["go"].models[0].capabilities.pricing, None);
    assert!(
        before.providers["go"].models[1]
            .capabilities
            .thinking
            .supported_efforts
            .contains(&ThinkingEffort::Max)
    );
    request(&bus, ConfigRefreshPresets)??;
    let after = request(&bus, ConfigGetProviders)??;
    assert_eq!(
        after.providers["go"].models[0].capabilities.pricing,
        Some(ModelPricing {
            input_per_mtok_micros: 1_400_000,
            output_per_mtok_micros: 4_400_000,
            cache_read_per_mtok_micros: Some(260_000),
            cache_write_per_mtok_micros: None,
        })
    );
    let text = fs::read_to_string(&cache)?;
    assert!(text.contains("\"version\":3"), "{text:.40}");
    assert!(text.contains("\"cost\""), "{text:.40}");
    let requests = server.join().map_err(|_| "server")??;
    assert_eq!(requests.len(), 1);
    let headers = requests[0].to_ascii_lowercase();
    assert!(!headers.contains("if-none-match"), "{headers}");
    assert!(!headers.contains("if-modified-since"), "{headers}");
    Ok(())
}
