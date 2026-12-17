//! Small HTTP helper shared by registry fetches and archive downloads.

use std::time::Duration;

use loom_core::{ErrorKind, LoomError};

use crate::error::{PackageError, PackageResult};

/// Upper bounds so a slow or hostile registry cannot hang package operations
/// indefinitely or stream unbounded memory into the process.
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) fn build_client() -> PackageResult<reqwest::Client> {
    build_client_with_timeout(HTTP_TIMEOUT)
}

fn build_client_with_timeout(timeout: Duration) -> PackageResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("loom-packages/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::Network,
                format!("failed to initialize HTTP client: {error}"),
            )
            .into()
        })
}

pub(crate) async fn get_bytes(url: &str) -> PackageResult<Vec<u8>> {
    let client = build_client()?;
    fetch_bytes(&client, url).await
}

pub(crate) async fn fetch_bytes(client: &reqwest::Client, url: &str) -> PackageResult<Vec<u8>> {
    fetch_bytes_with_limit(client, url, MAX_DOWNLOAD_BYTES).await
}

async fn fetch_bytes_with_limit(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> PackageResult<Vec<u8>> {
    let mut response = client.get(url).send().await.map_err(|error| {
        let context = format!("failed to fetch `{url}`");
        request_error(&context, error)
    })?;
    let status = response.status();
    if !status.is_success() {
        let kind = match status.as_u16() {
            401 => ErrorKind::Auth,
            403 => ErrorKind::Permission,
            404 => ErrorKind::NotFound,
            _ => ErrorKind::Upstream,
        };
        return Err(LoomError::new(
            kind,
            format!("request to `{url}` failed with HTTP {status}"),
        )
        .into());
    }
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return Err(too_large(url, max_bytes));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        let context = format!("failed to read response body from `{url}`");
        request_error(&context, error)
    })? {
        if body.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err(too_large(url, max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn request_error(context: &str, error: reqwest::Error) -> PackageError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    PackageError::from(LoomError::new(kind, format!("{context}: {error}")))
}

fn too_large(url: &str, max_bytes: u64) -> PackageError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("response from `{url}` exceeds the {max_bytes} byte download limit"),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn fetch_bytes_times_out_a_stalled_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(300))
                    .set_body_string("late"),
            )
            .mount(&server)
            .await;
        let client = build_client_with_timeout(Duration::from_millis(50)).unwrap();
        let url = format!("{}/slow", server.uri());
        let error = fetch_bytes(&client, &url).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout, "{error:?}");
    }

    #[tokio::test]
    async fn fetch_bytes_rejects_bodies_over_the_download_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/large"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 64]))
            .mount(&server)
            .await;
        let client = build_client().unwrap();
        let url = format!("{}/large", server.uri());
        let error = fetch_bytes_with_limit(&client, &url, 32).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        assert!(error.to_string().contains("download limit"), "{error:?}");
    }
}
