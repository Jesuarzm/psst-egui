//! Library and playlist changes through the Spotify Web API.
//!
//! Development Mode apps (Spotify's February 2026 changes) only have the new routes:
//! `/me/library` instead of `/me/tracks` and `/playlists/{id}/followers`, `/playlists/{id}/items`
//! instead of `/playlists/{id}/tracks`, and `POST /me/playlists` to create.

use std::io::Cursor;

use base64::Engine;
use serde::Deserialize;

const API: &str = "https://api.spotify.com/v1";

/// Largest cover Spotify accepts: the base64 text sent as the request body.
pub const MAX_COVER_BYTES: usize = 256 * 1024;
const COVER_SIDE: u32 = 640;

/// A failed request as a message for the user. 401, 403 and 429 get their own explanation.
fn status_message(status: u16, body: &str, retry_after: Option<u64>) -> String {
    match status {
        401 => t!("backend.webapi_401").to_string(),
        403 if body.to_ascii_lowercase().contains("scope") => t!("backend.webapi_403_scope").to_string(),
        403 => t!("backend.webapi_403").to_string(),
        429 => match retry_after {
            Some(secs) => t!("backend.spotify_retry_after", secs = secs).to_string(),
            None => t!("backend.webapi_429").to_string(),
        },
        _ => {
            let body: String = body.chars().take(200).collect();
            t!("backend.spotify_status_body", status = status, body = body).to_string()
        }
    }
}

fn check(response: reqwest::blocking::Response) -> Result<reqwest::blocking::Response, String> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    log::warn!("web API: error {}", status.as_u16());
    let body = response.text().unwrap_or_default();
    Err(status_message(status.as_u16(), &body, retry_after))
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::new()
}

fn playlist_id(playlist_uri: &str) -> Result<&str, String> {
    playlist_uri.strip_prefix("spotify:playlist:").ok_or_else(|| t!("backend.invalid_playlist_uri").to_string())
}

/// Saves (`true`) or removes a track, album or playlist URI in the user's library.
fn set_in_library(access_token: &str, uri: &str, saved: bool) -> Result<(), String> {
    let client = client();
    let request = if saved { client.put(format!("{API}/me/library")) } else { client.delete(format!("{API}/me/library")) };
    // cuerpo vacío explícito: sin `Content-Length: 0` Spotify contesta 411.
    let response = request.bearer_auth(access_token).query(&[("uris", uri)]).body("").send().map_err(|e| e.to_string())?;
    check(response).map(|_| ())
}

pub fn set_liked(access_token: &str, track_uri: &str, liked: bool) -> Result<(), String> {
    set_in_library(access_token, track_uri, liked)
}

/// Unfollows a playlist. Spotify has no real delete: for your own playlist this is "delete".
pub fn remove_playlist_from_library(access_token: &str, playlist_uri: &str) -> Result<(), String> {
    playlist_id(playlist_uri)?;
    set_in_library(access_token, playlist_uri, false)
}

pub fn add_to_playlist(access_token: &str, playlist_uri: &str, track_uri: &str) -> Result<(), String> {
    let id = playlist_id(playlist_uri)?;
    let response = client()
        .post(format!("{API}/playlists/{id}/items"))
        .bearer_auth(access_token)
        .json(&serde_json::json!({ "uris": [track_uri] }))
        .send()
        .map_err(|e| e.to_string())?;
    check(response).map(|_| ())
}

/// Removes every occurrence of `track_uri` from the playlist.
pub fn remove_from_playlist(access_token: &str, playlist_uri: &str, track_uri: &str) -> Result<(), String> {
    let id = playlist_id(playlist_uri)?;
    let response = client()
        .delete(format!("{API}/playlists/{id}/items"))
        .bearer_auth(access_token)
        .json(&serde_json::json!({ "items": [{ "uri": track_uri }] }))
        .send()
        .map_err(|e| e.to_string())?;
    check(response).map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PlaylistDetails {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Deserialize)]
struct Created {
    uri: String,
}

/// Creates an empty playlist for the current user and returns its URI. There is no
/// public/private choice: Spotify ignores `public: false` for development-mode apps and the
/// playlist ends up public anyway.
pub fn create_playlist(access_token: &str, name: &str, description: &str) -> Result<String, String> {
    let response = client()
        .post(format!("{API}/me/playlists"))
        .bearer_auth(access_token)
        .json(&serde_json::json!({ "name": name, "description": description }))
        .send()
        .map_err(|e| e.to_string())?;
    let created: Created = check(response)?.json().map_err(|e| e.to_string())?;
    Ok(created.uri)
}

pub fn playlist_details(access_token: &str, playlist_uri: &str) -> Result<PlaylistDetails, String> {
    let id = playlist_id(playlist_uri)?;
    let response = client()
        .get(format!("{API}/playlists/{id}"))
        .bearer_auth(access_token)
        .query(&[("fields", "name,description")])
        .send()
        .map_err(|e| e.to_string())?;
    check(response)?.json().map_err(|e| e.to_string())
}

pub fn update_playlist(access_token: &str, playlist_uri: &str, details: &PlaylistDetails) -> Result<(), String> {
    let id = playlist_id(playlist_uri)?;
    let body = serde_json::json!({ "name": details.name, "description": details.description.clone().unwrap_or_default() });
    let response =
        client().put(format!("{API}/playlists/{id}")).bearer_auth(access_token).json(&body).send().map_err(|e| e.to_string())?;
    check(response).map(|_| ())
}

/// Uploads `jpeg` (from [`prepare_cover`]) as the playlist cover.
pub fn upload_cover(access_token: &str, playlist_uri: &str, jpeg: &[u8]) -> Result<(), String> {
    let id = playlist_id(playlist_uri)?;
    let response = client()
        .put(format!("{API}/playlists/{id}/images"))
        .bearer_auth(access_token)
        .header(reqwest::header::CONTENT_TYPE, "image/jpeg")
        .body(base64::engine::general_purpose::STANDARD.encode(jpeg))
        .send()
        .map_err(|e| e.to_string())?;
    check(response).map(|_| ())
}

/// A local image (JPEG or PNG) made ready for [`upload_cover`]: cropped to a centered square,
/// scaled down to at most 640 px and re-encoded as a JPEG whose base64 form fits in 256 KB.
pub fn prepare_cover(image_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let image = image::load_from_memory(image_bytes).map_err(|_| t!("backend.cover_unreadable").to_string())?;
    let side = image.width().min(image.height());
    let square = image.crop_imm((image.width() - side) / 2, (image.height() - side) / 2, side, side);
    for target in [COVER_SIDE, 480, 320] {
        let scaled = if side > target { square.resize_exact(target, target, image::imageops::FilterType::CatmullRom) } else { square.clone() };
        let rgb = scaled.to_rgb8();
        for quality in [90, 80, 70, 60, 50] {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(Cursor::new(&mut jpeg), quality)
                .encode_image(&rgb)
                .map_err(|e| e.to_string())?;
            if base64_len(jpeg.len()) <= MAX_COVER_BYTES {
                return Ok(jpeg);
            }
        }
    }
    Err(t!("backend.cover_too_big").to_string())
}

fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_messages() {
        rust_i18n::set_locale("en");
        assert!(status_message(401, "", None).contains("401"));
        assert_ne!(status_message(403, "Insufficient client scope", None), status_message(403, "Forbidden", None));
        assert!(status_message(429, "", Some(7)).contains('7'));
        assert!(status_message(500, "boom", None).contains("boom"));
    }

    #[test]
    fn cover_is_square_jpeg_within_limit() {
        // noise compresses badly: the worst case for the size limit
        let mut seed = 12345u32;
        let noisy = image::RgbImage::from_fn(1600, 1000, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let [a, b, c, _] = seed.to_le_bytes();
            image::Rgb([a, b, c])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(noisy).write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();

        let jpeg = prepare_cover(&png).unwrap();
        assert!(base64_len(jpeg.len()) <= MAX_COVER_BYTES);
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!(decoded.width(), decoded.height());
        assert!(decoded.width() <= COVER_SIDE);
    }

    #[test]
    fn unreadable_cover_is_an_error() {
        assert!(prepare_cover(b"not an image").is_err());
    }
}
