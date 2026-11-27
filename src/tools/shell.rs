//! Shell command execution tool.
//!
//! Allows the agent to run shell commands on the host system.
//! Always requires approval (configurable via ApprovalGate).

use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;

use crate::process_registry::ProcessRegistry;

use super::safety::{scrub_sensitive_env, truncate_utf8_bytes};
use super::{Tool, ToolCategory, ToolContext, ToolOutput};

/// Default command timeout in seconds
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Maximum command timeout in seconds
const MAX_TIMEOUT_SECS: u64 = 300;

/// Maximum output size before truncation (bytes)
const MAX_OUTPUT_BYTES: usize = 100_000;

pub struct ShellTool {
    process_registry: Arc<ProcessRegistry>,
}

impl ShellTool {
    pub fn new(process_registry: Arc<ProcessRegistry>) -> Self {
        Self { process_registry }
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command on the host system. Returns stdout, stderr, and exit code. \
         Use this for system operations, file manipulation, git commands, package management, etc."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to execute (passed to /bin/sh -c)"
                },
                "working_directory": {
                    "type": "string",
                    "description": "Working directory for the command (defaults to agent's working directory)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 30, max: 300)"
                },
                "background": {
                    "type": "boolean",
                    "description": "When true, start the command as a tracked background process and return immediately"
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, params: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let command = match params["command"].as_str() {
            Some(cmd) => cmd,
            None => return Ok(ToolOutput::Error("Missing 'command' parameter".to_string())),
        };

        let working_dir = params["working_directory"]
            .as_str()
            .unwrap_or(&ctx.working_directory);

        let timeout_secs = params["timeout_secs"]
            .as_u64()
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(MAX_TIMEOUT_SECS);
        let background = params["background"].as_bool().unwrap_or(false);

        if background {
            let process = self.process_registry.start(command, working_dir).await?;
            tracing::info!(
                "ShellTool started background process {} (pid: {:?})",
                process.id,
                process.pid
            );
            return Ok(ToolOutput::Json(serde_json::json!({
                "started": true,
                "background": true,
                "process": process,
            })));
        }

        tracing::info!(
            "ShellTool executing: {} (cwd: {}, timeout: {}s)",
            command,
            working_dir,
            timeout_secs
        );

        // Execute command with scrubbed host secrets and kill-on-drop so timeouts don't orphan children
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(working_dir)
            .kill_on_drop(true);
        scrub_sensitive_env(&mut cmd);

        let result = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await;

        match result {
            Ok(Ok(output)) => {
                let mut stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let mut stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let exit_code = output.status.code().unwrap_or(-1);

                // Truncate safely on UTF-8 char boundaries if too large
                if stdout.len() > MAX_OUTPUT_BYTES {
                    let keep = truncate_utf8_bytes(&stdout, MAX_OUTPUT_BYTES).len();
                    stdout.truncate(keep);
                    stdout.push_str("\n[stdout truncated]");
                }
                if stderr.len() > MAX_OUTPUT_BYTES {
                    let keep = truncate_utf8_bytes(&stderr, MAX_OUTPUT_BYTES).len();
                    stderr.truncate(keep);
                    stderr.push_str("\n[stderr truncated]");
                }

                let mut result_text = String::new();
                result_text.push_str(&format!("Exit code: {}\n", exit_code));

                if !stdout.is_empty() {
                    result_text.push_str(&format!("\n--- stdout ---\n{}", stdout));
                }
                if !stderr.is_empty() {
                    result_text.push_str(&format!("\n--- stderr ---\n{}", stderr));
                }

                if exit_code == 0 {
                    Ok(ToolOutput::Text(result_text))
                } else {
                    // Still return the output even on non-zero exit — the agent needs to see errors
                    Ok(ToolOutput::Text(result_text))
                }
            }
            Ok(Err(e)) => Ok(ToolOutput::Error(format!(
                "Failed to execute command: {}",
                e
            ))),
            Err(_) => Ok(ToolOutput::Error(format!(
                "Command timed out after {} seconds",
                timeout_secs
            ))),
        }
    }

    fn requires_approval(&self) -> bool {
        true
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new(Arc::new(ProcessRegistry::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> ToolContext {
        ToolContext {
            working_directory: "/tmp".to_string(),
            username: "test".to_string(),
            conversation_id: None,
            autonomous: false,
            auto_approve_local: false,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            outbound_action_rate_limit: None,
            generation_observer: None,
        }
    }

    #[tokio::test]
    async fn test_echo_command() {
        let tool = ShellTool::new(Arc::new(ProcessRegistry::new()));
        let params = serde_json::json!({"command": "echo hello"});
        let result = tool.execute(params, &test_ctx()).await.unwrap();

        match result {
            ToolOutput::Text(text) => {
                assert!(text.contains("Exit code: 0"));
                assert!(text.contains("hello"));
            }
            other => panic!("Expected Text, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_failing_command() {
        let tool = ShellTool::new(Arc::new(ProcessRegistry::new()));
        let params = serde_json::json!({"command": "false"});
        let result = tool.execute(params, &test_ctx()).await.unwrap();

        match result {
            ToolOutput::Text(text) => {
                assert!(!text.contains("Exit code: 0"));
            }
            other => panic!("Expected Text, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_missing_command_param() {
        let tool = ShellTool::new(Arc::new(ProcessRegistry::new()));
        let params = serde_json::json!({});
        let result = tool.execute(params, &test_ctx()).await.unwrap();
        assert!(matches!(result, ToolOutput::Error(_)));
    }

    #[test]
    fn test_requires_approval() {
        let tool = ShellTool::new(Arc::new(ProcessRegistry::new()));
        assert!(tool.requires_approval());
    }

    #[test]
    fn test_schema_has_command() {
        let tool = ShellTool::new(Arc::new(ProcessRegistry::new()));
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["command"].is_object());
        assert!(schema["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("command")));
    }
}
