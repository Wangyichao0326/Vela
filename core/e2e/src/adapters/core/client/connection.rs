//! The connection task is the sole owner of the in-process transport.

use std::future::{Future, pending};
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;
use vela_core::{VelaClient, VelaError, VelaInbound};

use super::events::EventWriter;
use super::requests::{Dispatch, Pending, Request, Requests};
use super::{ClientError, ConnectionEnd, report};
use crate::CaseReporter;

pub(super) trait Transport: Send + 'static {
    fn submit(&self, request_id: &str, request: Request) -> Result<(), VelaError>;
    fn recv(&mut self) -> impl Future<Output = Option<VelaInbound>> + Send;
    fn close(self);
}

impl Transport for VelaClient {
    fn submit(&self, id: &str, request: Request) -> Result<(), VelaError> {
        match request {
            Request::CreateSession(request) => self.create_session_with(id, request),
            Request::StartRun(request) => self.start_run_with(id, *request),
            Request::LoadSession(session) => self.load_session_with(id, session),
            Request::SubmitApproval(request) => self.submit_approval_with(id, request),
            Request::CancelRun(request) => self.cancel_run_with(id, request),
        }
    }

    fn recv(&mut self) -> impl Future<Output = Option<VelaInbound>> + Send {
        self.recv()
    }

    fn close(self) {
        self.close();
    }
}

pub(super) struct Connection {
    pub(super) id: Uuid,
    pub(super) commands: mpsc::Receiver<Dispatch>,
    pub(super) stop: watch::Receiver<bool>,
    pub(super) events: EventWriter,
    pub(super) reports: CaseReporter,
}

impl Connection {
    pub(super) async fn run(mut self, mut transport: impl Transport) {
        let mut requests = Requests::default();
        let reason = self.drive(&mut transport, &mut requests).await;
        self.events.close(reason);
        self.commands.close();
        requests.close(reason);
        transport.close();
    }

    async fn drive(
        &mut self,
        transport: &mut impl Transport,
        requests: &mut Requests,
    ) -> ConnectionEnd {
        loop {
            if *self.stop.borrow() {
                return ConnectionEnd::Requested;
            }
            let deadline = requests.expire();
            tokio::select! {
                _ = self.stop.changed() => return ConnectionEnd::Requested,
                command = self.commands.recv() => {
                    let Some(command) = command else { return ConnectionEnd::Requested };
                    self.dispatch(transport, requests, command);
                }
                frame = transport.recv() => {
                    let Some(frame) = frame else { return ConnectionEnd::PeerClosed };
                    self.receive(requests, frame, std::time::Instant::now());
                }
                () = expiry(deadline) => {}
            }
        }
    }

    fn dispatch(&self, transport: &impl Transport, requests: &mut Requests, command: Dispatch) {
        if command.reply.is_closed() {
            return;
        }
        let pending = Pending {
            cursor: self.events.cursor(self.id),
            request: command.request.clone(),
            deadline: command.deadline,
            reply: command.reply,
        };
        if Instant::now() >= pending.deadline {
            pending.timeout();
            return;
        }
        if let Err(pending) = requests.register(pending) {
            let _ = pending
                .reply
                .send(Err(ClientError::DuplicateRequest(pending.request)));
            return;
        }
        report::request(&self.reports, &command.request);
        let id = &command.request.request_id;
        if let Err(source) = transport.submit(id, command.payload) {
            report::dispatch_failure(&self.reports, id);
            if let Some(pending) = requests.dispatch_failed(id) {
                let _ = pending.reply.send(Err(ClientError::Dispatch {
                    request: pending.request,
                    source: Box::new(source),
                }));
            }
        }
    }

    fn receive(
        &self,
        requests: &mut Requests,
        frame: VelaInbound,
        observed_at: std::time::Instant,
    ) {
        match frame {
            VelaInbound::Event(event) => {
                let event = Arc::new(event);
                self.events.append(event.clone());
                report::event(&self.reports, &event, observed_at);
                self.events.publish();
            }
            VelaInbound::Response {
                request_id,
                outcome,
            } => {
                let (operation, pending) = requests.take(&request_id);
                let now = Instant::now();
                let on_time = pending
                    .as_ref()
                    .is_some_and(|call| call.deadline > now && !call.reply.is_closed());
                let observation = report::response(request_id, operation, &outcome, !on_time);
                let _ = self.reports.try_record_at(observation, observed_at);
                if let Some(call) = pending {
                    if call.deadline <= now {
                        call.timeout();
                    } else {
                        call.respond(outcome);
                    }
                }
            }
        }
    }
}

async fn expiry(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        pending::<()>().await;
    }
}
