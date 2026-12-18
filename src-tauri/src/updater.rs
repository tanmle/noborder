use std::io::Write;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

const REPO_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/tanmle/noborder/releases/latest";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub asset_url: Option<String>,
    pub asset_name: Option<String>,
    pub release_notes: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgress {
    pub stage: String,
    pub percent: u8,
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
            asset_name: None,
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

    let asset = pick_platform_asset(&release.assets);
    let message = if has_update {
        format!("New version v{} is ready to install!", latest)
    } else {
        format!("You are up to date (v{}).", current)
    };

    Ok(UpdateInfo {
        current_version: current,
        latest_version: latest,
        has_update,
        release_url: release.html_url,
        asset_url: asset.as_ref().map(|a| a.browser_download_url.clone()),
        asset_name: asset.map(|a| a.name.clone()),
        release_notes: release.body,
        message,
    })
}

pub async fn download_and_install_update(
    app: AppHandle,
    asset_url: String,
    asset_name: String,
) -> Result<(), String> {
    let _ = app.emit(
        "noborder://update-progress",
        UpdateProgress {
            stage: "Downloading update...".into(),
            percent: 5,
        },
    );

    let client = reqwest::Client::builder()
        .user_agent(format!("NoBorder/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let mut resp = client
        .get(&asset_url)
        .send()
        .await
        .map_err(|e| format!("Download failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Download returned HTTP {}", resp.status()));
    }

    let total = resp.content_length().unwrap_or(0);
    let temp_path = std::env::temp_dir().join(&asset_name);
    let mut file = std::fs::File::create(&temp_path).map_err(|e| e.to_string())?;
    let mut downloaded: u64 = 0;

    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        let percent = if total > 0 {
            ((downloaded * 90) / total).min(95) as u8
        } else {
            50
        };
        let _ = app.emit(
            "noborder://update-progress",
            UpdateProgress {
                stage: format!("Downloading ({:.1} MB)...", downloaded as f64 / 1_048_576.0),
                percent,
            },
        );
    }
    drop(file);

    let _ = app.emit(
        "noborder://update-progress",
        UpdateProgress {
            stage: "Installing & restarting...".into(),
            percent: 100,
        },
    );

    spawn_installer_and_relaunch(&temp_path)?;
    app.exit(0);
    Ok(())
}

fn spawn_installer_and_relaunch(installer_path: &std::path::Path) -> Result<(), String> {
    let path_str = installer_path.to_string_lossy().to_string();

    #[cfg(target_os = "windows")]
    {
        let current_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let pid = std::process::id();

        let ps_script = if path_str.ends_with(".msi") {
            format!(
                "Wait-Process -Id {} -ErrorAction SilentlyContinue; \
                 Start-Process msiexec.exe -ArgumentList '/i', '\"{}\"', '/passive', '/norestart' -Wait; \
                 Start-Process ie4uinit.exe -ArgumentList '-show' -ErrorAction SilentlyContinue; \
                 Start-Process '{}'",
                pid, path_str, current_exe
            )
        } else {
            // NSIS setup.exe silent install + refresh Windows icon cache
            format!(
                "Wait-Process -Id {} -ErrorAction SilentlyContinue; \
                 Start-Process '{}' -ArgumentList '/S' -Wait; \
                 Start-Process ie4uinit.exe -ArgumentList '-show' -ErrorAction SilentlyContinue; \
                 Start-Process '{}'",
                pid, path_str, current_exe
            )
        };

        std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
            .spawn()
            .map_err(|e| format!("Failed to launch updater: {}", e))?;
    }

    #[cfg(target_os = "macos")]
    {
        let script = if path_str.ends_with(".tar.gz") {
            format!(
                "sleep 1; \
                 rm -rf /Applications/NoBorder.app; \
                 tar -xzf \"{}\" -C /Applications/; \
                 touch /Applications/NoBorder.app; \
                 open -a NoBorder",
                path_str
            )
        } else {
            format!(
                "sleep 1; \
                 MNT=$(hdiutil attach -nobrowse -readonly \"{}\" | grep '/Volumes/' | awk '{{print substr($0, index($0, $3))}}'); \
                 if [ -n \"$MNT\" ]; then \
                   rm -rf /Applications/NoBorder.app; \
                   cp -R \"$MNT/NoBorder.app\" /Applications/; \
                   hdiutil detach \"$MNT\" -quiet; \
                   touch /Applications/NoBorder.app; \
                   open -a NoBorder; \
                 fi",
                path_str
            )
        };
        std::process::Command::new("sh")
            .args(["-c", &script])
            .spawn()
            .map_err(|e| format!("Failed to launch macOS updater: {}", e))?;
    }

    Ok(())
}

fn pick_platform_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
    // Prefer NSIS -setup.exe on Windows (supports /S silent install), fallback to .msi
    #[cfg(target_os = "windows")]
    let exts = ["-setup.exe", ".exe", ".msi"];
    #[cfg(target_os = "macos")]
    let exts = [".dmg", ".app.tar.gz"];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let exts = [".AppImage", ".deb"];

    for ext in exts {
        if let Some(a) = assets.iter().find(|a| a.name.ends_with(ext)) {
            return Some(a);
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
