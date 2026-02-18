pub mod jsonrpc;
pub mod transport;
pub mod client;
pub mod manager;

pub use client::McpClient;
pub use manager::McpManager;

/// Configuration for a single MCP server connection.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub timeout_seconds: u64,
}
