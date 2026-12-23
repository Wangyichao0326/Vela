//! Headless single-prompt execution runner (`-p` / `--prompt`).

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::info;
use vela_core::{
    DEFAULT_REQUEST_TIMEOUT, VelaClient, VelaCore, VelaError, VelaEventKind, VelaInbound, VelaReply,
};
use vela_protocol::contracts::orchestrator::RunStart;
use vela_protocol::contracts::policy::ApprovalRequired;
use vela_protocol::contracts::session::{ListScope, SessionCreate, SessionList, SessionMeta};
use vela_protocol::contracts::session_folder::FolderFilter;
use vela_protocol::{ApprovalDecision, ConversationMessage, RunId, RunOutcome, SessionId};

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::ResumeTarget;
use crate::state::store::same_working_directory;

use super::files::build_core_options;
use super::{AppError, CliOptions, RUNTIME_SHUTDOWN_TIMEOUT, init_file_logging_with_level};

pub(super) fn run_prompt(opts: CliOptions, language: UiLanguage) -> Result<(), AppError> {
    let working_directory = match opts.working_directory.clone() {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let _log_guard =
        init_file_logging_with_level(opts.log_dir.as_deref(), opts.log_level.as_deref());
    let core_opts = build_core_options(&opts, &working_directory);
    info!(working_directory = %working_directory.display(), "booting VelaCore in headless prompt mode");
    let core = Arc::new(VelaCore::boot(core_opts)?);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let run_result = rt.block_on(execute_prompt(
        Arc::clone(&core),
        working_directory,
        opts,
        language,
    ));
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    match Arc::try_unwrap(core) {
        Ok(owned_core) => {
            let _ = owned_core.shutdown();
        }
        Err(shared_core) => drop(shared_core),
    }

    run_result
}

async fn execute_prompt(
    core: Arc<VelaCore>,
    working_directory: PathBuf,
    opts: CliOptions,
    language: UiLanguage,
) -> Result<(), AppError> {
    let prompt = opts.prompt.unwrap_or_default();
    let mut client = core.open_client()?;
    let session_id = match opts.resume {
        Some(target) => {
            resolve_and_load_session(&core, &mut client, &working_directory, &target, language)
                .await?
        }
        None => create_session(&mut client, working_directory, opts.profile.clone()).await?,
    };

    let run_req_id = "headless-run".to_owned();
    client.start_run_with(
        &run_req_id,
        RunStart {
            session_id,
            input: ConversationMessage::user_text(prompt),
            profile_id: opts.profile,
            policy_mode: opts.policy,
            root_session_id: None,
            parent_run_id: None,
        },
    )?;

    let res = stream_until_terminal(&mut client, &run_req_id).await;
    client.close();
    res
}

async fn resolve_and_load_session(
    core: &VelaCore,
    client: &mut VelaClient,
    working_directory: &Path,
    target: &ResumeTarget,
    language: UiLanguage,
) -> Result<SessionId, AppError> {
    let sessions = core
        .request_async(
            SessionList {
                folder_id: FolderFilter::All,
                scope: ListScope::Active,
                include_sub_sessions: false,
                limit: usize::MAX,
                offset: 0,
            },
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await?
        .map_err(VelaError::System)?;

    let session = match target {
        ResumeTarget::Latest => sessions
            .into_iter()
            .find(|meta| same_working_directory(&meta.working_directory, working_directory)),
        ResumeTarget::Query(query) => find_matching_session(&sessions, working_directory, query),
    }
    .ok_or_else(|| {
        let target_label = match target {
            ResumeTarget::Latest => "latest".to_owned(),
            ResumeTarget::Query(query) => query.clone(),
        };
        AppError::Cli(
            i18n::format(
                language,
                "cli-resume-not-found",
                &[("target", &target_label)],
            )
            .into_owned(),
        )
    })?;

    let req_id = "headless-load".to_owned();
    client.load_session_with(&req_id, session.session_id.clone())?;
    loop {
        let Some(inbound) = client.recv().await else {
            return Err(AppError::Cli("session channel closed".into()));
        };
        if let VelaInbound::Response {
            request_id,
            outcome,
        } = inbound
            && request_id == req_id
        {
            match outcome {
                Ok(VelaReply::SessionLoaded(_)) => return Ok(session.session_id),
                Ok(_) => return Err(AppError::Cli("unexpected session load reply".into())),
                Err(err) => return Err(AppError::Cli(err.to_string())),
            }
        }
    }
}

fn find_matching_session(
    sessions: &[SessionMeta],
    working_directory: &Path,
    query: &str,
) -> Option<SessionMeta> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = sessions
        .iter()
        .find(|meta| {
            same_working_directory(&meta.working_directory, working_directory)
                && meta.session_id.as_str() == trimmed
        })
        .or_else(|| {
            sessions
                .iter()
                .find(|meta| meta.session_id.as_str() == trimmed)
        })
    {
        return Some(exact.clone());
    }
    let needle = trimmed.to_ascii_lowercase();
    sessions
        .iter()
        .find(|meta| {
            same_working_directory(&meta.working_directory, working_directory)
                && (meta
                    .session_id
                    .as_str()
                    .to_ascii_lowercase()
                    .contains(&needle)
                    || meta
                        .title
                        .as_ref()
                        .is_some_and(|title| title.to_ascii_lowercase().contains(&needle)))
        })
        .cloned()
}

async fn create_session(
    client: &mut VelaClient,
    working_directory: PathBuf,
    default_profile_id: Option<vela_protocol::ProfileId>,
) -> Result<SessionId, AppError> {
    let req_id = "headless-create".to_owned();
    client.create_session_with(
        &req_id,
        SessionCreate {
            working_directory: Some(working_directory),
            default_profile_id,
            ..SessionCreate::default()
        },
    )?;
    loop {
        let Some(inbound) = client.recv().await else {
            return Err(AppError::Cli("session channel closed".into()));
        };
        if let VelaInbound::Response {
            request_id,
            outcome,
        } = inbound
            && request_id == req_id
        {
            match outcome {
                Ok(VelaReply::SessionCreated(meta)) => return Ok(meta.session_id),
                Ok(_) => return Err(AppError::Cli("unexpected session create reply".into())),
                Err(err) => return Err(AppError::Cli(err.to_string())),
            }
        }
    }
}

async fn stream_until_terminal(client: &mut VelaClient, run_req_id: &str) -> Result<(), AppError> {
    let mut active_run_id: Option<RunId> = None;
    let mut printed_any = false;
    let mut ended_with_newline = false;
    let mut stdout = io::stdout();

    loop {
        tokio::select! {
            inbound = client.recv() => {
                let Some(frame) = inbound else {
                    return Err(AppError::Cli("core event stream closed unexpectedly".into()));
                };
                match frame {
                    VelaInbound::Response { request_id, outcome } if request_id == run_req_id => {
                        match outcome {
                            Ok(VelaReply::RunStarted(reply)) => active_run_id = Some(reply.run_id),
                            Ok(_) => {}
                            Err(err) => return Err(AppError::Cli(err.to_string())),
                        }
                    }
                    VelaInbound::Response { .. } => {}
                    VelaInbound::Event(evt) => {
                        if let Some(res) = handle_headless_event(
                            client,
                            evt.kind,
                            &mut stdout,
                            &mut printed_any,
                            &mut ended_with_newline,
                        ) {
                            return res;
                        }
                    }
                }
            }
            () = super::wait_shutdown_signal() => {
                if let Some(run_id) = active_run_id.take() {
                    let _ = client.cancel_run(run_id);
                }
                if printed_any && !ended_with_newline {
                    let _ = writeln!(stdout);
                }
                return Err(AppError::Cli("run interrupted".into()));
            }
        }
    }
}

fn handle_headless_event(
    client: &VelaClient,
    kind: VelaEventKind,
    stdout: &mut io::Stdout,
    printed_any: &mut bool,
    ended_with_newline: &mut bool,
) -> Option<Result<(), AppError>> {
    match kind {
        VelaEventKind::ModelTextDelta(delta) => {
            let _ = write!(stdout, "{}", delta.delta);
            let _ = stdout.flush();
            *printed_any = true;
            *ended_with_newline = delta.delta.ends_with('\n');
            None
        }
        VelaEventKind::ModelStreamReset(_) => {
            if *printed_any && !*ended_with_newline {
                let _ = writeln!(stdout);
                let _ = stdout.flush();
                *ended_with_newline = true;
            }
            None
        }
        VelaEventKind::ApprovalRequired(req) => {
            let decision = prompt_headless_approval(&req);
            let _ = client.submit_approval(req.approval_id, decision);
            None
        }
        VelaEventKind::RunFinished(_) => {
            if *printed_any && !*ended_with_newline {
                let _ = writeln!(stdout);
                let _ = stdout.flush();
            }
            Some(Ok(()))
        }
        VelaEventKind::RunFailed(failed) => {
            if *printed_any && !*ended_with_newline {
                let _ = writeln!(stdout);
                let _ = stdout.flush();
            }
            let err = match failed.outcome {
                RunOutcome::Failed { error, .. } => AppError::Core(VelaError::System(error)),
                other => AppError::Cli(format!("run failed: {other:?}")),
            };
            Some(Err(err))
        }
        VelaEventKind::RunCancelled(_) => {
            if *printed_any && !*ended_with_newline {
                let _ = writeln!(stdout);
                let _ = stdout.flush();
            }
            Some(Err(AppError::Cli("run cancelled".into())))
        }
        _ => None,
    }
}

fn prompt_headless_approval(req: &ApprovalRequired) -> ApprovalDecision {
    let mut stderr = io::stderr();
    if !io::stdin().is_terminal() {
        let _ = writeln!(
            stderr,
            "[approval denied in non-interactive mode: {} {}]",
            req.tool_name, req.args_summary
        );
        return ApprovalDecision::Deny {
            reason: Some("non-interactive headless run".to_owned()),
        };
    }
    let _ = write!(
        stderr,
        "\n[approval required: {} {}] allow? [y/N]: ",
        req.tool_name, req.args_summary
    );
    let _ = stderr.flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_ok() {
        let trimmed = answer.trim();
        if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
            return ApprovalDecision::AllowOnce;
        }
    }
    ApprovalDecision::Deny {
        reason: Some("denied by user".to_owned()),
    }
}
