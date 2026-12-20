// Ported from librespot

use std::time::{Duration, SystemTime};

const EXPIRY_THRESHOLD: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct Token {
    pub access_token: String,
    pub expires_in: Duration,
    pub token_type: String,
    pub scopes: Vec<String>,
    /// Wall clock on purpose: `Instant` stops while the computer is suspended, so a
    /// token would look valid long after the server has expired it.
    pub timestamp: SystemTime,
}

impl Token {
    pub fn is_expired(&self) -> bool {
        let lifetime = self.expires_in.saturating_sub(EXPIRY_THRESHOLD);
        // an error means the clock went back: ask for a new token
        self.timestamp.elapsed().map_or(true, |age| age > lifetime)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_by_wall_clock() {
        let token = |age: u64| Token {
            access_token: String::new(),
            expires_in: Duration::from_secs(3600),
            token_type: String::new(),
            scopes: vec![],
            timestamp: SystemTime::now() - Duration::from_secs(age),
        };
        assert!(!token(60).is_expired());
        assert!(token(3595).is_expired());
        assert!(token(8 * 3600).is_expired());
    }
}
