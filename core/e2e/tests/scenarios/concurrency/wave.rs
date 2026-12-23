//! Dispatch a bounded burst and observe every active run on one event cursor.

use std::collections::HashMap;
use std::io;
use std::ops::Range;

use core_e2e::{EventCursor, EventFilter, ExpectedTurn, ScenarioContext, ScenarioError};
use futures_util::{StreamExt, TryStreamExt, stream};
use vela_core::prelude::{RunId, SessionId, VelaEventKind};

use super::{REPLY, gate, input};

const REQUEST_WINDOW: usize = 32;

pub(super) async fn run(
    ctx: &mut ScenarioContext<'_>,
    wave: u32,
    sessions: Range<u32>,
) -> Result<(), ScenarioError> {
    let active = sessions.end - sessions.start;
    let mut observation = start(ctx, wave, sessions).await?;
    observe(ctx, wave, &mut observation, Phase::Streaming).await?;
    ctx.record_concurrency_sample(wave, active)?;
    ctx.release_model_gate(&format!("wave-{wave}-release"), &gate(wave))?;
    observe(ctx, wave, &mut observation, Phase::Finished).await?;
    verify_history(ctx, wave, observation.runs).await?;
    ctx.flush_report().await
}

struct Wave {
    cursor: EventCursor,
    runs: HashMap<RunId, Run>,
}

struct Run {
    index: u32,
    session: SessionId,
    text: String,
    finished: bool,
}

async fn start(
    ctx: &mut ScenarioContext<'_>,
    wave: u32,
    sessions: Range<u32>,
) -> Result<Wave, ScenarioError> {
    let step = format!("wave-{wave}-create");
    let deadline = ctx.step(&step);
    let client = ctx.client(&step)?;
    let sessions: Vec<_> = stream::iter(sessions.map(|index| async move {
        let title = input(index);
        let reply = client
            .create_session(Some(&title), deadline)
            .await
            .map_err(|error| ScenarioError::step(&format!("session-{index}-create"), error))?;
        Ok::<_, ScenarioError>((index, reply.reply.session_id))
    }))
    .buffer_unordered(REQUEST_WINDOW)
    .try_collect()
    .await?;

    let step = format!("wave-{wave}-dispatch");
    let deadline = ctx.step(&step);
    let client = ctx.client(&step)?;
    let cursor = client.cursor();
    let count = sessions.len();
    let runs: HashMap<_, _> =
        stream::iter(sessions.into_iter().map(|(index, session)| async move {
            let reply = client
                .send_message(session.clone(), input(index), deadline)
                .await
                .map_err(|error| {
                    ScenarioError::step(&format!("session-{index}-dispatch"), error)
                })?;
            Ok::<_, ScenarioError>((
                reply.reply.run_id,
                Run {
                    index,
                    session,
                    text: String::new(),
                    finished: false,
                },
            ))
        }))
        .buffer_unordered(REQUEST_WINDOW)
        .try_collect()
        .await?;
    ctx.assert_that(&step, "distinct acknowledged run IDs", &runs.len(), &count)?;
    Ok(Wave { cursor, runs })
}

#[derive(Clone, Copy)]
enum Phase {
    Streaming,
    Finished,
}

impl Phase {
    const fn name(self) -> &'static str {
        match self {
            Self::Streaming => "await-first-text",
            Self::Finished => "await-completion",
        }
    }
}

async fn observe(
    ctx: &mut ScenarioContext<'_>,
    number: u32,
    wave: &mut Wave,
    phase: Phase,
) -> Result<(), ScenarioError> {
    let step = format!("wave-{number}-{}", phase.name());
    let deadline = ctx.step(&step);
    let filter = EventFilter::default();
    let mut remaining = wave.runs.len();
    while remaining > 0 {
        let observed = ctx
            .client(&step)?
            .wait_for_event(wave.cursor, &filter, deadline)
            .await
            .map_err(|error| {
                ScenarioError::step(
                    &step,
                    io::Error::other(format!("{remaining} sessions still waiting. {error}")),
                )
            })?;
        wave.cursor = observed.cursor;
        let event = &observed.event;
        let Some((run_id, run)) = event
            .trace
            .run_id
            .as_ref()
            .and_then(|run_id| wave.runs.get_mut(run_id).map(|run| (run_id, run)))
        else {
            continue;
        };
        match &event.kind {
            VelaEventKind::ModelTextDelta(delta) if !delta.delta.is_empty() => {
                check_session(ctx, run, event.trace.session_id.as_ref())?;
                if run.text.is_empty() && matches!(phase, Phase::Streaming) {
                    remaining -= 1;
                }
                run.text.push_str(&delta.delta);
            }
            VelaEventKind::RunFinished(_) if matches!(phase, Phase::Finished) && !run.finished => {
                check_session(ctx, run, event.trace.session_id.as_ref())?;
                ctx.assert_that(
                    &format!("session-{}-output", run.index),
                    "run text",
                    run.text.as_str(),
                    REPLY,
                )?;
                run.finished = true;
                remaining -= 1;
            }
            VelaEventKind::RunFinished(_)
            | VelaEventKind::RunFailed(_)
            | VelaEventKind::RunCancelled(_) => {
                return Err(ScenarioError::step(
                    &step,
                    io::Error::other(format!(
                        "session {} run {run_id} emitted {:?} with {remaining} sessions still waiting",
                        run.index, event.kind,
                    )),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_session(
    ctx: &mut ScenarioContext<'_>,
    run: &Run,
    observed: Option<&SessionId>,
) -> Result<(), ScenarioError> {
    ctx.assert_that(
        &format!("session-{}-routing", run.index),
        "event session ID",
        &observed,
        &Some(&run.session),
    )
}

async fn verify_history(
    ctx: &mut ScenarioContext<'_>,
    wave: u32,
    runs: HashMap<RunId, Run>,
) -> Result<(), ScenarioError> {
    let step = format!("wave-{wave}-read-history");
    let deadline = ctx.step(&step);
    let client = ctx.client(&step)?;
    let histories: Vec<_> = stream::iter(runs.into_iter().map(|(id, run)| async move {
        let reply = client
            .load_session(run.session.clone(), deadline)
            .await
            .map_err(|error| {
                ScenarioError::step(&format!("session-{}-history", run.index), error)
            })?;
        Ok::<_, ScenarioError>((id, run, reply.reply))
    }))
    .buffer_unordered(REQUEST_WINDOW)
    .try_collect()
    .await?;
    for (id, run, history) in histories {
        let step = format!("session-{}-history", run.index);
        ctx.assert_that(
            &step,
            "one turn in session history",
            &history.session.entries.len(),
            &2,
        )?;
        ctx.assert_committed_turns(
            &step,
            &history,
            &[ExpectedTurn::complete(&id, &input(run.index), REPLY)],
        )?;
    }
    Ok(())
}
