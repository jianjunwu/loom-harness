#!/usr/bin/env python3
"""Environment-gated terminal-multiplexer smoke test for the TUI.

Runs the real `loom` binary inside a private tmux server with an offline
OpenAI-compatible mock provider, sends a prompt in inline mode, verifies the
answer renders, and checks Ctrl+D exits cleanly. Skips with exit code 0 when
`tmux` is not installed so it is safe to run on any developer machine and is
not required by CI.
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


def build_sse_body(text: str) -> bytes:
    content = json.dumps(text)
    chunks = [
        'data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":%s},"finish_reason":null}]}\n\n'
        % content,
        'data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n',
        "data: [DONE]\n\n",
    ]
    return "".join(chunks).encode()


class MockHandler(http.server.BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802 - stdlib naming
        length = int(self.headers.get("Content-Length", "0"))
        self.rfile.read(length)
        if self.path != "/chat/completions":
            self.send_response(404)
            self.end_headers()
            return
        body = build_sse_body("MUX_OK")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        return


def start_mock_server() -> tuple[http.server.ThreadingHTTPServer, str]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    host, port = server.server_address[:2]
    return server, f"http://{host}:{port}"


def write_config(config_dir: Path, base_url: str) -> None:
    config_dir.mkdir(parents=True, exist_ok=True)
    (config_dir / "config.toml").write_text(
        f"""
model = "mock-model"
permission_mode = "bypass"

[ui]
theme = "dark"
mode = "inline"

[providers.mock]
kind = "openai-compatible"
base_url = "{base_url}"
api_key_env = "TEST_API_KEY"

[[providers.mock.models]]
id = "mock-model"
""".lstrip(),
        encoding="utf-8",
    )


def tmux(socket: str, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["tmux", "-L", socket, *args],
        text=True,
        capture_output=True,
        check=check,
    )


def capture(socket: str, target: str) -> str:
    result = tmux(socket, "capture-pane", "-p", "-t", target, check=False)
    return result.stdout if result.returncode == 0 else ""


def wait_for(socket: str, target: str, needle: str, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if needle in capture(socket, target):
            return True
        time.sleep(0.1)
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default="target/debug/loom", help="path to the loom binary")
    parser.add_argument("--timeout", type=float, default=20.0)
    args = parser.parse_args()

    if shutil.which("tmux") is None:
        print("tui mux smoke: skip (tmux not available)")
        return 0
    binary = Path(args.bin)
    if not binary.is_absolute():
        binary = Path(__file__).resolve().parent.parent / binary
    if not binary.exists():
        print(f"tui mux smoke: binary not found: {binary}", file=sys.stderr)
        return 1

    server, base_url = start_mock_server()
    socket = f"loom-smoke-{os.getpid()}"
    target = "smoke"
    try:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            home = root / "home"
            config_dir = home / ".config" / "loom"
            workspace = root / "ws"
            workspace.mkdir(parents=True, exist_ok=True)
            write_config(config_dir, base_url)

            shell_line = (
                "unset SSH_CONNECTION SSH_CLIENT SSH_TTY; "
                f"export HOME={shlex.quote(str(home))} "
                f"LOOM_CONFIG_DIR={shlex.quote(str(config_dir))} "
                "TEST_API_KEY=test-key TERM=screen-256color; "
                f"exec {shlex.quote(str(binary))} --ui-mode inline "
                f"--workspace {shlex.quote(str(workspace))}"
            )
            tmux(
                socket,
                "new-session",
                "-d",
                "-s",
                target,
                "-x",
                "100",
                "-y",
                "30",
                "-c",
                str(workspace),
                shell_line,
            )
            tmux(socket, "set-option", "-t", target, "remain-on-exit", "on")
            if not wait_for(socket, target, "mock-model", args.timeout):
                print("tui mux smoke: TUI did not start", file=sys.stderr)
                print(capture(socket, target), file=sys.stderr)
                return 1
            tmux(socket, "send-keys", "-t", target, "-l", "hello from tmux")
            tmux(socket, "send-keys", "-t", target, "Enter")
            if not wait_for(socket, target, "MUX_OK", args.timeout):
                print("tui mux smoke: prompt did not complete", file=sys.stderr)
                print(capture(socket, target), file=sys.stderr)
                return 1
            tmux(socket, "send-keys", "-t", target, "C-d")
            deadline = time.monotonic() + args.timeout
            dead = False
            while time.monotonic() < deadline:
                status = tmux(
                    socket, "display-message", "-p", "-t", target, "#{pane_dead}", check=False
                ).stdout.strip()
                if status == "1":
                    dead = True
                    break
                time.sleep(0.1)
            if not dead:
                print("tui mux smoke: Ctrl+D did not exit", file=sys.stderr)
                return 1
            exit_status = tmux(
                socket, "display-message", "-p", "-t", target, "#{pane_dead_status}", check=False
            ).stdout.strip()
            if exit_status != "0":
                print(f"tui mux smoke: exit status {exit_status!r}", file=sys.stderr)
                return 1
        print("tui mux smoke: ok (tmux inline)")
        return 0
    except subprocess.CalledProcessError as error:
        print(f"tui mux smoke: tmux failed: {error.stderr}", file=sys.stderr)
        return 1
    finally:
        tmux(socket, "kill-server", check=False)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    sys.exit(main())
