//! Optional real servers, launched by `scripts/test_mcp_interop.py`.
use super::{WAIT, invoke};
use serde_json::json;
use std::{
    env,
    error::Error,
    fs,
    sync::Arc,
    time::{Duration, Instant},
};
use vela_core::{MapEnv, SessionBackend, VelaCore, VelaOptions};
use vela_protocol::{ToolOutcome, contracts::tool::ToolList};

pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("shared");
    fs::create_dir(&root)?;
    let file = root.join("example.txt");
    fs::write(&file, "interop-ok")?;
    let config = tmp.path().join("core.toml");
    let fs = env::var("VELA_TEST_FS")?;
    let port = env::var("VELA_TEST_PORT")?.parse::<u16>()?;
    let rounds = env::var("VELA_TEST_ROUNDS")?.parse::<u32>()?;
    let learn = env::var("VELA_TEST_LEARN")? == "1";
    let mut settings = format!(
        r#"
[extensions.mcp_servers.files]
command = '{fs}'
args = ['{}']
[extensions.mcp_servers.python]
url = 'http://127.0.0.1:{port}/mcp'
bearer_token_env = "VELA_TEST_TOKEN"
"#,
        root.display()
    );
    if learn {
        settings.push_str(
            "\n[extensions.mcp_servers.learn]\nurl='https://learn.microsoft.com/api/mcp'\n",
        );
    }
    fs::write(&config, &settings)?;
    let core = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new())),
    )?;
    let start = Instant::now();
    exercise(&core, &file, rounds)?;
    eprintln!(
        "Filesystem and Python passed {rounds} concurrent rounds with config reloads in {:?}",
        start.elapsed()
    );
    if learn {
        wait(&core, "mcp__learn__microsoft_docs_search")?;
        eprintln!("Microsoft Learn tools listed");
    }
    assert_eq!(core.shutdown().timed_out.len(), 0);
    Ok(())
}

fn wait(core: &VelaCore, name: &str) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(32) {
        if core
            .request(ToolList::default(), WAIT)??
            .iter()
            .any(|t| t.schema.name == name)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("missing {name}, {:?}", core.mcp_diagnostics()).into())
}

fn exercise(core: &VelaCore, file: &std::path::Path, rounds: u32) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let files = "mcp__files__read_text_file";
    let python = "mcp__python__double";
    wait(core, files)?;
    wait(core, python)?;
    for i in 0..rounds {
        if i > 0 && i % 100 == 0 {
            assert!(core.set_mcp_running("files", false));
            super::wait_tool(core, files, false)?;
            rt.block_on(core.reload_config())?;
            assert!(core.set_mcp_running("files", true));
            wait(core, files)?;
        }
        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let read = scope.spawn(|| {
                let result = invoke(core, files, json!({"path":file}));
                matches!(result, Ok(ToolOutcome::Success { content, .. }) if content.contains("interop-ok"))
            });
            let double = scope.spawn(|| {
                let result = invoke(core, python, json!({"value":i}));
                matches!(result, Ok(ToolOutcome::Success { metadata: Some(meta), .. })
                    if meta["structuredContent"]["result"] == 2 * i)
            });
            rt.block_on(core.reload_config())?;
            assert!(
                read.join().map_err(|_| "read worker")?,
                "file read failed at {i}"
            );
            assert!(
                double.join().map_err(|_| "double worker")?,
                "Python call failed at {i}"
            );
            Ok(())
        })?;
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
