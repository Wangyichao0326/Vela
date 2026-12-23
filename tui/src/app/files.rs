//! Non-interactive CLI filesystem commands for inspecting and checking configuration.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use vela_core::{ConfigCheckReport, CorePathsReport, SessionBackend, VelaCore, VelaOptions};

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::config_sync::discover_config_paths;
use crate::state::{ConfigPathSet, load_tui_config_strict};

use super::{AppError, CliOptions, resolve_log_dir};

pub(super) fn build_core_options(opts: &CliOptions, working_directory: &Path) -> VelaOptions {
    let mut core_opts = VelaOptions::new()
        .with_working_directory(working_directory)
        .with_ignore_config(opts.ignore_config)
        .with_rebuild_config(opts.rebuild_config);
    if let Some(ref core_cfg) = opts.core_config {
        core_opts = core_opts.with_user_config_path(core_cfg);
    }
    if let Some(ref profile) = opts.profile {
        core_opts = core_opts.with_default_profile(profile.clone());
    }
    if let Some(ref model) = opts.model {
        core_opts = core_opts.with_default_model(model.clone());
    }
    if let Some(policy) = opts.policy {
        core_opts = core_opts.with_policy_mode(policy);
    }
    if let Some(ref level) = opts.log_level {
        core_opts = core_opts.with_log_level(level.clone());
    }
    if let Some(backend) = opts.session_backend {
        core_opts = core_opts.with_session_backend(backend);
    }
    if let Some(ref session_db) = opts.session_db {
        core_opts = core_opts.with_session_db_path(session_db);
    }
    core_opts
}

pub(super) fn run_show_paths(opts: &CliOptions, language: UiLanguage) -> Result<(), AppError> {
    let report = format_paths_report(opts, language)?;
    println!("{report}");
    Ok(())
}

pub(super) fn run_check_config(opts: &CliOptions, language: UiLanguage) -> Result<(), AppError> {
    let report = format_check_report(opts, language)?;
    println!("{report}");
    Ok(())
}

pub(super) fn format_paths_report(
    opts: &CliOptions,
    language: UiLanguage,
) -> Result<String, AppError> {
    let working_directory = resolve_working_directory(opts)?;
    let core_paths = VelaCore::resolve_paths(build_core_options(opts, &working_directory))?;
    let tui_paths = discover_config_paths(Some(&working_directory), opts.tui_config.as_deref());
    let log_dir = opts.log_dir.clone().or_else(resolve_log_dir);

    Ok(render_paths_report(
        &core_paths,
        &tui_paths,
        log_dir.as_deref(),
        language,
    ))
}

pub(super) fn format_check_report(
    opts: &CliOptions,
    language: UiLanguage,
) -> Result<String, AppError> {
    let working_directory = resolve_working_directory(opts)?;
    let core_res = VelaCore::check_config(build_core_options(opts, &working_directory));
    let tui_paths = discover_config_paths(Some(&working_directory), opts.tui_config.as_deref());
    let tui_res = if opts.ignore_config {
        Ok(None)
    } else {
        load_tui_config_strict(&tui_paths).map(Some)
    };

    match (core_res, tui_res) {
        (Ok(core), Ok(tui)) => Ok(render_check_report(&core, tui.as_ref(), language)),
        (Err(core_err), Ok(_)) => Err(format_core_check_error(&core_err, language)),
        (Ok(_), Err(tui_err)) => Err(AppError::Cli(tui_err.to_string())),
        (Err(core_err), Err(tui_err)) => Err(AppError::Cli(format!(
            "{}\n{tui_err}",
            format_core_check_error(&core_err, language)
        ))),
    }
}

fn format_core_check_error(err: &vela_core::VelaError, language: UiLanguage) -> AppError {
    match err {
        vela_core::VelaError::Config(cfg) => AppError::Cli(
            i18n::format(
                language,
                "cli-core-config-error",
                &[("error", &format!("{}: {}", cfg.location, cfg.message))],
            )
            .into_owned(),
        ),
        other => AppError::Cli(other.to_string()),
    }
}

fn resolve_working_directory(opts: &CliOptions) -> Result<PathBuf, AppError> {
    match opts.working_directory.clone() {
        Some(path) => Ok(path),
        None => std::env::current_dir().map_err(AppError::Io),
    }
}

fn render_paths_report(
    core: &CorePathsReport,
    tui: &ConfigPathSet,
    log_dir: Option<&Path>,
    language: UiLanguage,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", i18n::text(language, "cli-paths-header"));
    let _ = writeln!(
        out,
        "  working directory: {}",
        core.working_directory.display()
    );
    write_optional_path(
        &mut out,
        "core.toml (user)",
        core.user_core_config.as_deref(),
        core.user_core_config_required,
        language,
    );
    if let Some(paths) = &core.companions {
        for (label, path) in [
            ("providers.toml (user)", &paths.providers),
            ("presets.toml (user)", &paths.presets),
            ("state.toml (Vela)", &paths.state),
        ] {
            write_optional_path(&mut out, label, Some(path), false, language);
        }
    }
    write_optional_path(
        &mut out,
        "core.toml (working directory)",
        core.project_core_config.as_deref(),
        false,
        language,
    );
    write_optional_path(
        &mut out,
        "tui.toml (user)",
        tui.user_global.as_deref(),
        false,
        language,
    );
    write_optional_path(
        &mut out,
        "tui.toml (working directory)",
        tui.project_local.as_deref(),
        false,
        language,
    );
    if let Some(explicit) = tui.explicit_override.as_deref() {
        write_optional_path(
            &mut out,
            "tui.toml (override)",
            Some(explicit),
            false,
            language,
        );
    }
    match core.session_backend {
        SessionBackend::InMemory => {
            let _ = writeln!(out, "  session_db: in_memory");
        }
        SessionBackend::Sqlite => {
            write_optional_path(
                &mut out,
                "session_db",
                core.session_db_path.as_deref(),
                false,
                language,
            );
        }
    }
    write_optional_path(&mut out, "log_dir", log_dir, false, language);
    out.trim_end().to_owned()
}

fn write_optional_path(
    out: &mut String,
    label: &str,
    path: Option<&Path>,
    required: bool,
    language: UiLanguage,
) {
    match path {
        Some(p) => {
            let status = if p.exists() {
                i18n::text(language, "cli-path-exists")
            } else {
                i18n::text(language, "cli-path-missing")
            };
            if required {
                let req = i18n::text(language, "cli-path-required");
                let _ = writeln!(out, "  {label}: {} [{status}, {req}]", p.display());
            } else {
                let _ = writeln!(out, "  {label}: {} [{status}]", p.display());
            }
        }
        None => {
            let _ = writeln!(
                out,
                "  {label}: {}",
                i18n::text(language, "cli-path-unresolved")
            );
        }
    }
}

fn render_check_report(
    core: &ConfigCheckReport,
    tui: Option<&crate::state::TuiConfigLoadOutcome>,
    language: UiLanguage,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", i18n::text(language, "cli-check-ok"));
    let policy_str = core
        .policy_mode
        .map_or_else(|| "profile-default".to_owned(), |m| format!("{m:?}"));
    let session_str = match (core.paths.session_backend, &core.paths.session_db_path) {
        (SessionBackend::InMemory, _) => "in_memory".to_owned(),
        (SessionBackend::Sqlite, Some(path)) => format!("sqlite ({})", path.display()),
        (SessionBackend::Sqlite, None) => "sqlite".to_owned(),
    };
    let _ = writeln!(
        out,
        "  core: default_profile={}, policy_mode={policy_str}, log_level={}, web_search={}, session={session_str}",
        core.diagnostic.default_profile, core.log_level, core.web_search,
    );
    let _ = writeln!(out, "  providers ({}):", core.diagnostic.providers.len());
    for provider in &core.diagnostic.providers {
        let models = if provider.model_ids.is_empty() {
            "none".to_owned()
        } else {
            provider.model_ids.join(", ")
        };
        let _ = writeln!(
            out,
            "    - {}: protocols={:?}, base_url={}, credential={}, models=[{models}]",
            provider.name, provider.protocols, provider.base_url, provider.credential_display
        );
    }
    let _ = writeln!(out, "  profiles ({}):", core.diagnostic.profiles.len());
    for profile in &core.diagnostic.profiles {
        let default_mark = if profile.is_default { " [default]" } else { "" };
        let _ = writeln!(
            out,
            "    - {}{default_mark}: model_id={}, policy_mode={:?}",
            profile.profile_id, profile.model_id, profile.policy_mode
        );
    }
    if !core.mcp_servers.is_empty() || !core.skill_dirs.is_empty() {
        let _ = writeln!(
            out,
            "  extensions: mcp_servers={}, skill_dirs={}",
            core.mcp_servers.len(),
            core.skill_dirs.len()
        );
    }
    if let Some(tui) = tui {
        let _ = writeln!(
            out,
            "  tui: language={}, fps={}",
            tui.config.ui.language.code(),
            tui.config.ui.fps
        );
        for diag in &tui.diagnostics {
            let _ = writeln!(out, "  tui warning ({}): {}", diag.source, diag.message);
        }
    } else {
        let _ = writeln!(out, "  tui: ignored (--ignore-config)");
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_paths_works_even_with_broken_core_toml() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let core_cfg = tmp.path().join("core.toml");
        let tui_cfg = tmp.path().join("tui.toml");
        let log_dir = tmp.path().join("logs");
        std::fs::write(&core_cfg, "broken = [")?;
        std::fs::write(&tui_cfg, "[ui]\nlanguage = \"zh\"\n")?;

        let opts = CliOptions {
            working_directory: Some(tmp.path().to_path_buf()),
            core_config: Some(core_cfg.clone()),
            tui_config: Some(tui_cfg.clone()),
            log_dir: Some(log_dir.clone()),
            ..CliOptions::default()
        };
        let report = format_paths_report(&opts, UiLanguage::English)?;
        assert!(report.contains(&core_cfg.display().to_string()), "{report}");
        for name in ["providers.toml", "presets.toml", "state.toml"] {
            assert!(
                report.contains(&tmp.path().join(name).display().to_string()),
                "{report}"
            );
        }
        assert!(report.contains(&tui_cfg.display().to_string()), "{report}");
        assert!(report.contains(&log_dir.display().to_string()), "{report}");
        assert!(report.contains("exists"), "{report}");
        Ok(())
    }

    #[test]
    fn check_config_redacts_secrets_and_rejects_invalid_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let core_cfg = tmp.path().join("core.toml");
        let tui_cfg = tmp.path().join("tui.toml");
        std::fs::write(&core_cfg, "")?;
        std::fs::write(
            tmp.path().join("providers.toml"),
            r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "https://example.invalid/v1"
api_key = "sk-check-secret-xyz"
models = ["mock-gpt"]
"#,
        )?;
        std::fs::write(&tui_cfg, "[ui]\nfps = 90\n")?;

        let opts = CliOptions {
            working_directory: Some(tmp.path().to_path_buf()),
            core_config: Some(core_cfg.clone()),
            tui_config: Some(tui_cfg.clone()),
            session_backend: Some(SessionBackend::InMemory),
            ..CliOptions::default()
        };
        let report = format_check_report(&opts, UiLanguage::English)?;
        assert!(report.contains("Configuration is valid"), "{report}");
        assert!(report.contains("mock-gpt"), "{report}");
        assert!(report.contains("***"), "{report}");
        assert!(!report.contains("sk-check-secret-xyz"));
        assert!(report.contains("fps=90"), "{report}");

        std::fs::write(&tui_cfg, "[ui\nfps = bad")?;
        let err = format_check_report(&opts, UiLanguage::English)
            .err()
            .ok_or("expected tui.toml check error")?;
        assert!(err.to_string().contains("invalid tui.toml"), "{err}");
        Ok(())
    }
}
