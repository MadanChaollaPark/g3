use anyhow::{Context, Result};
use serde_json::json;
use tracing::{debug, info};

use crate::jsonrpc::{JsonRpcNotification, JsonRpcRequest};
use crate::transport::McpTransport;
use crate::transport::stdio::StdioTransport;
use crate::McpServerConfig;

/// Represents a tool definition from an MCP server.
#[derive(Debug, Clone)]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// MCP client managing a single server connection.
pub struct McpClient {
    config: McpServerConfig,
    transport: Option<StdioTransport>,
    tools: Vec<McpToolDef>,
    next_id: i64,
}

impl McpClient {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            transport: None,
            tools: Vec::new(),
            next_id: 1,
        }
    }

    fn next_request_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Connect to the MCP server: spawn process, run initialize handshake.
    pub async fn connect(&mut self) -> Result<()> {
        info!("Connecting to MCP server: {}", self.config.name);

        let transport = StdioTransport::spawn(
            &self.config.command,
            &self.config.args,
            &self.config.env,
        )?;
        self.transport = Some(transport);

        self.initialize().await?;
        self.list_tools().await?;

        info!(
            "MCP server '{}' connected with {} tools",
            self.config.name,
            self.tools.len()
        );
        Ok(())
    }

    /// Send the MCP `initialize` request and `initialized` notification.
    async fn initialize(&mut self) -> Result<()> {
        let id = self.next_request_id();
        let transport = self.transport.as_mut().context("Not connected")?;
        let request = JsonRpcRequest::new(
            id,
            "initialize",
            Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "g3",
                    "version": "0.1.0"
                }
            })),
        );

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(self.config.timeout_seconds),
            transport.send_request(request),
        )
        .await
        .context("MCP initialize timed out")?
        .context("MCP initialize failed")?;

        if let Some(error) = response.error {
            anyhow::bail!(
                "MCP initialize error: {} (code {})",
                error.message,
                error.code
            );
        }

        debug!(
            "MCP server '{}' initialized: {:?}",
            self.config.name, response.result
        );

        // Send initialized notification
        let notification = JsonRpcNotification::new("notifications/initialized", None);
        transport
            .send_notification(notification)
            .await
            .context("Failed to send initialized notification")?;

        Ok(())
    }

    /// Fetch the tool list from the server.
    async fn list_tools(&mut self) -> Result<()> {
        let id = self.next_request_id();
        let transport = self.transport.as_mut().context("Not connected")?;
        let request = JsonRpcRequest::new(id, "tools/list", None);

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(self.config.timeout_seconds),
            transport.send_request(request),
        )
        .await
        .context("MCP tools/list timed out")?
        .context("MCP tools/list failed")?;

        if let Some(error) = response.error {
            anyhow::bail!(
                "MCP tools/list error: {} (code {})",
                error.message,
                error.code
            );
        }

        let result = response.result.unwrap_or(json!({}));
        let tools_array = result
            .get("tools")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();

        self.tools.clear();
        for tool_value in tools_array {
            let name = tool_value
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("unknown")
                .to_string();
            let description = tool_value
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = tool_value
                .get("inputSchema")
                .cloned()
                .unwrap_or(json!({"type": "object", "properties": {}}));

            self.tools.push(McpToolDef {
                name,
                description,
                input_schema,
            });
        }

        debug!(
            "MCP server '{}' has {} tools: {:?}",
            self.config.name,
            self.tools.len(),
            self.tools.iter().map(|t| &t.name).collect::<Vec<_>>()
        );

        Ok(())
    }

    /// Get the cached list of tools from this server.
    pub fn get_tools(&self) -> &[McpToolDef] {
        &self.tools
    }

    /// Get the server name.
    pub fn server_name(&self) -> &str {
        &self.config.name
    }

    /// Call a tool on the MCP server.
    pub async fn call_tool(
        &mut self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<String> {
        let id = self.next_request_id();
        let transport = self.transport.as_mut().context("Not connected")?;
        let request = JsonRpcRequest::new(
            id,
            "tools/call",
            Some(json!({
                "name": tool_name,
                "arguments": arguments,
            })),
        );

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(self.config.timeout_seconds),
            transport.send_request(request),
        )
        .await
        .context("MCP tools/call timed out")?
        .context("MCP tools/call failed")?;

        if let Some(error) = response.error {
            anyhow::bail!(
                "MCP tool call error: {} (code {})",
                error.message,
                error.code
            );
        }

        // Extract text content from the response
        let result = response.result.unwrap_or(json!({}));
        let content = result
            .get("content")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();

        let mut output_parts = Vec::new();
        for item in &content {
            if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                output_parts.push(text.to_string());
            }
        }

        if output_parts.is_empty() {
            // Fallback: return the raw result JSON
            Ok(serde_json::to_string_pretty(&result)?)
        } else {
            Ok(output_parts.join("\n"))
        }
    }

    /// Gracefully shut down the connection.
    pub async fn shutdown(&mut self) -> Result<()> {
        if let Some(ref mut transport) = self.transport {
            transport.shutdown().await?;
        }
        self.transport = None;
        info!("MCP server '{}' disconnected", self.config.name);
        Ok(())
    }
}
