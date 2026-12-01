//! Desktop integration on Linux: `.gdoc`-style files open in the browser through
//! `lindrive open`, registered as a MIME type and handler for the current user.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use directories::BaseDirs;

/// (MIME type, extension, description)
const TYPES: &[(&str, &str, &str)] = &[
    ("application/x-lindrive-gdoc", "gdoc", "Documento Google"),
    ("application/x-lindrive-gsheet", "gsheet", "Planilha Google"),
    (
        "application/x-lindrive-gslides",
        "gslides",
        "Apresentação Google",
    ),
    ("application/x-lindrive-gdraw", "gdraw", "Desenho Google"),
    ("application/x-lindrive-gform", "gform", "Formulário Google"),
    (
        "application/x-lindrive-glink",
        "glink",
        "Item do Google Drive",
    ),
    ("application/x-lindrive-gmap", "gmap", "Mapa Google"),
    ("application/x-lindrive-gsite", "gsite", "Site Google"),
    ("application/x-lindrive-gscript", "gscript", "Apps Script"),
    ("application/x-lindrive-gjam", "gjam", "Jamboard"),
];

/// Opens a Google Docs link file in the default browser.
pub fn open_link_file(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path).with_context(|| format!("lendo {}", path.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text).context("arquivo de atalho inválido")?;
    let url = v["url"].as_str().context("atalho sem URL")?;
    if !url.starts_with("https://") {
        bail!("URL recusada (não é https): {url}");
    }
    let status = Command::new("xdg-open")
        .arg(url)
        .status()
        .context("executando xdg-open")?;
    if !status.success() {
        bail!("xdg-open falhou ({status})");
    }
    Ok(())
}

/// Registers the MIME types and the handler under ~/.local/share.
pub fn install() -> Result<()> {
    let base = BaseDirs::new().context("home directory")?;
    let data = base.data_dir();
    let exe = std::env::current_exe()?;

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n",
    );
    for (mime, ext, desc) in TYPES {
        xml.push_str(&format!(
            "  <mime-type type=\"{mime}\">\n    <comment>{desc}</comment>\n    <glob pattern=\"*.{ext}\"/>\n    <sub-class-of type=\"application/json\"/>\n  </mime-type>\n"
        ));
    }
    xml.push_str("</mime-info>\n");
    let mime_dir = data.join("mime");
    fs::create_dir_all(mime_dir.join("packages"))?;
    fs::write(mime_dir.join("packages/lindrive.xml"), xml)?;

    let mimes: Vec<&str> = TYPES.iter().map(|t| t.0).collect();
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=LinDrive: abrir no navegador\nExec=\"{}\" open %f\nMimeType={};\nNoDisplay=true\nTerminal=false\n",
        exe.display(),
        mimes.join(";")
    );
    let apps = data.join("applications");
    fs::create_dir_all(&apps)?;
    fs::write(apps.join("lindrive-open.desktop"), desktop)?;

    run_optional("update-mime-database", &[mime_dir.as_os_str()]);
    run_optional("update-desktop-database", &[apps.as_os_str()]);
    for m in &mimes {
        run_optional(
            "xdg-mime",
            &[
                "default".as_ref(),
                "lindrive-open.desktop".as_ref(),
                m.as_ref(),
            ],
        );
    }
    Ok(())
}

fn run_optional(cmd: &str, args: &[&std::ffi::OsStr]) {
    match Command::new(cmd).args(args).status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("aviso: {cmd} terminou com {s}"),
        Err(e) => eprintln!("aviso: {cmd} não executado: {e}"),
    }
}
