use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error};

use crate::{
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, LLMProvider, Message,
    MessageRole, Tool, ToolCall, Usage,
};

/// Azure AI provider for Claude models
/// 
/// Azure AI Model Catalog exposes Claude via the native Anthropic Messages API format,
/// but uses `api-key` header for authentication instead of `x-api-key`.
#[derive(Clone)]
pub struct AzureProvider {
    client: Client,
    endpoint: String,
    api_key: String,
    model: String,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    name: String,
}

impl AzureProvider {
    pub fn new(
        endpoint: String,
        api_key: String,
        deployment: String,
        _api_version: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Self::new_with_name(
            "azure".to_string(),
            endpoint,
            api_key,
            deployment,
            _api_version,
            max_tokens,
            temperature,
        )
    }

    pub fn new_with_name(
        name: String,
        endpoint: String,
        api_key: String,
        deployment: String,
        _api_version: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        // Normalize endpoint - remove trailing slash if present
        let endpoint = endpoint.trim_end_matches('/').to_string();
        
        Ok(Self {
            client: Client::new(),
            endpoint,
            api_key,
            model: deployment, // deployment name is used as model
            max_tokens,
            temperature,
            name,
        })
    }

    fn create_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
        stream: bool,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> serde_json::Value {
        // Convert messages to Anthropic format (system message separate)
        let (system_content, anthropic_messages) = convert_messages_to_anthropic(messages);
        
        let mut body = json!({
            "model": &self.model,
            "messages": anthropic_messages,
            "max_tokens": max_tokens.or(self.max_tokens).unwrap_or(4096),
            "stream": stream,
        });

        if let Some(system) = system_content {
            body["system"] = json!(system);
        }

        if let Some(temperature) = temperature.or(self.temperature) {
            body["temperature"] = json!(temperature);
        }

        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = json!(convert_tools_to_anthropic(tools));
            }
        }

        body
    }

    async fn parse_streaming_response(
        &self,
        mut stream: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
        tx: mpsc::Sender<Result<CompletionChunk>>,
    ) -> Option<Usage> {
        let mut buffer = String::new();
        let mut accumulated_usage: Option<Usage> = None;
        let mut current_tool_calls: Vec<AnthropicStreamingToolCall> = Vec::new();
        let mut partial_tool_json = String::new(); // Accumulate partial JSON for tool calls
        let mut byte_buffer = Vec::new(); // Buffer for incomplete UTF-8 sequences
        let mut message_stopped = false; // Track if we've received message_stop

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    // Append new bytes to our buffer
                    byte_buffer.extend_from_slice(&chunk);

                    // Try to convert the entire buffer to UTF-8
                    let chunk_str = match std::str::from_utf8(&byte_buffer) {
                        Ok(s) => {
                            // Successfully converted entire buffer, clear it and use the string
                            let result = s.to_string();
                            byte_buffer.clear();
                            result
                        }
                        Err(e) => {
                            // Check if this is an incomplete sequence at the end
                            let valid_up_to = e.valid_up_to();
                            if valid_up_to > 0 {
                                // We have some valid UTF-8, extract it and keep the rest
                                let valid_bytes =
                                    byte_buffer.drain(..valid_up_to).collect::<Vec<_>>();
                                std::str::from_utf8(&valid_bytes).unwrap().to_string()
                            } else {
                                // No valid UTF-8 at all, skip this chunk and continue
                                continue;
                            }
                        }
                    };

                    buffer.push_str(&chunk_str);

                    // Process complete lines (SSE format)
                    while let Some(line_end) = buffer.find('\n') {
                        let line = buffer[..line_end].trim().to_string();
                        buffer.drain(..line_end + 1);

                        if line.is_empty() {
                            continue;
                        }

                        // If we've already sent the final chunk, skip processing more events
                        if message_stopped {
                            debug!("Skipping event after message_stop: {}", line);
                            continue;
                        }

                        // Parse Server-Sent Events format
                        if let Some(data) = line.strip_prefix("data: ") {
                            if data == "[DONE]" {
                                debug!("Received stream completion marker");
                                let final_chunk = CompletionChunk {
                                    content: String::new(),
                                    finished: true,
                                    usage: accumulated_usage.clone(),
                                    tool_calls: if current_tool_calls.is_empty() {
                                        None
                                    } else {
                                        Some(
                                            current_tool_calls
                                                .iter()
                                                .filter_map(|tc| tc.to_tool_call())
                                                .collect(),
                                        )
                                    },
                                };
                                if tx.send(Ok(final_chunk)).await.is_err() {
                                    debug!("Receiver dropped, stopping stream");
                                }
                                return accumulated_usage;
                            }

                            match serde_json::from_str::<AnthropicStreamEvent>(data) {
                                Ok(event) => {
                                    match event.event_type.as_str() {
                                        "content_block_delta" => {
                                            if let Some(delta) = event.delta {
                                                if let Some(text) = delta.text {
                                                    let chunk = CompletionChunk {
                                                        content: text,
                                                        finished: false,
                                                        tool_calls: None,
                                                        usage: None,
                                                    };
                                                    if tx.send(Ok(chunk)).await.is_err() {
                                                        debug!("Receiver dropped, stopping stream");
                                                        return accumulated_usage;
                                                    }
                                                }
                                                // Handle partial JSON for tool calls
                                                if let Some(partial_json) = delta.partial_json {
                                                    partial_tool_json.push_str(&partial_json);
                                                    debug!(
                                                        "Accumulated tool JSON: {}",
                                                        partial_tool_json
                                                    );
                                                }
                                            }
                                        }
                                        "content_block_start" => {
                                            if let Some(content_block) = event.content_block {
                                                if content_block.block_type == "tool_use" {
                                                    current_tool_calls.push(AnthropicStreamingToolCall {
                                                        id: content_block.id,
                                                        name: content_block.name,
                                                        arguments: String::new(),
                                                    });
                                                    // Clear partial JSON accumulator for new tool
                                                    partial_tool_json.clear();
                                                }
                                            }
                                        }
                                        "content_block_stop" => {
                                            // Tool call block is complete - parse accumulated JSON
                                            if !current_tool_calls.is_empty()
                                                && !partial_tool_json.is_empty()
                                            {
                                                debug!(
                                                    "Parsing complete tool JSON: {}",
                                                    partial_tool_json
                                                );

                                                // Parse the accumulated JSON and update the last tool call
                                                if let Ok(parsed_args) =
                                                    serde_json::from_str::<serde_json::Value>(
                                                        &partial_tool_json,
                                                    )
                                                {
                                                    if let Some(last_tool) =
                                                        current_tool_calls.last_mut()
                                                    {
                                                        last_tool.arguments =
                                                            serde_json::to_string(&parsed_args)
                                                                .unwrap_or_default();
                                                        debug!(
                                                            "Updated tool call with complete args: {:?}",
                                                            last_tool
                                                        );
                                                    }
                                                } else {
                                                    debug!(
                                                        "Failed to parse accumulated JSON: {}",
                                                        partial_tool_json
                                                    );
                                                }

                                                // Clear the accumulator
                                                partial_tool_json.clear();
                                            }

                                            // Send the complete tool call
                                            if !current_tool_calls.is_empty() {
                                                let chunk = CompletionChunk {
                                                    content: String::new(),
                                                    finished: false,
                                                    usage: None,
                                                    tool_calls: Some(
                                                        current_tool_calls
                                                            .iter()
                                                            .filter_map(|tc| tc.to_tool_call())
                                                            .collect(),
                                                    ),
                                                };
                                                if tx.send(Ok(chunk)).await.is_err() {
                                                    debug!("Receiver dropped, stopping stream");
                                                    return accumulated_usage;
                                                }
                                                // Clear tool calls after sending to prevent duplicates
                                                current_tool_calls.clear();
                                            }
                                        }
                                        "message_delta" => {
                                            if let Some(usage) = event.usage {
                                                accumulated_usage = Some(Usage {
                                                    prompt_tokens: usage.input_tokens.unwrap_or(0),
                                                    completion_tokens: usage.output_tokens.unwrap_or(0),
                                                    total_tokens: usage.input_tokens.unwrap_or(0)
                                                        + usage.output_tokens.unwrap_or(0),
                                                });
                                            }
                                        }
                                        "message_stop" => {
                                            debug!("Received message stop event");
                                            message_stopped = true;
                                            let final_chunk = CompletionChunk {
                                                content: String::new(),
                                                finished: true,
                                                usage: accumulated_usage.clone(),
                                                tool_calls: if current_tool_calls.is_empty() {
                                                    None
                                                } else {
                                                    Some(
                                                        current_tool_calls
                                                            .iter()
                                                            .filter_map(|tc| tc.to_tool_call())
                                                            .collect(),
                                                    )
                                                },
                                            };
                                            if tx.send(Ok(final_chunk)).await.is_err() {
                                                debug!("Receiver dropped, stopping stream");
                                            }
                                            // Don't return here - let the stream naturally exhaust
                                            // This prevents dropping the sender prematurely
                                        }
                                        "error" => {
                                            if let Some(err) = event.error {
                                                error!("Azure API error: {:?}", err);
                                                let _ = tx
                                                    .send(Err(anyhow::anyhow!(
                                                        "Azure API error: {}",
                                                        err.message
                                                    )))
                                                    .await;
                                                // Break to let stream exhaust naturally
                                                break;
                                            }
                                        }
                                        _ => {
                                            debug!("Ignoring event type: {}", event.event_type);
                                        }
                                    }
                                }
                                Err(e) => {
                                    debug!("Failed to parse stream event: {} - Data: {}", e, data);
                                    // Don't error out on parse failures, just continue
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Stream error: {}", e);
                    let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                    // Don't return here - let the stream exhaust naturally
                    break;
                }
            }
        }

        // Send final chunk if we haven't already
        if !message_stopped {
            let final_chunk = CompletionChunk {
                content: String::new(),
                finished: true,
                usage: accumulated_usage.clone(),
                tool_calls: if current_tool_calls.is_empty() {
                    None
                } else {
                    Some(
                        current_tool_calls
                            .iter()
                            .filter_map(|tc| tc.to_tool_call())
                            .collect(),
                    )
                },
            };
            let _ = tx.send(Ok(final_chunk)).await;
        }

        accumulated_usage
    }
}

#[async_trait]
impl LLMProvider for AzureProvider {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        debug!(
            "Processing Azure/Anthropic completion request with {} messages",
            request.messages.len()
        );

        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            false,
            request.max_tokens,
            request.temperature,
        );

        debug!("Sending request to Azure endpoint: {}", self.endpoint);

        let response = self
            .client
            .post(&self.endpoint)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "Azure API error {}: {}",
                status,
                error_text
            ));
        }

        let anthropic_response: AnthropicResponse = response.json().await?;

        // Extract text content from response
        let content = anthropic_response
            .content
            .iter()
            .filter_map(|block| {
                if block.content_type == "text" {
                    block.text.clone()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("");

        let usage = Usage {
            prompt_tokens: anthropic_response.usage.input_tokens,
            completion_tokens: anthropic_response.usage.output_tokens,
            total_tokens: anthropic_response.usage.input_tokens
                + anthropic_response.usage.output_tokens,
        };

        debug!(
            "Azure completion successful: {} tokens generated",
            usage.completion_tokens
        );

        Ok(CompletionResponse {
            content,
            usage,
            model: self.model.clone(),
        })
    }

    async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        debug!(
            "Processing Azure/Anthropic streaming request with {} messages",
            request.messages.len()
        );

        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            true,
            request.max_tokens,
            request.temperature,
        );

        debug!("Sending streaming request to Azure endpoint: {}", self.endpoint);

        let response = self
            .client
            .post(&self.endpoint)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "Azure API error {}: {}",
                status,
                error_text
            ));
        }

        let stream = response.bytes_stream();
        let (tx, rx) = mpsc::channel(100);

        // Spawn task to process the stream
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

    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn has_native_tool_calling(&self) -> bool {
        true
    }

    fn supports_cache_control(&self) -> bool {
        // Azure Claude supports Anthropic's cache control
        true
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens.unwrap_or(16000)
    }

    fn temperature(&self) -> f32 {
        self.temperature.unwrap_or(0.1)
    }
}

/// Convert messages to Anthropic format
/// Returns (system_content, messages) where system is extracted separately
fn convert_messages_to_anthropic(messages: &[Message]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system_content: Option<String> = None;
    let mut anthropic_messages = Vec::new();

    for msg in messages {
        match msg.role {
            MessageRole::System => {
                // Anthropic puts system message at top level, not in messages array
                if let Some(ref mut existing) = system_content {
                    existing.push_str("\n\n");
                    existing.push_str(&msg.content);
                } else {
                    system_content = Some(msg.content.clone());
                }
            }
            MessageRole::User => {
                anthropic_messages.push(json!({
                    "role": "user",
                    "content": msg.content,
                }));
            }
            MessageRole::Assistant => {
                anthropic_messages.push(json!({
                    "role": "assistant",
                    "content": msg.content,
                }));
            }
        }
    }

    (system_content, anthropic_messages)
}

/// Convert tools to Anthropic format
fn convert_tools_to_anthropic(tools: &[Tool]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
            })
        })
        .collect()
}

// Anthropic API response structures
#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    content: Vec<ContentBlock>,
    usage: AnthropicUsage,
}

#[derive(Debug, Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    content_type: String,
    text: Option<String>,
    #[allow(dead_code)]
    id: Option<String>,
    #[allow(dead_code)]
    name: Option<String>,
    #[allow(dead_code)]
    input: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
}

// Streaming response structures
#[derive(Debug, Deserialize)]
struct AnthropicStreamEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    error: Option<StreamError>,
    delta: Option<StreamDelta>,
    content_block: Option<StreamContentBlock>,
    usage: Option<StreamUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamDelta {
    text: Option<String>,
    partial_json: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    id: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
}

/// Error structure for streaming error events
#[derive(Debug, Deserialize)]
struct StreamError {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    error_type: String,
    message: String,
}

// Streaming tool call accumulator
#[derive(Debug, Default)]
struct AnthropicStreamingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl AnthropicStreamingToolCall {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to create a test provider
    fn create_test_provider() -> AzureProvider {
        AzureProvider::new(
            "https://test.azure.com/v1/messages".to_string(),
            "test-api-key".to_string(),
            "claude-3-5-sonnet".to_string(),
            None,
            Some(4096),
            Some(0.7),
        )
        .unwrap()
    }

    // ==================== Message Conversion Tests ====================

    #[test]
    fn test_message_conversion_basic() {
        let messages = vec![
            Message::new(MessageRole::User, "Hello!".to_string()),
            Message::new(MessageRole::Assistant, "Hi there!".to_string()),
        ];

        let (system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        assert!(system.is_none());
        assert_eq!(anthropic_messages.len(), 2);
        assert_eq!(anthropic_messages[0]["role"], "user");
        assert_eq!(anthropic_messages[0]["content"], "Hello!");
        assert_eq!(anthropic_messages[1]["role"], "assistant");
        assert_eq!(anthropic_messages[1]["content"], "Hi there!");
    }

    #[test]
    fn test_message_conversion_with_system() {
        let messages = vec![
            Message::new(
                MessageRole::System,
                "You are a helpful assistant.".to_string(),
            ),
            Message::new(MessageRole::User, "Hello!".to_string()),
        ];

        let (system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        assert_eq!(system, Some("You are a helpful assistant.".to_string()));
        assert_eq!(anthropic_messages.len(), 1);
        assert_eq!(anthropic_messages[0]["role"], "user");
    }

    #[test]
    fn test_message_conversion_multiple_system_messages() {
        let messages = vec![
            Message::new(MessageRole::System, "First system message.".to_string()),
            Message::new(MessageRole::User, "Hello!".to_string()),
            Message::new(MessageRole::System, "Second system message.".to_string()),
        ];

        let (system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        // Multiple system messages should be concatenated
        assert_eq!(
            system,
            Some("First system message.\n\nSecond system message.".to_string())
        );
        assert_eq!(anthropic_messages.len(), 1);
    }

    #[test]
    fn test_message_conversion_empty() {
        let messages: Vec<Message> = vec![];
        let (system, anthropic_messages) = convert_messages_to_anthropic(&messages);

        assert!(system.is_none());
        assert!(anthropic_messages.is_empty());
    }

    // ==================== Request Body Creation Tests ====================

    #[test]
    fn test_request_body_basic() {
        let provider = create_test_provider();
        let messages = vec![Message::new(MessageRole::User, "Test message".to_string())];

        let body = provider.create_request_body(&messages, None, false, Some(1000), Some(0.5));

        assert_eq!(body["model"], "claude-3-5-sonnet");
        assert_eq!(body["max_tokens"], 1000);
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["stream"], false);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn test_request_body_with_system_message() {
        let provider = create_test_provider();
        let messages = vec![
            Message::new(MessageRole::System, "Be helpful.".to_string()),
            Message::new(MessageRole::User, "Hello".to_string()),
        ];

        let body = provider.create_request_body(&messages, None, false, None, None);

        assert_eq!(body["system"], "Be helpful.");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_request_body_streaming() {
        let provider = create_test_provider();
        let messages = vec![Message::new(MessageRole::User, "Test".to_string())];

        let body = provider.create_request_body(&messages, None, true, None, None);

        assert_eq!(body["stream"], true);
    }

    #[test]
    fn test_request_body_default_max_tokens() {
        let provider = AzureProvider::new(
            "https://test.azure.com".to_string(),
            "key".to_string(),
            "model".to_string(),
            None,
            None, // No max_tokens configured
            None,
        )
        .unwrap();

        let messages = vec![Message::new(MessageRole::User, "Test".to_string())];
        let body = provider.create_request_body(&messages, None, false, None, None);

        // Should default to 4096
        assert_eq!(body["max_tokens"], 4096);
    }

    // ==================== Tool Conversion Tests ====================

    #[test]
    fn test_tool_conversion_single() {
        let tools = vec![Tool {
            name: "get_weather".to_string(),
            description: "Get the current weather".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": {
                        "type": "string",
                        "description": "The city and state"
                    }
                },
                "required": ["location"]
            }),
        }];

        let anthropic_tools = convert_tools_to_anthropic(&tools);

        assert_eq!(anthropic_tools.len(), 1);
        assert_eq!(anthropic_tools[0]["name"], "get_weather");
        assert_eq!(anthropic_tools[0]["description"], "Get the current weather");
        assert_eq!(anthropic_tools[0]["input_schema"]["type"], "object");
        assert_eq!(
            anthropic_tools[0]["input_schema"]["required"][0],
            "location"
        );
    }

    #[test]
    fn test_tool_conversion_multiple() {
        let tools = vec![
            Tool {
                name: "tool_one".to_string(),
                description: "First tool".to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
            },
            Tool {
                name: "tool_two".to_string(),
                description: "Second tool".to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
            },
        ];

        let anthropic_tools = convert_tools_to_anthropic(&tools);

        assert_eq!(anthropic_tools.len(), 2);
        assert_eq!(anthropic_tools[0]["name"], "tool_one");
        assert_eq!(anthropic_tools[1]["name"], "tool_two");
    }

    #[test]
    fn test_tool_conversion_empty() {
        let tools: Vec<Tool> = vec![];
        let anthropic_tools = convert_tools_to_anthropic(&tools);

        assert!(anthropic_tools.is_empty());
    }

    #[test]
    fn test_request_body_with_tools() {
        let provider = create_test_provider();
        let messages = vec![Message::new(MessageRole::User, "Test".to_string())];
        let tools = vec![Tool {
            name: "test_tool".to_string(),
            description: "A test tool".to_string(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        }];

        let body = provider.create_request_body(&messages, Some(&tools), false, None, None);

        assert!(body.get("tools").is_some());
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["name"], "test_tool");
    }

    // ==================== Streaming Structure Tests ====================

    #[test]
    fn test_streaming_tool_call_conversion() {
        let tool_call = AnthropicStreamingToolCall {
            id: Some("call_123".to_string()),
            name: Some("get_weather".to_string()),
            arguments: r#"{"location": "San Francisco"}"#.to_string(),
        };

        let result = tool_call.to_tool_call();
        assert!(result.is_some());

        let tc = result.unwrap();
        assert_eq!(tc.id, "call_123");
        assert_eq!(tc.tool, "get_weather");
        assert_eq!(tc.args["location"], "San Francisco");
    }

    #[test]
    fn test_streaming_tool_call_missing_id() {
        let tool_call = AnthropicStreamingToolCall {
            id: None,
            name: Some("get_weather".to_string()),
            arguments: "{}".to_string(),
        };

        assert!(tool_call.to_tool_call().is_none());
    }

    #[test]
    fn test_streaming_tool_call_missing_name() {
        let tool_call = AnthropicStreamingToolCall {
            id: Some("call_123".to_string()),
            name: None,
            arguments: "{}".to_string(),
        };

        assert!(tool_call.to_tool_call().is_none());
    }

    #[test]
    fn test_streaming_tool_call_invalid_json() {
        let tool_call = AnthropicStreamingToolCall {
            id: Some("call_123".to_string()),
            name: Some("test".to_string()),
            arguments: "not valid json".to_string(),
        };

        let result = tool_call.to_tool_call();
        assert!(result.is_some());
        // Invalid JSON should result in Null args
        assert_eq!(result.unwrap().args, serde_json::Value::Null);
    }

    #[test]
    fn test_stream_event_parsing() {
        let event_json = r#"{
            "type": "content_block_delta",
            "delta": {"text": "Hello", "partial_json": null}
        }"#;

        let event: AnthropicStreamEvent = serde_json::from_str(event_json).unwrap();
        assert_eq!(event.event_type, "content_block_delta");
        assert!(event.delta.is_some());
        assert_eq!(event.delta.unwrap().text, Some("Hello".to_string()));
    }

    #[test]
    fn test_stream_content_block_parsing() {
        let block_json = r#"{
            "type": "tool_use",
            "id": "tool_123",
            "name": "get_weather"
        }"#;

        let block: StreamContentBlock = serde_json::from_str(block_json).unwrap();
        assert_eq!(block.block_type, "tool_use");
        assert_eq!(block.id, Some("tool_123".to_string()));
        assert_eq!(block.name, Some("get_weather".to_string()));
    }

    // ==================== Provider Configuration Tests ====================

    #[test]
    fn test_provider_endpoint_normalization() {
        let provider = AzureProvider::new(
            "https://test.azure.com/v1/messages/".to_string(), // trailing slash
            "key".to_string(),
            "model".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(provider.endpoint, "https://test.azure.com/v1/messages");
    }

    #[test]
    fn test_provider_trait_methods() {
        let provider = create_test_provider();

        assert_eq!(provider.name(), "azure");
        assert_eq!(provider.model(), "claude-3-5-sonnet");
        assert!(provider.has_native_tool_calling());
        assert!(provider.supports_cache_control());
        assert_eq!(provider.max_tokens(), 4096);
        assert!((provider.temperature() - 0.7).abs() < 0.001);
    }

    #[test]
    fn test_provider_default_values() {
        let provider = AzureProvider::new(
            "https://test.azure.com".to_string(),
            "key".to_string(),
            "model".to_string(),
            None,
            None, // No max_tokens
            None, // No temperature
        )
        .unwrap();

        // Should use defaults
        assert_eq!(provider.max_tokens(), 16000);
        assert!((provider.temperature() - 0.1).abs() < 0.001);
    }

    #[test]
    fn test_provider_with_custom_name() {
        let provider = AzureProvider::new_with_name(
            "my-azure-provider".to_string(),
            "https://test.azure.com".to_string(),
            "key".to_string(),
            "model".to_string(),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(provider.name(), "my-azure-provider");
    }

    // ==================== Error Event Parsing Tests ====================

    #[test]
    fn test_stream_error_parsing() {
        let error_json = r#"{
            "type": "error",
            "error": {
                "type": "rate_limit_error",
                "message": "Rate limit exceeded"
            }
        }"#;

        let event: AnthropicStreamEvent = serde_json::from_str(error_json).unwrap();
        assert_eq!(event.event_type, "error");
        assert!(event.error.is_some());
        let err = event.error.unwrap();
        assert_eq!(err.error_type, "rate_limit_error");
        assert_eq!(err.message, "Rate limit exceeded");
    }

    #[test]
    fn test_stream_event_with_usage() {
        let event_json = r#"{
            "type": "message_delta",
            "usage": {"input_tokens": 100, "output_tokens": 50}
        }"#;

        let event: AnthropicStreamEvent = serde_json::from_str(event_json).unwrap();
        assert_eq!(event.event_type, "message_delta");
        assert!(event.usage.is_some());
        let usage = event.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
    }

    #[test]
    fn test_stream_content_block_stop_parsing() {
        let event_json = r#"{
            "type": "content_block_stop",
            "index": 0
        }"#;

        let event: AnthropicStreamEvent = serde_json::from_str(event_json).unwrap();
        assert_eq!(event.event_type, "content_block_stop");
    }

    #[test]
    fn test_stream_message_stop_parsing() {
        let event_json = r#"{
            "type": "message_stop"
        }"#;

        let event: AnthropicStreamEvent = serde_json::from_str(event_json).unwrap();
        assert_eq!(event.event_type, "message_stop");
    }
}
