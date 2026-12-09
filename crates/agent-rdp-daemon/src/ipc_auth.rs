//! The shared secret of the IPC connection.
//!
//! The daemon listens on 127.0.0.1 (Windows) or a Unix socket, and a request carries no
//! credential of its own: any local process that finds the port could take screenshots, type
//! and click in the RDP session. A daemon started with `AGENT_RDP_IPC_TOKEN` set answers only
//! request lines that carry the same value in a top-level `token` field. Without the variable
//! every request is accepted, as before.

use std::fmt;
use std::sync::Arc;

use agent_rdp_protocol::IPC_TOKEN_ENV;
use serde::Deserialize;

/// The token a daemon expects on every request line.
#[derive(Clone)]
pub struct IpcToken(Arc<[u8]>);

impl IpcToken {
    pub fn new(value: &str) -> Self {
        Self(Arc::from(value.as_bytes()))
    }

    /// Reads the token from `AGENT_RDP_IPC_TOKEN` and removes the variable from this process,
    /// so programs the daemon starts do not inherit it. An empty value counts as none.
    pub fn take_from_env() -> Option<Self> {
        let value = std::env::var(IPC_TOKEN_ENV).ok();
        std::env::remove_var(IPC_TOKEN_ENV);
        value.filter(|v| !v.is_empty()).map(|v| Self::new(&v))
    }

    /// Does this request line carry the token? A line that is no JSON object, has no `token`
    /// field or another value does not.
    pub fn admits(&self, line: &str) -> bool {
        #[derive(Deserialize)]
        struct Credential {
            #[serde(default)]
            token: Option<String>,
        }
        match serde_json::from_str::<Credential>(line) {
            Ok(Credential { token: Some(given) }) => constant_time_eq(&self.0, given.as_bytes()),
            _ => false,
        }
    }
}

impl fmt::Debug for IpcToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IpcToken(..)")
    }
}

/// Compares two byte strings in time that depends on their length only, not on where they
/// differ. The length of the token is not secret.
fn constant_time_eq(expected: &[u8], given: &[u8]) -> bool {
    if expected.len() != given.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(given.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_whole_values() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"xbc"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abc", b""));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn admits_only_lines_with_the_token() {
        let token = IpcToken::new("s3cret");
        assert!(token.admits(r#"{"type":"ping","token":"s3cret"}"#));
        assert!(token.admits(r#"{"token":"s3cret","type":"screenshot","format":"png"}"#));
        assert!(!token.admits(r#"{"type":"ping"}"#));
        assert!(!token.admits(r#"{"type":"ping","token":"s3cre"}"#));
        assert!(!token.admits(r#"{"type":"ping","token":"S3CRET"}"#));
        assert!(!token.admits(r#"{"type":"ping","token":null}"#));
        assert!(!token.admits(r#"{"type":"ping","token":1}"#));
        assert!(!token.admits(r#"{"type":"connect","params":{"token":"s3cret"}}"#));
        assert!(!token.admits(r#"{"type":"ping","token":"s3cret","token":"s3cret"}"#));
        assert!(!token.admits("not json"));
        assert!(!token.admits(""));
    }

    #[test]
    fn debug_output_hides_the_value() {
        assert_eq!(format!("{:?}", IpcToken::new("s3cret")), "IpcToken(..)");
    }
}
