//! `orchestration.startVoiceCall` and `orchestration.stopVoiceCall`: the signaling of a voice
//! call on an existing Codex thread (`docs/voice-calls.md`). WebRTC media never comes here.
//!
//! The connection owns the call. Its stream carries the SDP answer and the end to that
//! connection alone, and closes with it, which ends the call: a client that comes back finds
//! nothing to resume. SDP goes into no log, error or stored event.

use conn_contract::{
    OrchestrationStartVoiceCallInput, OrchestrationStopVoiceCallInput,
    OrchestrationVoiceCallAnswer, OrchestrationVoiceCallEndReason, OrchestrationVoiceCallEnded,
    OrchestrationVoiceCallError, OrchestrationVoiceCallErrorReason, OrchestrationVoiceCallEvent,
    lit, to_json,
};
use conn_engine::{StartVoiceCall, VoiceCallEvent, VoiceCallRefusal};
use conn_provider::realtime::{CallEnd, Sdp};
use tokio::sync::mpsc;

use super::Deps;
use crate::table::{Failure, MethodTable};

/// Registers nothing while voice calls are off, so a client gets the answer of a server that
/// never had them: "not supported".
pub(super) fn register(table: &mut MethodTable, deps: &Deps) {
    let Some(engine) = deps.engine.clone().filter(|_| deps.voice_calls) else {
        return;
    };
    let calls = engine.clone();
    table.stream(
        "orchestration.startVoiceCall",
        move |ctx, input: OrchestrationStartVoiceCallInput| {
            let OrchestrationStartVoiceCallInput {
                call_id,
                thread_id,
                sdp,
            } = input;
            let mut events = calls.start_voice_call(StartVoiceCall {
                owner: ctx.connection_id,
                call_id: call_id.clone(),
                thread_id: thread_id.clone(),
                offer: Sdp::new(sdp),
            });
            let (tx, rx) = mpsc::channel(2);
            tokio::spawn(async move {
                loop {
                    let event = tokio::select! {
                        // The client left: dropping `events` ends the call.
                        () = tx.closed() => return,
                        event = events.recv() => event,
                    };
                    let item = match event {
                        None => return,
                        Some(Ok(event)) => Ok(to_json(&wire(&call_id, event))),
                        Some(Err(refusal)) => Err(refused(&thread_id, refusal)),
                    };
                    if tx.send(item).await.is_err() {
                        return;
                    }
                }
            });
            async move { Ok(rx) }
        },
    );
    table.unary(
        "orchestration.stopVoiceCall",
        move |ctx, input: OrchestrationStopVoiceCallInput| {
            let stopped =
                engine.stop_voice_call(ctx.connection_id, &input.thread_id, &input.call_id);
            async move { stopped.map_err(|refusal| refused(&input.thread_id, refusal)) }
        },
    );
}

fn wire(call_id: &str, event: VoiceCallEvent) -> OrchestrationVoiceCallEvent {
    let call_id = call_id.to_owned();
    match event {
        VoiceCallEvent::Answer(sdp) => {
            OrchestrationVoiceCallEvent::Answer(OrchestrationVoiceCallAnswer {
                kind: lit::Answer,
                call_id,
                sdp: sdp.into_inner(),
            })
        }
        VoiceCallEvent::Ended(end) => {
            OrchestrationVoiceCallEvent::Ended(OrchestrationVoiceCallEnded {
                kind: lit::Ended,
                call_id,
                reason: match end {
                    CallEnd::Stopped => OrchestrationVoiceCallEndReason::Stopped,
                    CallEnd::Closed => OrchestrationVoiceCallEndReason::Closed,
                    CallEnd::Failed => OrchestrationVoiceCallEndReason::Failed,
                    CallEnd::Lost => OrchestrationVoiceCallEndReason::Lost,
                },
            })
        }
    }
}

fn refused(thread_id: &str, refusal: VoiceCallRefusal) -> Failure {
    use OrchestrationVoiceCallErrorReason as Reason;
    let (reason, message, retryable) = match refusal {
        VoiceCallRefusal::Unsupported(why) => (Reason::Unsupported, why, false),
        VoiceCallRefusal::ThreadNotFound => (
            Reason::ThreadNotFound,
            "This thread does not exist or is archived.",
            false,
        ),
        VoiceCallRefusal::Busy => (
            Reason::Busy,
            "This thread is working or in another call. Try again when it is idle.",
            true,
        ),
        VoiceCallRefusal::NotOwner => (
            Reason::NotOwner,
            "Another client owns the call on this thread.",
            false,
        ),
        VoiceCallRefusal::TimedOut => (Reason::TimedOut, "Codex did not answer the call.", true),
        VoiceCallRefusal::Failed => (Reason::Failed, "The call could not start.", true),
    };
    Failure::fail(&OrchestrationVoiceCallError {
        tag: lit::OrchestrationVoiceCallError,
        thread_id: thread_id.to_owned(),
        reason,
        message: message.to_owned(),
        retryable,
    })
}
