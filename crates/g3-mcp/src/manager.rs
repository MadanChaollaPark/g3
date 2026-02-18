use anyhow::Result;
use g3_providers::Tool;
use tracing::{info, warn};

use crate::client::McpClient;
use crate::McpServerConfig;

/// Prefix used for MCP tool namespacing.
const MCP_PREFIX: &str = "mcp__";

/// Separator between server name and tool name in namespaced tool names.
const MCP_SEPARATOR: &str = "__";

/// Orchestrates multiple MCP server connections.
pub struct McpManager {
    clients: Vec<McpClient>,
}

impl McpManager {
    /// Create a new McpManager and connect to all configured servers.
    pub async fn initialize(configs: Vec<McpServerConfig>) -> Result<Self> {
        let mut clients = Vec::new();

        for config in configs {
            let name = config.name.clone();
            let mut client = McpClient::new(config);
            match client.connect().await {
                Ok(()) => {
                    info!("MCP server '{}' connected successfully", name);
                    clients.push(client);
                }
                Err(e) => {
                    warn!("Failed to connect to MCP server '{}': {}", name, e);
                    // Continue without this server
                }
            }
        }

        info!(
            "MCP manager initialized with {}/{} servers",
            clients.len(),
            clients.len()
        );

        Ok(Self { clients })
    }

    /// Return namespaced G3 `Tool` definitions from all connected servers.
    pub fn get_all_tools(&self) -> Vec<Tool> {
        let mut tools = Vec::new();

        for client in &self.clients {
            let server_name = client.server_name();
            for tool_def in client.get_tools() {
                let namespaced_name =
                    format!("{}{}{}{}", MCP_PREFIX, server_name, MCP_SEPARATOR, tool_def.name);

                tools.push(Tool {
                    name: namespaced_name,
                    description: format!(
                        "[MCP: {}] {}",
                        server_name, tool_def.description
                    ),
                    input_schema: tool_def.input_schema.clone(),
                });
            }
        }

        tools
    }

    /// Check if a tool name is an MCP-namespaced tool.
    pub fn is_mcp_tool(name: &str) -> bool {
        name.starts_with(MCP_PREFIX)
    }

    /// Parse a namespaced tool name into (server_name, tool_name).
    fn parse_tool_name(namespaced: &str) -> Option<(String, String)> {
        let without_prefix = namespaced.strip_prefix(MCP_PREFIX)?;
        // Find the first __ separator after the prefix
        let sep_idx = without_prefix.find(MCP_SEPARATOR)?;
        let server_name = &without_prefix[..sep_idx];
        let tool_name = &without_prefix[sep_idx + MCP_SEPARATOR.len()..];
        if server_name.is_empty() || tool_name.is_empty() {
            return None;
        }
        Some((server_name.to_string(), tool_name.to_string()))
    }

    /// Route a tool call to the correct MCP server client.
    pub async fn execute_tool_call(
        &mut self,
        namespaced_name: &str,
        arguments: serde_json::Value,
    ) -> Result<String> {
        let (server_name, tool_name) = Self::parse_tool_name(namespaced_name)
            .ok_or_else(|| anyhow::anyhow!("Invalid MCP tool name: {}", namespaced_name))?;

        let client = self
            .clients
            .iter_mut()
            .find(|c| c.server_name() == server_name)
            .ok_or_else(|| {
                anyhow::anyhow!("MCP server '{}' not found or not connected", server_name)
            })?;

        client.call_tool(&tool_name, arguments).await
    }

    /// Shut down all MCP server connections.
    pub async fn shutdown_all(&mut self) {
        for client in &mut self.clients {
            if let Err(e) = client.shutdown().await {
                warn!(
                    "Error shutting down MCP server '{}': {}",
                    client.server_name(),
                    e
                );
            }
        }
        self.clients.clear();
    }

    /// Number of connected servers.
    pub fn server_count(&self) -> usize {
        self.clients.len()
    }

    /// Total number of tools across all servers.
    pub fn tool_count(&self) -> usize {
        self.clients.iter().map(|c| c.get_tools().len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_mcp_tool() {
        assert!(McpManager::is_mcp_tool("mcp__filesystem__read_file"));
        assert!(McpManager::is_mcp_tool("mcp__github__list_repos"));
        assert!(!McpManager::is_mcp_tool("shell"));
        assert!(!McpManager::is_mcp_tool("read_file"));
        assert!(!McpManager::is_mcp_tool("mcp_notvalid"));
    }

    #[test]
    fn test_parse_tool_name() {
        let result = McpManager::parse_tool_name("mcp__filesystem__read_file");
        assert_eq!(
            result,
            Some(("filesystem".to_string(), "read_file".to_string()))
        );

        let result = McpManager::parse_tool_name("mcp__github__list_repos");
        assert_eq!(
            result,
            Some(("github".to_string(), "list_repos".to_string()))
        );

        // Tool name with underscores
        let result = McpManager::parse_tool_name("mcp__my_server__my_cool_tool");
        assert_eq!(
            result,
            Some(("my_server".to_string(), "my_cool_tool".to_string()))
        );

        // Invalid names
        assert_eq!(McpManager::parse_tool_name("shell"), None);
        assert_eq!(McpManager::parse_tool_name("mcp__"), None);
        assert_eq!(McpManager::parse_tool_name("mcp____"), None);
    }

    #[test]
    fn test_tool_namespacing_roundtrip() {
        // Simulate what get_all_tools does
        let server_name = "filesystem";
        let tool_name = "read_file";
        let namespaced = format!("mcp__{}__{}",server_name, tool_name);

        let (parsed_server, parsed_tool) = McpManager::parse_tool_name(&namespaced).unwrap();
        assert_eq!(parsed_server, server_name);
        assert_eq!(parsed_tool, tool_name);
    }
}
