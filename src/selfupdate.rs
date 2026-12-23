// selfupdate — checa a release mais recente no GitHub e reinstala o EXE
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

const REPO_API: &str =
    "https://api.github.com/repos/JooJinT3/comando-launcher/releases/latest";
const ASSET_NAME: &str = "comando-launcher.exe";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Se uma versão mais nova existe, baixa o novo EXE para um arquivo
/// temporário na mesma pasta, dispara um script que espera 1s,
/// renomeia o arquivo temporário para o caminho do EXE atual
/// e inicia a nova versão.
/// Retorna `true` se o chamador deve encerrar o processo atual.
pub fn maybe_self_update() -> bool {
    let current = env!("CARGO_PKG_VERSION");
    let latest = match fetch_latest_release() {
        Ok(r) => r,
        Err(_) => return false,
    };
    let latest_version = latest.tag_name.trim_start_matches('v');
    if !is_newer(&current, latest_version) {
        return false;
    }
    let asset = match latest.assets.iter().find(|a| a.name == ASSET_NAME) {
        Some(a) => a,
        None => return false,
    };
    let exe_path = match env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let dir = match exe_path.parent() {
        Some(d) => d.to_path_buf(),
        None => return false,
    };
    let temp_path = dir.join("comando-launcher.new.exe");
    if let Err(_) = download_asset(&asset.browser_download_url, &temp_path) {
        return false;
    }
    // O processo atual vai encerrar logo depois; o script espera 1s
    // para liberar o arquivo antes de renomear e iniciar a nova versão.
    let _ = spawn_relaunch(&temp_path, &exe_path);
    true
}

fn fetch_latest_release() -> Result<Release, reqwest::Error> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build client");
    let resp = client.get(REPO_API).send()?;
    let release: Release = resp.json()?;
    Ok(release)
}

fn download_asset(url: &str, dest: &Path) -> anyhow::Result<()> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("build client");
    let resp = client.get(url).send()?;
    let bytes = resp.bytes()?;
    fs::write(dest, &bytes)?;
    Ok(())
}

fn spawn_relaunch(temp_path: &Path, exe_path: &Path) {
    let script = format!(
        "timeout /t 1 /nobreak >nul & ren \"{}\" \"{}\" & start \"\" \"{}\"",
        temp_path.display(),
        exe_path.display(),
        exe_path.display()
    );
    let _ = Command::new("cmd.exe")
        .args(["/c", &script])
        .spawn();
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 3 {
        return None;
    }
    let major = parts[0].parse().ok()?;
    let minor = parts[1].parse().ok()?;
    let patch = parts[2].parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("0.1.0", "0.1.1"));
        assert!(is_newer("0.1.1", "0.2.0"));
        assert!(!is_newer("0.1.1", "0.1.1"));
        assert!(!is_newer("0.2.0", "0.1.1"));
    }
}
