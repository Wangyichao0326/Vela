//! Active model stream delta reducers and timeline flushing.

use std::sync::Arc;
use std::time::Instant;

use vela_protocol::contracts::model::{ModelToolCallDelta, ModelWebSearch};
use vela_protocol::{StepIndex, TraceContext};

use crate::contracts::TimelineItemId;
use crate::state::store::{
    ActiveStreamBuffer, AgentPhase, InFlightToolCall, SessionActivity, SessionState, TimelineItem,
};

pub(super) fn on_thinking_delta(
    ws: &mut SessionState,
    attempt: u32,
    delta: &str,
    now: Instant,
) -> bool {
    let mut changed = update_agent_phase(&mut ws.activity, AgentPhase::Thinking);
    if let Some(stream) = ws.stream.as_mut()
        && attempt >= stream.attempt
    {
        changed |= stream.thinking_started_at.is_none() || !delta.is_empty();
        stream.thinking_started_at.get_or_insert(now);
        stream.thinking_text.push_str(delta);
    }
    changed
}

pub(super) fn on_text_delta(ws: &mut SessionState, attempt: u32, delta: &str) -> bool {
    let mut changed = update_agent_phase(&mut ws.activity, AgentPhase::Streaming);
    if let Some(stream) = ws.stream.as_mut()
        && attempt >= stream.attempt
    {
        changed |= !delta.is_empty();
        stream.assistant_text.push_str(delta);
    }
    changed
}

fn update_agent_phase(activity: &mut SessionActivity, next_phase: AgentPhase) -> bool {
    if let SessionActivity::AgentRunning { phase, .. } = activity {
        let changed = *phase != next_phase;
        *phase = next_phase;
        return changed;
    }
    false
}

pub(super) fn reset_stream(stream: &mut ActiveStreamBuffer, next_attempt: u32) -> bool {
    let changed = stream.attempt != next_attempt
        || stream.thinking_started_at.is_some()
        || !stream.thinking_text.is_empty()
        || !stream.assistant_text.is_empty()
        || !stream.citations.is_empty()
        || !stream.web_searches.is_empty()
        || !stream.tool_calls_in_flight.is_empty();
    stream.reset_for_attempt(next_attempt);
    changed
}

pub(super) fn current_stream<'a>(
    ws: &'a mut SessionState,
    trace: &TraceContext,
    attempt: u32,
) -> Option<&'a mut ActiveStreamBuffer> {
    ws.stream.as_mut().filter(|stream| {
        attempt >= stream.attempt
            && trace.run_id.as_ref().is_none_or(|id| id == &stream.run_id)
            && trace
                .step_index
                .zip(stream.step_index)
                .is_none_or(|(event, current)| event == current)
    })
}

pub(super) fn on_web_search(
    ws: &mut SessionState,
    trace: &TraceContext,
    event: ModelWebSearch,
) -> bool {
    let Some(stream) = current_stream(ws, trace, event.attempt) else {
        return false;
    };
    if let Some(call) = stream
        .web_searches
        .iter_mut()
        .find(|c| c.id == event.call.id)
    {
        if *call == event.call {
            return false;
        }
        *call = event.call;
    } else {
        stream.web_searches.push(event.call);
    }
    true
}

pub(super) fn on_tool_call_delta(ws: &mut SessionState, ev: ModelToolCallDelta) -> bool {
    let Some(stream) = ws.stream.as_mut() else {
        return false;
    };
    if ev.attempt < stream.attempt {
        return false;
    }
    if let Some(existing) = stream
        .tool_calls_in_flight
        .iter_mut()
        .find(|tc| tc.index == ev.index)
    {
        let mut changed = !ev.arguments_delta.is_empty();
        if ev.tool_call_id.is_some() && existing.tool_call_id != ev.tool_call_id {
            existing.tool_call_id = ev.tool_call_id;
            changed = true;
        }
        if ev.tool_name.is_some() && existing.tool_name != ev.tool_name {
            existing.tool_name = ev.tool_name;
            changed = true;
        }
        existing.arguments_buf.push_str(&ev.arguments_delta);
        return changed;
    }
    stream.tool_calls_in_flight.push(InFlightToolCall {
        index: ev.index,
        tool_call_id: ev.tool_call_id,
        tool_name: ev.tool_name,
        arguments_buf: ev.arguments_delta,
    });
    true
}

pub(super) fn flush_stream_to_timeline(ws: &mut SessionState, truncated: bool, now: Instant) {
    let SessionState {
        stream, timeline, ..
    } = ws;
    let Some(stream) = stream.as_mut() else {
        return;
    };
    let timeline = Arc::make_mut(timeline);
    let step_index = stream.step_index.unwrap_or(StepIndex::FIRST);
    if !stream.thinking_text.is_empty() {
        let duration_ms = stream.thinking_started_at.map(|start| {
            u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
        });
        timeline.push(TimelineItem::ThinkingBlock {
            id: TimelineItemId::next(),
            run_id: stream.run_id.clone(),
            step_index,
            text: std::mem::take(&mut stream.thinking_text),
            duration_ms,
            collapsed: true,
        });
    }
    stream.thinking_started_at = None;
    if !stream.web_searches.is_empty() {
        timeline.push(TimelineItem::web_search(
            &stream.run_id,
            std::mem::take(&mut stream.web_searches),
        ));
    }
    if !stream.assistant_text.is_empty() || !stream.citations.is_empty() {
        timeline.push(TimelineItem::AssistantTurn {
            id: std::mem::replace(&mut stream.assistant_id, TimelineItemId::next()),
            run_id: stream.run_id.clone(),
            step_index,
            text: std::mem::take(&mut stream.assistant_text),
            citations: std::mem::take(&mut stream.citations),
            truncated,
        });
    }
    stream.tool_calls_in_flight.clear();
}
