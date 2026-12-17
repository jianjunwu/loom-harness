use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tempfile::tempdir;
use vt100::Parser;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROWS: u16 = 30;
const COLS: u16 = 100;
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

fn sse_text(text: &str) -> ResponseTemplate {
    let body = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
}

async fn mount_server(text: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_text(text))
        .mount(&server)
        .await;
    server
}

struct PtyHarness {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    workspace: std::path::PathBuf,
}

impl PtyHarness {
    async fn new(assistant_text: &str) -> (Self, MockServer) {
        let server = mount_server(assistant_text).await;
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config/loom");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let config = format!(
            r#"
model = "mock-model"
permission_mode = "bypass"

[ui]
theme = "dark"

[providers.mock]
kind = "openai-compatible"
base_url = "{}"
api_key_env = "TEST_API_KEY"

[[providers.mock.models]]
id = "mock-model"
"#,
            server.uri()
        );
        std::fs::write(config_dir.join("config.toml"), config).unwrap();
        (
            Self {
                _dir: dir,
                home,
                config_dir,
                workspace,
            },
            server,
        )
    }

    fn command(&self, args: &[&str]) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_loom"));
        cmd.args(args);
        cmd.cwd(&self.workspace);
        cmd.env("HOME", &self.home);
        cmd.env("LOOM_CONFIG_DIR", &self.config_dir);
        cmd.env("TERM", "xterm-256color");
        cmd.env("TEST_API_KEY", "test-key");
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "LOOM_MODEL",
            "LOOM_PROVIDER",
            "LOOM_BASE_URL",
        ] {
            cmd.env_remove(key);
        }
        cmd
    }
}

struct PtyChild {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    raw: Vec<u8>,
    parser: Parser,
}

impl PtyChild {
    fn spawn(harness: &PtyHarness, args: &[&str]) -> Self {
        let pty_system = NativePtySystem::default();
        let pair = pty_system
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let child = pair.slave.spawn_command(harness.command(args)).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if tx.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            writer,
            rx,
            raw: Vec::new(),
            parser: Parser::new(ROWS, COLS, 0),
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }

    fn drain(&mut self, timeout: Duration) {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => self.feed(chunk),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        }
    }

    fn feed(&mut self, chunk: Vec<u8>) {
        self.parser.process(&chunk);
        self.raw.extend_from_slice(&chunk);
    }

    fn screen_text(&self) -> String {
        self.parser.screen().contents()
    }

    fn wait_for_screen(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if self.screen_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for `{needle}` on screen:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    fn wait_for_exit(&mut self) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            self.drain(Duration::from_millis(50));
            if let Some(status) = self.child.try_wait().unwrap() {
                // Collect any remaining output flushed before exit.
                while let Ok(chunk) = self.rx.recv_timeout(Duration::from_millis(100)) {
                    self.feed(chunk);
                }
                return status;
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!(
            "timed out waiting for loom to exit:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[tokio::test]
async fn tui_renders_answers_prompt_and_restores_terminal_on_quit() {
    let (harness, _server) = PtyHarness::new("PTY_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    // Initial frame renders the footer with the configured model.
    pty.wait_for_screen("mock-model");

    pty.send(b"hello from pty\r");
    pty.wait_for_screen("PTY_ANSWER_OK");

    // Ctrl+D quits from the composer.
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        String::from_utf8_lossy(&pty.raw)
    );
    let raw = String::from_utf8_lossy(&pty.raw);
    assert!(
        raw.contains("\x1b[?1049h"),
        "TUI did not enter the alternate screen"
    );
    assert!(
        raw.contains("\x1b[?1049l"),
        "TUI did not leave the alternate screen before exit"
    );
}

#[tokio::test]
async fn repl_flag_stays_on_line_repl_in_a_terminal() {
    let (harness, _server) = PtyHarness::new("UNUSED_REPLY").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--repl", "--workspace", &workspace_arg]);

    pty.wait_for_screen("model mock-model");
    pty.send(b"/quit\n");
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom --repl exited with {status:?}\nraw tail:\n{}",
        String::from_utf8_lossy(&pty.raw)
    );
    let raw = String::from_utf8_lossy(&pty.raw);
    assert!(
        !raw.contains("\x1b[?1049h"),
        "--repl must not enter the alternate screen"
    );
}
