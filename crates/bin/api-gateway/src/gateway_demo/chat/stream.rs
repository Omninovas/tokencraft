use std::{convert::Infallible, future::Future, sync::Arc, time::Duration};

use axum::http::{HeaderValue, StatusCode};
use axum::response::{
    sse::{Event, KeepAlive, Sse},
    IntoResponse, Response,
};
use db_queries::gateway_requests::chat_streams;
use serde_json::{json, Value};
use tokio::sync::{mpsc, OwnedSemaphorePermit};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    anthropic, read_completion, request_headers, requests, responses, result_removed,
    supported_finish_reason, wait_for_change, AcceptedRequest, ChatError, ReadAccess, RequestStatus, Wire,
    X_SHOULD_RETRY,
};
use crate::error::ApiError;
use crate::gateway_demo::chat_input::{ChatDelta, ChatResult};
use crate::gateway_demo::providers::{stream_chunk_purpose, ProviderRuntime};
use crate::gateway_demo::read_capacity;
use crate::state::AppState;

const WAIT: Duration = Duration::from_secs(45);
const DELIVERY_WAIT: Duration = Duration::from_secs(10);
const DETACH_WRITE_WAIT: Duration = Duration::from_secs(1);
const MAX_POLL_DELAY: Duration = Duration::from_millis(400);
type Sender = mpsc::Sender<Result<Event, Infallible>>;

pub(super) fn response(
    state: AppState,
    runtime: Arc<ProviderRuntime>,
    accepted: AcceptedRequest,
    model: String,
    read: ReadAccess,
    wire: Wire,
    permit: OwnedSemaphorePermit,
) -> Response {
    let mut response = request_headers(&accepted);
    response.insert(X_SHOULD_RETRY, HeaderValue::from_static("false"));
    response.insert("x-accel-buffering", HeaderValue::from_static("no"));
    let reader = Reader {
        state,
        runtime,
        accepted,
        model,
        read,
        wire,
    };
    let (send, receive) = mpsc::channel(8);
    tokio::spawn(reader.run(send, permit));
    (
        response,
        Sse::new(ReceiverStream::new(receive)).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

struct Reader {
    state: AppState,
    runtime: Arc<ProviderRuntime>,
    accepted: AcceptedRequest,
    model: String,
    read: ReadAccess,
    wire: Wire,
}

impl Reader {
    async fn run(self, send: Sender, permit: OwnedSemaphorePermit) {
        let mut responses_stream = responses::Stream::default();
        let mut anthropic_stream = anthropic::Stream::default();
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let outcome = tokio::select! {
            result = tokio::time::timeout(
                WAIT, self.pump(&mut delivery, &mut responses_stream, &mut anthropic_stream)
            ) => Some(result),
            _ = send.closed() => None,
        };
        let (error, mut detached) = match outcome {
            None => (None, true),
            Some(_) if send.is_closed() => (None, true),
            Some(_) if delivery.stalled => (
                Some(ChatError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "stream_backpressure",
                    "Stream delivery stalled. Follow Location to poll the accepted request.",
                )),
                true,
            ),
            Some(Err(_)) => (
                Some(ChatError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "request_pending",
                    "The request is still running. Follow Location to poll its status.",
                )),
                true,
            ),
            Some(Ok(Err(error))) => (Some(error), false),
            Some(Ok(Ok(()))) => (None, false),
        };
        if let Some(error) = error {
            let event = match self.wire {
                Wire::Chat { .. } => Event::default().data(error.stream_data()),
                // A batch can reserve sequence numbers for frames that never reached the queue.
                Wire::Responses(_) => responses::Stream::error(error, delivery.queued),
                Wire::Anthropic => error.traced(&self.accepted).anthropic_event(),
            };
            detached |= send
                .send_timeout(Ok(event), Duration::from_secs(1))
                .await
                .is_err();
        }
        drop(send);
        drop(permit);
        if detached {
            self.record_detach().await;
        }
    }

    async fn record_detach(&self) {
        let Ok(_slot) = self.runtime.stream_detach_writes.try_acquire() else {
            return;
        };
        let result = tokio::time::timeout(
            DETACH_WRITE_WAIT,
            chat_streams::record_detach(&self.state.pool, &self.accepted.id),
        )
        .await;
        if let Ok(Err(error)) = result {
            tracing::debug!(sqlstate = ?error.as_database_error().and_then(|error| error.code()),
                "could not record chat stream detachment");
        }
    }

    async fn pump(
        &self,
        delivery: &mut Delivery<'_>,
        responses_stream: &mut responses::Stream,
        anthropic_stream: &mut anthropic::Stream,
    ) -> Result<(), ChatError> {
        let id = &self.accepted.id;
        let scope = self.read.scope();
        let mut after = 0;
        let mut sent_bytes = 0;
        let mut response_started = false;
        let mut item_started = false;
        let mut delay = Duration::from_millis(100);
        loop {
            let batch = read_capacity::chat_read(
                &self.state.pool,
                &self.runtime.stream_batch_reads,
                async |connection| chat_streams::read(connection, scope, id, after).await,
            )
                .await
                .map_err(ApiError::from)?;
            let Some(page) = batch else {
                wait_for_change(&mut delay, MAX_POLL_DELAY).await;
                continue;
            };
            self.read.confirm(&self.state).await?;
            let page = page.ok_or_else(|| ApiError::NotFound("request not found".into()))?;
            if page.content_removed_at.is_some() {
                return Err(result_removed());
            }
            if !page.chunks.is_empty() {
                self.read.confirm_content(&self.state, id).await?;
            }
            let created = page.created_at.timestamp();
            let lifecycle = match &self.wire {
                Wire::Chat { .. } | Wire::Anthropic => None,
                Wire::Responses(settings) => Some(responses::TextLifecycle {
                    request: id.as_str(),
                    model: &self.model,
                    created,
                    settings,
                }),
            };
            if !response_started {
                let sent = if let Some(lifecycle) = lifecycle.as_ref() {
                    self.emit_all(delivery, responses_stream.created(lifecycle))
                        .await?
                } else if matches!(self.wire, Wire::Anthropic) {
                    self.emit(delivery, anthropic_stream.start(id.as_str(), &self.model))
                        .await?
                } else {
                    true
                };
                if !sent {
                    return Ok(());
                }
                response_started = true;
            }
            if matches!(self.wire, Wire::Chat { .. })
                && !item_started
                && (!page.chunks.is_empty() || page.status == RequestStatus::Succeeded)
            {
                let sent = self
                    .emit_chat(
                        delivery,
                        created,
                        json!([choice(json!({"role":"assistant"}), Value::Null)]),
                        None,
                    )
                    .await?;
                if !sent {
                    return Ok(());
                }
                item_started = true;
            }
            let more = page.chunks.len() == chat_streams::PAGE_SIZE;
            for chunk in page.chunks {
                let delta = self
                    .runtime
                    .payloads
                    .open(
                        id.as_str(),
                        &stream_chunk_purpose(chunk.ordinal),
                        &chunk.payload,
                    )
                    .and_then(ChatDelta::decode)
                    .ok_or_else(stream_unavailable)?;
                if chunk.ordinal != after + 1 {
                    return Err(stream_unavailable());
                }
                after = chunk.ordinal;
                sent_bytes += delta.content.as_ref().map_or(0, String::len);
                let sent = match &lifecycle {
                    Some(lifecycle) => {
                        self.emit_all(delivery, responses_stream.delta(lifecycle, delta))
                            .await?
                    }
                    None if matches!(self.wire, Wire::Anthropic) => {
                        self.emit_all(delivery, anthropic_stream.delta(delta))
                            .await?
                    }
                    None => {
                        self.emit_chat(
                            delivery,
                            created,
                            json!([choice(json!(delta), Value::Null)]),
                            None,
                        )
                        .await?
                    }
                };
                if !sent {
                    return Ok(());
                }
                delay = Duration::from_millis(100);
            }
            if more {
                continue;
            }
            match page.status {
                RequestStatus::Queued | RequestStatus::Running => {
                    wait_for_change(&mut delay, MAX_POLL_DELAY).await;
                }
                RequestStatus::Succeeded => {
                    let include_usage = !matches!(self.wire, Wire::Chat { include_usage: false });
                    let completion = read_completion(
                        &self.state.pool, &self.runtime.stream_batch_reads, scope, id, include_usage,
                    ).await;
                    self.read.confirm(&self.state).await?;
                    self.read.confirm_content(&self.state, id).await?;
                    let completion = completion?;
                    let tokens = completion.input_tokens.zip(completion.output_tokens);
                    let result: ChatResult = requests::decode_provider_result(&self.runtime, id, &completion.payload)?;
                    if result.text.len() != sent_bytes {
                        return Err(stream_unavailable());
                    }
                    if let Some(lifecycle) = &lifecycle {
                        let reason = supported_finish_reason(result.finish_reason.as_deref())?;
                        let completed_at = completion.succeeded_at.timestamp();
                        let response =
                            lifecycle.terminal(result, reason, completed_at, tokens);
                        self.emit_all(delivery, responses_stream.finish(lifecycle, response))
                            .await?;
                        return Ok(());
                    }
                    if matches!(self.wire, Wire::Anthropic) {
                        let reason = supported_finish_reason(result.finish_reason.as_deref())?;
                        let envelope = anthropic::Envelope::terminal(
                            id.as_str(),
                            &self.model,
                            result,
                            reason,
                            tokens,
                        )?;
                        self.emit_all(delivery, anthropic_stream.finish(envelope))
                            .await?;
                        return Ok(());
                    }
                    if !self
                        .emit_chat(
                            delivery,
                            created,
                            json!([choice(json!({}), json!(result.finish_reason))]),
                            None,
                        )
                        .await?
                    {
                        return Ok(());
                    }
                    if matches!(
                        self.wire,
                        Wire::Chat {
                            include_usage: true
                        }
                    ) {
                        if let Some((prompt, completion)) = tokens {
                            let usage = json!({"prompt_tokens": prompt, "completion_tokens": completion,
                                "total_tokens": i64::from(prompt) + i64::from(completion)});
                            if !self
                                .emit_chat(delivery, created, json!([]), Some(usage))
                                .await?
                            {
                                return Ok(());
                            }
                        }
                    }
                    self.emit(delivery, Event::default().data("[DONE]")).await?;
                    return Ok(());
                }
                RequestStatus::AwaitingReconciliation => return Err(ChatError::new(
                    StatusCode::BAD_GATEWAY,
                    "provider_outcome_unconfirmed",
                    "The provider outcome is unconfirmed. Follow Location to inspect this request.",
                )),
                RequestStatus::Failed => {
                    return Err(ChatError::new(
                        StatusCode::BAD_GATEWAY,
                        "provider_failed",
                        "The provider request failed. Follow Location to inspect this request.",
                    ))
                }
                RequestStatus::Canceled => {
                    return Err(ChatError::new(
                        StatusCode::CONFLICT,
                        "request_canceled",
                        "The request was canceled.",
                    ))
                }
            }
        }
    }

    async fn emit_chat(
        &self,
        delivery: &mut Delivery<'_>,
        created: i64,
        choices: Value,
        usage: Option<Value>,
    ) -> Result<bool, ChatError> {
        let mut payload = json!({
            "id": self.accepted.id, "object": "chat.completion.chunk",
            "created": created, "model": self.model, "choices": choices
        });
        if matches!(
            self.wire,
            Wire::Chat {
                include_usage: true
            }
        ) {
            payload["usage"] = usage.unwrap_or(Value::Null);
        }
        self.emit(delivery, Event::default().data(payload.to_string()))
            .await
    }

    async fn emit(&self, delivery: &mut Delivery<'_>, event: Event) -> Result<bool, ChatError> {
        delivery
            .emit(event, || async {
                self.read.confirm(&self.state).await?;
                self.read
                    .confirm_content(&self.state, &self.accepted.id)
                    .await
            })
            .await
    }

    async fn emit_all(
        &self,
        delivery: &mut Delivery<'_>,
        events: impl IntoIterator<Item = Event>,
    ) -> Result<bool, ChatError> {
        for event in events {
            if !self.emit(delivery, event).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

struct Delivery<'a> {
    send: &'a Sender,
    wait: Duration,
    queued: u64,
    stalled: bool,
}

impl<'a> Delivery<'a> {
    fn new(send: &'a Sender, wait: Duration) -> Self {
        Self {
            send,
            wait,
            queued: 0,
            stalled: false,
        }
    }

    async fn emit<Fut>(
        &mut self,
        event: Event,
        confirm: impl FnOnce() -> Fut,
    ) -> Result<bool, ChatError>
    where
        Fut: Future<Output = Result<(), ChatError>>,
    {
        let permit = match self.send.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(())) => return Ok(false),
            Err(mpsc::error::TrySendError::Full(())) => {
                let permit = match tokio::time::timeout(self.wait, self.send.reserve()).await {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => return Ok(false),
                    Err(_) => {
                        self.stalled = true;
                        return Ok(false);
                    }
                };
                // The permission check for this page predates the queue wait.
                confirm().await?;
                permit
            }
        };
        permit.send(Ok(event));
        self.queued += 1;
        Ok(true)
    }
}

fn choice(delta: Value, finish_reason: Value) -> Value {
    json!({"index": 0, "delta": delta, "finish_reason": finish_reason})
}

fn stream_unavailable() -> ChatError {
    ChatError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "stream_unavailable",
        "Stored stream data is unavailable. Follow Location to inspect this request.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_delivery_queue_times_out_without_dropping_queued_events() {
        let (send, mut receive) = mpsc::channel(1);
        let mut delivery = Delivery::new(&send, Duration::from_millis(5));
        let confirm = || async { panic!("no frame should wait for authorization here") };
        assert!(matches!(
            delivery.emit(Event::default().data("first"), confirm).await,
            Ok(true)
        ));
        assert!(matches!(
            delivery
                .emit(Event::default().data("second"), confirm)
                .await,
            Ok(false)
        ));
        assert!(delivery.stalled);
        assert_eq!(delivery.queued, 1);
        assert!(receive.try_recv().is_ok());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn a_closed_delivery_queue_is_not_classified_as_stalled() {
        let (send, receive) = mpsc::channel(1);
        drop(receive);
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let confirm = || async { panic!("a closed queue cannot deliver a frame") };
        assert!(matches!(
            delivery
                .emit(Event::default().data("closed"), confirm)
                .await,
            Ok(false)
        ));
        assert!(!delivery.stalled);
        assert_eq!(delivery.queued, 0);
    }

    #[tokio::test]
    async fn a_waiting_frame_requires_fresh_authorization_before_queueing() {
        let (send, mut receive) = mpsc::channel(1);
        assert!(send.try_send(Ok(Event::default().data("first"))).is_ok());
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let pending = delivery.emit(Event::default().data("waiting"), || async {
            Err(ApiError::Unauthorized("credential is no longer valid".into()).into())
        });
        let mut pending = std::pin::pin!(pending);
        let waits_for_space = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(pending.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(waits_for_space);
        assert!(receive.try_recv().is_ok());
        assert!(pending.await.is_err());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
