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
const EXIT_IDLE_GRACE: Duration = Duration::from_millis(150);
const ABORT_DRAIN_GRACE: Duration = Duration::from_millis(100);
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

/// Incremental UTF-8 decoder for streamed tool output: bytes are decoded as
/// soon as a complete scalar value is available, while an incomplete trailing
/// multi-byte sequence stays buffered across coalescing flushes. Lossy
/// replacement is applied only when the stream ends.
struct Utf8Decoder {
    bytes: Vec<u8>,
    text: String,
}

impl Utf8Decoder {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            text: String::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        self.decode_valid();
    }

    fn buffered_len(&self) -> usize {
        self.bytes.len() + self.text.len()
    }

    fn decode_valid(&mut self) {
        let mut consumed = 0usize;
        loop {
            if consumed >= self.bytes.len() {
                break;
            }
            match std::str::from_utf8(&self.bytes[consumed..]) {
                Ok(valid) => {
                    self.text.push_str(valid);
                    consumed = self.bytes.len();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid =
                            std::str::from_utf8(&self.bytes[consumed..consumed + valid_up_to])
                                .expect("valid_up_to prefix is valid UTF-8");
                        self.text.push_str(valid);
                    }
                    consumed += valid_up_to;
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.text.push('\u{FFFD}');
                            consumed += invalid_len;
                        }
                        None => break,
                    }
                }
            }
        }
        if consumed > 0 {
            self.bytes.drain(..consumed);
        }
    }

    fn finish(&mut self) {
        self.decode_valid();
        if !self.bytes.is_empty() {
            self.text.push_str(&String::from_utf8_lossy(&self.bytes));
            self.bytes.clear();
        }
    }

    fn take_text(&mut self) -> String {
        std::mem::take(&mut self.text)
    }
}

fn flush_pending(ctx: &ToolContext, decoder: &mut Utf8Decoder, kind: &str) {
    decoder.decode_valid();
    let delta = decoder.take_text();
    if delta.is_empty() {
        return;
    }
    ctx.emit_update(serde_json::json!({"kind": kind, "delta": delta}));
}

fn flush_pending_final(ctx: &ToolContext, decoder: &mut Utf8Decoder, kind: &str) {
    decoder.finish();
    let delta = decoder.take_text();
    if delta.is_empty() {
        return;
    }
    ctx.emit_update(serde_json::json!({"kind": kind, "delta": delta}));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortReason {
    Timeout,
    Cancelled,
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Negative pid signals the whole process group created with
        // `process_group(0)`, so descendants that keep pipes open die too.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    kill_process_group(pid);
    let _ = child.start_kill();
    let _ = child.wait().await;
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
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return ToolResult::error(format!("failed to run command: {err}")),
        };
        let pid = child.id();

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
        let mut out_decoder = Utf8Decoder::new();
        let mut err_decoder = Utf8Decoder::new();
        let mut readers_open = true;
        let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
        let mut abort: Option<AbortReason> = None;
        let mut idle_deadline: Option<tokio::time::Instant> = None;
        let timeout_secs = args.timeout;
        let timeout_fut = async {
            match timeout_secs {
                Some(secs) => Delay::new(Duration::from_secs(secs)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout_fut);

        loop {
            if abort.is_some() || (!readers_open && exit.is_some()) {
                break;
            }
            tokio::select! {
                chunk = rx.recv(), if readers_open => match chunk {
                    Some((kind, bytes)) => {
                        if exit.is_some() {
                            // Bounded idle grace: background descendants may
                            // still be streaming briefly after the direct shell
                            // exits, but an idle pipe holder must not hang us.
                            idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                        }
                        match kind {
                            0 => {
                                stdout_bytes.extend_from_slice(&bytes);
                                out_decoder.push(&bytes);
                                if out_decoder.buffered_len() >= FLUSH_THRESHOLD_BYTES {
                                    flush_pending(&ctx, &mut out_decoder, STDOUT_KIND);
                                }
                            }
                            1 => {
                                stderr_bytes.extend_from_slice(&bytes);
                                err_decoder.push(&bytes);
                                if err_decoder.buffered_len() >= FLUSH_THRESHOLD_BYTES {
                                    flush_pending(&ctx, &mut err_decoder, STDERR_KIND);
                                }
                            }
                            _ => {}
                        }
                    }
                    None => {
                        readers_open = false;
                        idle_deadline = None;
                        flush_pending_final(&ctx, &mut out_decoder, STDOUT_KIND);
                        flush_pending_final(&ctx, &mut err_decoder, STDERR_KIND);
                    }
                },
                status = child.wait(), if exit.is_none() => {
                    exit = Some(status);
                    if readers_open {
                        idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                    }
                }
                _ = tokio::time::sleep_until(idle_deadline.unwrap_or_else(tokio::time::Instant::now)), if idle_deadline.is_some() => {
                    while let Ok((kind, bytes)) = rx.try_recv() {
                        match kind {
                            0 => {
                                stdout_bytes.extend_from_slice(&bytes);
                                out_decoder.push(&bytes);
                            }
                            1 => {
                                stderr_bytes.extend_from_slice(&bytes);
                                err_decoder.push(&bytes);
                            }
                            _ => {}
                        }
                    }
                    kill_process_group(pid);
                    readers_open = false;
                    idle_deadline = None;
                    flush_pending_final(&ctx, &mut out_decoder, STDOUT_KIND);
                    flush_pending_final(&ctx, &mut err_decoder, STDERR_KIND);
                }
                _ = ticker.tick() => {
                    flush_pending(&ctx, &mut out_decoder, STDOUT_KIND);
                    flush_pending(&ctx, &mut err_decoder, STDERR_KIND);
                }
                _ = &mut timeout_fut => {
                    abort = Some(AbortReason::Timeout);
                }
                _ = ctx.cancel.cancelled() => {
                    abort = Some(AbortReason::Cancelled);
                }
            }
        }

        if let Some(reason) = abort {
            terminate_child(&mut child, pid).await;
            let drain = async {
                while let Some((kind, bytes)) = rx.recv().await {
                    match kind {
                        0 => {
                            stdout_bytes.extend_from_slice(&bytes);
                            out_decoder.push(&bytes);
                        }
                        1 => {
                            stderr_bytes.extend_from_slice(&bytes);
                            err_decoder.push(&bytes);
                        }
                        _ => {}
                    }
                }
            };
            let _ = tokio::time::timeout(ABORT_DRAIN_GRACE, drain).await;
            flush_pending_final(&ctx, &mut out_decoder, STDOUT_KIND);
            flush_pending_final(&ctx, &mut err_decoder, STDERR_KIND);
            let partial = build_text(&stdout_bytes, &stderr_bytes);
            let header = match reason {
                AbortReason::Timeout => format!(
                    "command timed out after {}s",
                    timeout_secs.unwrap_or_default()
                ),
                AbortReason::Cancelled => "command cancelled".to_string(),
            };
            return if partial == "(no output)" {
                ToolResult::error(header)
            } else {
                ToolResult::error(format!("{header}\n{partial}"))
            };
        }

        flush_pending_final(&ctx, &mut out_decoder, STDOUT_KIND);
        flush_pending_final(&ctx, &mut err_decoder, STDERR_KIND);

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
