//! `lindrive`: sign in, mount the drive, mark files available offline, open Google Docs.

mod config;
mod desktop;

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use lindrive_core::cache::ContentCache;
use lindrive_core::store::Store;
use lindrive_core::sync::{SyncConfig, SyncEngine};
use lindrive_core::vfs::{Vfs, VfsConfig, XATTR_PINNED, XATTR_STATE};
use lindrive_gdrive::{ClientCredentials, DriveClient, Endpoints, TokenSource};
use tracing::{info, warn};

use crate::config::{Config, Paths};

#[derive(Parser)]
#[command(
    name = "lindrive",
    version,
    about = "Google Drive como uma pasta: streaming e arquivos offline"
)]
struct Cli {
    /// Mais mensagens de diagnóstico.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Entra na conta Google (abre o navegador). Pede o Client ID na primeira vez.
    Login {
        /// JSON baixado do Google Cloud Console (cliente "App para computador").
        #[arg(long, conflicts_with_all = ["client_id", "client_secret"])]
        credentials_file: Option<PathBuf>,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        client_secret: Option<String>,
    },
    /// Monta o drive e sincroniza até receber Ctrl+C.
    Mount {
        /// Ponto de montagem (padrão: o da configuração, ~/LinDrive).
        mount_point: Option<PathBuf>,
    },
    /// Mostra o estado da sincronização.
    Status,
    /// Deixa arquivos ou pastas disponíveis offline.
    Pin { paths: Vec<PathBuf> },
    /// Deixa de manter arquivos ou pastas offline.
    Unpin { paths: Vec<PathBuf> },
    /// Abre um atalho de documento Google (.gdoc, .gsheet, ...) no navegador.
    Open { file: PathBuf },
    /// Registra a abertura de .gdoc/.gsheet/... no navegador (sistema de arquivos do usuário).
    InstallDesktop,
}

fn main() {
    let cli = Cli::parse();
    let filter = if cli.verbose { "debug" } else { "info" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = run(cli.command) {
        eprintln!("erro: {e:#}");
        std::process::exit(1);
    }
}

fn run(cmd: Cmd) -> Result<()> {
    let paths = Paths::new()?;
    match cmd {
        Cmd::Login {
            credentials_file,
            client_id,
            client_secret,
        } => {
            let (id, secret) = match credentials_file {
                Some(f) => {
                    let (i, s) = read_credentials_file(&f)?;
                    (Some(i), Some(s))
                }
                None => (client_id, client_secret),
            };
            login(&paths, id, secret)
        }
        Cmd::Mount { mount_point } => mount(&paths, mount_point),
        Cmd::Status => status(&paths),
        Cmd::Pin { paths: p } => set_pinned(&p, true),
        Cmd::Unpin { paths: p } => set_pinned(&p, false),
        Cmd::Open { file } => desktop::open_link_file(&file),
        Cmd::InstallDesktop => {
            desktop::install()?;
            println!("Pronto: arquivos .gdoc/.gsheet/.gslides abrem no navegador.");
            Ok(())
        }
    }
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}: ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

/// Reads the client ID and secret from the JSON the Google Cloud Console downloads
/// (`{"installed": {"client_id": ..., "client_secret": ...}}`).
fn read_credentials_file(path: &Path) -> Result<(String, String)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("lendo {}", path.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).context("JSON de credenciais inválido")?;
    let Some(c) = v.get("installed") else {
        bail!(
            "o arquivo não é de um cliente \"App para computador\" (falta a chave \"installed\")"
        );
    };
    let id = c["client_id"].as_str().context("client_id ausente")?;
    let secret = c["client_secret"]
        .as_str()
        .context("client_secret ausente")?;
    Ok((id.to_owned(), secret.to_owned()))
}

fn login(paths: &Paths, client_id: Option<String>, client_secret: Option<String>) -> Result<()> {
    let mut cfg = Config::load(paths)?;
    if let Some(id) = client_id {
        cfg.client_id = id;
    }
    if let Some(s) = client_secret {
        cfg.client_secret = s;
    }
    if cfg.client_id.is_empty() || cfg.client_secret.is_empty() {
        println!(
            "O LinDrive usa as SUAS credenciais OAuth do Google Cloud (tipo \"App para computador\")."
        );
        println!("Veja docs/credenciais-google.md para criá-las.\n");
        if cfg.client_id.is_empty() {
            cfg.client_id = prompt("Client ID")?;
        }
        if cfg.client_secret.is_empty() {
            cfg.client_secret = prompt("Client secret")?;
        }
    }
    if cfg.client_id.is_empty() || cfg.client_secret.is_empty() {
        bail!("Client ID e Client secret são obrigatórios");
    }
    cfg.save(paths)?;
    let creds = ClientCredentials {
        client_id: cfg.client_id.clone(),
        client_secret: cfg.client_secret.clone(),
    };
    let refresh = lindrive_gdrive::authorize_interactive(&Endpoints::default(), &creds, |url| {
        println!(
            "Abrindo o navegador para entrar na conta Google.\nSe não abrir, acesse:\n\n{url}\n"
        );
        if let Err(e) = Command::new("xdg-open").arg(url).status() {
            eprintln!("aviso: não foi possível abrir o navegador: {e}");
        }
    })?;
    config::write_private(&paths.token_file, refresh.as_bytes())?;
    println!("Login concluído. Agora rode: lindrive mount");
    Ok(())
}

fn mount(paths: &Paths, mount_point: Option<PathBuf>) -> Result<()> {
    let cfg = Config::load(paths)?;
    let refresh = config::read_refresh_token(paths)?;
    let mount_point = mount_point.unwrap_or_else(|| cfg.mount_point.clone());
    prepare_mount_point(&mount_point)?;

    let endpoints = Endpoints::default();
    let creds = ClientCredentials {
        client_id: cfg.client_id.clone(),
        client_secret: cfg.client_secret.clone(),
    };
    let remote = Arc::new(DriveClient::new(
        endpoints.clone(),
        TokenSource::new(endpoints, creds, refresh),
    ));

    std::fs::create_dir_all(&paths.account_dir)?;
    let store = Store::open(&paths.account_dir.join("metadata.db"))?;
    let cache = ContentCache::new(&paths.account_dir.join("cache"))?;
    let vfs_config = VfsConfig {
        upload_delay: Duration::from_secs(cfg.upload_delay_secs),
        lost_and_found: paths.lost_and_found.clone(),
        ..VfsConfig::default()
    };
    let vfs = Arc::new(Vfs::new(store, cache, remote, vfs_config));
    let sync = Arc::new(SyncEngine::new(
        vfs.clone(),
        SyncConfig {
            poll_interval: Duration::from_secs(cfg.poll_interval_secs),
            cache_limit: cfg.cache_limit_gib << 30,
            ..SyncConfig::default()
        },
    ));

    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, stop.clone())?;
    }

    let session = lindrive_fuse::spawn_mount(vfs.clone(), &mount_point, 8)
        .with_context(|| format!("montando em {}", mount_point.display()))?;
    info!("montado em {}", mount_point.display());

    let sync_thread = {
        let (sync, stop) = (sync.clone(), stop.clone());
        std::thread::Builder::new()
            .name("sync".into())
            .spawn(move || sync.run(&stop))?
    };
    while !stop.load(Ordering::Relaxed) {
        write_status(paths, &sync, &mount_point);
        std::thread::sleep(Duration::from_secs(2));
    }
    info!("encerrando…");
    let _ = sync_thread.join();
    let st = sync.status();
    if st.pending_items + st.pending_deletions > 0 {
        warn!(
            "{} alteração(ões) ainda não enviadas; serão enviadas na próxima montagem",
            st.pending_items + st.pending_deletions
        );
    }
    let _ = std::fs::remove_file(&paths.status_file);
    session
        .umount_and_join()
        .context("desmontando (algum programa ainda usa a pasta?)")?;
    Ok(())
}

fn prepare_mount_point(mp: &Path) -> Result<()> {
    match std::fs::read_dir(mp) {
        Ok(mut it) => {
            if it.next().is_some() {
                bail!(
                    "{} não está vazia; escolha uma pasta vazia para montar",
                    mp.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(std::fs::create_dir_all(mp)?),
        // ENOTCONN: a previous instance died without unmounting.
        Err(e) if e.raw_os_error() == Some(107) => {
            bail!(
                "montagem anterior abandonada em {0}; rode: fusermount3 -u {0}",
                mp.display()
            )
        }
        Err(e) => Err(e).with_context(|| format!("acessando {}", mp.display())),
    }
}

fn write_status(paths: &Paths, sync: &SyncEngine, mount_point: &Path) {
    let st = sync.status();
    let v = serde_json::json!({
        "pid": std::process::id(),
        "mount_point": mount_point,
        "online": st.online,
        "initial_load_done": st.initial_load_done,
        "pending_items": st.pending_items,
        "pending_deletions": st.pending_deletions,
        "last_error": st.last_error,
        "errors": st.errors,
        "lost_and_found": st.lost_and_found,
    });
    if let Some(dir) = paths.status_file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = paths.status_file.with_extension("tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &paths.status_file);
    }
}

fn status(paths: &Paths) -> Result<()> {
    let text = match std::fs::read_to_string(&paths.status_file) {
        Ok(t) => t,
        Err(_) => {
            println!("LinDrive não está montado.");
            return Ok(());
        }
    };
    let v: serde_json::Value = serde_json::from_str(&text)?;
    println!("Montado em: {}", v["mount_point"].as_str().unwrap_or("?"));
    let state = match (v["initial_load_done"].as_bool(), v["online"].as_bool()) {
        (Some(false), _) => "carregando a lista de arquivos",
        (_, Some(true)) => "conectado",
        _ => "sem conexão (tentando novamente)",
    };
    println!("Estado: {state}");
    println!(
        "Pendentes: {} envio(s)/alteração(ões), {} exclusão(ões)",
        v["pending_items"], v["pending_deletions"]
    );
    if let Some(e) = v["last_error"].as_str() {
        println!("Último erro: {e}");
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        println!(
            "  erro em {}: {}",
            e[0].as_str().unwrap_or("?"),
            e[1].as_str().unwrap_or("?")
        );
    }
    for p in v["lost_and_found"].as_array().into_iter().flatten() {
        println!(
            "  salvo em perdidos e achados: {}",
            p.as_str().unwrap_or("?")
        );
    }
    Ok(())
}

fn set_pinned(paths: &[PathBuf], pinned: bool) -> Result<()> {
    if paths.is_empty() {
        bail!("informe ao menos um caminho dentro do LinDrive");
    }
    for p in paths {
        let r = if pinned {
            xattr::set(p, XATTR_PINNED, b"1")
        } else {
            xattr::remove(p, XATTR_PINNED)
        };
        r.with_context(|| {
            format!(
                "{} (está dentro da pasta do LinDrive montada?)",
                p.display()
            )
        })?;
        let state = xattr::get(p, XATTR_STATE)
            .ok()
            .flatten()
            .unwrap_or_default();
        println!(
            "{}: {} ({})",
            p.display(),
            if pinned {
                "disponível offline"
            } else {
                "somente online"
            },
            String::from_utf8_lossy(&state)
        );
    }
    Ok(())
}
