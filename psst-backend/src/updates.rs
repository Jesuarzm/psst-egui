//! "Check for updates" in Settings → About: asks GitHub's public API for the latest release,
//! only when the user presses the button.

use std::time::Duration;

pub const REPO_URL: &str = "https://github.com/Jesuarzm/psst-egui";
const LATEST_RELEASE_API: &str = "https://api.github.com/repos/Jesuarzm/psst-egui/releases/latest";

/// The tag of the latest published release, e.g. `v0.4.0`.
pub fn latest_release() -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
    }
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("psst-egui")
        .build()
        .map_err(|e| e.to_string())?
        .get(LATEST_RELEASE_API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    response.json::<Release>().map(|r| r.tag_name).map_err(|e| e.to_string())
}

/// `1.2.3` (or `v1.2.3`) as numbers; anything after `-`/`+` and non-numeric parts are ignored.
fn parse(version: &str) -> Vec<u64> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or_default();
    core.split('.').map(|part| part.parse().unwrap_or(0)).collect()
}

/// Whether `latest` is newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let (mut a, mut b) = (parse(latest), parse(current));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.4.1", "0.4.0"));
        assert!(is_newer("v0.10.0", "0.9.3"));
        assert!(is_newer("1.0", "0.99.99"));
        assert!(!is_newer("v0.4.0", "0.4.0"));
        assert!(!is_newer("0.4", "0.4.0"));
        assert!(!is_newer("v0.3.1", "0.4.0"));
        assert!(!is_newer("v0.4.0-rc1", "0.4.0"));
    }
}
