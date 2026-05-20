use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::StreamExt;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error};

use crate::{
    openai_chatgpt_auth::{OpenAIChatGptAuth, OpenAIChatGptAuthOptions, CHATGPT_CODEX_BASE_URL},
    streaming::{make_final_chunk, make_text_chunk},
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, LLMProvider, Message,
    MessageRole, Tool, ToolCall, Usage,
};

const OPENAI_API_BASE_URL: &str = "https://api.openai.com/v1";
const CHATGPT_ORIGINATOR: &str = "codex_cli_rs";

#[derive(Clone)]
enum OpenAIAuth {
    ApiKey(String),
    ChatGpt(OpenAIChatGptAuth),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenAIWireApi {
    ChatCompletions,
    Responses,
}

struct OpenAIAuthHeaders {
    bearer_token: String,
    chatgpt_account_id: Option<String>,
}

#[derive(Clone)]
pub struct OpenAIProvider {
    client: Client,
    auth: OpenAIAuth,
    wire_api: OpenAIWireApi,
    model: String,
    base_url: String,
    max_tokens: Option<u32>,
    _temperature: Option<f32>,
    name: String,
}

impl OpenAIProvider {
    pub fn new(
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Self::new_with_name(
            "openai".to_string(),
            api_key,
            model,
            base_url,
            max_tokens,
            temperature,
        )
    }

    pub fn new_with_name(
        name: String,
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::new(),
            auth: OpenAIAuth::ApiKey(api_key),
            wire_api: OpenAIWireApi::ChatCompletions,
            model: model.unwrap_or_else(|| "gpt-4o".to_string()),
            base_url: base_url.unwrap_or_else(|| OPENAI_API_BASE_URL.to_string()),
            max_tokens,
            _temperature: temperature,
            name,
        })
    }

    pub fn new_chatgpt_with_name(
        name: String,
        model: Option<String>,
        base_url: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        auth_options: OpenAIChatGptAuthOptions,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::new(),
            auth: OpenAIAuth::ChatGpt(OpenAIChatGptAuth::new(auth_options)?),
            wire_api: OpenAIWireApi::Responses,
            model: model.unwrap_or_else(|| "gpt-5".to_string()),
            base_url: base_url.unwrap_or_else(|| CHATGPT_CODEX_BASE_URL.to_string()),
            max_tokens,
            _temperature: temperature,
            name,
        })
    }

    async fn auth_headers(&self, force_refresh: bool) -> Result<OpenAIAuthHeaders> {
        match &self.auth {
            OpenAIAuth::ApiKey(api_key) => Ok(OpenAIAuthHeaders {
                bearer_token: api_key.clone(),
                chatgpt_account_id: None,
            }),
            OpenAIAuth::ChatGpt(auth) => {
                let token = if force_refresh {
                    auth.force_refresh().await?
                } else {
                    auth.access_token().await?
                };
                Ok(OpenAIAuthHeaders {
                    bearer_token: token.access_token,
                    chatgpt_account_id: token.account_id,
                })
            }
        }
    }

    fn is_chatgpt_auth(&self) -> bool {
        matches!(self.auth, OpenAIAuth::ChatGpt(_))
    }

    fn attach_auth_headers(
        &self,
        builder: RequestBuilder,
        auth_headers: OpenAIAuthHeaders,
    ) -> RequestBuilder {
        let builder = builder.header(
            "Authorization",
            format!("Bearer {}", auth_headers.bearer_token),
        );

        if let Some(account_id) = auth_headers.chatgpt_account_id {
            builder
                .header("chatgpt-account-id", account_id)
                .header("originator", CHATGPT_ORIGINATOR)
        } else {
            builder
        }
    }

    async fn post_json(&self, path: &str, body: &Value, stream: bool) -> Result<Response> {
        let url = format!("{}/{}", self.base_url.trim_end_matches('/'), path);
        let mut response = self
            .build_post_request(&url, body, stream, false)
            .await?
            .send()
            .await?;

        if response.status() == StatusCode::UNAUTHORIZED && self.is_chatgpt_auth() {
            debug!("OpenAI ChatGPT request returned 401; refreshing token and retrying");
            response = self
                .build_post_request(&url, body, stream, true)
                .await?
                .send()
                .await?;
        }

        Ok(response)
    }

    async fn build_post_request(
        &self,
        url: &str,
        body: &Value,
        stream: bool,
        force_refresh: bool,
    ) -> Result<RequestBuilder> {
        let auth_headers = self.auth_headers(force_refresh).await?;
        let mut builder = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .json(body);

        if stream {
            builder = builder.header("Accept", "text/event-stream");
        }

        Ok(self.attach_auth_headers(builder, auth_headers))
    }

    fn create_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
        stream: bool,
        max_tokens: Option<u32>,
        _temperature: Option<f32>,
    ) -> serde_json::Value {
        let mut body = json!({
            "model": self.model,
            "messages": convert_messages(messages),
            "stream": stream,
        });

        if let Some(max_tokens) = max_tokens.or(self.max_tokens) {
            body["max_completion_tokens"] = json!(max_tokens);
        }

        // OpenAI calls with temp setting seem to fail, so don't send one.
        // if let Some(temperature) = temperature.or(self.temperature) {
        //     body["temperature"] = json!(temperature);
        // }

        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = json!(convert_tools(tools));
            }
        }

        if stream {
            body["stream_options"] = json!({
                "include_usage": true,
            });
        }

        body
    }

    fn create_responses_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
        stream: bool,
        max_tokens: Option<u32>,
    ) -> serde_json::Value {
        let instructions = messages
            .iter()
            .filter(|msg| matches!(msg.role, MessageRole::System))
            .map(|msg| msg.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        let input = convert_messages_to_responses_input(messages);
        let mut body = json!({
            "model": self.model,
            "instructions": instructions,
            "input": input,
            "parallel_tool_calls": true,
            "store": false,
            "stream": stream,
        });

        if let Some(max_tokens) = max_tokens.or(self.max_tokens) {
            body["max_output_tokens"] = json!(max_tokens);
        }

        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = json!(convert_responses_tools(tools));
                body["tool_choice"] = json!("auto");
            }
        }

        body
    }

    async fn complete_chat_completions(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse> {
        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            false,
            request.max_tokens,
            request.temperature,
        );

        debug!("Sending request to OpenAI API: model={}", self.model);

        let response = self.post_json("chat/completions", &body, false).await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI API error {}: {}",
                status,
                error_text
            ));
        }

        let openai_response: OpenAIResponse = response.json().await?;

        let content = openai_response
            .choices
            .first()
            .and_then(|choice| choice.message.content.clone())
            .unwrap_or_default();

        let usage = Usage {
            prompt_tokens: openai_response.usage.prompt_tokens,
            completion_tokens: openai_response.usage.completion_tokens,
            total_tokens: openai_response.usage.total_tokens,
            cache_creation_tokens: 0,
            cache_read_tokens: openai_response
                .usage
                .prompt_tokens_details
                .as_ref()
                .map(|d| d.cached_tokens)
                .unwrap_or(0),
        };

        debug!(
            "OpenAI completion successful: {} tokens generated",
            usage.completion_tokens
        );

        Ok(CompletionResponse {
            content,
            usage,
            model: self.model.clone(),
        })
    }

    async fn complete_responses(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        let body = self.create_responses_request_body(
            &request.messages,
            request.tools.as_deref(),
            false,
            request.max_tokens,
        );

        debug!(
            "Sending request to OpenAI Responses API: model={}",
            self.model
        );
        let response = self.post_json("responses", &body, false).await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI Responses API error {}: {}",
                status,
                error_text
            ));
        }

        let value: serde_json::Value = response.json().await?;
        let content = extract_responses_output_text(&value);
        let usage = parse_responses_usage(value.get("usage")).unwrap_or_default();

        Ok(CompletionResponse {
            content,
            usage,
            model: self.model.clone(),
        })
    }

    async fn stream_chat_completions(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream> {
        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            true,
            request.max_tokens,
            request.temperature,
        );

        debug!(
            "Sending streaming request to OpenAI API: model={}",
            self.model
        );

        let response = self.post_json("chat/completions", &body, true).await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI API error {}: {}",
                status,
                error_text
            ));
        }

        let stream = response.bytes_stream();
        let (tx, rx) = mpsc::channel(100);

        let provider = self.clone();
        tokio::spawn(async move {
            let usage = provider.parse_streaming_response(stream, tx).await;
            if let Some(usage) = usage {
                debug!(
                    "Stream completed with usage - prompt: {}, completion: {}, total: {}",
                    usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
                );
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    async fn stream_responses(&self, request: CompletionRequest) -> Result<CompletionStream> {
        let body = self.create_responses_request_body(
            &request.messages,
            request.tools.as_deref(),
            true,
            request.max_tokens,
        );

        debug!(
            "Sending streaming request to OpenAI Responses API: model={}",
            self.model
        );

        let response = self.post_json("responses", &body, true).await?;
        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI Responses API error {}: {}",
                status,
                error_text
            ));
        }

        let stream = response.bytes_stream();
        let (tx, rx) = mpsc::channel(100);

        let provider = self.clone();
        tokio::spawn(async move {
            let usage = provider
                .parse_responses_streaming_response(stream, tx)
                .await;
            if let Some(usage) = usage {
                debug!(
                    "Responses stream completed with usage - prompt: {}, completion: {}, total: {}",
                    usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
                );
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    async fn parse_streaming_response(
        &self,
        mut stream: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
        tx: mpsc::Sender<Result<CompletionChunk>>,
    ) -> Option<Usage> {
        let mut buffer = String::new();
        let mut accumulated_content = String::new();
        let mut accumulated_usage: Option<Usage> = None;
        let mut current_tool_calls: Vec<OpenAIStreamingToolCall> = Vec::new();

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    let chunk_str = match std::str::from_utf8(&chunk) {
                        Ok(s) => s,
                        Err(e) => {
                            error!("Failed to parse chunk as UTF-8: {}", e);
                            continue;
                        }
                    };

                    buffer.push_str(chunk_str);

                    // Process complete lines
                    while let Some(line_end) = buffer.find('\n') {
                        let line = buffer[..line_end].trim().to_string();
                        buffer.drain(..line_end + 1);

                        if line.is_empty() {
                            continue;
                        }

                        // Parse Server-Sent Events format
                        if let Some(data) = line.strip_prefix("data: ") {
                            if data == "[DONE]" {
                                debug!("Received stream completion marker");

                                // Send final chunk with accumulated content and tool calls
                                if !accumulated_content.is_empty() || !current_tool_calls.is_empty()
                                {
                                    let tool_calls = if current_tool_calls.is_empty() {
                                        None
                                    } else {
                                        Some(
                                            current_tool_calls
                                                .iter()
                                                .filter_map(|tc| tc.to_tool_call())
                                                .collect(),
                                        )
                                    };

                                    let final_chunk = CompletionChunk {
                                        content: accumulated_content.clone(),
                                        finished: true,
                                        tool_calls,
                                        usage: accumulated_usage.clone(),
                                        stop_reason: None, // TODO: Extract from OpenAI response
                                        tool_call_streaming: None,
                                    };
                                    let _ = tx.send(Ok(final_chunk)).await;
                                }

                                return accumulated_usage;
                            }

                            // Parse the JSON data
                            match serde_json::from_str::<OpenAIStreamChunk>(data) {
                                Ok(chunk_data) => {
                                    // Handle content
                                    for choice in &chunk_data.choices {
                                        if let Some(content) = &choice.delta.content {
                                            accumulated_content.push_str(content);

                                            let chunk = make_text_chunk(content.clone());
                                            if tx.send(Ok(chunk)).await.is_err() {
                                                debug!("Receiver dropped, stopping stream");
                                                return accumulated_usage;
                                            }
                                        }

                                        // Handle tool calls
                                        if let Some(delta_tool_calls) = &choice.delta.tool_calls {
                                            for delta_tool_call in delta_tool_calls {
                                                if let Some(index) = delta_tool_call.index {
                                                    // Ensure we have enough tool calls in our vector
                                                    while current_tool_calls.len() <= index {
                                                        current_tool_calls.push(
                                                            OpenAIStreamingToolCall::default(),
                                                        );
                                                    }

                                                    let tool_call = &mut current_tool_calls[index];

                                                    if let Some(id) = &delta_tool_call.id {
                                                        tool_call.id = Some(id.clone());
                                                    }

                                                    if let Some(function) =
                                                        &delta_tool_call.function
                                                    {
                                                        if let Some(name) = &function.name {
                                                            tool_call.name = Some(name.clone());
                                                        }
                                                        if let Some(arguments) = &function.arguments
                                                        {
                                                            tool_call.arguments.push_str(arguments);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    // Handle usage
                                    if let Some(usage) = chunk_data.usage {
                                        accumulated_usage = Some(Usage {
                                            prompt_tokens: usage.prompt_tokens,
                                            completion_tokens: usage.completion_tokens,
                                            total_tokens: usage.total_tokens,
                                            cache_creation_tokens: 0, // OpenAI doesn't report cache creation
                                            cache_read_tokens: usage
                                                .prompt_tokens_details
                                                .as_ref()
                                                .map(|d| d.cached_tokens)
                                                .unwrap_or(0),
                                        });
                                    }
                                }
                                Err(e) => {
                                    debug!("Failed to parse stream chunk: {} - Data: {}", e, data);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Stream error: {}", e);
                    let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                    return accumulated_usage;
                }
            }
        }

        // Send final chunk if we haven't already
        let tool_calls = if current_tool_calls.is_empty() {
            vec![]
        } else {
            current_tool_calls
                .iter()
                .filter_map(|tc| tc.to_tool_call())
                .collect()
        };

        let final_chunk = make_final_chunk(tool_calls, accumulated_usage.clone());
        let _ = tx.send(Ok(final_chunk)).await;

        accumulated_usage
    }

    async fn parse_responses_streaming_response(
        &self,
        mut stream: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
        tx: mpsc::Sender<Result<CompletionChunk>>,
    ) -> Option<Usage> {
        let mut buffer = String::new();
        let mut accumulated_usage: Option<Usage> = None;
        let mut current_tool_calls: HashMap<String, OpenAIStreamingToolCall> = HashMap::new();
        let mut tool_call_order: Vec<String> = Vec::new();

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    let chunk_str = match std::str::from_utf8(&chunk) {
                        Ok(s) => s,
                        Err(e) => {
                            error!("Failed to parse Responses chunk as UTF-8: {}", e);
                            continue;
                        }
                    };

                    buffer.push_str(chunk_str);

                    while let Some(line_end) = buffer.find('\n') {
                        let line = buffer[..line_end].trim().to_string();
                        buffer.drain(..line_end + 1);

                        if line.is_empty() {
                            continue;
                        }

                        let Some(data) = line.strip_prefix("data: ") else {
                            continue;
                        };

                        if data == "[DONE]" {
                            let final_chunk = make_final_chunk(
                                collect_response_stream_tool_calls(
                                    &current_tool_calls,
                                    &tool_call_order,
                                ),
                                accumulated_usage.clone(),
                            );
                            let _ = tx.send(Ok(final_chunk)).await;
                            return accumulated_usage;
                        }

                        let value: Value = match serde_json::from_str(data) {
                            Ok(value) => value,
                            Err(e) => {
                                debug!(
                                    "Failed to parse Responses stream chunk: {} - Data: {}",
                                    e, data
                                );
                                continue;
                            }
                        };

                        let event_type = value
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default();

                        match event_type {
                            "response.output_text.delta" => {
                                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                    if tx
                                        .send(Ok(make_text_chunk(delta.to_string())))
                                        .await
                                        .is_err()
                                    {
                                        debug!("Receiver dropped, stopping Responses stream");
                                        return accumulated_usage;
                                    }
                                }
                            }
                            "response.function_call_arguments.delta" => {
                                let key = response_stream_item_key(&value);
                                if !tool_call_order.contains(&key) {
                                    tool_call_order.push(key.clone());
                                }
                                let tool_call = current_tool_calls.entry(key).or_default();
                                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                    tool_call.arguments.push_str(delta);
                                }
                            }
                            "response.output_item.added" | "response.output_item.done" => {
                                if let Some(item) = value.get("item") {
                                    update_response_stream_tool_call(
                                        item,
                                        &mut current_tool_calls,
                                        &mut tool_call_order,
                                    );
                                }
                            }
                            "response.completed" => {
                                if let Some(response) = value.get("response") {
                                    accumulated_usage =
                                        parse_responses_usage(response.get("usage"));
                                    collect_response_tool_calls_from_output(
                                        response.get("output"),
                                        &mut current_tool_calls,
                                        &mut tool_call_order,
                                    );
                                }

                                let final_chunk = make_final_chunk(
                                    collect_response_stream_tool_calls(
                                        &current_tool_calls,
                                        &tool_call_order,
                                    ),
                                    accumulated_usage.clone(),
                                );
                                let _ = tx.send(Ok(final_chunk)).await;
                                return accumulated_usage;
                            }
                            "response.failed" | "response.incomplete" | "error" => {
                                let error_message =
                                    extract_responses_error(&value).unwrap_or_else(|| {
                                        "OpenAI Responses stream failed".to_string()
                                    });
                                let _ = tx.send(Err(anyhow::anyhow!(error_message))).await;
                                return accumulated_usage;
                            }
                            _ => {
                                if let Some(usage) = parse_responses_usage(value.get("usage")) {
                                    accumulated_usage = Some(usage);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Responses stream error: {}", e);
                    let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                    return accumulated_usage;
                }
            }
        }

        let final_chunk = make_final_chunk(
            collect_response_stream_tool_calls(&current_tool_calls, &tool_call_order),
            accumulated_usage.clone(),
        );
        let _ = tx.send(Ok(final_chunk)).await;

        accumulated_usage
    }
}

#[async_trait]
impl LLMProvider for OpenAIProvider {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        debug!(
            "Processing OpenAI completion request with {} messages",
            request.messages.len()
        );
        match self.wire_api {
            OpenAIWireApi::ChatCompletions => self.complete_chat_completions(request).await,
            OpenAIWireApi::Responses => self.complete_responses(request).await,
        }
    }

    async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        debug!(
            "Processing OpenAI streaming request with {} messages",
            request.messages.len()
        );
        match self.wire_api {
            OpenAIWireApi::ChatCompletions => self.stream_chat_completions(request).await,
            OpenAIWireApi::Responses => self.stream_responses(request).await,
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn has_native_tool_calling(&self) -> bool {
        // OpenAI models support native tool calling
        true
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens.unwrap_or(32000)
    }

    fn temperature(&self) -> f32 {
        self._temperature.unwrap_or(0.1)
    }
}

fn convert_messages(messages: &[Message]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|msg| {
            json!({
                "role": match msg.role {
                    MessageRole::System => "system",
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                },
                "content": msg.content,
            })
        })
        .collect()
}

fn convert_tools(tools: &[Tool]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                }
            })
        })
        .collect()
}

fn convert_messages_to_responses_input(messages: &[Message]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .filter(|msg| !matches!(msg.role, MessageRole::System))
        .map(|msg| {
            let (role, content_type) = match msg.role {
                MessageRole::User => ("user", "input_text"),
                MessageRole::Assistant => ("assistant", "output_text"),
                MessageRole::System => unreachable!("system messages are handled as instructions"),
            };

            json!({
                "type": "message",
                "role": role,
                "content": [{
                    "type": content_type,
                    "text": msg.content,
                }],
            })
        })
        .collect()
}

fn convert_responses_tools(tools: &[Tool]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
                "strict": false,
            })
        })
        .collect()
}

fn extract_responses_output_text(value: &Value) -> String {
    if let Some(output_text) = value.get("output_text").and_then(Value::as_str) {
        return output_text.to_string();
    }

    let mut text = String::new();
    if let Some(output_items) = value.get("output").and_then(Value::as_array) {
        for item in output_items {
            if let Some(content_items) = item.get("content").and_then(Value::as_array) {
                for content in content_items {
                    let content_type = content
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if matches!(content_type, "output_text" | "text" | "") {
                        if let Some(chunk) = content.get("text").and_then(Value::as_str) {
                            text.push_str(chunk);
                        }
                    }
                }
            }
        }
    }

    text
}

fn parse_responses_usage(usage: Option<&Value>) -> Option<Usage> {
    let usage = usage?;
    Some(Usage {
        prompt_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default() as u32,
        completion_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default() as u32,
        total_tokens: usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default() as u32,
        cache_creation_tokens: 0,
        cache_read_tokens: usage
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_default() as u32,
    })
}

fn response_stream_item_key(value: &Value) -> String {
    value
        .get("item_id")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            value
                .get("output_index")
                .and_then(Value::as_u64)
                .map(|index| format!("output_{index}"))
                .unwrap_or_else(|| "response_tool_call".to_string())
        })
}

fn update_response_stream_tool_call(
    item: &Value,
    current_tool_calls: &mut HashMap<String, OpenAIStreamingToolCall>,
    tool_call_order: &mut Vec<String>,
) {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return;
    }

    let key = item
        .get("id")
        .or_else(|| item.get("call_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| response_stream_item_key(item));

    if !tool_call_order.contains(&key) {
        tool_call_order.push(key.clone());
    }

    let tool_call = current_tool_calls.entry(key).or_default();
    if tool_call.id.is_none() {
        tool_call.id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    if tool_call.name.is_none() {
        tool_call.name = item.get("name").and_then(Value::as_str).map(str::to_string);
    }
    if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
        tool_call.arguments = arguments.to_string();
    }
}

fn collect_response_tool_calls_from_output(
    output: Option<&Value>,
    current_tool_calls: &mut HashMap<String, OpenAIStreamingToolCall>,
    tool_call_order: &mut Vec<String>,
) {
    let Some(output_items) = output.and_then(Value::as_array) else {
        return;
    };

    for item in output_items {
        update_response_stream_tool_call(item, current_tool_calls, tool_call_order);
    }
}

fn collect_response_stream_tool_calls(
    current_tool_calls: &HashMap<String, OpenAIStreamingToolCall>,
    tool_call_order: &[String],
) -> Vec<ToolCall> {
    tool_call_order
        .iter()
        .filter_map(|key| current_tool_calls.get(key))
        .filter_map(OpenAIStreamingToolCall::to_tool_call)
        .collect()
}

fn extract_responses_error(value: &Value) -> Option<String> {
    value
        .pointer("/response/error/message")
        .or_else(|| value.pointer("/error/message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

// OpenAI API response structures
#[derive(Debug, Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
    usage: OpenAIUsage,
}

#[derive(Debug, Deserialize)]
struct OpenAIChoice {
    message: OpenAIMessage,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIToolCall>>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIToolCall {
    id: String,
    function: OpenAIFunction,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIFunction {
    name: String,
    arguments: String,
}

// Streaming tool call accumulator
#[derive(Debug, Default)]
struct OpenAIStreamingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl OpenAIStreamingToolCall {
    fn to_tool_call(&self) -> Option<ToolCall> {
        let id = self.id.as_ref()?;
        let name = self.name.as_ref()?;

        let args = serde_json::from_str(&self.arguments).unwrap_or(serde_json::Value::Null);

        Some(ToolCall {
            id: id.clone(),
            tool: name.clone(),
            args,
        })
    }
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
    /// Detailed breakdown of prompt tokens including cache info
    #[serde(default)]
    prompt_tokens_details: Option<OpenAIPromptTokensDetails>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAIPromptTokensDetails {
    /// Tokens retrieved from cache (cache hit)
    #[serde(default)]
    cached_tokens: u32,
}

// Streaming response structures
#[derive(Debug, Deserialize)]
struct OpenAIStreamChunk {
    choices: Vec<OpenAIStreamChoice>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamChoice {
    delta: OpenAIDelta,
}

#[derive(Debug, Deserialize)]
struct OpenAIDelta {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIDeltaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAIDeltaToolCall {
    index: Option<usize>,
    id: Option<String>,
    function: Option<OpenAIDeltaFunction>,
}

#[derive(Debug, Deserialize)]
struct OpenAIDeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_input_uses_instructions_for_system_messages() {
        let messages = vec![
            Message::new(MessageRole::System, "system prompt".to_string()),
            Message::new(MessageRole::User, "hello".to_string()),
            Message::new(MessageRole::Assistant, "hi".to_string()),
        ];

        let input = convert_messages_to_responses_input(&messages);

        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
    }

    #[test]
    fn extracts_responses_text_and_usage() {
        let response = json!({
            "output": [{
                "type": "message",
                "content": [{
                    "type": "output_text",
                    "text": "hello"
                }]
            }],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 4,
                "total_tokens": 14,
                "input_tokens_details": {
                    "cached_tokens": 3
                }
            }
        });

        let usage = parse_responses_usage(response.get("usage")).unwrap();

        assert_eq!(extract_responses_output_text(&response), "hello");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.total_tokens, 14);
        assert_eq!(usage.cache_read_tokens, 3);
    }

    #[test]
    fn extracts_responses_function_call() {
        let mut current_tool_calls = HashMap::new();
        let mut tool_call_order = Vec::new();
        collect_response_tool_calls_from_output(
            Some(&json!([{
                "type": "function_call",
                "id": "fc_123",
                "call_id": "call_123",
                "name": "read_file",
                "arguments": "{\"path\":\"README.md\"}"
            }])),
            &mut current_tool_calls,
            &mut tool_call_order,
        );

        let calls = collect_response_stream_tool_calls(&current_tool_calls, &tool_call_order);

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_123");
        assert_eq!(calls[0].tool, "read_file");
        assert_eq!(calls[0].args["path"], "README.md");
    }
}
