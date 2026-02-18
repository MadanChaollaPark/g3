use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{debug, warn};

use crate::jsonrpc::{JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
use crate::transport::McpTransport;

/// Stdio-based MCP transport that spawns a server subprocess.
pub struct StdioTransport {
    child: Child,
    stdin: tokio::process::ChildStdin,
    reader: BufReader<tokio::process::ChildStdout>,
}

impl StdioTransport {
    /// Spawn the MCP server process and return a transport.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &std::collections::HashMap<String, String>,
    ) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn MCP server: {} {:?}", command, args))?;

        let stdin = child.stdin.take().context("Failed to capture MCP server stdin")?;
        let stdout = child.stdout.take().context("Failed to capture MCP server stdout")?;
        let reader = BufReader::new(stdout);

        debug!("Spawned MCP server process: {} {:?}", command, args);

        Ok(Self {
            child,
            stdin,
            reader,
        })
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn send_request(&mut self, request: JsonRpcRequest) -> Result<JsonRpcResponse> {
        // Serialize and write the request as a single line
        let mut json = serde_json::to_string(&request)
            .context("Failed to serialize JSON-RPC request")?;
        json.push('\n');

        debug!("MCP -> {}", json.trim());

        self.stdin
            .write_all(json.as_bytes())
            .await
            .context("Failed to write to MCP server stdin")?;
        self.stdin
            .flush()
            .await
            .context("Failed to flush MCP server stdin")?;

        // Read lines until we get a response matching our request id
        loop {
            let mut line = String::new();
            let bytes_read = self
                .reader
                .read_line(&mut line)
                .await
                .context("Failed to read from MCP server stdout")?;

            if bytes_read == 0 {
                anyhow::bail!("MCP server closed stdout (process exited)");
            }

            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            debug!("MCP <- {}", line);

            // Try to parse as a JSON-RPC response
            match serde_json::from_str::<JsonRpcResponse>(line) {
                Ok(response) => {
                    // Check if this response matches our request
                    if response.id == Some(request.id.clone()) {
                        return Ok(response);
                    }
                    // Response for a different request — skip (shouldn't happen in serial mode)
                    debug!("Received response for different request id, skipping");
                }
                Err(_) => {
                    // Could be a notification from the server — skip it
                    debug!("Received non-response message from MCP server, skipping");
                }
            }
        }
    }

    async fn send_notification(&mut self, notification: JsonRpcNotification) -> Result<()> {
        let mut json = serde_json::to_string(&notification)
            .context("Failed to serialize JSON-RPC notification")?;
        json.push('\n');

        debug!("MCP -> {}", json.trim());

        self.stdin
            .write_all(json.as_bytes())
            .await
            .context("Failed to write notification to MCP server stdin")?;
        self.stdin
            .flush()
            .await
            .context("Failed to flush MCP server stdin")?;

        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        // Try to kill the process gracefully
        if let Err(e) = self.child.kill().await {
            warn!("Failed to kill MCP server process: {}", e);
        }
        Ok(())
    }
}
