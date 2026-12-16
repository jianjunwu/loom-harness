mod common;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use common::TestEnv;
use loom_app_server::serve;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

struct BlockingWriter {
    dropped: Arc<AtomicBool>,
    blocked: Arc<Notify>,
}

impl Drop for BlockingWriter {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AsyncWrite for BlockingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.blocked.notify_one();
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn serve_aborts_blocked_writer_before_returning() {
    let env = TestEnv::new(vec![]);
    let config = env.server_config();
    let factory = env.factory.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(Notify::new());
    let writer = BlockingWriter {
        dropped: dropped.clone(),
        blocked: blocked.clone(),
    };
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, _server_write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(server_read, writer, config, factory).await });

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "client_info": {"name": "test-client", "version": "0.1.0"},
            "protocol_version": 1
        }
    });
    let line = serde_json::to_string(&request).expect("serialize initialize");
    loom_protocol::write_frame(&mut client_io, &line)
        .await
        .expect("write initialize");
    client_io.flush().await.expect("flush initialize");
    tokio::time::timeout(Duration::from_secs(2), blocked.notified())
        .await
        .expect("writer task must block writing the initialize response");

    drop(client_io);
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve must finish after bounded writer shutdown")
        .expect("serve task join");
    assert!(outcome.is_ok(), "serve failed: {outcome:?}");
    assert!(
        dropped.load(Ordering::SeqCst),
        "blocked writer task must be aborted before serve returns"
    );
}
