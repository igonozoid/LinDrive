//! Google Drive backend for LinDrive: OAuth sign-in and a [`lindrive_core::RemoteDrive`]
//! implementation over the public Drive API v3 (and nothing else).

pub mod auth;
pub mod client;

pub use auth::{ClientCredentials, TokenSource, authorize_interactive};
pub use client::DriveClient;

/// Service URLs. Configurable so tests can point the client at a local server.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub auth_url: String,
    pub token_url: String,
    /// e.g. `https://www.googleapis.com/drive/v3`
    pub api_base: String,
    /// e.g. `https://www.googleapis.com/upload/drive/v3`
    pub upload_base: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            api_base: "https://www.googleapis.com/drive/v3".into(),
            upload_base: "https://www.googleapis.com/upload/drive/v3".into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GdriveError {
    #[error("falha de rede: {0}")]
    Network(String),
    #[error("autenticação: {0}")]
    Auth(String),
    #[error("resposta inesperada do Google: {0}")]
    Protocol(String),
    #[error("E/S: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = GdriveError> = std::result::Result<T, E>;

impl From<GdriveError> for lindrive_core::Error {
    fn from(e: GdriveError) -> Self {
        use lindrive_core::RemoteErrorKind as K;
        match e {
            GdriveError::Network(m) => Self::remote(K::Transient, m),
            GdriveError::Auth(m) => Self::remote(
                K::Transient,
                format!("autenticação: {m} (faça `lindrive login` de novo se persistir)"),
            ),
            GdriveError::Protocol(m) => Self::remote(K::Transient, m),
            GdriveError::Io(e) => Self::Io(e),
        }
    }
}
