//! User configuration (`~/.config/lindrive/config.toml`) and file locations.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::{BaseDirs, ProjectDirs};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// OAuth "Desktop app" client ID from the user's Google Cloud project.
    pub client_id: String,
    pub client_secret: String,
    /// Where the drive is mounted.
    pub mount_point: PathBuf,
    /// Maximum size of the content cache, in GiB (offline and modified files are kept anyway).
    pub cache_limit_gib: u64,
    /// Seconds between checks for changes made in the cloud.
    pub poll_interval_secs: u64,
    /// Seconds to wait after a file is closed before uploading it.
    pub upload_delay_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        let home = BaseDirs::new().map_or_else(|| PathBuf::from("."), |b| b.home_dir().to_owned());
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            mount_point: home.join("LinDrive"),
            cache_limit_gib: 10,
            poll_interval_secs: 15,
            upload_delay_secs: 3,
        }
    }
}

pub struct Paths {
    pub config_file: PathBuf,
    pub token_file: PathBuf,
    /// Metadata database and content cache of the account.
    pub account_dir: PathBuf,
    pub lost_and_found: PathBuf,
    pub status_file: PathBuf,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "lindrive")
            .context("could not determine the home directory")?;
        let account_dir = dirs.data_dir().join("default");
        let runtime = dirs
            .runtime_dir()
            .map_or_else(|| dirs.cache_dir().to_owned(), Path::to_owned);
        Ok(Self {
            config_file: dirs.config_dir().join("config.toml"),
            token_file: dirs.config_dir().join("refresh_token"),
            lost_and_found: account_dir.join("perdidos-e-achados"),
            account_dir,
            status_file: runtime.join("status.json"),
        })
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        match fs::read_to_string(&paths.config_file) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("invalid {}", paths.config_file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", paths.config_file.display())),
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        // Holds the client secret: readable by the user only.
        write_private(&paths.config_file, toml::to_string_pretty(self)?.as_bytes())
    }
}

/// Writes a file readable and writable only by the user (mode 0600), atomically.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path without parent")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_refresh_token(paths: &Paths) -> Result<String> {
    let t = fs::read_to_string(&paths.token_file)
        .with_context(|| "não há login: rode `lindrive login` primeiro".to_owned())?;
    Ok(t.trim().to_owned())
}
