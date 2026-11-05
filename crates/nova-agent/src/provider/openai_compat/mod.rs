pub mod conv;

use crate::config::ProviderConfig;
use crate::message::Message;
use crate::provider::openai_compat::conv::{build_request, map_finish_reason, map_usage};
use crate::provider::sse::{RawSseEvent, SseParser};
use crate::provider::types::ProviderRequestContext;
use crate::provider::types::{StopReason, ToolDefinition, Usage};
use crate::provider::{LlmClient, ModelConfig, ProviderStreamEvent, StreamReceiver};
use anyhow::{anyhow, Result};
use async_openai::types::chat::CreateChatCompletionStreamResponse;
use async_trait::async_trait;
use log::trace;
use reqwest::{header, Client};
use std::collections::{HashMap, VecDeque};

const HEADER_SESSION_ID: &str = "x-session-id";
const HEADER_AGENT_ID: &str = "x-agent-id";
const HEADER_MESSAGE_ID: &str = "x-message-id";

/// Client for interacting with OpenAI-compatible APIs using async-openai SDK.
pub struct OpenAiCompatClient {
    endpoint: OpenAiCompatEndpoint,
    http: Client,
}

enum OpenAiCompatEndpoint {
    Fixed {
        api_key: String,
        base_url: String,
    },
    Registry {
        providers: HashMap<String, ProviderConfig>,
        default_provider: String,
    },
}

impl OpenAiCompatClient {
    /// Constructs a new `OpenAiCompatClient` with the provided API key and base URL.
    pub fn new(api_key: String, base_url: String) -> Self {
        Self::with_http_client(api_key, base_url, Client::new())
    }

    pub fn with_http_client(api_key: String, base_url: String, http: Client) -> Self {
        Self {
            endpoint: OpenAiCompatEndpoint::Fixed { api_key, base_url },
            http,
        }
    }

    pub fn from_registry(providers: HashMap<String, ProviderConfig>, default_provider: String) -> Self {
        Self::from_registry_with_http_client(providers, default_provider, Client::new())
    }

    pub fn from_registry_with_http_client(
        providers: HashMap<String, ProviderConfig>,
        default_provider: String,
        http: Client,
    ) -> Self {
        Self {
            endpoint: OpenAiCompatEndpoint::Registry {
                providers,
                default_provider,
            },
            http,
        }
    }

    fn enrich_request_body_for_diagnostics(
        request: &serde_json::Value,
        extra_body: Option<&serde_json::Value>,
    ) -> serde_json::Value {
        let mut request_body = request.clone();
        if let (Some(obj), Some(extra_body)) = (request_body.as_object_mut(), extra_body) {
            obj.insert("extra_body".to_string(), extra_body.clone());
        }
        request_body
    }

    fn resolve_endpoint(&self, config: &ModelConfig) -> Result<(String, String)> {
        match &self.endpoint {
            OpenAiCompatEndpoint::Fixed { api_key, base_url } => Ok((api_key.clone(), base_url.clone())),
            OpenAiCompatEndpoint::Registry {
                providers,
                default_provider,
            } => {
                let provider_id = config.provider.as_deref().unwrap_or(default_provider.as_str());
                let provider = providers
                    .get(provider_id)
                    .ok_or_else(|| anyhow!("Unknown provider '{}' for model '{}'", provider_id, config.model))?;
                Ok((provider.api_key.clone(), provider.base_url.clone()))
            }
        }
    }

    /// 根据 `ProviderRequestContext` 构建需要注入的额外 Header。
    /// 仅当字段 trim 后非空时才注入，不注入空串或仅空白值。
    fn build_request_headers(request_context: &ProviderRequestContext) -> Vec<(String, String)> {
        let mut headers = Vec::new();

        if let Some(ref session_id) = request_context.session_id {
            let trimmed = session_id.trim();
            if !trimmed.is_empty() {
                headers.push((HEADER_SESSION_ID.to_string(), trimmed.to_string()));
            }
        }

        let trimmed_agent = request_context.agent_id.trim();
        if !trimmed_agent.is_empty() {
            headers.push((HEADER_AGENT_ID.to_string(), trimmed_agent.to_string()));
        }

        let trimmed_message = request_context.message_id.trim();
        if !trimmed_message.is_empty() {
            headers.push((HEADER_MESSAGE_ID.to_string(), trimmed_message.to_string()));
        }

        headers
    }
}

#[async_trait]
impl LlmClient for OpenAiCompatClient {
    async fn stream(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        config: &ModelConfig,
        request_context: &ProviderRequestContext,
    ) -> Result<Box<dyn StreamReceiver>> {
        let request = build_request(messages, tools, config);
        let (api_key, base_url) = self.resolve_endpoint(config)?;
        let base = base_url.trim_end_matches('/').to_string();

        trace!(
            "[OUTBOUND] LLM HTTP request via reqwest: provider={:?}, model={}, msg_count={}",
            config.provider,
            config.model,
            messages.len()
        );

        // 序列化请求体并注入 openai-compatible 扩展参数用于日志/诊断
        let request_body = Self::enrich_request_body_for_diagnostics(
            &serde_json::to_value(&request).unwrap_or(serde_json::Value::Null),
            config.extra_body.as_ref(),
        );

        // 构建请求 Header 并注入 x-session-id / x-agent-id / x-message-id
        let extra_headers = Self::build_request_headers(request_context);
        let session_injected = extra_headers.iter().any(|(k, _)| k == HEADER_SESSION_ID);
        let agent_injected = extra_headers.iter().any(|(k, _)| k == HEADER_AGENT_ID);
        let message_id_value = extra_headers
            .iter()
            .find(|(k, _)| k == HEADER_MESSAGE_ID)
            .map(|(_, v)| v.as_str())
            .unwrap_or("-");
        trace!(
            "[OUTBOUND] LLM request headers: session_id={}, agent_id={}, message_id={}",
            session_injected,
            agent_injected,
            message_id_value
        );

        let url = format!("{}/chat/completions", base);
        let mut request_builder = self
            .http
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .bearer_auth(api_key)
            .json(&request_body);

        // 逐条注入额外 Header
        for (key, value) in extra_headers {
            request_builder = request_builder.header(key, value);
        }

        let response = request_builder
            .send()
            .await
            .map_err(|e| anyhow!("Failed to create chat stream: {}", e))?
            .error_for_status()
            .map_err(|e| anyhow!("OpenAI-compatible response error status: {}", e))?;

        Ok(Box::new(OpenAiCompatStreamReceiver::new(response, request_body)))
    }
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    #[allow(dead_code)]
    id: String,
    #[allow(dead_code)]
    name: String,
    arguments_buffer: String,
}

pub struct OpenAiCompatStreamReceiver {
    response: reqwest::Response,
    parser: SseParser,
    /// 按 index 存储正在组装的 tool calls
    pending_tool_calls: Vec<Option<PendingToolCall>>,
    pending_stop_reason: Option<StopReason>,
    /// 缓存待发射的事件（单个 chunk 可能产生多个 ProviderStreamEvent）
    event_queue: VecDeque<ProviderStreamEvent>,
    request_body: serde_json::Value,
    response_chunks: Vec<serde_json::Value>,
}

impl OpenAiCompatStreamReceiver {
    fn new(response: reqwest::Response, request_body: serde_json::Value) -> Self {
        Self {
            response,
            parser: SseParser::new(),
            pending_tool_calls: Vec::new(),
            pending_stop_reason: None,
            event_queue: VecDeque::new(),
            request_body,
            response_chunks: Vec::new(),
        }
    }
}

#[async_trait]
impl StreamReceiver for OpenAiCompatStreamReceiver {
    async fn next_event(&mut self) -> Result<Option<ProviderStreamEvent>> {
        loop {
            // 1. 先消费缓冲队列
            if let Some(event) = self.event_queue.pop_front() {
                trace!(
                    "[INBOUND] Stream: event from buffer, event_type={}",
                    std::any::type_name_of_val(&event)
                );
                return Ok(Some(event));
            }

            // 2. 尝试先从 parser 消费一个 SSE 帧
            if let Some(raw_event) = self.parser.next_raw()? {
                match raw_event {
                    RawSseEvent::Done => {
                        trace!("[INBOUND] Stream: [DONE] received from LLM");
                        self.flush_pending_tool_calls();
                        if let Some(event) = self.event_queue.pop_front() {
                            return Ok(Some(event));
                        }
                        return Ok(None);
                    }
                    RawSseEvent::Data(json_str) => {
                        // 原始 wire JSON 先留一份：强类型 round-trip 会丢掉
                        // `async-openai` 未定义的字段（`delta.reasoning` 就是
                        // 这么丢的），trace 里存 round-trip 结果等于把证据擦掉。
                        let raw: serde_json::Value = serde_json::from_str(&json_str)
                            .map_err(|e| anyhow!("Failed to parse openai-compatible SSE JSON: {}", e))?;
                        let response: CreateChatCompletionStreamResponse = serde_json::from_value(raw.clone())
                            .map_err(|e| anyhow!("Failed to parse openai-compatible SSE JSON: {}", e))?;
                        self.process_response(response, &raw);
                        self.response_chunks.push(raw);
                        continue;
                    }
                }
            }

            // 3. 拉取新的字节块喂给 parser
            match self.response.chunk().await {
                Ok(Some(chunk)) => self.parser.feed(&chunk),
                Ok(None) => {
                    trace!("[INBOUND] Stream: upstream closed");
                    self.flush_pending_tool_calls();
                    if let Some(event) = self.event_queue.pop_front() {
                        return Ok(Some(event));
                    }
                    return Ok(None);
                }
                Err(e) => return Err(anyhow!("OpenAI stream error: {}", e)),
            }
        }
    }

    fn response_body(&self) -> Option<serde_json::Value> {
        Some(serde_json::Value::Array(self.response_chunks.clone()))
    }

    fn request_body(&self) -> Option<serde_json::Value> {
        Some(self.request_body.clone())
    }
}

impl OpenAiCompatStreamReceiver {
    fn process_response(&mut self, response: CreateChatCompletionStreamResponse, raw: &serde_json::Value) {
        // --- Usage 处理 ---
        if let Some(usage) = response.usage {
            self.event_queue.push_back(ProviderStreamEvent::MessageComplete {
                usage: map_usage(&usage),
                stop_reason: self.pending_stop_reason.take(),
            });
            return;
        }

        let Some(choice) = response.choices.first() else { return };

        // --- finish_reason 处理 ---
        if let Some(reason) = &choice.finish_reason {
            self.pending_stop_reason = Some(map_finish_reason(reason));
        }

        let delta = &choice.delta;

        // --- Reasoning / thinking 增量 ---
        // 必须从原始 JSON 取：见 extract_reasoning_delta 的说明。顺序置于 content
        // 之前，与 Anthropic 侧 thinking 先于 text 的既有顺序一致。
        if let Some(reasoning) = extract_reasoning_delta(raw) {
            self.event_queue
                .push_back(ProviderStreamEvent::ThinkingDelta(reasoning));
        }

        // --- Text content ---
        if let Some(content) = &delta.content {
            if !content.is_empty() {
                self.event_queue
                    .push_back(ProviderStreamEvent::TextDelta(content.clone()));
            }
        }

        // --- Tool calls 增量组装 ---
        if let Some(tool_calls) = &delta.tool_calls {
            for tc in tool_calls {
                let idx = tc.index as usize;
                while self.pending_tool_calls.len() <= idx {
                    self.pending_tool_calls.push(None);
                }

                if let Some(id) = &tc.id {
                    let name = tc
                        .function
                        .as_ref()
                        .and_then(|f| f.name.as_ref())
                        .cloned()
                        .unwrap_or_default();
                    self.pending_tool_calls[idx] = Some(PendingToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments_buffer: String::new(),
                    });
                    self.event_queue
                        .push_back(ProviderStreamEvent::ToolUseStart { id: id.clone(), name });
                }

                // 追加 arguments 增量
                if let Some(func) = &tc.function {
                    if let Some(args) = &func.arguments {
                        if !args.is_empty() {
                            if let Some(Some(pending)) = self.pending_tool_calls.get_mut(idx) {
                                pending.arguments_buffer.push_str(args);
                            }
                            self.event_queue
                                .push_back(ProviderStreamEvent::ToolUseInputDelta(args.clone()));
                        }
                    }
                }
            }
        }
    }

    /// 在流结束时（[DONE] 或 finish_reason=tool_calls），关闭所有未完成的 tool calls
    fn flush_pending_tool_calls(&mut self) {
        let count = self.pending_tool_calls.iter().filter(|p| p.is_some()).count();
        for _ in 0..count {
            self.event_queue.push_back(ProviderStreamEvent::ToolUseEnd);
        }
        self.pending_tool_calls.clear();

        // 如果还有未发射的 MessageComplete
        if let Some(reason) = self.pending_stop_reason.take() {
            self.event_queue.push_back(ProviderStreamEvent::MessageComplete {
                usage: Usage::default(),
                stop_reason: Some(reason),
            });
        }
    }
}

/// 从**原始** SSE chunk 中提取 reasoning 增量。
///
/// 为什么不走强类型：`async-openai` 0.36.1 的
/// `ChatCompletionStreamResponseDelta` 只有 `content` / `tool_calls` /
/// `role` / `refusal`，没有任何 reasoning 字段，serde 会把未知字段静默丢弃。
///
/// 两个 key 都认：
/// - `reasoning_content` —— DeepSeek 起头、目前较通行的事实标准；
/// - `reasoning` —— vllm `--reasoning-parser` 实际吐的裸字段名。
///
/// 2026-11-04 线上事故即由后者引起：vllm（`--reasoning-parser gemma4` + 不闭合
/// 定界符的去审查权重）把**全部正文**放进 `delta.reasoning`，`delta.content`
/// 全程为空，于是整轮回复变空并被宿主静默丢弃，用户一个字都收不到。
/// 详见 zero 仓库 `docs/rfc/2026-11-05-reasoning-delta-silent-drop/`。
fn extract_reasoning_delta(chunk: &serde_json::Value) -> Option<String> {
    let delta = chunk.get("choices")?.get(0)?.get("delta")?;
    ["reasoning", "reasoning_content"]
        .into_iter()
        .filter_map(|key| delta.get(key).and_then(|value| value.as_str()))
        .find(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_context(session: Option<&str>, agent: &str) -> ProviderRequestContext {
        make_context_with_msg(session, agent, "")
    }

    fn make_context_with_msg(session: Option<&str>, agent: &str, message_id: &str) -> ProviderRequestContext {
        ProviderRequestContext {
            session_id: session.map(|s| s.to_string()),
            agent_id: agent.to_string(),
            message_id: message_id.to_string(),
        }
    }

    // ===================== Header 构建单元测试 =====================

    #[test]
    fn test_build_request_headers_both_fields() {
        let ctx = make_context(Some("sess-123"), "agent-456");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);

        assert_eq!(headers.len(), 2);
        assert!(headers.iter().any(|(k, v)| k == HEADER_SESSION_ID && v == "sess-123"));
        assert!(headers.iter().any(|(k, v)| k == HEADER_AGENT_ID && v == "agent-456"));
    }

    #[test]
    fn test_build_request_headers_empty_values_filtered() {
        let ctx = make_context(Some(""), "");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);
        assert!(headers.is_empty());

        let ctx = make_context(Some("  "), "\t\n");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);
        assert!(headers.is_empty());

        let ctx = make_context(None, "");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);
        assert!(headers.is_empty());
    }

    #[test]
    fn test_build_request_headers_partial_values() {
        let ctx = make_context(Some("sess-123"), "");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);
        assert_eq!(headers.len(), 1);
        assert!(headers.iter().any(|(k, _)| k == HEADER_SESSION_ID));
        assert!(!headers.iter().any(|(k, _)| k == HEADER_AGENT_ID));

        let ctx = make_context(None, "agent-456");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);
        assert_eq!(headers.len(), 1);
        assert!(headers.iter().any(|(k, _)| k == HEADER_AGENT_ID));
        assert!(!headers.iter().any(|(k, _)| k == HEADER_SESSION_ID));
    }

    #[test]
    fn test_build_request_headers_trim_applied() {
        let ctx = make_context(Some("  sess-123  "), "  agent-456  ");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);

        assert_eq!(headers.len(), 2);
        assert!(headers.iter().any(|(k, v)| k == HEADER_SESSION_ID && v == "sess-123"));
        assert!(headers.iter().any(|(k, v)| k == HEADER_AGENT_ID && v == "agent-456"));
    }

    #[test]
    fn test_build_request_headers_includes_message_id() {
        let ctx = make_context_with_msg(Some("sess-1"), "agent-1", "  msg-abc  ");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);

        assert_eq!(headers.len(), 3);
        assert!(headers.iter().any(|(k, v)| k == HEADER_MESSAGE_ID && v == "msg-abc"));
    }

    #[test]
    fn test_build_request_headers_blank_message_id_filtered() {
        let ctx = make_context_with_msg(Some("sess-1"), "agent-1", "   ");
        let headers = OpenAiCompatClient::build_request_headers(&ctx);

        assert_eq!(headers.len(), 2);
        assert!(!headers.iter().any(|(k, _)| k == HEADER_MESSAGE_ID));
    }

    #[test]
    fn test_enrich_request_body_injects_extra_body() {
        let extra_body = serde_json::json!({
            "newking": true,
            "chat_template_kwargs": {
                "enable_thinking": true,
                "preserve_thinking": true
            }
        });
        let body = OpenAiCompatClient::enrich_request_body_for_diagnostics(
            &serde_json::json!({
                "model": "test-model"
            }),
            Some(&extra_body),
        );

        assert_eq!(body["extra_body"]["newking"], serde_json::json!(true));
        assert_eq!(
            body["extra_body"]["chat_template_kwargs"]["enable_thinking"],
            serde_json::json!(true)
        );
        assert_eq!(
            body["extra_body"]["chat_template_kwargs"]["preserve_thinking"],
            serde_json::json!(true)
        );
    }

    // ============ delta.reasoning 流式增量提取（2026-11-05） ============
    //
    // 背景：vllm 配 `--reasoning-parser gemma4` 时会把正文放进
    // `choices[].delta.reasoning`（裸 `reasoning`，非规范的 `reasoning_content`），
    // `delta.content` 全程为空。`async-openai` 0.36.1 的
    // ChatCompletionStreamResponseDelta 没有这两个字段，serde 静默丢弃，
    // 于是整轮回复变空、用户收不到任何东西。详见
    // zero: docs/rfc/2026-11-05-reasoning-delta-silent-drop/

    #[test]
    fn reasoning_delta_is_extracted() {
        let chunk = serde_json::json!({
            "choices": [{ "index": 0, "delta": { "reasoning": "图中" } }]
        });
        assert_eq!(extract_reasoning_delta(&chunk).as_deref(), Some("图中"));
    }

    #[test]
    fn reasoning_content_delta_is_extracted() {
        let chunk = serde_json::json!({
            "choices": [{ "index": 0, "delta": { "reasoning_content": "图中" } }]
        });
        assert_eq!(extract_reasoning_delta(&chunk).as_deref(), Some("图中"));
    }

    #[test]
    fn empty_reasoning_is_ignored() {
        for delta in [
            serde_json::json!({ "reasoning": "" }),
            serde_json::json!({ "reasoning": serde_json::Value::Null }),
            serde_json::json!({ "reasoning_content": "" }),
            serde_json::json!({ "content": "abc" }),
        ] {
            let chunk = serde_json::json!({ "choices": [{ "index": 0, "delta": delta }] });
            assert_eq!(extract_reasoning_delta(&chunk), None, "delta={chunk}");
        }
    }

    #[test]
    fn missing_delta_is_ignored() {
        for chunk in [
            serde_json::json!({ "choices": [] }),
            serde_json::json!({}),
            serde_json::json!({ "choices": [{ "index": 0 }] }),
        ] {
            assert_eq!(extract_reasoning_delta(&chunk), None, "chunk={chunk}");
        }
    }

    /// 2026-11-04 21:50:55 微信「这个笔画怎么读？」实际抓到的 SSE 序列：正文 23 个
    /// token 全在 `delta.reasoning`，`content` 只有第一帧的空串。拼接后必须拿回
    /// 完整答案，而不是空。
    #[test]
    fn gemma4_reasoning_only_stream_yields_full_text() {
        let frames = [
            serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"图中"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"红圈圈出的笔"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"画是“了”"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"字的撇"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"笔，"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"读音为 **le"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"**。"},"finish_reason":"stop"}]}),
        ];

        let joined: String = frames
            .iter()
            .filter_map(extract_reasoning_delta)
            .collect::<Vec<_>>()
            .join("");

        assert_eq!(joined, "图中红圈圈出的笔画是“了”字的撇笔，读音为 **le**。");
    }
}
