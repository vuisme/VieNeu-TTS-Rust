//! In-app GitHub Release auto-updater & changelog fetcher for `VieNeu TTS Rust`.
//!
//! Queries the official repository releases API (`vuisme/VieNeu-TTS-Rust`), compares
//! semver tags against `CARGO_PKG_VERSION`, selects the matching OS/arch Setup installer
//! (`.exe` on Windows, `.dmg` on macOS, `.deb` on Linux), streams the download with live
//! progress events, verifies SHA-256 when `SHA256SUMS*.txt` is attached, and launches the
//! installer cleanly.

use std::{
    cmp::Ordering,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vieneu_tts::{DownloadProgressCallback, DownloadProgressEvent};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const GITHUB_REPO: &str = "vuisme/VieNeu-TTS-Rust";
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/vuisme/VieNeu-TTS-Rust/releases?per_page=6";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    browser_download_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub size: u64,
    pub download_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchedUpdateAsset {
    pub name: String,
    pub size: u64,
    pub download_url: String,
    pub is_installer: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseSummary {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub published_at: String,
    pub body: String,
    pub html_url: String,
    pub prerelease: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResponse {
    pub repo: String,
    pub current_version: String,
    pub latest_version: String,
    pub latest_tag: String,
    pub release_name: String,
    pub published_at: String,
    pub html_url: String,
    pub has_update: bool,
    pub changelog_markdown: String,
    pub asset: Option<MatchedUpdateAsset>,
    pub checksum_url: Option<String>,
    pub recent_releases: Vec<ReleaseSummary>,
}

pub fn normalize_version_tag(tag: &str) -> String {
    let t = tag.trim();
    for prefix in ["studio-v", "desktop-v", "app-v", "v", "V"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
    }
    t.to_string()
}

fn parse_semver(raw: &str) -> Option<([u64; 3], String)> {
    let norm = normalize_version_tag(raw);
    let (core, pre) = match norm.split_once('-') {
        Some((c, p)) => (c, p.trim().to_string()),
        None => (norm.as_str(), String::new()),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.trim().parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").trim().parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").trim().parse::<u64>().ok()?;
    Some(([major, minor, patch], pre))
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater, // stable > prerelease
        (false, true) => Ordering::Less,
        (false, false) => {
            let mut ai = a.split('.');
            let mut bi = b.split('.');
            loop {
                match (ai.next(), bi.next()) {
                    (None, None) => return Ordering::Equal,
                    (Some(_), None) => return Ordering::Greater,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(x), Some(y)) => {
                        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                            (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => x.cmp(y),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

pub fn compare_semver(a: &str, b: &str) -> Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some((ca, pa)), Some((cb, pb))) => ca.cmp(&cb).then_with(|| compare_prerelease(&pa, &pb)),
        _ => normalize_version_tag(a).cmp(&normalize_version_tag(b)),
    }
}

pub fn select_platform_asset(
    assets: &[ReleaseAssetInfo],
    os: &str,
    arch: &str,
) -> Option<MatchedUpdateAsset> {
    let pick = |pred: &dyn Fn(&str) -> bool, is_installer: bool| {
        assets.iter().find(|a| {
            let n = a.name.to_ascii_lowercase();
            pred(&n)
        }).map(|a| MatchedUpdateAsset {
            name: a.name.clone(),
            size: a.size,
            download_url: a.download_url.clone(),
            is_installer,
        })
    };

    match (os, arch) {
        ("windows", _) => pick(
            &|n| n.ends_with(".exe") && (n.contains("setup") || n.contains("vieneu")),
            true,
        )
        .or_else(|| {
            pick(
                &|n| n.ends_with(".zip") && n.contains("windows") && (n.contains("x86_64") || n.contains("x64")),
                false,
            )
        }),
        ("macos", "aarch64") => pick(
            &|n| n.ends_with(".dmg") && (n.contains("arm64") || n.contains("aarch64")),
            true,
        )
        .or_else(|| pick(&|n| n.ends_with(".dmg"), true))
        .or_else(|| {
            pick(
                &|n| n.ends_with(".tar.gz") && n.contains("macos") && (n.contains("arm64") || n.contains("aarch64")),
                false,
            )
        }),
        ("macos", "x86_64") => pick(
            &|n| n.ends_with(".dmg") && (n.contains("x86_64") || n.contains("intel")),
            true,
        )
        .or_else(|| {
            pick(
                &|n| n.ends_with(".tar.gz") && n.contains("macos") && n.contains("x86_64"),
                false,
            )
        }),
        ("linux", "x86_64") => pick(
            &|n| n.ends_with(".deb") && (n.contains("amd64") || n.contains("x86_64")),
            true,
        )
        .or_else(|| pick(&|n| n.ends_with(".deb"), true))
        .or_else(|| {
            pick(
                &|n| n.ends_with(".tar.gz") && n.contains("linux") && n.contains("x86_64"),
                false,
            )
        }),
        ("linux", "aarch64") => pick(
            &|n| n.ends_with(".deb") && (n.contains("arm64") || n.contains("aarch64")),
            true,
        )
        .or_else(|| {
            pick(
                &|n| n.ends_with(".tar.gz") && n.contains("linux") && (n.contains("arm64") || n.contains("aarch64")),
                false,
            )
        }),
        _ => None,
    }
}

pub fn find_expected_sha256(sums_text: &str, file_name: &str) -> Option<String> {
    let target = file_name.trim();
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = rest.trim().trim_start_matches('*');
        let base = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        if base.eq_ignore_ascii_case(target) || name.eq_ignore_ascii_case(target) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn is_allowed_update_url(raw_url: &str) -> bool {
    let url = raw_url.trim();
    if url.starts_with("https://github.com/vuisme/VieNeu-TTS-Rust/")
        || url.starts_with("https://objects.githubusercontent.com/")
        || url.starts_with("https://api.github.com/repos/vuisme/VieNeu-TTS-Rust/")
        || url.starts_with("https://release-assets.githubusercontent.com/")
    {
        return true;
    }
    #[cfg(test)]
    if url.starts_with("http://127.0.0.1:") {
        return true;
    }
    false
}

fn sanitize_asset_filename(raw: &str) -> Result<String, String> {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base.is_empty() || base.contains("..") || base.contains('/') || base.contains('\\') {
        return Err("Tên tệp cập nhật không hợp lệ.".to_string());
    }
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        return Err("Tên tệp cập nhật trống.".to_string());
    }
    Ok(cleaned)
}

fn has_desktop_installer_asset(rel: &GhRelease) -> bool {
    rel.assets.iter().any(|a| {
        let n = a.name.to_ascii_lowercase();
        n.ends_with(".exe") || n.ends_with(".dmg") || n.ends_with(".deb")
    })
}

fn pick_latest_release_for_version(releases: &[GhRelease], current_version: &str) -> Option<GhRelease> {
    let allow_prerelease = parse_semver(current_version).is_some_and(|(_, pre)| !pre.is_empty());
    let mut candidates: Vec<&GhRelease> = releases
        .iter()
        .filter(|r| !r.draft && (!r.prerelease || allow_prerelease))
        .collect();
    if candidates.is_empty() {
        return releases.iter().find(|r| !r.draft).cloned();
    }
    candidates.sort_by(|a, b| {
        let va = normalize_version_tag(&a.tag_name);
        let vb = normalize_version_tag(&b.tag_name);
        compare_semver(&vb, &va)
            .then_with(|| has_desktop_installer_asset(b).cmp(&has_desktop_installer_asset(a)))
    });
    candidates.into_iter().next().cloned()
}

pub async fn check_github_updates(api_url: &str) -> Result<UpdateCheckResponse, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("Không khởi tạo được kết nối kiểm tra cập nhật: {e}"))?;

    let resp = client
        .get(api_url)
        .header(
            reqwest::header::USER_AGENT,
            format!("VieNeu-TTS-Rust/{CURRENT_VERSION}"),
        )
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Không kết nối được GitHub Releases: {e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(
            "GitHub API tạm thời giới hạn lượt truy cập. Vui lòng thử lại sau ít phút hoặc mở trang Releases."
                .to_string(),
        );
    }
    if !status.is_success() {
        return Err(format!("GitHub Releases trả HTTP {status}."));
    }

    let text = resp
        .text()
        .await
        .map_err(|e| format!("Lỗi đọc dữ liệu GitHub Releases: {e}"))?;

    let raw_list: Vec<GhRelease> = if text.trim_start().starts_with('{') {
        let single: GhRelease = serde_json::from_str(&text)
            .map_err(|e| format!("Dữ liệu bản phát hành GitHub không hợp lệ: {e}"))?;
        vec![single]
    } else {
        serde_json::from_str(&text)
            .map_err(|e| format!("Danh sách bản phát hành GitHub không hợp lệ: {e}"))?
    };

    let visible: Vec<GhRelease> = raw_list.into_iter().filter(|r| !r.draft).collect();
    if visible.is_empty() {
        return Err("Chưa có bản phát hành công khai nào trên GitHub.".to_string());
    }

    let latest = pick_latest_release_for_version(&visible, CURRENT_VERSION)
        .unwrap_or_else(|| visible[0].clone());

    let latest_version = normalize_version_tag(&latest.tag_name);
    let has_update = compare_semver(&latest_version, CURRENT_VERSION) == Ordering::Greater;

    let asset_infos: Vec<ReleaseAssetInfo> = latest
        .assets
        .iter()
        .map(|a| ReleaseAssetInfo {
            name: a.name.clone(),
            size: a.size,
            download_url: a.browser_download_url.clone(),
        })
        .collect();

    let matched_asset =
        select_platform_asset(&asset_infos, std::env::consts::OS, std::env::consts::ARCH);

    let checksum_url = latest
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS-desktop.txt"))
        .or_else(|| {
            latest
                .assets
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        })
        .map(|a| a.browser_download_url.clone());

    let recent_releases: Vec<ReleaseSummary> = visible
        .into_iter()
        .take(5)
        .map(|r| ReleaseSummary {
            version: normalize_version_tag(&r.tag_name),
            name: if r.name.trim().is_empty() {
                r.tag_name.clone()
            } else {
                r.name
            },
            tag: r.tag_name,
            published_at: r.published_at,
            body: r.body,
            html_url: r.html_url,
            prerelease: r.prerelease,
        })
        .collect();

    let release_name = if latest.name.trim().is_empty() {
        latest.tag_name.clone()
    } else {
        latest.name.clone()
    };

    Ok(UpdateCheckResponse {
        repo: GITHUB_REPO.to_string(),
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        latest_tag: latest.tag_name,
        release_name,
        published_at: latest.published_at,
        html_url: if latest.html_url.is_empty() {
            format!("https://github.com/{GITHUB_REPO}/releases")
        } else {
            latest.html_url
        },
        has_update,
        changelog_markdown: latest.body,
        asset: matched_asset,
        checksum_url,
        recent_releases,
    })
}

pub async fn download_update_asset(
    download_url: &str,
    asset_name: &str,
    checksum_url: Option<&str>,
    updates_dir: &Path,
    progress: Option<DownloadProgressCallback>,
) -> Result<PathBuf, String> {
    if !is_allowed_update_url(download_url) {
        return Err("Đường dẫn tải cập nhật không thuộc kho GitHub chính thức của VieNeu TTS Rust.".to_string());
    }
    if let Some(cu) = checksum_url
        && !cu.trim().is_empty()
        && !is_allowed_update_url(cu)
    {
        return Err("Đường dẫn tệp kiểm tra SHA-256 không hợp lệ.".to_string());
    }

    let safe_name = sanitize_asset_filename(asset_name)?;
    std::fs::create_dir_all(updates_dir)
        .map_err(|e| format!("Không tạo được thư mục tải bản cập nhật: {e}"))?;

    let part_path = updates_dir.join(format!("{safe_name}.part"));
    let dest_path = updates_dir.join(&safe_name);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("Không khởi tạo HTTP client tải bản cập nhật: {e}"))?;

    let resp = client
        .get(download_url)
        .header(
            reqwest::header::USER_AGENT,
            format!("VieNeu-TTS-Rust/{CURRENT_VERSION}"),
        )
        .send()
        .await
        .map_err(|e| format!("Lỗi kết nối khi tải bản cập nhật: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Máy chủ trả HTTP {} khi tải bản cập nhật.", resp.status()));
    }

    let total_bytes = resp.content_length();
    let mut file = std::fs::File::create(&part_path)
        .map_err(|e| format!("Không tạo được tệp tạm bản cập nhật: {e}"))?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut last_emit = std::time::Instant::now();

    if let Some(ref cb) = progress {
        cb(DownloadProgressEvent {
            phase: "app_update".to_string(),
            repo: Some("GitHub Release".to_string()),
            file: Some(safe_name.clone()),
            file_index: 1,
            file_total: 1,
            downloaded_bytes: 0,
            total_bytes,
            message: format!("Đang tải {safe_name}…"),
        });
    }

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("Lỗi mạng khi tải bản cập nhật: {e}"));
            }
        };
        if let Err(e) = file.write_all(&chunk) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("Lỗi ghi tệp bản cập nhật: {e}"));
        }
        hasher.update(&chunk);
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if let Some(ref cb) = progress
            && last_emit.elapsed() >= Duration::from_millis(120)
        {
            cb(DownloadProgressEvent {
                phase: "app_update".to_string(),
                repo: Some("GitHub Release".to_string()),
                file: Some(safe_name.clone()),
                file_index: 1,
                file_total: 1,
                downloaded_bytes: downloaded,
                total_bytes,
                message: match total_bytes {
                    Some(tot) if tot > 0 => format!(
                        "Đang tải {safe_name} — {:.1}/{:.1} MB",
                        downloaded as f64 / (1024.0 * 1024.0),
                        tot as f64 / (1024.0 * 1024.0)
                    ),
                    _ => format!(
                        "Đang tải {safe_name} — {:.1} MB",
                        downloaded as f64 / (1024.0 * 1024.0)
                    ),
                },
            });
            last_emit = std::time::Instant::now();
        }
    }
    let _ = file.flush();
    drop(file);

    let actual_sha = hex::encode(hasher.finalize());
    if let Some(cu) = checksum_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(sum_resp) = client
            .get(cu)
            .header(
                reqwest::header::USER_AGENT,
                format!("VieNeu-TTS-Rust/{CURRENT_VERSION}"),
            )
            .send()
            .await
            && sum_resp.status().is_success()
            && let Ok(sum_text) = sum_resp.text().await
            && let Some(expected_sha) = find_expected_sha256(&sum_text, &safe_name)
        {
            if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
                let _ = std::fs::remove_file(&part_path);
                return Err(format!(
                    "Kiểm tra SHA-256 thất bại cho `{safe_name}` (tệp tải về bị hỏng hoặc không khớp)."
                ));
            }
            if let Some(ref cb) = progress {
                cb(DownloadProgressEvent {
                    phase: "app_update".to_string(),
                    repo: Some("GitHub Release".to_string()),
                    file: Some(safe_name.clone()),
                    file_index: 1,
                    file_total: 1,
                    downloaded_bytes: downloaded,
                    total_bytes: total_bytes.or(Some(downloaded)),
                    message: format!("Đã xác thực SHA-256 cho {safe_name}."),
                });
            }
        }
    }

    if dest_path.exists() {
        let _ = std::fs::remove_file(&dest_path);
    }
    std::fs::rename(&part_path, &dest_path)
        .map_err(|e| format!("Không lưu được tệp cài đặt `{}`: {e}", dest_path.display()))?;

    #[cfg(unix)]
    if safe_name.ends_with(".AppImage") {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&dest_path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&dest_path, perms);
        }
    }

    if let Some(ref cb) = progress {
        cb(DownloadProgressEvent {
            phase: "done".to_string(),
            repo: Some("GitHub Release".to_string()),
            file: Some(safe_name.clone()),
            file_index: 1,
            file_total: 1,
            downloaded_bytes: downloaded,
            total_bytes: total_bytes.or(Some(downloaded)),
            message: format!("Đã tải xong bản cài đặt {safe_name}!"),
        });
    }

    Ok(dest_path)
}

/// Launches the downloaded OS installer. Returns `Ok(true)` when the current process
/// should exit promptly so the Windows Setup installer can replace the running `.exe`.
pub fn launch_downloaded_installer(installer_path: &Path) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let is_exe = installer_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if is_exe {
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.arg("/C")
                .arg("start")
                .arg("")
                .arg(installer_path)
                .creation_flags(CREATE_NO_WINDOW);
            cmd.spawn()
                .map_err(|e| format!("Không mở được trình cài đặt: {e}"))?;
            return Ok(true);
        }
        let parent = installer_path.parent().unwrap_or(installer_path);
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(parent).creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
            .map_err(|e| format!("Không mở được thư mục chứa bản cập nhật: {e}"))?;
        Ok(false)
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(installer_path)
            .spawn()
            .map_err(|e| format!("Không mở được tệp cài đặt macOS: {e}"))?;
        Ok(false)
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(installer_path)
            .spawn()
            .map_err(|e| format!("Không mở được gói cài đặt Linux: {e}"))?;
        Ok(false)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = installer_path;
        Err("Hệ điều hành này chưa hỗ trợ tự động mở trình cài đặt.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_compare_semver() {
        assert_eq!(compare_semver("0.2.9", "0.2.8"), Ordering::Greater);
        assert_eq!(compare_semver("v0.2.8", "0.2.8"), Ordering::Equal);
        assert_eq!(compare_semver("0.2.8", "0.2.8-beta.1"), Ordering::Greater);
        assert_eq!(compare_semver("0.2.9-beta.2", "0.2.9-beta.1"), Ordering::Greater);
        assert_eq!(compare_semver("studio-v0.3.0", "v0.2.15"), Ordering::Greater);
        assert_eq!(compare_semver("0.2.7", "0.2.8"), Ordering::Less);
    }

    #[test]
    fn test_pick_latest_release_for_version() {
        let mk = |tag: &str, prerelease: bool, asset: &str| GhRelease {
            tag_name: tag.into(),
            name: tag.into(),
            body: String::new(),
            draft: false,
            prerelease,
            published_at: String::new(),
            html_url: String::new(),
            assets: vec![GhAsset {
                name: asset.into(),
                size: 100,
                browser_download_url: format!("https://github.com/vuisme/VieNeu-TTS-Rust/releases/{asset}"),
            }],
        };

        let releases = vec![
            mk("desktop-v0.2.9-beta.1", true, "VieNeu-TTS-Rust-macos-arm64.dmg"),
            mk("v0.2.8", false, "vieneu-linux-x86_64.tar.gz"),
        ];
        // Beta build stays on 0.2.9-beta.1 instead of regressing to older stable 0.2.8.
        assert_eq!(
            pick_latest_release_for_version(&releases, "0.2.9-beta.1").unwrap().tag_name,
            "desktop-v0.2.9-beta.1"
        );
        // Stable build ignores newer beta pre-release.
        assert_eq!(
            pick_latest_release_for_version(&releases, "0.2.8").unwrap().tag_name,
            "v0.2.8"
        );

        let with_beta2 = vec![
            mk("desktop-v0.2.9-beta.2", true, "VieNeu-TTS-Rust-Setup-x64.exe"),
            mk("desktop-v0.2.9-beta.1", true, "VieNeu-TTS-Rust-Setup-x64.exe"),
            mk("v0.2.8", false, "vieneu-windows-x86_64.zip"),
        ];
        assert_eq!(
            pick_latest_release_for_version(&with_beta2, "0.2.9-beta.1").unwrap().tag_name,
            "desktop-v0.2.9-beta.2"
        );

        let with_stable = vec![
            mk("v0.2.9", false, "VieNeu-TTS-Rust-Setup-x64.exe"),
            mk("desktop-v0.2.9-beta.2", true, "VieNeu-TTS-Rust-Setup-x64.exe"),
            mk("v0.2.8", false, "vieneu-windows-x86_64.zip"),
        ];
        assert_eq!(
            pick_latest_release_for_version(&with_stable, "0.2.9-beta.1").unwrap().tag_name,
            "v0.2.9"
        );
    }

    #[test]
    fn test_select_platform_asset() {
        let assets = vec![
            ReleaseAssetInfo {
                name: "VieNeu-TTS-Rust-Setup-x64.exe".into(),
                size: 18_000_000,
                download_url: "https://example.com/win.exe".into(),
            },
            ReleaseAssetInfo {
                name: "VieNeu-TTS-Rust-macos-arm64.dmg".into(),
                size: 20_000_000,
                download_url: "https://example.com/arm.dmg".into(),
            },
            ReleaseAssetInfo {
                name: "VieNeu-TTS-Rust-macos-x86_64.dmg".into(),
                size: 21_000_000,
                download_url: "https://example.com/intel.dmg".into(),
            },
            ReleaseAssetInfo {
                name: "VieNeu-TTS-Rust-linux-amd64.deb".into(),
                size: 16_000_000,
                download_url: "https://example.com/linux.deb".into(),
            },
        ];
        assert_eq!(
            select_platform_asset(&assets, "windows", "x86_64").unwrap().name,
            "VieNeu-TTS-Rust-Setup-x64.exe"
        );
        assert_eq!(
            select_platform_asset(&assets, "macos", "aarch64").unwrap().name,
            "VieNeu-TTS-Rust-macos-arm64.dmg"
        );
        assert_eq!(
            select_platform_asset(&assets, "macos", "x86_64").unwrap().name,
            "VieNeu-TTS-Rust-macos-x86_64.dmg"
        );
        assert_eq!(
            select_platform_asset(&assets, "linux", "x86_64").unwrap().name,
            "VieNeu-TTS-Rust-linux-amd64.deb"
        );
    }

    #[test]
    fn test_find_expected_sha256() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let text = format!("{h1}  other.zip\n{h2} *VieNeu-TTS-Rust-Setup-x64.exe\n");
        assert_eq!(
            find_expected_sha256(&text, "VieNeu-TTS-Rust-Setup-x64.exe").as_deref(),
            Some(h2.as_str())
        );
        assert!(find_expected_sha256(&text, "missing.deb").is_none());
    }

    #[tokio::test]
    async fn test_check_and_download_with_sha256_verification() {
        let payload = b"fake-installer-payload-bytes".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let sums = format!("{sha}  VieNeu-TTS-Rust-linux-amd64.deb\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let releases_json = serde_json::json!([
            {
                "tag_name": "v99.0.0",
                "name": "VieNeu TTS Rust v99.0.0",
                "body": "## Thay doi\n- Them tinh nang moi",
                "draft": false,
                "prerelease": false,
                "published_at": "2027-01-01T10:00:00Z",
                "html_url": "https://github.com/vuisme/VieNeu-TTS-Rust/releases/tag/v99.0.0",
                "assets": [
                    {
                        "name": "VieNeu-TTS-Rust-linux-amd64.deb",
                        "size": payload.len(),
                        "browser_download_url": format!("{base}/dl/app.deb")
                    },
                    {
                        "name": "SHA256SUMS-desktop.txt",
                        "size": sums.len(),
                        "browser_download_url": format!("{base}/dl/SHA256SUMS-desktop.txt")
                    }
                ]
            }
        ])
        .to_string();

        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (ctype, body): (&str, Vec<u8>) = if first_line.contains("/releases") {
                    ("application/json", releases_json.clone().into_bytes())
                } else if first_line.contains("SHA256SUMS") {
                    ("text/plain", sums.clone().into_bytes())
                } else {
                    ("application/octet-stream", payload.clone())
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        let check = check_github_updates(&format!("{base}/releases")).await.unwrap();
        assert!(check.has_update);
        assert_eq!(check.latest_version, "99.0.0");
        assert!(check.changelog_markdown.contains("Them tinh nang moi"));

        let tmp_dir = std::env::temp_dir().join(format!("vieneu-upd-test-{}", uuid::Uuid::new_v4()));
        let saved = download_update_asset(
            &format!("{base}/dl/app.deb"),
            "VieNeu-TTS-Rust-linux-amd64.deb",
            Some(&format!("{base}/dl/SHA256SUMS-desktop.txt")),
            &tmp_dir,
            None,
        )
        .await
        .unwrap();
        assert!(saved.is_file());
        assert_eq!(std::fs::read(&saved).unwrap(), b"fake-installer-payload-bytes");

        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = srv.await;
    }
}
