//! Refresh a single service's tools without invalidating unchanged calls.
use super::{Bridge, Connection, Routes, client, content};
use rmcp::{Peer, RoleClient, service::Subscription};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use vela_protocol::contracts::tool::{ToolDelta, ToolRegister};
use vela_protocol::{Envelope, ToolRiskLevel, ToolSchema, TraceContext};

pub(super) enum RefreshError {
    Rejected(&'static str),
    // A lost acknowledgement cannot establish which registry version is live.
    Unconfirmed,
}

impl RefreshError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Rejected(reason) => reason,
            Self::Unconfirmed => "tool registration unconfirmed",
        }
    }
}

pub(super) struct Catalog<'a> {
    bridge: &'a Bridge,
    name: &'a str,
    timeout: Option<u64>,
    peer: Peer<RoleClient>,
    current: BTreeMap<String, ToolSchema>,
    routes: Routes,
}

impl<'a> Catalog<'a> {
    pub fn new(
        bridge: &'a Bridge,
        name: &'a str,
        timeout: Option<u64>,
        peer: Peer<RoleClient>,
    ) -> Self {
        Self {
            bridge,
            name,
            timeout,
            peer,
            current: BTreeMap::new(),
            routes: Routes::default(),
        }
    }

    pub async fn watch(
        &mut self,
        notify: &Notify,
        mut stream: Option<Subscription>,
        mut report: impl FnMut(Option<(&'static str, u32, Instant)>),
    ) -> &'static str {
        let mut failures = 0u32;
        loop {
            tokio::select! {
                () = notify.notified() => {},
                result = next(&mut stream) => {
                    if !matches!(result, Ok(Some(_))) { return "subscription closed"; }
                }
            }
            loop {
                match self.refresh().await {
                    Ok(()) => {
                        if failures != 0 {
                            report(None);
                            failures = 0;
                        }
                        break;
                    }
                    Err(RefreshError::Unconfirmed) => return RefreshError::Unconfirmed.reason(),
                    Err(RefreshError::Rejected(reason)) => {
                        failures = failures.saturating_add(1);
                        let retry = super::supervisor::deadline(failures);
                        report(Some((reason, failures, retry)));
                        tokio::time::sleep_until(retry.into()).await;
                    }
                }
            }
        }
    }

    pub async fn refresh(&mut self) -> Result<(), RefreshError> {
        use RefreshError::Rejected;
        let mut names = BTreeMap::new();
        let mut next = BTreeMap::new();
        if self
            .peer
            .peer_info()
            .is_some_and(|i| i.capabilities.tools.is_some())
        {
            let list = tokio::time::timeout(
                Duration::from_secs(15),
                self.peer.list_all_tools_with_max_pages(64),
            )
            .await
            .map_err(|_| Rejected("tools/list timeout"))?
            .map_err(|_| Rejected("tools/list"))?;
            for tool in list.items {
                let Some(mut schema) = client::schema(self.name, &tool) else {
                    continue;
                };
                if schema.name != format!("mcp__{}__{}", self.name, tool.name) {
                    schema.description = format!(
                        "[{}] {}",
                        tool.name.chars().take(128).collect::<String>(),
                        schema.description
                    );
                }
                let validator = tool
                    .output_schema
                    .as_ref()
                    .map(|obj| {
                        jsonschema::validator_for(&serde_json::Value::Object((**obj).clone()))
                            .map(Arc::new)
                    })
                    .transpose()
                    .map_err(|_| Rejected("invalid outputSchema"))?;
                if names
                    .insert(
                        schema.name.clone(),
                        content::Target::Tool(tool.name.to_string(), validator),
                    )
                    .is_some()
                {
                    return Err(Rejected("duplicate tool"));
                }
                next.insert(schema.name.clone(), schema);
            }
        }
        if self
            .peer
            .peer_info()
            .is_some_and(|i| i.capabilities.resources.is_some())
        {
            content::resource_tools(self.name, &mut names, &mut next);
        }
        self.publish(names, next).await
    }

    async fn publish(
        &mut self,
        names: BTreeMap<String, content::Target>,
        next: BTreeMap<String, ToolSchema>,
    ) -> Result<(), RefreshError> {
        let mut routes = self.routes.write().await;
        self.bridge
            .peers
            .write()
            .await
            .entry(self.name.to_owned())
            .or_insert_with(|| Connection {
                prefix: vela_protocol::contracts::mcp::tool_prefix(self.name),
                peer: self.peer.clone(),
                names: self.routes.clone(),
            });
        if self.current != next {
            let delta = self.delta(&next);
            let result = tokio::task::block_in_place(|| {
                self.bridge.bus.send_command_wait(
                    Envelope::new(TraceContext::new(), delta),
                    Duration::from_secs(3),
                )
            });
            match result {
                Ok(Ok(())) => self.current = next,
                Ok(Err(_)) => return Err(RefreshError::Rejected("tool registration")),
                Err(_) => return Err(RefreshError::Unconfirmed),
            }
        }
        *routes = names;
        Ok(())
    }

    fn delta(&self, next: &BTreeMap<String, ToolSchema>) -> ToolDelta {
        let owner_id = format!("mcp.{}", self.name);
        let removed = self
            .current
            .iter()
            .filter(|(k, v)| next.get(*k) != Some(*v))
            .map(|(k, _)| k.clone())
            .collect();
        let added = next
            .iter()
            .filter(|(k, v)| self.current.get(*k) != Some(*v))
            .map(|(_, schema)| ToolRegister {
                owner_id: owner_id.clone(),
                schema: schema.clone(),
                risk_level: ToolRiskLevel::Mutating,
                target_opcode: self.bridge.opcode,
                default_timeout_ms: self.timeout,
            })
            .collect();
        ToolDelta {
            owner_id,
            removed,
            added,
        }
    }
}

async fn next(
    stream: &mut Option<Subscription>,
) -> Result<Option<rmcp::model::ServerNotification>, rmcp::ServiceError> {
    match stream {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}
