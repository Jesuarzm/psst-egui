//! Requests to the lyrics sources: own User-Agent, timeout, size limit, and a pause after
//! a 429 for as long as the source asks.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use reqwest::{header, RequestBuilder, StatusCode};
use serde::{de::DeserializeOwned, Serialize};

use super::{health::health, LyricsError, LyricsSource};

static APP_VERSION: OnceLock<&'static str> = OnceLock::new();

/// Versión de la app para el User-Agent de las fuentes de letras (llamar al arrancar).
pub fn set_app_version(version: &'static str) {
    let _ = APP_VERSION.set(version);
}

fn user_agent() -> String {
    format!(
        "psst-egui/{} (https://github.com/Jesuarzm/psst-egui)",
        APP_VERSION.get().copied().unwrap_or("dev")
    )
}

/// For each request; a source may need several.
const TIMEOUT: Duration = Duration::from_secs(4);
/// Far above any lyrics; stops a broken or hostile answer from filling the memory.
pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Pause after a 429 without a usable `Retry-After`, and the longest one honored.
const DEFAULT_PAUSE: Duration = Duration::from_secs(60);
const MAX_PAUSE: Duration = Duration::from_secs(60 * 60);

fn client() -> Result<&'static reqwest::Client, LyricsError> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| reqwest::Client::builder().user_agent(user_agent()).timeout(TIMEOUT).build().ok())
        .as_ref()
        .ok_or_else(|| LyricsError::Failed("HTTP client".into()))
}

fn pause_for(retry_after: Option<&str>) -> Duration {
    retry_after.and_then(|v| v.trim().parse().ok()).map_or(DEFAULT_PAUSE, Duration::from_secs).min(MAX_PAUSE)
}

/// Before the only retry of a request that failed for a passing reason.
const RETRY_WAIT: Duration = Duration::from_millis(300);

/// Worth asking again: the server had a hiccup or the connection was cut. Not a timeout (there
/// is no time left for another) nor any other answer, which would be the same again.
fn temporary_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 500 | 502 | 503 | 504)
}

fn network_error(error: reqwest::Error) -> LyricsError {
    if error.is_timeout() {
        LyricsError::Timeout
    } else {
        // `without_url`: the query carries the song, which has no place in an error message
        LyricsError::Failed(error.without_url().to_string())
    }
}

pub(super) struct Http {
    source: LyricsSource,
    /// statuses that mean "no lyrics" here, besides 404
    missing: &'static [StatusCode],
}

impl Http {
    pub fn new(source: LyricsSource) -> Self {
        Self { source, missing: &[] }
    }

    pub fn missing_on(self, missing: &'static [StatusCode]) -> Self {
        Self { missing, ..self }
    }

    pub async fn get<T: DeserializeOwned>(&self, url: &str, query: &[(&str, String)]) -> Result<T, LyricsError> {
        self.send(client()?.get(url).query(query)).await
    }

    pub async fn post<T: DeserializeOwned>(&self, url: &str, headers: &[(&'static str, &str)], body: &impl Serialize) -> Result<T, LyricsError> {
        let request = headers.iter().fold(client()?.post(url).json(body), |r, (name, value)| r.header(*name, *value));
        self.send(request).await
    }

    async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, LyricsError> {
        let again = request.try_clone();
        let mut result = request.send().await;
        let temporary = match &result {
            Ok(response) => temporary_status(response.status()),
            Err(e) => !e.is_timeout() && (e.is_connect() || e.is_request()),
        };
        if let Some(again) = again.filter(|_| temporary) {
            tokio::time::sleep(RETRY_WAIT).await;
            result = again.send().await;
        }
        let mut response = result.map_err(network_error)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let pause = pause_for(response.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()));
            health().rate_limited(self.source, pause, Instant::now());
        }
        if status == StatusCode::NOT_FOUND || self.missing.contains(&status) {
            return Err(LyricsError::NotFound);
        }
        if !status.is_success() {
            return Err(LyricsError::Failed(format!("HTTP {}", status.as_u16())));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if body.len() + chunk.len() > MAX_BYTES {
                return Err(LyricsError::Failed("response too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|e| LyricsError::Failed(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_after_429() {
        assert_eq!(pause_for(Some("7")), Duration::from_secs(7));
        assert_eq!(pause_for(Some("999999")), MAX_PAUSE);
        assert_eq!(pause_for(Some("Wed, 21 Oct 2026 07:28:00 GMT")), DEFAULT_PAUSE);
        assert_eq!(pause_for(None), DEFAULT_PAUSE);
    }

    /// Answers each connection with the next status, and counts them.
    async fn answers(statuses: &'static [&'static str]) -> (Result<serde_json::Value, LyricsError>, usize) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = served.clone();
        tokio::spawn(async move {
            for status in statuses {
                let (mut stream, _) = server.accept().await.unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0; 2048]).await;
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await;
            }
        });
        let request = reqwest::Client::builder().no_proxy().build().unwrap().get(url).timeout(Duration::from_secs(2));
        let result = Http::new(LyricsSource::Kugou).send::<serde_json::Value>(request).await;
        (result, served.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn only_temporary_errors_are_retried() {
        let (result, served) = answers(&["503 Busy", "200 OK"]).await;
        assert!(result.is_ok() && served == 2);
        let (result, served) = answers(&["503 Busy", "503 Busy", "200 OK"]).await;
        assert!(matches!(result, Err(LyricsError::Failed(e)) if e == "HTTP 503") && served == 2, "only once");
        let (result, served) = answers(&["403 No", "200 OK"]).await;
        assert!(matches!(result, Err(LyricsError::Failed(_))) && served == 1);
        let (result, served) = answers(&["404 None", "200 OK"]).await;
        assert!(matches!(result, Err(LyricsError::NotFound)) && served == 1);
    }

    /// A server that accepts the connection and never answers.
    #[tokio::test]
    async fn silent_server_is_a_timeout() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let request = reqwest::Client::builder().no_proxy().build().unwrap().get(url).timeout(Duration::from_millis(100));
        let result = Http::new(LyricsSource::LyricsPlus).send::<serde_json::Value>(request).await;
        assert!(matches!(result, Err(LyricsError::Timeout)));
    }
}
