//! One independently cancellable supervisor per server.
use std::time::{Duration, Instant};
use tokio::sync::watch;
use vela_protocol::contracts::{
    mcp::McpServerConfig,
    tool::{ToolUnregister, ToolUnregisterTarget},
};
use vela_protocol::{Envelope, TraceContext};

use super::{Bridge, ServerState, Status, client};

type Sender = std::sync::Weak<watch::Sender<Status>>;
type Receiver = watch::Receiver<Status>;

fn update(tx: &Sender, generation: u64, apply: impl FnOnce(&mut Status)) {
    if let Some(tx) = tx.upgrade() {
        tx.send_if_modified(|s| {
            if s.generation != generation {
                return false;
            }
            apply(s);
            true
        });
    }
}

async fn interrupted(rx: &mut Receiver, generation: u64) {
    let _ = rx.wait_for(|s| s.generation != generation).await;
}

pub(super) async fn run(
    bridge: Bridge,
    name: String,
    config: McpServerConfig,
    tx: Sender,
    mut rx: Receiver,
) {
    while rx
        .wait_for(|s| s.state == ServerState::Connecting)
        .await
        .is_ok()
    {
        if rx.has_changed().is_err() {
            break;
        }
        let status = rx.borrow().clone();
        if status.state != ServerState::Connecting {
            continue;
        }
        let generation = status.generation;
        let start = Instant::now();
        let attempt = serve(&bridge, &name, &config, &tx, generation);
        tokio::select! {
            biased;
            () = interrupted(&mut rx, generation) => {},
            reason = attempt => update(&tx, generation, |s| record_failure(s, reason, start.elapsed()))
        }
        cleanup(&bridge, &name).await;
        let status = rx.borrow().clone();
        if let Some(at) = status.retry_at {
            tokio::select! {
                () = interrupted(&mut rx, status.generation) => {},
                () = tokio::time::sleep_until(at.into()) => update(&tx, status.generation, |s| {
                    s.state = ServerState::Connecting;
                    s.retry_at = None;
                })
            }
        }
    }
}

fn record_failure(s: &mut Status, reason: &'static str, elapsed: Duration) {
    s.state = ServerState::Offline;
    s.failure = Some(reason);
    s.failures = if elapsed >= Duration::from_secs(60) {
        1
    } else {
        s.failures.saturating_add(1)
    };
    s.retry_at = Some(deadline(s.failures));
}

pub(super) fn deadline(failures: u32) -> Instant {
    Instant::now() + Duration::from_secs((1u64 << failures.min(6)).min(60))
}

async fn serve(
    bridge: &Bridge,
    name: &str,
    config: &McpServerConfig,
    tx: &Sender,
    generation: u64,
) -> &'static str {
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let connection = client::connect(client::Handler(notify.clone()), config);
    let (service, stream) = match tokio::time::timeout(Duration::from_secs(15), connection).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(reason)) => return reason,
        Err(_) => return "startup timeout",
    };
    let peer = service.peer().clone();
    let mut catalog = super::tools::Catalog::new(bridge, name, config.timeout_ms, peer);
    if let Err(reason) = catalog.refresh().await {
        return reason.reason();
    }
    update(tx, generation, |s| {
        s.state = ServerState::Online;
        s.failure = None;
    });
    let changes = catalog.watch(&notify, stream, |failure| {
        update(tx, generation, |s| {
            s.failure = failure.map(|f| f.0);
            s.failures = failure.map_or(0, |f| f.1);
            s.retry_at = failure.map(|f| f.2);
        });
    });
    tokio::select! {
        _ = service.waiting() => "disconnected",
        reason = changes => reason,
    }
}

async fn cleanup(bridge: &Bridge, name: &str) {
    if bridge.peers.write().await.remove(name).is_none() {
        return;
    }
    let bus = bridge.bus.clone();
    let cmd = ToolUnregister {
        target: ToolUnregisterTarget::ByOwner(format!("mcp.{name}")),
    };
    let _ = tokio::task::spawn_blocking(move || {
        bus.send_command_wait(
            Envelope::new(TraceContext::new(), cmd),
            Duration::from_secs(2),
        )
    })
    .await;
}
