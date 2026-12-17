use serde::{Deserialize, Serialize};

const REPO_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/tanmle/noborder/releases/latest";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub asset_url: Option<String>,
    pub release_notes: Option<String>,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    body: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

pub async fn check_github_release() -> Result<UpdateInfo, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();

    let client = reqwest::Client::builder()
        .user_agent(format!("NoBorder/{}", current))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .get(REPO_LATEST_RELEASE_URL)
        .send()
        .await
        .map_err(|e| format!("Network error: {}", e))?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(UpdateInfo {
            current_version: current.clone(),
            latest_version: current,
            has_update: false,
            release_url: "https://github.com/tanmle/noborder/releases".into(),
            asset_url: None,
            release_notes: None,
            message: "You are on the latest version (no releases published yet).".into(),
        });
    }

    if !resp.status().is_success() {
        return Err(format!("GitHub API returned HTTP {}", resp.status()));
    }

    let release: GitHubRelease = resp.json().await.map_err(|e| e.to_string())?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    let has_update = is_newer_version(&current, &latest);

    let asset_url = pick_platform_asset(&release.assets);
    let message = if has_update {
        format!("New version v{} is available!", latest)
    } else {
        format!("You are up to date (v{}).", current)
    };

    Ok(UpdateInfo {
        current_version: current,
        latest_version: latest,
        has_update,
        release_url: release.html_url,
        asset_url,
        release_notes: release.body,
        message,
    })
}

fn pick_platform_asset(assets: &[GitHubAsset]) -> Option<String> {
    #[cfg(target_os = "windows")]
    let exts = [".msi", ".exe"];
    #[cfg(target_os = "macos")]
    let exts = [".dmg", ".app.tar.gz"];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let exts = [".AppImage", ".deb"];

    for ext in exts {
        if let Some(a) = assets.iter().find(|a| a.name.ends_with(ext)) {
            return Some(a.browser_download_url.clone());
        }
    }
    None
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    let parse = |s: &str| -> (u32, u32, u32) {
        let mut parts = s.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    };
    parse(latest) > parse(current)
}

pub fn open_url_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.9", "0.2.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
    }
}
