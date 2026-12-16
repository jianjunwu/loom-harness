//! Small HTTP helper shared by registry fetches and archive downloads.

use loom_core::{ErrorKind, LoomError};

use crate::error::{PackageError, PackageResult};

pub(crate) fn build_client() -> PackageResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("loom-packages/", env!("CARGO_PKG_VERSION")))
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
    let response = client.get(url).send().await.map_err(|error| {
        PackageError::from(LoomError::new(
            ErrorKind::Network,
            format!("failed to fetch `{url}`: {error}"),
        ))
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
    let bytes = response.bytes().await.map_err(|error| {
        PackageError::from(LoomError::new(
            ErrorKind::Network,
            format!("failed to read response body from `{url}`: {error}"),
        ))
    })?;
    Ok(bytes.to_vec())
}
