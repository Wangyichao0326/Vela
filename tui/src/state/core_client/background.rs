//! Non-blocking preset, model and trash probes that stream results through a channel.

use std::sync::Arc;

use tokio::sync::mpsc;
use vela_core::{DEFAULT_REQUEST_TIMEOUT, VelaCore, VelaError};
use vela_protocol::contracts::config::{ConfigEditModels, ConfigGetModels};
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::contracts::orchestrator::SessionTrashError;
use vela_protocol::contracts::session::{
    ListScope, SessionList, SessionMeta, SessionPurge, SessionRestore,
};
use vela_protocol::contracts::session_folder::FolderFilter;
use vela_protocol::{ConversationMessage, SessionId};

use crate::i18n::UiText;
use crate::state::effect::ExtensionAction;
use crate::state::events::{ManagementEvent, StateEvent};

/// Metadata retained for each in-flight `VelaClient` request to enable rollback on `VelaCallError`.
use super::{CoreClientBridge, probe_error};

impl CoreClientBridge {
    /// Refreshes sessions, profiles and model routes without blocking the UI.
    pub fn refresh_management(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        self.refresh_models(tx.clone());
        let sessions = list_root_sessions(&self.core, ListScope::Active);
        let core = Arc::downgrade(&self.core);
        tokio::spawn(async move {
            let initial = sessions.await;
            let mut last = initial.as_ref().cloned().unwrap_or_default();
            let _ = tx.send(StateEvent::Management(ManagementEvent::SessionsListed(
                initial,
            )));
            loop {
                tokio::select! {
                    () = tx.closed() => return,
                    () = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                }
                let Some(query) = core
                    .upgrade()
                    .map(|c| list_root_sessions(&c, ListScope::Active))
                else {
                    return;
                };
                let Ok(sessions) = query.await else { continue };
                if sessions == last {
                    continue;
                }
                let ids: std::collections::HashSet<_> =
                    sessions.iter().map(|s| &s.session_id).collect();
                let removed = last
                    .iter()
                    .filter(|s| !ids.contains(&s.session_id))
                    .map(|s| s.session_id.clone())
                    .collect();
                last.clone_from(&sessions);
                if tx
                    .send(StateEvent::Management(ManagementEvent::SessionsChanged {
                        sessions,
                        removed,
                    }))
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    pub(crate) fn refresh_extensions(
        &self,
        id: u64,
        profile: Option<vela_protocol::ProfileId>,
        action: Option<ExtensionAction>,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let mut control = None;
        let (retried, reload) = match action {
            Some(ExtensionAction::Skills(command)) => {
                control = Some((self.core.clone(), command));
                (None, None)
            }
            Some(ExtensionAction::Browse(request)) => {
                let response = self.core.browse_mcp(profile, request);
                tokio::spawn(async move {
                    let result = response.await.map_err(|e| e.to_string());
                    let _ = tx.send(StateEvent::Management(ManagementEvent::McpContent {
                        id,
                        result,
                    }));
                });
                return;
            }
            Some(ExtensionAction::Running(name, running)) => {
                (Some(self.core.set_mcp_running(&name, running)), None)
            }
            Some(ExtensionAction::Retry(name)) => (Some(self.core.retry_mcp(&name)), None),
            Some(ExtensionAction::ReloadSkills) => (None, Some(self.core.reload_skills())),
            None => (None, None),
        };
        let health = self.core.mcp_diagnostics();
        let snapshot = self.core.extension_catalog(profile);
        tokio::spawn(async move {
            let result = async {
                if let Some((core, command)) = control {
                    core.request_async(command, DEFAULT_REQUEST_TIMEOUT)
                        .await??;
                }
                if let Some(scan) = reload {
                    scan.await?;
                }
                snapshot.await
            }
            .await
            .map(|snapshot| extension_catalog(snapshot, health))
            .map_err(|e| e.to_string());
            let _ = tx.send(StateEvent::Management(ManagementEvent::ExtensionsLoaded {
                id,
                result,
                retried,
            }));
        });
    }

    pub(crate) fn refresh_models(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        let query = self
            .core
            .request_async(ConfigGetModels, DEFAULT_REQUEST_TIMEOUT);
        tokio::spawn(async move {
            let configured = query
                .await
                .map_err(|err| err.to_string())
                .and_then(|result| result.map_err(|err| err.to_string()));
            let _ = tx.send(StateEvent::Management(
                ManagementEvent::ConfiguredModelsLoaded(configured),
            ));
        });
    }

    pub(crate) fn watch_preset_changes(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        let mut changes = self.core.watch_preset_changes();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    result = changes.changed() => {
                        if result.is_err()
                            || tx.send(StateEvent::Management(ManagementEvent::PresetsChanged)).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
    }

    pub(crate) fn refresh_presets(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        let operation = self.core.request_async(
            vela_protocol::contracts::config::ConfigRefreshPresets,
            std::time::Duration::from_secs(100),
        );
        tokio::spawn(async move {
            let result = operation
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map(|_| ()).map_err(|e| e.to_string()));
            let _ = tx.send(StateEvent::Management(ManagementEvent::PresetsRefreshed(
                result,
            )));
        });
    }

    /// Spawns non-blocking `VelaCore::reload_config()` and forwards the result into `tx`.
    pub fn reload_core_config(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let res = core.reload_config().await.map_err(|e| e.to_string());
            let _ = tx.send(StateEvent::Management(ManagementEvent::CoreConfigReloaded(
                res,
            )));
        });
    }

    pub(crate) fn edit_models(
        &self,
        id: u64,
        request: ConfigEditModels,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let edit = self
            .core
            .request_async(request, std::time::Duration::from_mins(1));
        tokio::spawn(async move {
            let outcome = edit
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            let _ = tx.send(StateEvent::Management(ManagementEvent::ModelConfigEdited {
                id,
                outcome,
            }));
        });
    }

    pub(crate) fn probe_model(
        &mut self,
        id: u64,
        model_id: String,
        revision: u64,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let core = Arc::clone(&self.core);
        let cancellation = tokio_util::sync::CancellationToken::new();
        self.probes.insert(id, cancellation.clone());
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let request = ModelGenerate {
                model_id,
                expected_config_revision: revision,
                system_prompt: None,
                messages: vec![ConversationMessage::user_text("Hello")],
                tools: Vec::new(),
                cache_hints: None,
                allow_hosted_web_search: false,
                visibility: vela_protocol::ModelVisibility::ConnectivityProbe,
                options: vela_protocol::ModelOptions {
                    max_tokens: Some(32),
                    ..Default::default()
                },
                cancellation: cancellation.clone(),
            };
            let deadline = std::time::Duration::from_secs(30);
            let call = core.request_async(request, deadline + std::time::Duration::from_secs(1));
            let outcome = tokio::select! {
                () = cancellation.cancelled() => return,
                result = tokio::time::timeout(deadline, call) => match result {
                    Err(_) => Err("model-test-timeout".to_owned()),
                    Ok(Err(_)) => Err("model-test-request-error".to_owned()),
                    Ok(Ok(result)) => result.map(|_| started.elapsed().as_millis()).map_err(probe_error),
                },
            };
            cancellation.cancel();
            let _ = tx.send(StateEvent::Management(
                ManagementEvent::ModelProbeFinished { id, outcome },
            ));
        });
    }

    pub(crate) fn cancel_probe(&mut self, id: u64) {
        if let Some(token) = self.probes.remove(&id) {
            token.cancel();
        }
    }

    pub(crate) fn forget_probe(&mut self, id: u64) {
        self.probes.remove(&id);
    }

    /// Spawns non-blocking `VelaCore::trash_session()` and forwards the result into `tx`.
    pub fn trash_session(&self, session_id: SessionId, tx: mpsc::UnboundedSender<StateEvent>) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let outcome = trash_one(&core, session_id.clone()).await;
            let _ = tx.send(StateEvent::Management(ManagementEvent::SessionTrashed {
                session_id,
                outcome,
            }));
        });
    }

    pub(crate) fn list_trashed_sessions(
        &self,
        request_id: u64,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let outcome = list_root_sessions(&core, ListScope::Trashed).await;
            let _ = tx.send(StateEvent::Management(
                ManagementEvent::TrashedSessionsListed {
                    request_id,
                    outcome,
                },
            ));
        });
    }

    pub(crate) fn restore_session(
        &self,
        session_id: SessionId,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let request = SessionRestore {
                session_id: session_id.clone(),
            };
            let outcome = core
                .request_async(request, DEFAULT_REQUEST_TIMEOUT)
                .await
                .map_err(|error| error.to_string())
                .and_then(|reply| reply.map_err(|error| error.to_string()));
            let _ = tx.send(StateEvent::Management(ManagementEvent::SessionRestored {
                session_id,
                outcome,
            }));
        });
    }

    pub(crate) fn purge_session(
        &self,
        session_id: SessionId,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let outcome = purge_one(&core, session_id.clone()).await;
            let _ = tx.send(StateEvent::Management(ManagementEvent::SessionPurged {
                session_id,
                outcome,
            }));
        });
    }

    pub(crate) fn empty_session_trash(
        &self,
        sessions: Vec<SessionId>,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let mut outcomes = Vec::with_capacity(sessions.len());
            for session_id in sessions {
                let outcome = purge_one(&core, session_id.clone()).await;
                outcomes.push((session_id, outcome));
            }
            let _ = tx.send(StateEvent::Management(
                ManagementEvent::SessionTrashEmptied { outcomes },
            ));
        });
    }
}

fn list_root_sessions(
    core: &VelaCore,
    scope: ListScope,
) -> impl Future<Output = Result<Vec<SessionMeta>, String>> + use<> {
    let request = SessionList {
        folder_id: FolderFilter::All,
        scope,
        include_sub_sessions: false,
        limit: usize::MAX,
        offset: 0,
    };
    let query = core.request_async(request, DEFAULT_REQUEST_TIMEOUT);
    async move {
        query
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }
}

async fn trash_one(core: &VelaCore, session_id: SessionId) -> Result<(), UiText> {
    core.trash_session(session_id)
        .await
        .map_err(|error| match error {
            VelaError::SessionTrash(SessionTrashError::Busy(_)) => {
                UiText::key("session-trash-busy")
            }
            error => UiText::with_args("session-delete-failed", [("error", error.to_string())]),
        })
}

async fn purge_one(core: &VelaCore, session_id: SessionId) -> Result<(), String> {
    core.request_async(SessionPurge { session_id }, DEFAULT_REQUEST_TIMEOUT)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

fn extension_catalog(
    snapshot: vela_core::ExtensionCatalog,
    health: std::collections::BTreeMap<String, vela_core::McpStatus>,
) -> crate::state::store::extensions::Catalog {
    use crate::state::store::extensions::{Catalog, Entry};
    let health = health
        .into_iter()
        .map(|(name, s)| {
            let retry = s.retry_at.map_or_else(String::new, |at| {
                format!(
                    " · {}s",
                    at.saturating_duration_since(std::time::Instant::now())
                        .as_secs()
                        + 1
                )
            });
            Entry {
                name,
                description: s.failure.map_or_else(String::new, |reason| {
                    format!("{reason} ×{}{retry}", s.failures)
                }),
                status: Some(s.state),
                insert: None,
            }
        })
        .collect();
    let details = |issue: vela_protocol::contracts::skill::SkillDiagnostic| Entry {
        name: issue
            .path
            .display()
            .to_string()
            .replace(char::is_control, " "),
        description: issue.reason.replace(char::is_control, " "),
        status: None,
        insert: None,
    };
    let diagnostics = snapshot
        .skill_diagnostics
        .into_iter()
        .map(details)
        .collect();
    let skill_details = snapshot.skill_details.into_iter().map(details).collect();
    let skills = snapshot.skills.into_iter().map(Entry::from).collect();
    let tools: Vec<_> = snapshot
        .tools
        .into_iter()
        .map(|t| Entry {
            name: t.name,
            description: t
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            status: None,
            insert: None,
        })
        .collect();
    let servers = snapshot
        .servers
        .into_iter()
        .map(|(name, status)| {
            let prefix = vela_protocol::contracts::mcp::tool_prefix(&name);
            let count = tools.iter().filter(|t| t.name.starts_with(&prefix)).count();
            Entry {
                name,
                description: count.to_string(),
                status: Some(status),
                insert: None,
            }
        })
        .collect();
    Catalog {
        health,
        content: Arc::default(),
        diagnostics,
        skill_details,
        skills,
        tools: tools.into(),
        servers,
    }
}
