use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use savfox_http_client::StreamResponse;
use savfox_protocol::models::{ContentItem, ReasoningItemContent, ResponseItem};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

use crate::common::{ResponseEvent, ResponseStream};
use crate::error::ApiError;
use crate::telemetry::SseTelemetry;

pub(crate) fn spawn_chat_stream(
    stream_response: StreamResponse,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    _turn_state: Option<Arc<OnceLock<String>>>,
) -> ResponseStream {
    let (tx_event, rx_event) = mpsc::channel::<Result<ResponseEvent, ApiError>>(1600);
    tokio::spawn(async move {
        process_chat_sse(stream_response.bytes, tx_event, idle_timeout, telemetry).await;
    });
    ResponseStream { rx_event }
}

/// Complete only on a protocol terminal. EOF without one is a truncated turn.
pub async fn process_chat_sse<S>(
    stream: S,
    tx_event: mpsc::Sender<Result<ResponseEvent, ApiError>>,
    idle_timeout: Duration,
    telemetry: Option<std::sync::Arc<dyn SseTelemetry>>,
) where
    S: Stream<Item = Result<bytes::Bytes, savfox_http_client::TransportError>> + Unpin,
{
    let mut stream = stream.eventsource();

    #[derive(Default, Debug)]
    struct ToolCallState {
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    }

    let mut tool_calls: HashMap<usize, ToolCallState> = HashMap::new();
    let mut tool_call_order: Vec<usize> = Vec::new();
    let mut calls = Vec::new();
    let mut tool_call_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut next_tool_call_index = 0usize;
    let mut last_tool_call_index: Option<usize> = None;
    let mut assistant_item: Option<ResponseItem> = None;
    let mut reasoning_item: Option<ResponseItem> = None;
    loop {
        let start = Instant::now();
        let response = tokio::select! {
            _ = tx_event.closed() => return,
            response = timeout(idle_timeout, stream.next()) => response,
        };
        if let Some(t) = telemetry.as_ref() {
            t.on_sse_poll(&response, start.elapsed());
        }
        let sse = match response {
            Ok(Some(Ok(sse))) => sse,
            Ok(Some(Err(e))) => {
                let _ = tx_event.send(Err(ApiError::Stream(e.to_string()))).await;
                return;
            }
            Ok(None) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream(
                        "chat stream ended before completion".into(),
                    )))
                    .await;
                return;
            }
            Err(_) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream("idle timeout waiting for SSE".into())))
                    .await;
                return;
            }
        };

        let data = sse.data.trim();

        if data.is_empty() {
            continue;
        }

        if matches!(data, "[DONE]" | "DONE") {
            if !tool_calls.is_empty() {
                let _ = tx_event
                    .send(Err(ApiError::Stream("unfinished tool calls".into())))
                    .await;
                return;
            }
            break;
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
            let _ = tx_event
                .send(Err(ApiError::Stream("invalid chat stream JSON".into())))
                .await;
            return;
        };
        let Some(choices) = value.get("choices").and_then(|c| c.as_array()) else {
            let _ = tx_event
                .send(Err(ApiError::Stream("chat event missing choices".into())))
                .await;
            return;
        };
        let mut finished = false;
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                // Check both "reasoning" (OpenAI) and "reasoning_content" (ZhiPu, DeepSeek)
                let reasoning_val = delta
                    .get("reasoning")
                    .or_else(|| delta.get("reasoning_content"));
                if let Some(reasoning) = reasoning_val {
                    if let Some(text) = reasoning.as_str() {
                        append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned())
                            .await;
                    } else if let Some(text) = reasoning.get("text").and_then(|v| v.as_str()) {
                        append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned())
                            .await;
                    } else if let Some(text) = reasoning.get("content").and_then(|v| v.as_str()) {
                        append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned())
                            .await;
                    }
                }

                if let Some(content) = delta.get("content") {
                    if content.is_array() {
                        for item in content.as_array().unwrap_or(&vec![]) {
                            if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                                append_assistant_text(
                                    &tx_event,
                                    &mut assistant_item,
                                    text.to_owned(),
                                )
                                .await;
                            }
                        }
                    } else if let Some(text) = content.as_str() {
                        append_assistant_text(&tx_event, &mut assistant_item, text.to_owned())
                            .await;
                    }
                }

                if let Some(tool_call_values) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                    for tool_call in tool_call_values {
                        let mut index = tool_call
                            .get("index")
                            .and_then(serde_json::Value::as_u64)
                            .map(|i| i as usize);

                        let mut call_id_for_lookup = None;
                        if let Some(call_id) = tool_call.get("id").and_then(|i| i.as_str()) {
                            call_id_for_lookup = Some(call_id.to_owned());
                            if let Some(existing) = tool_call_index_by_id.get(call_id) {
                                index = Some(*existing);
                            }
                        }

                        if index.is_none() && call_id_for_lookup.is_none() {
                            index = last_tool_call_index;
                        }

                        let index = index.unwrap_or_else(|| {
                            while tool_calls.contains_key(&next_tool_call_index) {
                                next_tool_call_index += 1;
                            }
                            let idx = next_tool_call_index;
                            next_tool_call_index += 1;
                            idx
                        });

                        let call_state = tool_calls.entry(index).or_insert_with(|| {
                            tool_call_order.push(index);
                            ToolCallState::default()
                        });

                        if let Some(id) = tool_call.get("id").and_then(|i| i.as_str()) {
                            call_state.id.get_or_insert_with(|| id.to_owned());
                            tool_call_index_by_id.entry(id.to_owned()).or_insert(index);
                        }

                        if let Some(func) = tool_call.get("function") {
                            if let Some(fname) = func.get("name").and_then(|n| n.as_str())
                                && !fname.is_empty()
                            {
                                call_state.name.get_or_insert_with(|| fname.to_owned());
                            }
                            if let Some(arguments) = func.get("arguments").and_then(|a| a.as_str())
                            {
                                call_state.arguments.push_str(arguments);
                            }
                        }

                        last_tool_call_index = Some(index);
                    }
                }
            }

            if let Some(message) = choice.get("message")
                && let Some(reasoning) = message
                    .get("reasoning")
                    .or_else(|| message.get("reasoning_content"))
            {
                if let Some(text) = reasoning.as_str() {
                    append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned()).await;
                } else if let Some(text) = reasoning.get("text").and_then(|v| v.as_str()) {
                    append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned()).await;
                } else if let Some(text) = reasoning.get("content").and_then(|v| v.as_str()) {
                    append_reasoning_text(&tx_event, &mut reasoning_item, text.to_owned()).await;
                }
            }

            match choice.get("finish_reason").and_then(|r| r.as_str()) {
                None => continue,
                Some("stop") if tool_calls.is_empty() => finished = true,
                Some("length") => {
                    let _ = tx_event.send(Err(ApiError::ContextWindowExceeded)).await;
                    return;
                }
                Some("tool_calls") if !tool_calls.is_empty() => {
                    finished = true;
                    for index in tool_call_order.drain(..) {
                        let Some(ToolCallState {
                            id,
                            name: Some(name),
                            arguments,
                        }) = tool_calls.remove(&index)
                        else {
                            let _ = tx_event
                                .send(Err(ApiError::Stream("missing tool call name".into())))
                                .await;
                            return;
                        };
                        if !serde_json::from_str::<serde_json::Value>(&arguments)
                            .is_ok_and(|value| value.is_object())
                        {
                            let _ = tx_event
                                .send(Err(ApiError::Stream("incomplete tool arguments".into())))
                                .await;
                            return;
                        }
                        calls.push(ResponseItem::FunctionCall {
                            id: None,
                            name,
                            arguments,
                            call_id: id.unwrap_or_else(|| format!("tool-call-{index}")),
                        });
                    }
                }
                Some(reason) => {
                    let _ = tx_event
                        .send(Err(ApiError::Stream(format!(
                            "invalid chat termination: {reason}"
                        ))))
                        .await;
                    return;
                }
            }
        }
        if finished {
            if !tool_calls.is_empty() {
                let _ = tx_event
                    .send(Err(ApiError::Stream("unfinished tool calls".into())))
                    .await;
                return;
            }
            break;
        }
    }
    for item in reasoning_item
        .into_iter()
        .chain(calls)
        .chain(assistant_item)
    {
        let _ = tx_event.send(Ok(ResponseEvent::OutputItemDone(item))).await;
    }
    let _ = tx_event
        .send(Ok(ResponseEvent::Completed {
            response_id: String::new(),
            token_usage: None,
        }))
        .await;
}

async fn append_assistant_text(
    tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    assistant_item: &mut Option<ResponseItem>,
    text: String,
) {
    if assistant_item.is_none() {
        let item = ResponseItem::Message {
            id: None,
            role: "assistant".to_owned(),
            content: vec![],
            end_turn: None,
            phase: None,
        };
        *assistant_item = Some(item.clone());
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(item)))
            .await;
    }

    if let Some(ResponseItem::Message { content, .. }) = assistant_item {
        if let Some(ContentItem::OutputText { text: existing }) = content.last_mut() {
            existing.push_str(&text);
        } else {
            content.push(ContentItem::OutputText { text: text.clone() });
        }
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputTextDelta(text.clone())))
            .await;
    }
}

async fn append_reasoning_text(
    tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    reasoning_item: &mut Option<ResponseItem>,
    text: String,
) {
    if reasoning_item.is_none() {
        let item = ResponseItem::Reasoning {
            id: String::new(),
            summary: Vec::new(),
            content: Some(vec![]),
            encrypted_content: None,
        };
        *reasoning_item = Some(item.clone());
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(item)))
            .await;
    }

    if let Some(ResponseItem::Reasoning {
        content: Some(content),
        ..
    }) = reasoning_item
    {
        let content_index = if let Some(last) = content.last_mut() {
            match last {
                ReasoningItemContent::ReasoningText { text: existing }
                | ReasoningItemContent::Text { text: existing } => {
                    existing.push_str(&text);
                    (content.len().saturating_sub(1)) as i64
                }
            }
        } else {
            content.push(ReasoningItemContent::ReasoningText { text: text.clone() });
            0
        };

        let _ = tx_event
            .send(Ok(ResponseEvent::ReasoningContentDelta {
                delta: text.clone(),
                content_index,
            }))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use assert_matches::assert_matches;
    use futures::TryStreamExt;
    use savfox_protocol::models::{ContentItem, ReasoningItemContent, ResponseItem};
    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio_util::io::ReaderStream;

    use super::*;

    fn build_body(events: &[serde_json::Value]) -> String {
        let mut body = String::new();
        for e in events {
            body.push_str(&format!("event: message\ndata: {e}\n\n"));
        }
        body
    }

    /// Regression test: the stream should complete when we see a `[DONE]` sentinel.
    ///
    /// This is important for tests/mocks that don't immediately close the underlying
    /// connection after emitting the sentinel.
    #[tokio::test]
    async fn completes_on_done_sentinel_without_json() {
        let events = collect_events("event: message\ndata: [DONE]\n\n").await;
        assert_matches!(&events[..], [ResponseEvent::Completed { .. }]);
    }

    async fn collect_events(body: &str) -> Vec<ResponseEvent> {
        let reader = ReaderStream::new(std::io::Cursor::new(body.to_owned()))
            .map_err(|err| savfox_http_client::TransportError::Network(err.to_string()));
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        tokio::spawn(process_chat_sse(
            reader,
            tx,
            Duration::from_millis(1000),
            None,
        ));

        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            out.push(ev.expect("stream error"));
        }
        out
    }

    #[tokio::test]
    async fn concatenates_tool_call_arguments_across_deltas() {
        let delta_name = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_a",
                        "index": 0,
                        "function": { "name": "do_a" }
                    }]
                }
            }]
        });

        let delta_args_1 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "{ \"foo\":" }
                    }]
                }
            }]
        });

        let delta_args_2 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "1}" }
                    }]
                }
            }]
        });

        let finish = json!({
            "choices": [{
                "finish_reason": "tool_calls"
            }]
        });

        let body = build_body(&[delta_name, delta_args_1, delta_args_2, finish]);
        let events = collect_events(&body).await;
        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, name, arguments, .. }),
                ResponseEvent::Completed { .. }
            ] if call_id == "call_a" && name == "do_a" && arguments == "{ \"foo\":1}"
        );
    }

    #[tokio::test]
    async fn completes_tool_call_when_provider_keeps_stream_open() {
        use futures::stream;

        let finish = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_a",
                        "index": 0,
                        "function": { "name": "do_a", "arguments": "{}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = build_body(&[finish]);
        let first = stream::once(async move {
            Ok::<_, savfox_http_client::TransportError>(bytes::Bytes::from(body))
        });
        let never_closes =
            stream::pending::<Result<bytes::Bytes, savfox_http_client::TransportError>>();
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);

        tokio::spawn(process_chat_sse(
            Box::pin(first.chain(never_closes)),
            tx,
            Duration::from_secs(30),
            None,
        ));

        let events = tokio::time::timeout(Duration::from_secs(1), async move {
            let mut out = Vec::new();
            while let Some(event) = rx.recv().await {
                out.push(event.expect("stream error"));
            }
            out
        })
        .await
        .expect("tool-call finish_reason should complete without waiting for stream close");

        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, name, arguments, .. }),
                ResponseEvent::Completed { .. }
            ] if call_id == "call_a" && name == "do_a" && arguments == "{}"
        );
    }

    #[tokio::test]
    async fn emits_multiple_tool_calls() {
        let delta_a = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_a",
                        "function": { "name": "do_a", "arguments": "{\"foo\":1}" }
                    }]
                }
            }]
        });

        let delta_b = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_b",
                        "function": { "name": "do_b", "arguments": "{\"bar\":2}" }
                    }]
                }
            }]
        });

        let finish = json!({
            "choices": [{
                "finish_reason": "tool_calls"
            }]
        });

        let body = build_body(&[delta_a, delta_b, finish]);
        let events = collect_events(&body).await;
        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id: call_a, name: name_a, arguments: args_a, .. }),
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id: call_b, name: name_b, arguments: args_b, .. }),
                ResponseEvent::Completed { .. }
            ] if call_a == "call_a" && name_a == "do_a" && args_a == "{\"foo\":1}" && call_b == "call_b" && name_b == "do_b" && args_b == "{\"bar\":2}"
        );
    }

    #[tokio::test]
    async fn emits_tool_calls_for_multiple_choices() {
        let payload = json!({
            "choices": [
                {
                    "delta": {
                        "tool_calls": [{
                            "id": "call_a",
                            "index": 0,
                            "function": { "name": "do_a", "arguments": "{}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                },
                {
                    "delta": {
                        "tool_calls": [{
                            "id": "call_b",
                            "index": 0,
                            "function": { "name": "do_b", "arguments": "{}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }
            ]
        });

        let body = build_body(&[payload]);
        let events = collect_events(&body).await;
        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id: call_a, name: name_a, arguments: args_a, .. }),
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id: call_b, name: name_b, arguments: args_b, .. }),
                ResponseEvent::Completed { .. }
            ] if call_a == "call_a" && name_a == "do_a" && args_a == "{}" && call_b == "call_b" && name_b == "do_b" && args_b == "{}"
        );
    }

    #[tokio::test]
    async fn merges_tool_calls_by_index_when_id_missing_on_subsequent_deltas() {
        let delta_with_id = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_a",
                        "function": { "name": "do_a", "arguments": "{ \"foo\":" }
                    }]
                }
            }]
        });

        let delta_without_id = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "1}" }
                    }]
                }
            }]
        });

        let finish = json!({
            "choices": [{
                "finish_reason": "tool_calls"
            }]
        });

        let body = build_body(&[delta_with_id, delta_without_id, finish]);
        let events = collect_events(&body).await;
        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, name, arguments, .. }),
                ResponseEvent::Completed { .. }
            ] if call_id == "call_a" && name == "do_a" && arguments == "{ \"foo\":1}"
        );
    }

    #[tokio::test]
    async fn preserves_tool_call_name_when_empty_deltas_arrive() {
        let delta_with_name = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_a",
                        "function": { "name": "do_a" }
                    }]
                }
            }]
        });

        let delta_with_empty_name = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "id": "call_a",
                        "function": { "name": "", "arguments": "{}" }
                    }]
                }
            }]
        });

        let finish = json!({
            "choices": [{
                "finish_reason": "tool_calls"
            }]
        });

        let body = build_body(&[delta_with_name, delta_with_empty_name, finish]);
        let events = collect_events(&body).await;
        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { name, arguments, .. }),
                ResponseEvent::Completed { .. }
            ] if name == "do_a" && arguments == "{}"
        );
    }

    #[tokio::test]
    async fn emits_tool_calls_even_when_content_and_reasoning_present() {
        let delta_content_and_tools = json!({
            "choices": [{
                "delta": {
                    "content": [{"text": "hi"}],
                    "reasoning": "because",
                    "tool_calls": [{
                        "id": "call_a",
                        "function": { "name": "do_a", "arguments": "{}" }
                    }]
                }
            }]
        });

        let finish = json!({
            "choices": [{
                "finish_reason": "tool_calls"
            }]
        });

        let body = build_body(&[delta_content_and_tools, finish]);
        let events = collect_events(&body).await;

        assert_matches!(
            &events[..],
            [
                ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. }),
                ResponseEvent::ReasoningContentDelta { .. },
                ResponseEvent::OutputItemAdded(ResponseItem::Message { .. }),
                ResponseEvent::OutputTextDelta(delta),
                ResponseEvent::OutputItemDone(ResponseItem::Reasoning { .. }),
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, name, .. }),
                ResponseEvent::OutputItemDone(ResponseItem::Message { .. }),
                ResponseEvent::Completed { .. }
            ] if delta == "hi" && call_id == "call_a" && name == "do_a"
        );
    }

    #[tokio::test]
    async fn truncation_or_invalid_events_never_publish_a_tool_or_success() {
        let partial = json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"name":"valid","arguments":"{}"}},
            {"index":1,"function":{"name":"partial","arguments":"{"}}
        ]}}]});
        for body in [
            String::new(),
            build_body(&[json!({"choices":[{"delta":{"content":"half"}}]})]),
            "data: {bad\n\ndata: [DONE]\n\n".into(),
            build_body(std::slice::from_ref(&partial)),
            format!(
                "{}data: [DONE]\n\n",
                build_body(std::slice::from_ref(&partial))
            ),
            build_body(&[
                partial.clone(),
                json!({"choices":[{"finish_reason":"stop"}]}),
            ]),
            build_body(&[partial, json!({"choices":[{"finish_reason":"tool_calls"}]})]),
        ] {
            let (tx, mut rx) = mpsc::channel(16);
            process_chat_sse(
                futures::stream::iter([Ok(bytes::Bytes::from(body))]),
                tx,
                Duration::from_secs(1),
                None,
            )
            .await;
            let mut errors = 0;
            while let Some(event) = rx.recv().await {
                assert!(!matches!(
                    event,
                    Ok(ResponseEvent::Completed { .. } | ResponseEvent::OutputItemDone(_))
                ));
                errors += usize::from(event.is_err());
            }
            assert_eq!(errors, 1);
        }
    }

    #[tokio::test]
    async fn stop_completes_once_on_an_open_stream_and_drop_cancels_polling() {
        for cancel in [false, true] {
            let (tx, mut rx) = mpsc::channel(16);
            let body = format!(
                "{}data: [DONE]\n\n",
                build_body(&[json!({"choices":[{"finish_reason":"stop"}]})])
            );
            let stream = futures::stream::iter((!cancel).then_some(Ok(bytes::Bytes::from(body))))
                .chain(futures::stream::pending());
            if cancel {
                rx.close();
            }
            timeout(
                Duration::from_secs(1),
                process_chat_sse(stream, tx, Duration::from_secs(60), None),
            )
            .await
            .unwrap();
            if !cancel {
                assert_matches!(rx.recv().await, Some(Ok(ResponseEvent::Completed { .. })));
            }
            assert!(rx.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn coalesces_chunked_text_and_reasoning_into_single_entries() {
        let delta_one = json!({
            "choices": [{
                "delta": {
                    "reasoning": "because ",
                    "content": "Hello"
                }
            }]
        });
        let delta_two = json!({
            "choices": [{
                "delta": {
                    "reasoning": "it works",
                    "content": " world"
                }
            }]
        });
        let finish = json!({
            "choices": [{
                "finish_reason": "stop"
            }]
        });

        let body = build_body(&[delta_one, delta_two, finish]);
        let events = collect_events(&body).await;

        let mut assistant_done_text: Option<String> = None;
        let mut reasoning_done_text: Option<String> = None;

        for ev in &events {
            match ev {
                ResponseEvent::OutputItemDone(ResponseItem::Message { content, .. }) => {
                    assert_eq!(content.len(), 1);
                    if let Some(ContentItem::OutputText { text }) = content.first() {
                        assistant_done_text = Some(text.clone());
                    }
                }
                ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                    content: Some(content),
                    ..
                }) => {
                    assert_eq!(content.len(), 1);
                    if let Some(ReasoningItemContent::ReasoningText { text }) = content.first() {
                        reasoning_done_text = Some(text.clone());
                    }
                }
                _ => {}
            }
        }

        assert_eq!(assistant_done_text.as_deref(), Some("Hello world"));
        assert_eq!(reasoning_done_text.as_deref(), Some("because it works"));
    }
}
