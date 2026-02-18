pub mod stdio;

use anyhow::Result;
use async_trait::async_trait;

use crate::jsonrpc::{JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};

/// Transport layer for MCP communication.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Send a JSON-RPC request and wait for the response.
    async fn send_request(&mut self, request: JsonRpcRequest) -> Result<JsonRpcResponse>;

    /// Send a JSON-RPC notification (no response expected).
    async fn send_notification(&mut self, notification: JsonRpcNotification) -> Result<()>;

    /// Shut down the transport (kill subprocess, close streams).
    async fn shutdown(&mut self) -> Result<()>;
}
