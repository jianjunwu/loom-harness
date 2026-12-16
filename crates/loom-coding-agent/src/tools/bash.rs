use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use futures_timer::Delay;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args, schema_for};
use schemars::JsonSchema;
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const MAX_OUTPUT_CHARS: usize = 30_000;
const COALESCE_WINDOW: Duration = Duration::from_millis(30);
const FLUSH_THRESHOLD_BYTES: usize = 16 * 1024;
const STDOUT_KIND: &str = "stdout_delta";
const STDERR_KIND: &str = "stderr_delta";

#[derive(Debug, Deserialize, JsonSchema)]
struct BashArgs {
    #[schemars(description = "Shell command to run with `sh -c` in the workspace root")]
    command: String,
    #[schemars(description = "Optional timeout in seconds")]
    timeout: Option<u64>,
}

pub struct BashTool {
    root: PathBuf,
}

impl BashTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    kind: u8,
    tx: mpsc::UnboundedSender<(u8, Vec<u8>)>,
) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send((kind, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn flush_pending(ctx: &ToolContext, pending: &mut Vec<u8>, kind: &str) {
    if pending.is_empty() {
        return;
    }
    let delta = String::from_utf8_lossy(pending).into_owned();
    pending.clear();
    ctx.emit_update(serde_json::json!({"kind": kind, "delta": delta}));
}

fn build_text(stdout_bytes: &[u8], stderr_bytes: &[u8]) -> String {
    let stdout_cow = String::from_utf8_lossy(stdout_bytes);
    let stderr_cow = String::from_utf8_lossy(stderr_bytes);
    let stdout = trim_trailing_newlines(&stdout_cow);
    let stderr = trim_trailing_newlines(&stderr_cow);
    let mut text = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::from("(no output)"),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    if text.chars().count() > MAX_OUTPUT_CHARS {
        let truncated: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        text = format!("{truncated}\n... (output truncated)");
    }
    text
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command with `sh -c` in the workspace root and return its combined stdout and stderr."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<BashArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<BashArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return ToolResult::error(format!("failed to run command: {err}")),
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
        if let Some(stdout) = child.stdout.take() {
            spawn_reader(stdout, 0, tx.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_reader(stderr, 1, tx.clone());
        }
        drop(tx);

        let mut ticker = tokio::time::interval(COALESCE_WINDOW);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut stdout_bytes: Vec<u8> = Vec::new();
        let mut stderr_bytes: Vec<u8> = Vec::new();
        let mut pending_out: Vec<u8> = Vec::new();
        let mut pending_err: Vec<u8> = Vec::new();
        let mut readers_open = true;
        let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
        let timeout_secs = args.timeout;
        let timeout_fut = async {
            match timeout_secs {
                Some(secs) => Delay::new(Duration::from_secs(secs)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout_fut);

        loop {
            if !readers_open && exit.is_some() {
                break;
            }
            tokio::select! {
                chunk = rx.recv(), if readers_open => match chunk {
                    Some((0, bytes)) => {
                        stdout_bytes.extend_from_slice(&bytes);
                        pending_out.extend_from_slice(&bytes);
                        if pending_out.len() >= FLUSH_THRESHOLD_BYTES {
                            flush_pending(&ctx, &mut pending_out, STDOUT_KIND);
                        }
                    }
                    Some((1, bytes)) => {
                        stderr_bytes.extend_from_slice(&bytes);
                        pending_err.extend_from_slice(&bytes);
                        if pending_err.len() >= FLUSH_THRESHOLD_BYTES {
                            flush_pending(&ctx, &mut pending_err, STDERR_KIND);
                        }
                    }
                    Some(_) => {}
                    None => {
                        readers_open = false;
                        flush_pending(&ctx, &mut pending_out, STDOUT_KIND);
                        flush_pending(&ctx, &mut pending_err, STDERR_KIND);
                    }
                },
                status = child.wait(), if exit.is_none() => {
                    exit = Some(status);
                }
                _ = ticker.tick() => {
                    flush_pending(&ctx, &mut pending_out, STDOUT_KIND);
                    flush_pending(&ctx, &mut pending_err, STDERR_KIND);
                }
                _ = &mut timeout_fut => {
                    return ToolResult::error(format!(
                        "command timed out after {}s",
                        timeout_secs.unwrap_or_default()
                    ));
                }
                _ = ctx.cancel.cancelled() => {
                    return ToolResult::error("command cancelled");
                }
            }
        }

        flush_pending(&ctx, &mut pending_out, STDOUT_KIND);
        flush_pending(&ctx, &mut pending_err, STDERR_KIND);

        let status = match exit {
            Some(Ok(status)) => status,
            Some(Err(err)) => return ToolResult::error(format!("failed to run command: {err}")),
            None => return ToolResult::error("failed to run command: no exit status"),
        };
        let text = build_text(&stdout_bytes, &stderr_bytes);
        if status.success() {
            ToolResult::text(text)
        } else {
            match status.code() {
                Some(code) => ToolResult::error(format!("{text}\n(exit code {code})")),
                None => ToolResult::error(format!("{text}\n(exit code unknown)")),
            }
        }
    }
}
