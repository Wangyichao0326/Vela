//! Integration tests for `app` CLI parsing, file logging, timers, and boot/shutdown.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use vela_core::{SessionBackend, VelaCore, VelaOptions};
use vela_protocol::{PolicyMode, ProfileId};

use vela_tui::app::{TimerDeadlines, cli_help_text, init_file_logging, parse_cli_args};
use vela_tui::contracts::{ComposerEvent, InputEvent};
use vela_tui::state::{StateEngine, StateEvent, TimerKind};
use vela_tui::ui::UiEngine;

#[test]
fn cli_arg_parsing_extracts_explicit_paths() {
    let opts_res = parse_cli_args([
        "vela-tui",
        "-w",
        "/tmp/repo",
        "--tui-config",
        "/tmp/tui.toml",
        "--core-config",
        "/tmp/core.toml",
        "--profile",
        "reviewer",
        "--model",
        "openai/gpt-4o",
        "--policy",
        "interactive",
        "--log-level",
        "debug",
        "--session-backend",
        "sqlite",
        "--session-db",
        "/tmp/sessions.db",
        "--log-dir",
        "/tmp/logs",
        "--ignore-config",
        "--rebuild-config",
        "--show-paths",
        "--check-config",
    ]);
    assert!(opts_res.is_ok());
    if let Ok(opts) = opts_res {
        assert_eq!(opts.working_directory, Some(PathBuf::from("/tmp/repo")));
        assert_eq!(opts.tui_config, Some(PathBuf::from("/tmp/tui.toml")));
        assert_eq!(opts.core_config, Some(PathBuf::from("/tmp/core.toml")));
        assert_eq!(
            opts.profile,
            ProfileId::new("reviewer").ok(),
            "expected reviewer profile"
        );
        assert_eq!(opts.model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(opts.policy, Some(PolicyMode::Interactive));
        assert_eq!(opts.log_level.as_deref(), Some("debug"));
        assert_eq!(opts.session_backend, Some(SessionBackend::Sqlite));
        assert_eq!(opts.session_db, Some(PathBuf::from("/tmp/sessions.db")));
        assert_eq!(opts.log_dir, Some(PathBuf::from("/tmp/logs")));
        assert_cli_flags(&opts);
    }
}

fn assert_cli_flags(opts: &vela_tui::app::CliOptions) {
    assert!(opts.ignore_config);
    assert!(opts.rebuild_config);
    assert!(opts.show_paths);
    assert!(opts.check_config);
    assert!(!opts.show_help);
    assert!(!opts.show_version);
}

#[test]
fn cli_arg_parsing_accepts_ephemeral_and_inline_resume() {
    let ephemeral = parse_cli_args(["vela-tui", "--ephemeral", "-c", "-p", "hello"]);
    assert!(matches!(
        ephemeral,
        Ok(o) if o.session_backend == Some(SessionBackend::InMemory)
            && o.resume.is_some()
            && o.prompt.as_deref() == Some("hello")
    ));

    let inline = parse_cli_args(["vela-tui", "--lang=en", "--resume=abc", "."]);
    assert!(inline.is_ok());
    if let Ok(opts) = inline {
        assert_eq!(opts.working_directory, Some(PathBuf::from(".")));
        assert!(opts.resume.is_some());
    }
}

#[test]
fn cli_arg_parsing_handles_help_and_version() {
    let help = parse_cli_args(["vela-tui", "--help"]);
    assert!(matches!(help, Ok(o) if o.show_help));
    let help_text = cli_help_text();
    for flag in [
        "--tui-config",
        "--ignore-config",
        "--rebuild-config",
        "--check-config",
        "--show-paths",
        "--continue",
        "--resume",
        "--prompt",
    ] {
        assert!(help_text.contains(flag));
    }

    let ver = parse_cli_args(["vela-tui", "-V"]);
    assert!(matches!(ver, Ok(o) if o.show_version));
    assert_eq!(
        vela_tui::TUI_VERSION,
        concat!("v", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        vela_tui::APP_VERSION_LABEL,
        concat!("Vela (v", env!("CARGO_PKG_VERSION"), ")")
    );
    assert_eq!(vela_tui::APP_VERSION_LABEL, "Vela (v0.0.1)");
}

#[test]
fn cli_arg_parsing_rejects_invalid_values() {
    assert!(parse_cli_args(["vela-tui", "--unknown"]).is_err());
    assert!(parse_cli_args(["vela-tui", "--working-directory"]).is_err());
    assert!(parse_cli_args(["vela-tui", "--profile", "   "]).is_err());
    assert!(parse_cli_args(["vela-tui", "--model", "missing-slash"]).is_err());
    assert!(parse_cli_args(["vela-tui", "--policy", "unknown"]).is_err());
    assert!(parse_cli_args(["vela-tui", "--log-level", "verbose"]).is_err());
    assert!(parse_cli_args(["vela-tui", "--session-backend", "redis"]).is_err());
}

#[test]
fn cli_help_follows_config_and_explicit_language() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("tui.toml");
    fs::write(&config, "[ui]\nlanguage = \"zh\"\n")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_vela-tui"))
            .current_dir(tmp.path())
            .arg("--tui-config")
            .arg(&config)
            .args(args)
            .output()
    };

    let chinese = run(&["--help"])?;
    assert!(chinese.status.success());
    assert!(String::from_utf8(chinese.stdout)?.contains("用法：vela-tui"));
    let english = run(&["--lang", "en", "--help"])?;
    assert!(english.status.success());
    assert!(String::from_utf8(english.stdout)?.contains("Usage: vela-tui"));
    let bad = run(&["--unknown"])?;
    assert!(!bad.status.success());
    assert!(String::from_utf8(bad.stderr)?.contains("未知参数：--unknown"));
    let bad = run(&["--unknown", "--lang", "en"])?;
    assert!(!bad.status.success());
    assert!(String::from_utf8(bad.stderr)?.contains("Unknown argument: --unknown"));

    let core_cfg = tmp.path().join("core.toml");
    fs::write(&core_cfg, "")?;
    fs::write(
        tmp.path().join("providers.toml"),
        "[providers.deepseek]\npreset_id = \"deepseek\"\n",
    )?;
    let broken_zh = run(&["--core-config", core_cfg.to_str().ok_or("utf8")?])?;
    assert!(!broken_zh.status.success());
    let stderr_zh = String::from_utf8(broken_zh.stderr)?;
    assert!(stderr_zh.contains("preset_id"), "{stderr_zh}");
    assert_recovery_options(&stderr_zh);

    let broken_en = run(&[
        "--lang",
        "en",
        "--core-config",
        core_cfg.to_str().ok_or("utf8")?,
    ])?;
    assert!(!broken_en.status.success());
    let stderr_en = String::from_utf8(broken_en.stderr)?;
    assert!(stderr_en.contains("Configuration error"), "{stderr_en}");
    assert_recovery_options(&stderr_en);
    Ok(())
}

fn assert_recovery_options(stderr: &str) {
    assert!(stderr.contains("--ignore-config"), "{stderr}");
    assert!(stderr.contains("--rebuild-config"), "{stderr}");
}

#[test]
fn timer_deadlines_picks_earliest_and_clears_cleanly() {
    let base = Instant::now();
    let mut deadlines = TimerDeadlines::default();
    assert!(!deadlines.has_any());
    assert_eq!(deadlines.next_deadline(), None);

    let t_toast = base + Duration::from_millis(2500);
    let t_trans = base + Duration::from_millis(300);
    deadlines.schedule(TimerKind::ToastExpire, t_toast);
    deadlines.schedule(TimerKind::WelcomeTransitionFinish, t_trans);
    assert!(deadlines.has_any());
    assert_eq!(
        deadlines.next_deadline(),
        Some((TimerKind::WelcomeTransitionFinish, t_trans))
    );

    deadlines.clear(TimerKind::WelcomeTransitionFinish);
    assert_eq!(
        deadlines.next_deadline(),
        Some((TimerKind::ToastExpire, t_toast))
    );

    deadlines.clear(TimerKind::ToastExpire);
    assert!(!deadlines.has_any());
}

#[test]
fn file_logging_initializes_directory_without_panicking() {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let log_dir = dir.path().join("logs");
    let guard = init_file_logging(Some(&log_dir));
    assert!(log_dir.exists());
    // Global subscriber may or may not have been claimed by an earlier test,
    // so only verify no panic and directory creation.
    drop(guard);
}

#[test]
fn full_core_state_ui_boot_render_and_two_phase_shutdown() {
    let Ok(temp) = tempfile::tempdir() else {
        return;
    };
    let ws_root = temp.path().join("workspace");
    let core_cfg = temp.path().join("core.toml");
    let tui_cfg = temp.path().join("tui.toml");
    assert!(fs::create_dir_all(&ws_root).is_ok());
    assert!(fs::write(&core_cfg, "").is_ok());
    assert!(fs::write(&tui_cfg, "[ui]\nfps = 60\n").is_ok());

    let core_opts = VelaOptions::new()
        .with_working_directory(&ws_root)
        .with_user_config_path(&core_cfg)
        .with_session_backend(SessionBackend::InMemory);
    let core_res = VelaCore::boot(core_opts);
    assert!(
        core_res.is_ok(),
        "VelaCore::boot failed: {:?}",
        core_res.err()
    );
    let Ok(core) = core_res else {
        return;
    };
    let core = Arc::new(core);

    let rt_res = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    assert!(rt_res.is_ok());
    let Ok(rt) = rt_res else {
        return;
    };

    rt.block_on(async {
        let booted = StateEngine::boot(Arc::clone(&core), Some(tui_cfg), ws_root);
        assert!(booted.is_ok(), "StateEngine::boot failed");
        let Ok((mut state, _startup_cmds)) = booted else {
            return;
        };

        let mut ui = UiEngine::start(state.store().config.tui_config.ui.fps);
        let backend = TestBackend::new(90, 28);
        let Ok(mut terminal) = Terminal::new(backend);

        let first = ui.render_at(&mut terminal, state.store(), Instant::now());
        assert!(matches!(first, Ok(Some(_))));

        // Simulate typing into welcome composer and re-rendering.
        let disp = state.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar('h'),
        )));
        assert!(disp.is_ok());
        let second = ui.render_at(&mut terminal, state.store(), Instant::now());
        assert!(matches!(second, Ok(Some(_))));

        ui.suspend();
        state.shutdown();
    });

    rt.shutdown_timeout(Duration::from_secs(2));

    let owned = Arc::try_unwrap(core);
    assert!(owned.is_ok(), "all Arc<VelaCore> handles must be released");
    if let Ok(owned_core) = owned {
        let report = owned_core.shutdown();
        assert_eq!(report.timed_out.len(), 0);
    }
}

#[test]
fn cli_inline_equals_positional_directory_and_show_paths_work_end_to_end()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("my-repo");
    let dash_ws = tmp.path().join("-dash-repo");
    fs::create_dir_all(&ws)?;
    fs::create_dir_all(&dash_ws)?;
    let core_cfg = tmp.path().join("core.toml");
    fs::write(&core_cfg, "")?;

    let out_zh = Command::new(env!("CARGO_BIN_EXE_vela-tui"))
        .arg("--lang=zh")
        .arg(format!("--core-config={}", core_cfg.display()))
        .arg("--show-paths")
        .arg(&ws)
        .output()?;
    assert!(out_zh.status.success(), "{out_zh:?}");
    let stdout_zh = String::from_utf8(out_zh.stdout)?;
    assert!(stdout_zh.contains("当前解析的 Vela 路径"), "{stdout_zh}");
    assert!(stdout_zh.contains(&ws.display().to_string()), "{stdout_zh}");

    let out_dash = Command::new(env!("CARGO_BIN_EXE_vela-tui"))
        .current_dir(tmp.path())
        .arg("--lang=en")
        .arg("--show-paths")
        .arg("--")
        .arg("-dash-repo")
        .output()?;
    assert!(out_dash.status.success(), "{out_dash:?}");
    let stdout_dash = String::from_utf8(out_dash.stdout)?;
    assert!(stdout_dash.contains("-dash-repo"), "{stdout_dash}");
    Ok(())
}

type MockEndpoint = (String, std::thread::JoinHandle<Vec<String>>);

fn spawn_mock_openai_sse(
    expected_requests: usize,
) -> Result<MockEndpoint, Box<dyn std::error::Error>> {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}/v1");
    let handle = std::thread::spawn(move || {
        let mut recorded = Vec::with_capacity(expected_requests);
        for idx in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req = Vec::new();
            let mut buf = [0_u8; 4096];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let len = String::from_utf8_lossy(&req[..end])
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break;
                }
            }
            recorded.push(String::from_utf8_lossy(&req).into_owned());
            let sse = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\ndata: {{\"id\":\"c-{idx}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"reply-{idx}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
            );
            let _ = stream.write_all(sse.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        recorded
    });
    Ok((base_url, handle))
}

#[test]
fn headless_prompt_and_continue_resume_stream_and_persist_session()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("repo");
    let log_dir = tmp.path().join("logs");
    let session_db = tmp.path().join("sessions.db");
    let core_cfg = tmp.path().join("core.toml");
    fs::create_dir_all(&ws)?;

    let (base_url, server) = spawn_mock_openai_sse(3)?;
    fs::write(&core_cfg, "")?;
    fs::write(
        tmp.path().join("providers.toml"),
        format!(
            "[providers.mock]\ndefault_protocol = \"chat_completions\"\nbase_url = \"{base_url}\"\nmodels = [\"mock-gpt\"]\n"
        ),
    )?;

    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_vela-tui"))
            .arg("--lang=en")
            .arg(format!("--core-config={}", core_cfg.display()))
            .arg(format!("--session-db={}", session_db.display()))
            .arg(format!("--log-dir={}", log_dir.display()))
            .arg("--policy=full_auto")
            .args(extra)
            .arg(&ws)
            .output()
    };

    let first = run(&["-p", "initial prompt"])?;
    assert!(first.status.success(), "{first:?}");
    assert_eq!(String::from_utf8(first.stdout)?.trim(), "reply-0");

    let second = run(&["-c", "-p", "second turn"])?;
    assert!(second.status.success(), "{second:?}");
    assert_eq!(String::from_utf8(second.stdout)?.trim(), "reply-1");

    let third = run(&["--resume=initial", "--prompt=third turn"])?;
    assert!(third.status.success(), "{third:?}");
    assert_eq!(String::from_utf8(third.stdout)?.trim(), "reply-2");

    let missing = run(&["-r", "no-such-session", "-p", "hi"])?;
    assert!(!missing.status.success());
    assert!(
        String::from_utf8(missing.stderr)?.contains("No matching active session found"),
        "expected missing resume error"
    );

    let requests = server.join().map_err(|_| "mock server panicked")?;
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("initial prompt"), "{}", requests[1]);
    assert!(requests[2].contains("second turn"), "{}", requests[2]);
    Ok(())
}
