use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use tempfile::tempdir;
use vt100::Parser;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROWS: u16 = 30;
const COLS: u16 = 100;
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

fn sse_text(text: &str) -> ResponseTemplate {
    let content = serde_json::to_string(text).unwrap();
    let body = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{content}}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
}

async fn mount_server(text: &str, delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    let template = if delay.is_zero() {
        sse_text(text)
    } else {
        sse_text(text).set_delay(delay)
    };
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(template)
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
        Self::new_delayed(assistant_text, Duration::ZERO).await
    }

    async fn new_delayed(assistant_text: &str, delay: Duration) -> (Self, MockServer) {
        Self::new_with_notifications(assistant_text, delay, "").await
    }

    async fn new_with_notifications(
        assistant_text: &str,
        delay: Duration,
        notifications: &str,
    ) -> (Self, MockServer) {
        let server = mount_server(assistant_text, delay).await;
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
{notifications}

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
            "TERM_PROGRAM",
            "WT_SESSION",
            "TMUX",
            "STY",
            "ZELLIJ",
            "ZELLIJ_SESSION_NAME",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
        ] {
            cmd.env_remove(key);
        }
        cmd
    }
}

struct PtyChild {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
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
        let master = pair.master;
        let mut reader = master.try_clone_reader().unwrap();
        let writer = master.take_writer().unwrap();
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
            master,
            writer,
            rx,
            raw: Vec::new(),
            parser: Parser::new(ROWS, COLS, 2000),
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

    fn resize(&mut self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        self.parser.set_size(rows, cols);
    }

    fn screen_text(&self) -> String {
        self.parser.screen().contents()
    }

    fn raw_text(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn wait_for_raw(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if self.raw_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for raw `{needle}`:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    /// True when `needle` appears in the emulated terminal scrollback or
    /// visible screen. Offsets stay within the viewport height because vt100
    /// exposes scrollback only through relative scroll offsets.
    fn history_contains(&mut self, needle: &str) -> bool {
        let mut found = false;
        let mut offset = 0usize;
        while offset <= usize::from(ROWS) {
            self.parser.set_scrollback(offset);
            if self.screen_text().contains(needle) {
                found = true;
                break;
            }
            if self.parser.screen().scrollback() < offset {
                break;
            }
            offset += 5;
        }
        self.parser.set_scrollback(0);
        found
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

    fn wait_for_screen_absent(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if !self.screen_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for `{needle}` to leave screen:\n{}\nraw tail:\n{}",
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
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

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
async fn inline_tui_renders_prompt_and_response_without_alternate_screen() {
    let (harness, _server) = PtyHarness::new("INLINE_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "inline TUI must not enter the alternate screen"
    );
    assert!(
        pty.raw_text().contains("\x1b[?2004h"),
        "inline TUI must enable bracketed paste"
    );

    pty.send(b"hello inline\r");
    pty.wait_for_screen("INLINE_ANSWER_OK");
    let screen = pty.screen_text();
    assert!(screen.contains("hello inline"), "screen:\n{screen}");
    assert!(screen.contains("INLINE_ANSWER_OK"), "screen:\n{screen}");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "inline TUI entered the alternate screen while rendering"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "inline TUI exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1049h") && !raw.contains("\x1b[?1049l"),
        "inline TUI touched the alternate screen:\n{raw}"
    );
    assert!(
        raw.contains("\x1b[?2004l"),
        "inline TUI must disable bracketed paste on exit"
    );
    assert!(
        raw.contains("\x1b[?25h"),
        "inline TUI must restore cursor visibility on exit"
    );
}

#[tokio::test]
async fn inline_tui_scrolls_committed_history_into_scrollback() {
    let lines: Vec<String> = (0..36)
        .map(|index| format!("- SCROLL_LINE_{index:02}"))
        .collect();
    let answer = lines.join("\n");
    let (harness, _server) = PtyHarness::new(&answer).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    pty.send(b"scrolling prompt\r");
    pty.wait_for_screen("SCROLL_LINE_35");

    // The first committed rows leave the visible screen and stay in native
    // scrollback instead of being rewritten by the live region.
    assert!(
        !pty.screen_text().contains("SCROLL_LINE_00"),
        "first line should have scrolled off:\n{}",
        pty.screen_text()
    );
    assert!(
        pty.history_contains("SCROLL_LINE_00"),
        "committed history was not preserved in scrollback:\n{}",
        pty.screen_text()
    );
    assert!(
        pty.history_contains("scrolling prompt"),
        "user prompt was not preserved in scrollback"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "inline TUI exited with {status:?}");
    assert!(!pty.raw_text().contains("\x1b[?1049h"));
}

#[tokio::test]
async fn inline_tui_resize_keeps_history_and_redraws_live_region() {
    let (harness, _server) = PtyHarness::new("RESIZE_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "inline", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"resize before\r");
    pty.wait_for_screen("RESIZE_ANSWER_OK");
    pty.wait_for_screen("compaction skipped");

    pty.resize(18, 64);
    // Escape dismisses the completion palette so Enter submits the command.
    pty.send(b"/help\x1b\r");
    pty.wait_for_screen("Keybindings");
    assert!(
        pty.history_contains("RESIZE_ANSWER_OK"),
        "resize lost committed content:\n{}",
        pty.screen_text()
    );
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "resize switched out of inline mode"
    );

    pty.send(&[0x1b]);
    pty.wait_for_screen_absent("Keybindings");
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "inline TUI exited with {status:?}");
}

#[tokio::test]
async fn display_command_switches_modes_and_preserves_session() {
    let (harness, _server) = PtyHarness::new("MODE_SWITCH_ANSWER").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "inline", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"switch prompt\r");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");
    pty.wait_for_screen("compaction skipped");
    let initial_raw = pty.raw_text();
    assert!(
        !initial_raw.contains("\x1b[?1049h") && !initial_raw.contains("\x1b[?1049l"),
        "inline session touched the alternate screen:\n{initial_raw}"
    );

    pty.send(b"/display fullscreen\r");
    pty.wait_for_raw("\x1b[?1049h");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");

    pty.send(b"/display inline\r");
    pty.wait_for_raw("\x1b[?1049l");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");
    let screen = pty.screen_text();
    assert!(screen.contains("switch prompt"), "screen:\n{screen}");
    assert!(pty.history_contains("switch prompt"));

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "mode-switch session exited with {status:?}"
    );
    let raw = pty.raw_text();
    assert_eq!(
        raw.matches("\x1b[?1049h").count(),
        1,
        "expected one fullscreen transition:\n{raw}"
    );
    assert_eq!(
        raw.matches("\x1b[?1049l").count(),
        1,
        "expected one inline transition:\n{raw}"
    );
}

#[tokio::test]
async fn display_switch_is_blocked_during_active_turn() {
    let (harness, _server) =
        PtyHarness::new_delayed("SLOW_ANSWER", Duration::from_millis(700)).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    pty.send(b"slow prompt\r");
    pty.wait_for_screen("working");

    pty.send(b"/display fullscreen\r");
    pty.wait_for_screen("cannot switch display mode during a dialog or active turn");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "blocked switch must keep inline mode active"
    );

    pty.wait_for_screen("SLOW_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.send(b"/display fullscreen\r");
    pty.wait_for_raw("\x1b[?1049h");

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "blocked-switch session exited with {status:?}"
    );
}

#[tokio::test]
async fn notifications_emit_osc_after_focus_lost_and_agent_end() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "NOTIFY_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmethod = \"osc777\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_for_raw("\x1b[?1004h");

    // Focus reporting enables delivery; a focus-lost report followed by a
    // normal completion emits OSC 777 outside synchronized frames.
    pty.send(b"\x1b[O");
    pty.send(b"notify prompt\r");
    pty.wait_for_screen("NOTIFY_ANSWER");
    pty.wait_for_raw("\x1b]777;notify;loom: ");
    pty.wait_for_raw("agent completed");

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
    let raw = pty.raw_text();
    assert!(
        raw.contains("\x1b[?1004l"),
        "focus reporting must be disabled on restore:\n{raw}"
    );
}

#[tokio::test]
async fn focused_terminal_suppresses_default_unfocused_notification() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "FOCUSED_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmethod = \"osc777\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_for_raw("\x1b[?1004h");
    pty.send(b"\x1b[I");
    pty.send(b"focused prompt\r");
    pty.wait_for_screen("FOCUSED_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.send(b"\x1b[I");
    // Give the runner a frame interval to process any queued notification.
    pty.drain(Duration::from_millis(200));
    assert!(
        !pty.raw_text().contains("\x1b]777;notify;"),
        "focused terminal must not notify:\n{}",
        pty.raw_text()
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
}

#[tokio::test]
async fn notifications_off_suppresses_sequences_and_focus_reporting() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "OFF_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmode = \"off\"\ncondition = \"always\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"\x1b[O");
    pty.send(b"off prompt\r");
    pty.wait_for_screen("OFF_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.drain(Duration::from_millis(200));
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1004h") && !raw.contains("\x1b[?1004l"),
        "mode off must not enable focus reporting:\n{raw}"
    );
    assert!(
        !raw.contains("\x1b]777;notify;") && !raw.contains("\x1b]9;"),
        "mode off must not emit notifications:\n{raw}"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1004"),
        "focus reporting touched:\n{raw}"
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
