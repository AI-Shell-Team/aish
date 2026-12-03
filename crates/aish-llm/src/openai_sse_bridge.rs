use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use aish_core::AishError;
use bytes::Bytes;
use reqwest::Response;
use serde_json::{json, Value};

use crate::api::google_generative::map_google_finish_reason;
use crate::llm_stream::LlmStream;
use crate::providers::codex::{extract_stream_failure, parse_sse_text};

fn openai_content_delta(text: &str) -> String {
    let payload = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null,
        }]
    });
    format!("data: {payload}\n\n")
}

fn openai_tool_call_delta(
    index: usize,
    id: Option<&str>,
    name: Option<&str>,
    arguments: Option<&str>,
) -> String {
    openai_tool_call_delta_with_metadata(index, id, name, arguments, None)
}

fn openai_tool_call_delta_with_metadata(
    index: usize,
    id: Option<&str>,
    name: Option<&str>,
    arguments: Option<&str>,
    provider_metadata: Option<&Value>,
) -> String {
    let mut tool_call = json!({"index": index, "type": "function"});
    if let Some(metadata) = provider_metadata {
        tool_call["provider_metadata"] = metadata.clone();
    }
    if let Some(id) = id.filter(|s| !s.is_empty()) {
        tool_call["id"] = json!(id);
    }
    let mut function = serde_json::Map::new();
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        function.insert("name".to_string(), json!(name));
    }
    if let Some(args) = arguments.filter(|s| !s.is_empty()) {
        function.insert("arguments".to_string(), json!(args));
    }
    if !function.is_empty() {
        tool_call["function"] = Value::Object(function);
    }
    let payload = json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [tool_call]},
            "finish_reason": null,
        }]
    });
    format!("data: {payload}\n\n")
}

fn openai_finish_chunk(finish_reason: &str, usage: Option<(u64, u64)>) -> String {
    let mut payload = json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason,
        }]
    });
    if let Some((prompt, completion)) = usage {
        payload["usage"] = json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
        });
    }
    format!("data: {payload}\n\n")
}

fn openai_usage_chunk(usage: (u64, u64)) -> String {
    openai_usage_chunk_detailed(usage.0, usage.1, 0)
}

fn openai_usage_chunk_detailed(prompt: u64, completion: u64, cached: u64) -> String {
    let mut payload = json!({
        "choices": [],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
        }
    });
    if cached > 0 {
        payload["usage"]["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    format!("data: {payload}\n\n")
}

fn openai_reasoning_delta(text: &str) -> String {
    let payload = json!({
        "choices": [{
            "index": 0,
            "delta": {"reasoning_content": text},
            "finish_reason": null,
        }]
    });
    format!("data: {payload}\n\n")
}

const OPENAI_SSE_DONE: &str = "data: [DONE]\n\n";

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_sse_block_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    find_subsequence(buf, b"\r\n\r\n")
        .map(|pos| (pos, 4))
        .or_else(|| find_subsequence(buf, b"\n\n").map(|pos| (pos, 2)))
}

fn decode_sse_block(bytes: &[u8]) -> Result<String, AishError> {
    std::str::from_utf8(bytes)
        .map(|s| s.to_string())
        .map_err(|e| AishError::Llm(format!("Invalid UTF-8 in SSE block: {e}")))
}

struct AnthropicSseTranslator {
    tool_calls: HashMap<usize, (String, String)>,
    stop_reason: Option<String>,
    usage: Option<(u64, u64)>,
    finished: bool,
}

impl AnthropicSseTranslator {
    fn new() -> Self {
        Self {
            tool_calls: HashMap::new(),
            stop_reason: None,
            usage: None,
            finished: false,
        }
    }

    fn finish_reason(&self) -> &'static str {
        match self.stop_reason.as_deref() {
            Some("tool_use") => "tool_calls",
            Some("max_tokens") => "length",
            _ if !self.tool_calls.is_empty() => "tool_calls",
            _ => "stop",
        }
    }

    fn finish_chunks(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        vec![
            openai_finish_chunk(self.finish_reason(), self.usage),
            OPENAI_SSE_DONE.to_string(),
        ]
    }

    fn process_data_line(&mut self, data: &str) -> Result<Vec<String>, AishError> {
        if data == "[DONE]" {
            return Ok(self.finish_chunks());
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return Ok(Vec::new());
        };
        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut out = Vec::new();

        match event_type {
            "content_block_start" => {
                if let Some(block) = event.get("content_block") {
                    if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                        let index =
                            event.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.tool_calls.insert(index, (id.clone(), name.clone()));
                        out.push(openai_tool_call_delta(
                            index,
                            Some(&id),
                            Some(&name),
                            Some(""),
                        ));
                    }
                }
            }
            "content_block_delta" => {
                if let Some(delta) = event.get("delta") {
                    match delta.get("type").and_then(|t| t.as_str()) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(|t| t.as_str()) {
                                if !text.is_empty() {
                                    out.push(openai_content_delta(text));
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            let index =
                                event.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            if let Some(partial) =
                                delta.get("partial_json").and_then(|v| v.as_str())
                            {
                                out.push(openai_tool_call_delta(index, None, None, Some(partial)));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = event.get("delta") {
                    if let Some(reason) = delta.get("stop_reason").and_then(|v| v.as_str()) {
                        self.stop_reason = Some(reason.to_string());
                    }
                }
                if let Some(usage) = event.get("usage") {
                    let (input_tokens, output_tokens) = self.usage.unwrap_or((0, 0));
                    let usage = (
                        usage
                            .get("input_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(input_tokens),
                        usage
                            .get("output_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(output_tokens),
                    );
                    self.usage = Some(usage);
                    out.push(openai_usage_chunk(usage));
                }
            }
            "message_start" => {
                if let Some(message) = event.get("message") {
                    if let Some(usage) = message.get("usage") {
                        self.usage = Some((
                            usage
                                .get("input_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            usage
                                .get("output_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        ));
                        out.push(openai_usage_chunk(self.usage.unwrap()));
                    }
                }
            }
            "message_stop" => {
                out.extend(self.finish_chunks());
            }
            _ => {}
        }

        Ok(out)
    }
}

struct CodexResponsesSseTranslator {
    tool_index: usize,
    usage: Option<(u64, u64)>,
    finished: bool,
}

impl CodexResponsesSseTranslator {
    fn new() -> Self {
        Self {
            tool_index: 0,
            usage: None,
            finished: false,
        }
    }

    fn process_event(
        &mut self,
        event_type: &str,
        payload: &Value,
    ) -> Result<Vec<String>, AishError> {
        let mut out = Vec::new();
        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        out.push(openai_content_delta(delta));
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = payload.get("item") {
                    let item_type = item
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if item_type == "function_call" {
                        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let arguments = item.get("arguments").cloned().unwrap_or(json!({}));
                        let args_str = match &arguments {
                            Value::String(s) => s.clone(),
                            other => {
                                serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string())
                            }
                        };
                        if !name.is_empty() && !call_id.is_empty() {
                            let index = self.tool_index;
                            self.tool_index += 1;
                            out.push(openai_tool_call_delta(
                                index,
                                Some(call_id),
                                Some(name),
                                Some(&args_str),
                            ));
                        }
                    }
                }
            }
            "response.failed" => {
                return Err(AishError::Llm(extract_stream_failure(payload)));
            }
            "response.incomplete" => {
                let reason = payload
                    .get("response")
                    .and_then(|v| v.get("incomplete_details"))
                    .and_then(|v| v.get("reason"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(AishError::Llm(format!("Incomplete response: {reason}")));
            }
            "response.completed" => {
                if let Some(resp) = payload.get("response") {
                    if let Some(usage) = resp.get("usage") {
                        self.usage = Some((
                            usage
                                .get("input_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            usage
                                .get("output_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        ));
                    }
                }
                self.finished = true;
                out.push(openai_finish_chunk("stop", self.usage));
                out.push(OPENAI_SSE_DONE.to_string());
            }
            _ => {}
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<String>, AishError> {
        if self.finished {
            return Ok(Vec::new());
        }
        Err(AishError::Llm(
            "Stream ended before response.completed".to_string(),
        ))
    }
}

fn spawn_sse_translation<F, G>(
    mut resp: Response,
    mut translate_block: F,
    mut on_end: G,
) -> Pin<Box<dyn futures::Stream<Item = Result<Bytes, AishError>> + Send>>
where
    F: FnMut(&str) -> Result<Vec<String>, AishError> + Send + 'static,
    G: FnMut() -> Result<Vec<String>, AishError> + Send + 'static,
{
    let (tx, rx) = futures::channel::mpsc::unbounded();

    tokio::spawn(async move {
        let mut buffer = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    buffer.extend_from_slice(&chunk);
                    while let Some((pos, delim_len)) = find_sse_block_delimiter(&buffer) {
                        let block = match decode_sse_block(&buffer[..pos]) {
                            Ok(block) => block,
                            Err(err) => {
                                let _ = tx.unbounded_send(Err(err));
                                return;
                            }
                        };
                        buffer.drain(..pos + delim_len);
                        if block.trim().is_empty() {
                            continue;
                        }
                        match translate_block(&block) {
                            Ok(lines) => {
                                for line in lines {
                                    if tx.unbounded_send(Ok(Bytes::from(line))).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = tx.unbounded_send(Err(err));
                                return;
                            }
                        }
                    }
                }
                Ok(None) => {
                    if !buffer.is_empty() {
                        match decode_sse_block(&buffer) {
                            Ok(block) if !block.trim().is_empty() => {
                                match translate_block(&block) {
                                    Ok(lines) => {
                                        for line in lines {
                                            if tx.unbounded_send(Ok(Bytes::from(line))).is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let _ = tx.unbounded_send(Err(err));
                                        return;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let _ = tx.unbounded_send(Err(err));
                                return;
                            }
                        }
                    }
                    match on_end() {
                        Ok(lines) => {
                            for line in lines {
                                let _ = tx.unbounded_send(Ok(Bytes::from(line)));
                            }
                        }
                        Err(err) => {
                            let _ = tx.unbounded_send(Err(err));
                        }
                    }
                    break;
                }
                Err(err) => {
                    let _ = tx.unbounded_send(Err(AishError::Llm(err.to_string())));
                    return;
                }
            }
        }
    });

    Box::pin(rx)
}

struct GoogleSseTranslator {
    response_id: String,
    next_call_index: usize,
    finish_reason: Option<String>,
    finished: bool,
}

impl GoogleSseTranslator {
    fn new() -> Self {
        Self {
            response_id: uuid::Uuid::new_v4().to_string(),
            next_call_index: 0,
            finish_reason: None,
            finished: false,
        }
    }

    fn finish(&mut self) -> Result<Vec<String>, AishError> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        // A clean EOF without a terminal finishReason is a truncated stream.
        // Emit nothing so the session reports an incomplete response instead of
        // accepting a partial answer or dispatching accumulated tool calls.
        let Some(reason) = self.finish_reason.as_deref() else {
            return Ok(Vec::new());
        };
        let reason = if reason == "stop" && self.next_call_index > 0 {
            "tool_calls"
        } else {
            reason
        };
        Ok(vec![
            openai_finish_chunk(reason, None),
            OPENAI_SSE_DONE.to_string(),
        ])
    }

    fn process_data_line(&mut self, data: &str) -> Result<Vec<String>, AishError> {
        if data == "[DONE]" {
            return self.finish();
        }
        let Ok(json) = serde_json::from_str::<Value>(data) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();

        if let Some(usage) = json.get("usageMetadata") {
            let prompt = usage
                .get("promptTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let completion = usage
                .get("candidatesTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                + usage
                    .get("thoughtsTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
            let cached = usage
                .get("cachedContentTokenCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if prompt > 0 || completion > 0 {
                out.push(openai_usage_chunk_detailed(prompt, completion, cached));
            }
        }

        let parts = json
            .get("candidates")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array());
        if let Some(parts) = parts {
            for part in parts {
                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                    if !text.is_empty() {
                        if part
                            .get("thought")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            out.push(openai_reasoning_delta(text));
                        } else {
                            out.push(openai_content_delta(text));
                        }
                    }
                }
                if let Some(call) = part.get("functionCall") {
                    if let Some(name) = call.get("name").and_then(|n| n.as_str()) {
                        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                        let arguments =
                            serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                        let provided = call.get("id").and_then(|id| id.as_str()).unwrap_or("");
                        let id = if provided.is_empty() {
                            format!("google-{}-{}", self.response_id, self.next_call_index)
                        } else {
                            provided.to_string()
                        };
                        let provider_metadata = part
                            .get("thoughtSignature")
                            .and_then(|signature| signature.as_str())
                            .map(
                                |signature| json!({ "google": { "thoughtSignature": signature } }),
                            );
                        out.push(openai_tool_call_delta_with_metadata(
                            self.next_call_index,
                            Some(&id),
                            Some(name),
                            Some(&arguments),
                            provider_metadata.as_ref(),
                        ));
                        self.next_call_index += 1;
                    }
                }
            }
        }

        if let Some(reason) = json
            .get("candidates")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
            .and_then(|c| c.get("finishReason"))
            .and_then(|r| r.as_str())
        {
            self.finish_reason = Some(map_google_finish_reason(reason).to_string());
        }
        if let Some(block) = json
            .get("promptFeedback")
            .and_then(|p| p.get("blockReason"))
            .and_then(|b| b.as_str())
        {
            if !block.is_empty() {
                self.finish_reason = Some("content_filter".to_string());
            }
        }

        Ok(out)
    }
}

pub fn translate_google_sse_stream(resp: Response) -> LlmStream {
    let translator = Arc::new(Mutex::new(GoogleSseTranslator::new()));
    let translator_block = Arc::clone(&translator);
    let translator_end = Arc::clone(&translator);
    let stream = spawn_sse_translation(
        resp,
        move |block| {
            let mut translator = translator_block
                .lock()
                .map_err(|e| AishError::Llm(format!("SSE translator lock poisoned: {e}")))?;
            let mut out = Vec::new();
            for line in block.lines() {
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                out.extend(translator.process_data_line(data.trim_start())?);
            }
            Ok(out)
        },
        move || {
            let mut translator = translator_end
                .lock()
                .map_err(|e| AishError::Llm(format!("SSE translator lock poisoned: {e}")))?;
            translator.finish()
        },
    );
    LlmStream::from_translated(stream)
}

pub fn translate_anthropic_sse_stream(resp: Response) -> LlmStream {
    let translator = Arc::new(Mutex::new(AnthropicSseTranslator::new()));
    let translator_block = Arc::clone(&translator);
    let stream = spawn_sse_translation(
        resp,
        move |block| {
            let mut translator = translator_block
                .lock()
                .map_err(|e| AishError::Llm(format!("SSE translator lock poisoned: {e}")))?;
            let mut out = Vec::new();
            for line in block.lines() {
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                out.extend(translator.process_data_line(data.trim_start())?);
            }
            Ok(out)
        },
        || Ok(Vec::new()),
    );
    LlmStream::from_translated(stream)
}

pub fn translate_codex_responses_sse_stream(resp: Response) -> LlmStream {
    let translator = Arc::new(Mutex::new(CodexResponsesSseTranslator::new()));
    let translator_block = Arc::clone(&translator);
    let translator_end = Arc::clone(&translator);
    let stream = spawn_sse_translation(
        resp,
        move |block| {
            let mut translator = translator_block
                .lock()
                .map_err(|e| AishError::Llm(format!("SSE translator lock poisoned: {e}")))?;
            let events = parse_sse_text(block);
            let mut out = Vec::new();
            for (event_type, payload) in events {
                out.extend(translator.process_event(&event_type, &payload)?);
            }
            Ok(out)
        },
        move || {
            let mut translator = translator_end
                .lock()
                .map_err(|e| AishError::Llm(format!("SSE translator lock poisoned: {e}")))?;
            translator.finish()
        },
    );
    LlmStream::from_translated(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming::{SseEvent, StreamParser};

    #[test]
    fn anthropic_text_delta_translates_to_openai_sse() {
        let mut translator = AnthropicSseTranslator::new();
        let out = translator
            .process_data_line(
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi"}}"#,
            )
            .unwrap();
        assert_eq!(out.len(), 1);
        let (events, _) = StreamParser::parse_sse_chunk(out[0].trim());
        assert!(matches!(events.first(), Some(SseEvent::ContentDelta(text)) if text == "Hi"));
    }

    #[test]
    fn anthropic_max_tokens_translates_to_incomplete_finish_reason() {
        let mut translator = AnthropicSseTranslator::new();
        translator
            .process_data_line(r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#)
            .unwrap();

        let chunks = translator
            .process_data_line(r#"{"type":"message_stop"}"#)
            .unwrap();
        let mut finish_reason = None;
        let mut saw_done = false;
        for chunk in chunks {
            for line in chunk.lines() {
                for event in StreamParser::parse_sse_chunk(line).0 {
                    match event {
                        SseEvent::Finish(reason) => finish_reason = Some(reason),
                        SseEvent::Done => saw_done = true,
                        _ => {}
                    }
                }
            }
        }

        assert_eq!(finish_reason.as_deref(), Some("length"));
        assert!(saw_done);
    }

    #[test]
    fn anthropic_does_not_signal_completion_before_message_stop() {
        let mut translator = AnthropicSseTranslator::new();
        let chunks = translator
            .process_data_line(
                r#"{"type":"message_start","message":{"usage":{"input_tokens":11}}}"#,
            )
            .unwrap();
        assert_eq!(chunks.len(), 1);
        let chunks = translator
            .process_data_line(
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}"#,
            )
            .unwrap();
        assert_eq!(chunks.len(), 1);
        let chunks = translator
            .process_data_line(
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
            )
            .unwrap();
        let mut finish_reason = None;
        let mut saw_done = false;
        let mut usage = None;
        for chunk in chunks {
            for line in chunk.lines() {
                let (events, parsed_usage) = StreamParser::parse_sse_chunk(line);
                if parsed_usage.is_some() {
                    usage = parsed_usage;
                }
                for event in events {
                    match event {
                        SseEvent::Finish(reason) => finish_reason = Some(reason),
                        SseEvent::Done => saw_done = true,
                        _ => {}
                    }
                }
            }
        }
        assert!(finish_reason.is_none());
        assert!(!saw_done);
        let usage = usage.unwrap();
        assert_eq!(usage.prompt_tokens, 11);
        assert_eq!(usage.completion_tokens, 5);

        let chunks = translator
            .process_data_line(r#"{"type":"message_stop"}"#)
            .unwrap();
        let events: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| {
                chunk
                    .lines()
                    .flat_map(|line| StreamParser::parse_sse_chunk(line).0)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, SseEvent::Finish(reason) if reason == "stop")));
        assert!(events.iter().any(|event| matches!(event, SseEvent::Done)));
    }

    #[test]
    fn codex_text_delta_translates_to_openai_sse() {
        let mut translator = CodexResponsesSseTranslator::new();
        let out = translator
            .process_event("response.output_text.delta", &json!({"delta": "Hello"}))
            .unwrap();
        assert_eq!(out.len(), 1);
        let (events, _) = StreamParser::parse_sse_chunk(out[0].trim());
        assert!(matches!(events.first(), Some(SseEvent::ContentDelta(text)) if text == "Hello"));
    }

    #[test]
    fn sse_block_delimiter_handles_lf_and_crlf() {
        assert_eq!(
            find_sse_block_delimiter(b"event: x\r\n\r\nrest"),
            Some((8, 4))
        );
        assert_eq!(find_sse_block_delimiter(b"event: x\n\nrest"), Some((8, 2)));
    }

    #[test]
    fn decode_sse_block_rejects_invalid_utf8() {
        assert!(decode_sse_block(&[0xff, 0xfe]).is_err());
    }
    #[test]
    fn google_text_and_tool_call_translate_to_openai_sse() {
        let mut translator = GoogleSseTranslator::new();
        let out = translator
            .process_data_line(r#"{"candidates":[{"content":{"parts":[{"text":"Hi"}]}}]}"#)
            .unwrap();
        let (events, _) = StreamParser::parse_sse_chunk(out[0].trim());
        assert!(matches!(events.first(), Some(SseEvent::ContentDelta(text)) if text == "Hi"));

        let out = translator
            .process_data_line(
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"bash","args":{"command":"ls"}}}]}}]}"#,
            )
            .unwrap();
        let mut saw_call = false;
        for chunk in out {
            for line in chunk.lines() {
                for event in StreamParser::parse_sse_chunk(line).0 {
                    if let SseEvent::ToolCallDelta {
                        id,
                        name,
                        arguments,
                        ..
                    } = event
                    {
                        assert!(id.unwrap().starts_with("google-"));
                        assert_eq!(name.as_deref(), Some("bash"));
                        assert_eq!(arguments.as_deref(), Some(r#"{"command":"ls"}"#));
                        saw_call = true;
                    }
                }
            }
        }
        assert!(saw_call);
    }

    #[test]
    fn google_max_tokens_maps_to_length_and_finishes() {
        let mut translator = GoogleSseTranslator::new();
        translator
            .process_data_line(r#"{"candidates":[{"finishReason":"MAX_TOKENS"}]}"#)
            .unwrap();
        let chunks = translator.finish().unwrap();
        let mut finish_reason = None;
        let mut saw_done = false;
        for chunk in chunks {
            for line in chunk.lines() {
                for event in StreamParser::parse_sse_chunk(line).0 {
                    match event {
                        SseEvent::Finish(reason) => finish_reason = Some(reason),
                        SseEvent::Done => saw_done = true,
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(finish_reason.as_deref(), Some("length"));
        assert!(saw_done);
    }

    #[test]
    fn google_duplicate_call_ids_are_preserved() {
        let mut translator = GoogleSseTranslator::new();
        let first = translator
            .process_data_line(
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"same","name":"a","args":{}}}]}}]}"#,
            )
            .unwrap();
        let second = translator
            .process_data_line(
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"same","name":"b","args":{}}}]}}]}"#,
            )
            .unwrap();
        let mut ids = Vec::new();
        for chunk in first.into_iter().chain(second) {
            for line in chunk.lines() {
                for event in StreamParser::parse_sse_chunk(line).0 {
                    if let SseEvent::ToolCallDelta { id, .. } = event {
                        ids.push(id.unwrap());
                    }
                }
            }
        }
        assert_eq!(ids[0], "same");
        assert_eq!(ids[1], "same");
    }
    #[test]
    fn google_eof_without_finish_reason_is_incomplete() {
        let mut translator = GoogleSseTranslator::new();
        translator
            .process_data_line(r#"{"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}"#)
            .unwrap();
        assert!(
            translator.finish().unwrap().is_empty(),
            "EOF without finishReason must not emit Done"
        );
    }
    #[test]
    fn google_sse_preserves_thought_signature() {
        let mut translator = GoogleSseTranslator::new();
        let out = translator
            .process_data_line(
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"bash","args":{"command":"ls"}},"thoughtSignature":"opaque-signature"}]}}]}"#,
            )
            .unwrap();
        let mut found = false;
        for chunk in out {
            for line in chunk.lines() {
                for event in StreamParser::parse_sse_chunk(line).0 {
                    if let SseEvent::ToolCallDelta {
                        provider_metadata, ..
                    } = event
                    {
                        assert_eq!(
                            provider_metadata.unwrap()["google"]["thoughtSignature"],
                            "opaque-signature"
                        );
                        found = true;
                    }
                }
            }
        }
        assert!(found);
    }
}
