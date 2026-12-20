use std::{
    io::Read,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use librespot_protocol::storage_resolve::StorageResolveResponse;
use parking_lot::Mutex;
use protobuf::Message;

use crate::{
    connection::Transport,
    error::Error,
    item_id::FileId,
    session::{
        client_token::{ClientTokenProvider, ClientTokenProviderHandle},
        login5::Login5,
        SessionService,
    },
    util::default_ureq_agent_builder,
};

pub type CdnHandle = Arc<Cdn>;

pub struct Cdn {
    session: SessionService,
    agent: ureq::Agent,
    login5: Login5,
    client_token_provider: ClientTokenProviderHandle,
    spclient_base: Mutex<Option<String>>,
    proxy_url: Option<String>,
}

impl Cdn {
    pub fn new(session: SessionService, proxy_url: Option<&str>) -> Result<CdnHandle, Error> {
        let agent = default_ureq_agent_builder(proxy_url).build();
        // Share a single ClientTokenProvider between Login5 and Cdn to avoid
        // redundant round-trips to the client token API.
        let client_token_provider = ClientTokenProvider::new_shared(proxy_url);
        Ok(Arc::new(Self {
            session,
            agent: agent.into(),
            login5: Login5::new(Some(Arc::clone(&client_token_provider)), proxy_url),
            client_token_provider,
            spclient_base: Mutex::new(None),
            proxy_url: proxy_url.map(String::from),
        }))
    }

    /// Resolve and cache the spclient base URL (e.g. "https://gew1-spclient.spotify.com:443").
    fn get_spclient_base(&self) -> Result<String, Error> {
        let mut cached = self.spclient_base.lock();
        if let Some(ref url) = *cached {
            return Ok(url.clone());
        }
        let hosts = Transport::resolve_spclient(self.proxy_url.as_deref())?;
        let host = hosts.first().ok_or(Error::UnexpectedResponse)?;
        let base = format!("https://{host}");
        log::info!("using spclient base URL: {base}");
        *cached = Some(base.clone());
        Ok(base)
    }

    pub fn resolve_audio_file_url(&self, id: FileId) -> Result<CdnUrl, Error> {
        match self.request_audio_file_url(id) {
            Err(err) if err.http_status() == Some(401) => {
                log::warn!("the access token was rejected, requesting a new one");
                self.login5.invalidate();
                self.request_audio_file_url(id)
            }
            result => result,
        }
    }

    fn request_audio_file_url(&self, id: FileId) -> Result<CdnUrl, Error> {
        let spclient_base = self.get_spclient_base()?;
        // The spclient endpoint returns protobuf natively and does not require
        // the query parameters that the old api.spotify.com/v1/storage-resolve
        // JSON endpoint needed (?alt=json&version=10000000&product=9&platform=39).
        // This matches librespot's implementation.
        let locations_uri = format!(
            "{spclient_base}/storage-resolve/files/audio/interactive/{}",
            id.to_base16()
        );
        let access_token = self.login5.get_access_token(&self.session)?;
        let client_token = self.client_token_provider.get()?;
        let mut response = self
            .agent
            .get(&locations_uri)
            .header(
                "Authorization",
                &format!("Bearer {}", access_token.access_token),
            )
            .header("client-token", &client_token)
            .call()?;

        // Parse the protobuf StorageResolveResponse.
        let bytes = response.body_mut().read_to_vec()?;
        let msg = StorageResolveResponse::parse_from_bytes(&bytes)
            .map_err(|e| Error::AudioFetchingError(Box::new(e)))?;

        // Pick a file URL from the returned CDN list.
        let file_uri = msg
            .cdnurl
            .into_iter()
            .next()
            .ok_or(Error::UnexpectedResponse)?;

        let uri = CdnUrl::new(file_uri);
        Ok(uri)
    }

    pub fn fetch_file_range(
        &self,
        uri: &str,
        offset: u64,
        length: u64,
    ) -> Result<(u64, impl Read), Error> {
        let response = self
            .agent
            .get(uri)
            .header("Range", &range_header(offset, length))
            .call()?;
        let total_length = parse_total_content_length(&response).ok_or(Error::UnexpectedResponse)?;
        let data_reader = response.into_body().into_reader();
        Ok((total_length, data_reader))
    }
}

#[derive(Clone)]
pub struct CdnUrl {
    pub url: String,
    /// Wall clock: an `Instant` does not advance while the computer is suspended.
    pub expires: SystemTime,
}

impl CdnUrl {
    // In case we fail to parse the expiration time from URL, this default is used.
    const DEFAULT_EXPIRATION: Duration = Duration::from_secs(60 * 30);

    // Consider URL expired even before the official expiration time.
    const EXPIRATION_TIME_THRESHOLD: Duration = Duration::from_secs(5);

    fn new(url: String) -> Self {
        let now = SystemTime::now();
        let expires = parse_expiration(&url)
            .filter(|expires| *expires > now)
            .unwrap_or_else(|| {
                // the URL is signed: keep it out of the log
                log::warn!("failed to parse the expiration time of an audio file URL");
                now + Self::DEFAULT_EXPIRATION
            });
        Self { url, expires }
    }

    pub fn is_expired(&self) -> bool {
        self.expires
            .duration_since(SystemTime::now())
            .map_or(true, |left| left < Self::EXPIRATION_TIME_THRESHOLD)
    }
}

impl From<ureq::Error> for Error {
    fn from(err: ureq::Error) -> Self {
        Error::AudioFetchingError(Box::new(err))
    }
}

/// Constructs a Range header value for given offset and length.
fn range_header(offfset: u64, length: u64) -> String {
    let last_byte = offfset + length - 1; // Offset of the last byte of the range is inclusive.
    format!("bytes={offfset}-{last_byte}")
}

/// Parses a total content length from a Content-Range response header.
///
/// For example, returns 146515 for a response with header
/// "Content-Range: bytes 0-1023/146515".
fn parse_total_content_length(
    response: &ureq::http::response::Response<ureq::Body>,
) -> Option<u64> {
    response
        .headers()
        .get("Content-Range")?
        .to_str()
        .ok()?
        .split('/')
        .next_back()?
        .parse()
        .ok()
}

/// Parses an expiration of an audio file URL: a Unix time in seconds.
fn parse_expiration(url: &str) -> Option<SystemTime> {
    let token_exp = url.split("__token__=exp=").nth(1);
    let expires = if let Some(token_exp) = token_exp {
        // Parse from the expiration token param
        token_exp.split('~').next()?
    } else if let Some(verify_exp) = url.split("verify=").nth(1) {
        // Parse from verify parameter (new spotifycdn.com format)
        verify_exp.split('-').next()?
    } else {
        // Parse from the first param
        let first_param = url.split('?').nth(1)?;
        first_param.split('_').next()?
    };
    UNIX_EPOCH.checked_add(Duration::from_secs(expires.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_expiration_is_a_unix_time() {
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(parse_expiration("https://a.test/f?__token__=exp=1700000000~hmac=x"), at(1_700_000_000));
        assert_eq!(parse_expiration("https://a.test/f?verify=1700000000-abc"), at(1_700_000_000));
        assert_eq!(parse_expiration("https://a.test/f?1700000000_abc"), at(1_700_000_000));
        assert_eq!(parse_expiration("https://a.test/f"), None);

        let in_an_hour = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
        assert!(!CdnUrl::new(format!("https://a.test/f?verify={in_an_hour}-x")).is_expired());
        assert!(CdnUrl { url: String::new(), expires: SystemTime::now() - Duration::from_secs(1) }.is_expired());
    }
}
