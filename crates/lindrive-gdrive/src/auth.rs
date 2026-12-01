//! OAuth 2.0 for installed applications: loopback redirect (127.0.0.1) with PKCE.
//! Each user supplies their own client ID/secret ("Desktop app" credentials).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::{Endpoints, GdriveError, Result};

/// Full access to the user's Drive files (needed to sync everything).
pub const SCOPE_DRIVE: &str = "https://www.googleapis.com/auth/drive";

#[derive(Debug, Clone)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct TokenError {
    error: String,
    error_description: Option<String>,
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::fill(&mut buf[..]);
    URL_SAFE_NO_PAD.encode(buf)
}

/// PKCE S256 challenge for a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Runs the browser sign-in. `open_browser` receives the URL to open (the caller should also
/// print it, in case no browser can be started). Returns the refresh token.
pub fn authorize_interactive(
    endpoints: &Endpoints,
    creds: &ClientCredentials,
    open_browser: impl FnOnce(&str),
) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let verifier = random_token(48);
    let state = random_token(16);
    let mut url =
        url::Url::parse(&endpoints.auth_url).map_err(|e| GdriveError::Protocol(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", &creds.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE_DRIVE)
        .append_pair("code_challenge", &pkce_challenge(&verifier))
        .append_pair("code_challenge_method", "S256")
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", &state);
    open_browser(url.as_str());

    let code = wait_for_code(&listener, &state)?;
    let agent = crate::client::new_agent();
    let mut resp = agent
        .post(&endpoints.token_url)
        .send_form([
            ("code", code.as_str()),
            ("client_id", creds.client_id.as_str()),
            ("client_secret", creds.client_secret.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier.as_str()),
        ])
        .map_err(|e| GdriveError::Network(e.to_string()))?;
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| GdriveError::Network(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(token_error(&body));
    }
    let tokens: TokenResponse =
        serde_json::from_str(&body).map_err(|e| GdriveError::Protocol(e.to_string()))?;
    tokens
        .refresh_token
        .ok_or_else(|| GdriveError::Auth("Google não devolveu refresh token".into()))
}

/// Accepts browser requests until one carries the authorization code (or an error).
fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        // "GET /?code=...&state=... HTTP/1.1"
        let target = line.split_whitespace().nth(1).unwrap_or("/");
        let url = url::Url::parse(&format!("http://127.0.0.1{target}"))
            .map_err(|e| GdriveError::Protocol(e.to_string()))?;
        let get = |k: &str| {
            url.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
        };
        let (status, message, result) = match (get("code"), get("error"), get("state")) {
            (Some(code), _, Some(s)) if s == state => (
                "200 OK",
                "Login concluído. Pode fechar esta aba.",
                Some(Ok(code)),
            ),
            (Some(_), _, _) => (
                "400 Bad Request",
                "Resposta inválida (state).",
                Some(Err(GdriveError::Auth("state inválido".into()))),
            ),
            (None, Some(err), _) => (
                "400 Bad Request",
                "Login cancelado ou recusado.",
                Some(Err(GdriveError::Auth(err))),
            ),
            _ => ("404 Not Found", "", None), // e.g. /favicon.ico
        };
        let html = format!(
            "<!DOCTYPE html><html lang=\"pt-BR\"><meta charset=\"utf-8\"><title>LinDrive</title><body><p>{message}</p></body></html>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        if let Some(r) = result {
            return r;
        }
    }
}

fn token_error(body: &str) -> GdriveError {
    match serde_json::from_str::<TokenError>(body) {
        Ok(e) => GdriveError::Auth(format!(
            "{}: {}",
            e.error,
            e.error_description.unwrap_or_default()
        )),
        Err(_) => GdriveError::Auth(body.chars().take(200).collect()),
    }
}

/// Supplies valid access tokens, refreshing them with the refresh token when needed.
pub struct TokenSource {
    endpoints: Endpoints,
    creds: ClientCredentials,
    refresh_token: String,
    cached: Mutex<Option<(String, Instant)>>,
}

impl TokenSource {
    pub fn new(endpoints: Endpoints, creds: ClientCredentials, refresh_token: String) -> Self {
        Self {
            endpoints,
            creds,
            refresh_token,
            cached: Mutex::new(None),
        }
    }

    pub fn access_token(&self) -> Result<String> {
        let mut cached = self.cached.lock();
        if let Some((tok, exp)) = cached.as_ref() {
            if Instant::now() + Duration::from_secs(60) < *exp {
                return Ok(tok.clone());
            }
        }
        debug!("refreshing access token");
        let mut resp = crate::client::new_agent()
            .post(&self.endpoints.token_url)
            .send_form([
                ("client_id", self.creds.client_id.as_str()),
                ("client_secret", self.creds.client_secret.as_str()),
                ("refresh_token", self.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .map_err(|e| GdriveError::Network(e.to_string()))?;
        let body = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| GdriveError::Network(e.to_string()))?;
        if resp.status().is_server_error() {
            return Err(GdriveError::Network(format!(
                "token endpoint {}",
                resp.status()
            )));
        }
        if !resp.status().is_success() {
            return Err(token_error(&body));
        }
        let t: TokenResponse =
            serde_json::from_str(&body).map_err(|e| GdriveError::Protocol(e.to_string()))?;
        let exp = Instant::now() + Duration::from_secs(t.expires_in.unwrap_or(3600));
        *cached = Some((t.access_token.clone(), exp));
        Ok(t.access_token)
    }

    /// Forgets the cached token (after the API rejected it).
    pub fn invalidate(&self) {
        *self.cached.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_example() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_url_safe_and_distinct() {
        let a = random_token(32);
        assert_ne!(a, random_token(32));
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }
}
