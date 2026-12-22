//! Blocking GitHub release checks and downloads. Call off the UI thread.

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

pub const GITHUB_REPO: &str = "biground/SchrodingerBox";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/biground/SchrodingerBox/releases/latest";
pub const LATEST_RELEASE_WEB_URL: &str =
    "https://github.com/biground/SchrodingerBox/releases/latest";
pub const RELEASE_DOWNLOAD_BASE_URL: &str =
    "https://github.com/biground/SchrodingerBox/releases/download";
pub const RELEASE_TAG_BASE_URL: &str =
    "https://github.com/biground/SchrodingerBox/releases/tag";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetInfo {
    pub name: String,
    #[serde(alias = "browser_download_url")]
    pub download_url: String,
    #[serde(alias = "size", default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub published_at: String,
    pub target_asset: Option<ReleaseAssetInfo>,
    pub checksums_asset: Option<ReleaseAssetInfo>,
    pub is_installer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: String,
        latest: String,
    },
    UpdateAvailable {
        current: String,
        release: UpdateReleaseInfo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateInstallAction {
    LaunchedInstallerAndShouldExit {
        installer_path: PathBuf,
    },
    OpenedDownloadFolder {
        file_path: PathBuf,
        instruction: String,
    },
}

fn numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn valid_identifiers(value: &str, prerelease: bool) -> bool {
    value.split('.').all(|id| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !(prerelease && numeric(id) && id.len() > 1 && id.starts_with('0'))
    })
}

pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let raw = raw.trim();
    if let Some(revision) = raw.strip_prefix("dev-") {
        return valid_identifiers(revision, false).then(|| SemVer {
            major: 0,
            minor: 0,
            patch: 0,
            prerelease: Some("dev".into()),
        });
    }
    let mut version = raw.strip_prefix('v').unwrap_or(raw);
    if let Some((base, build)) = version.split_once('+') {
        if !valid_identifiers(build, false) {
            return None;
        }
        version = base;
    }
    let prerelease = if let Some((base, pre)) = version.split_once('-') {
        if !valid_identifiers(pre, true) {
            return None;
        }
        version = base;
        Some(pre.to_owned())
    } else {
        None
    };
    let mut parts = version.split('.');
    let mut next_number = || {
        let id = parts.next()?;
        if !numeric(id) || (id.len() > 1 && id.starts_with('0')) {
            return None;
        }
        id.parse::<u64>().ok()
    };
    let parsed = SemVer {
        major: next_number()?,
        minor: next_number()?,
        patch: next_number()?,
        prerelease,
    };
    parts.next().is_none().then_some(parsed)
}

// Numeric identifiers precede text. Compare digit counts first to avoid integer overflow.
fn prerelease_key(id: &str) -> (bool, usize, &str) {
    if numeric(id) {
        (false, id.len(), id)
    } else {
        (true, 0, id)
    }
}

pub fn is_version_newer(current: &str, latest: &str) -> bool {
    let (Some(a), Some(b)) = (parse_semver(current), parse_semver(latest)) else {
        return false;
    };
    match (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => match (a.prerelease, b.prerelease) {
            (Some(_), None) => true,
            (Some(x), Some(y)) => x
                .split('.')
                .map(prerelease_key)
                .cmp(y.split('.').map(prerelease_key))
                .is_lt(),
            _ => false,
        },
    }
}

pub fn select_platform_asset(
    assets: &[ReleaseAssetInfo],
    target_os: &str,
    target_arch: &str,
) -> (Option<ReleaseAssetInfo>, bool) {
    let find = |prefix: &str, suffix: &str| {
        assets.iter().find(|asset| {
            let name = &asset.name;
            name.starts_with(prefix)
                && name.ends_with(suffix)
                && name.len() > prefix.len() + suffix.len()
        })
    };
    let selected = match (target_os, target_arch) {
        ("windows", "x86_64") => {
            let prefix = "sb-windows-x64-";
            if let Some(exe) = find(prefix, "-setup.exe").or_else(|| find(prefix, ".exe")) {
                return (Some(exe.clone()), true);
            }
            find(prefix, ".zip")
        }
        ("macos", "aarch64" | "x86_64") => {
            let prefix = if target_arch == "aarch64" {
                "sb-macos-arm64-"
            } else {
                "sb-macos-x64-"
            };
            find(prefix, ".zip").or_else(|| find(prefix, ".tar.gz"))
        }
        ("linux", "x86_64") => find("sb_", "_amd64.deb")
            .or_else(|| find("sb-linux-x64-", ".deb"))
            .or_else(|| find("sb-linux-x64-", ".tar.gz")),
        _ => None,
    };
    (selected.cloned(), false)
}

pub fn parse_github_release_json(
    json_str: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    #[derive(Deserialize)]
    struct GithubRelease {
        tag_name: String,
        name: Option<String>,
        body: Option<String>,
        #[serde(default)]
        html_url: String,
        published_at: Option<String>,
        #[serde(default)]
        assets: Vec<ReleaseAssetInfo>,
    }

    let release: GithubRelease =
        serde_json::from_str(json_str).map_err(|err| format!("无法解析 GitHub 发布信息：{err}"))?;
    let (target_asset, is_installer) =
        select_platform_asset(&release.assets, target_os, target_arch);
    let checksums_asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name.eq_ignore_ascii_case("SHA256SUMS.txt"));
    Ok(UpdateReleaseInfo {
        name: release.name.unwrap_or_else(|| release.tag_name.clone()),
        tag_name: release.tag_name,
        body: release.body.unwrap_or_default(),
        html_url: release.html_url,
        published_at: release.published_at.unwrap_or_default(),
        target_asset,
        checksums_asset,
        is_installer,
    })
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = value.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(char::is_control)
}

fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains(['/', '\\'])
        && !tag.contains("..")
        && !tag.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        && parse_semver(tag).is_some()
}

pub fn extract_release_tag_from_location(location: &str) -> Option<String> {
    let location = location.trim();
    let rest = strip_ascii_prefix(location, RELEASE_TAG_BASE_URL)
        .and_then(|s| s.strip_prefix('/'))
        .or_else(|| {
            location
                .strip_prefix('/')
                .and_then(|s| strip_ascii_prefix(s, GITHUB_REPO))
                .and_then(|s| strip_ascii_prefix(s, "/releases/tag/"))
        })?;
    let raw_tag = rest.split(['?', '#']).next()?;
    let tag = raw_tag.strip_suffix('/').unwrap_or(raw_tag);
    is_safe_release_tag(tag).then(|| tag.to_owned())
}

pub fn extract_release_tag_from_headers(headers: &str) -> Result<String, String> {
    let location = headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("location") {
                Some(value.trim())
            } else {
                None
            }
        })
        .next_back()
        .ok_or_else(|| "GitHub Release 页面响应头中缺少 Location 重定向地址".to_owned())?;
    extract_release_tag_from_location(location)
        .ok_or_else(|| format!("GitHub Release 重定向地址无效：{location}"))
}

pub fn parse_sha256sums_entries(sums_text: &str) -> Vec<(String, String)> {
    sums_text
        .lines()
        .filter_map(|line| {
            let (hash, rest) = line.split_once(' ')?;
            let name = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('*'))?;
            (hash.len() == 64
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && is_safe_asset_filename(name))
            .then(|| (hash.to_ascii_lowercase(), name.to_owned()))
        })
        .collect()
}

pub fn parse_sha256sums_for_file(sums_text: &str, filename: &str) -> Option<String> {
    parse_sha256sums_entries(sums_text)
        .into_iter()
        .find_map(|(hash, name)| name.eq_ignore_ascii_case(filename).then_some(hash))
}

pub fn parse_release_from_sha256sums(
    tag: &str,
    sums_text: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    if !is_safe_release_tag(tag) {
        return Err(format!("无效的发布版本标签：{tag}"));
    }
    let entries = parse_sha256sums_entries(sums_text);
    if entries.is_empty() {
        return Err(format!(
            "无法解析 {tag} 的 SHA256SUMS.txt：未找到有效的校验项"
        ));
    }
    let assets: Vec<ReleaseAssetInfo> = entries
        .into_iter()
        .map(|(_, filename)| ReleaseAssetInfo {
            download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/{filename}"),
            name: filename,
            size_bytes: 0,
        })
        .collect();
    let (target_asset, is_installer) = select_platform_asset(&assets, target_os, target_arch);
    let checksums_asset = Some(ReleaseAssetInfo {
        name: "SHA256SUMS.txt".to_owned(),
        download_url: format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/SHA256SUMS.txt"),
        size_bytes: 0,
    });
    Ok(UpdateReleaseInfo {
        tag_name: tag.to_owned(),
        name: tag.to_owned(),
        body: String::new(),
        html_url: format!("{RELEASE_TAG_BASE_URL}/{tag}"),
        published_at: String::new(),
        target_asset,
        checksums_asset,
        is_installer,
    })
}

pub fn compute_file_sha256_hex(path: &Path) -> Result<String, String> {
    use std::fmt::Write as _;
    let read_error = |err| format!("无法读取更新包 {}：{err}", path.display());
    let mut file = File::open(path).map_err(read_error)?;
    let mut context = Context::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(read_error)?;
        if count == 0 {
            break;
        }
        context.update(&buffer[..count]);
    }
    let mut hex = String::with_capacity(64);
    for byte in context.finish().as_ref() {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    Ok(hex)
}

fn curl_request(
    url: &str,
    current_version: &str,
    extra_args: &[&str],
    follow_redirects: bool,
    output: Option<File>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new("curl");
    crate::harness::apply_sanitized_harness_env(&mut command, &[]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    // Ignore local curlrc options and disallow non-HTTPS redirects.
    command
        .args([
            "-q",
            if follow_redirects { "-fsSL" } else { "-fsS" },
            "--connect-timeout",
            "15",
            "--proto",
            "=https",
            "--globoff",
        ])
        .args(extra_args)
        .arg("--user-agent")
        .arg(format!("SchrodingerBox/{current_version}"))
        .arg("--")
        .arg(url);
    if let Some(file) = output {
        command.stdout(Stdio::from(file));
    }
    let response = command
        .output()
        .map_err(|err| format!("无法启动 curl：{err}"))?;
    if !response.status.success() {
        return Err(format!(
            "请求更新失败（{}）：{}",
            response.status,
            String::from_utf8_lossy(&response.stderr).trim()
        ));
    }
    Ok(response.stdout)
}

fn curl(url: &str, current_version: &str, output: Option<File>) -> Result<Vec<u8>, String> {
    curl_request(url, current_version, &[], true, output)
}

fn curl_text(url: &str, version: &str) -> Result<String, String> {
    String::from_utf8(curl(url, version, None)?)
        .map_err(|err| format!("更新信息不是有效的 UTF-8 文本：{err}"))
}

fn curl_api_text(url: &str, version: &str) -> Result<String, String> {
    let bytes = curl_request(
        url,
        version,
        &[
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
        ],
        true,
        None,
    )?;
    String::from_utf8(bytes).map_err(|err| format!("更新信息不是有效的 UTF-8 文本：{err}"))
}

fn curl_head_headers(url: &str, version: &str) -> Result<String, String> {
    let bytes = curl_request(url, version, &["--head"], false, None)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn format_combined_check_error(api_err: &str, fallback_err: &str) -> String {
    if api_err.contains("403") {
        format!(
            "GitHub API 限流（403），且零限流降级通道检查失败：{fallback_err}（API 原始错误：{api_err}）"
        )
    } else {
        format!("GitHub API 检查失败：{api_err}；降级通道亦失败：{fallback_err}")
    }
}

fn resolve_latest_release(
    fetch_api: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
    fetch_fallback: impl FnOnce() -> Result<UpdateReleaseInfo, String>,
) -> Result<UpdateReleaseInfo, String> {
    match fetch_api() {
        Ok(release) => Ok(release),
        Err(api_err) => fetch_fallback()
            .map_err(|fallback_err| format_combined_check_error(&api_err, &fallback_err)),
    }
}

fn fetch_latest_release_via_api(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    let json = curl_api_text(LATEST_RELEASE_API_URL, current_version)?;
    parse_github_release_json(&json, target_os, target_arch)
}

fn fetch_latest_release_via_web_fallback(
    current_version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<UpdateReleaseInfo, String> {
    let headers = curl_head_headers(LATEST_RELEASE_WEB_URL, current_version)?;
    let tag = extract_release_tag_from_headers(&headers)?;
    let checksums_url = format!("{RELEASE_DOWNLOAD_BASE_URL}/{tag}/SHA256SUMS.txt");
    let sums_text = curl_text(&checksums_url, current_version)?;
    parse_release_from_sha256sums(&tag, &sums_text, target_os, target_arch)
}

pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckOutcome, String> {
    let target_os = std::env::consts::OS;
    let target_arch = std::env::consts::ARCH;
    let release = resolve_latest_release(
        || fetch_latest_release_via_api(current_version, target_os, target_arch),
        || fetch_latest_release_via_web_fallback(current_version, target_os, target_arch),
    )?;
    let current = current_version.to_owned();
    if is_version_newer(&current, &release.tag_name) {
        Ok(UpdateCheckOutcome::UpdateAvailable { current, release })
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current,
            latest: release.tag_name,
        })
    }
}

// Only publish complete files. Never truncate an existing package or follow a stale .part symlink.
fn stage_download(
    path: &Path,
    expected: Option<&str>,
    download: impl FnOnce(File) -> Result<(), String>,
) -> Result<(), String> {
    let part = path.with_added_extension(format!("{}.part", std::process::id()));
    let file = File::create_new(&part)
        .map_err(|err| format!("无法创建临时文件 {}：{err}", part.display()))?;
    let result = download(file).and_then(|()| {
        if let Some(expected) = expected {
            let actual = compute_file_sha256_hex(&part)?;
            if actual != expected {
                return Err(format!(
                    "更新包 SHA-256 校验失败，预期 {expected}，实际 {actual}"
                ));
            }
        }
        fs::rename(&part, path).map_err(|err| format!("无法保存更新包 {}：{err}", path.display()))
    });
    result.map_err(|error| match fs::remove_file(&part) {
        Ok(()) => error,
        Err(err) => format!("{error}；无法删除临时文件 {}：{err}", part.display()),
    })
}

pub fn download_and_verify_release(
    release: &UpdateReleaseInfo,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let asset = release
        .target_asset
        .as_ref()
        .ok_or("此版本没有适用于当前平台的更新包")?;
    let name = asset.name.as_str();
    if !is_safe_asset_filename(name) {
        return Err(format!("更新包文件名无效：{name}"));
    }
    fs::create_dir_all(dest_dir)
        .map_err(|err| format!("无法创建下载目录 {}：{err}", dest_dir.display()))?;
    // SB_APP_VERSION is scoped to the app crate. The release job supplies the same tag to core.
    let version = option_env!("RELEASE_TAG")
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let expected = if let Some(checksums) = &release.checksums_asset {
        let sums = curl_text(&checksums.download_url, version)?;
        Some(
            parse_sha256sums_for_file(&sums, name)
                .ok_or_else(|| format!("SHA256SUMS.txt 中没有 {name} 的有效 SHA-256 校验值"))?,
        )
    } else {
        None
    };
    let path = dest_dir.join(name);
    stage_download(&path, expected.as_deref(), |file| {
        curl(&asset.download_url, version, Some(file)).map(|_| ())
    })?;
    Ok(path)
}

pub fn launch_downloaded_update(
    file_path: &Path,
    is_installer: bool,
) -> Result<UpdateInstallAction, String> {
    let path = std::path::absolute(file_path).map_err(|err| format!("更新包路径无效：{err}"))?;
    if !path.is_file() {
        return Err(format!("找不到更新包：{}", path.display()));
    }
    #[cfg(windows)]
    if is_installer {
        Command::new(&path)
            .args(["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("无法启动更新安装程序：{err}"))?;
        return Ok(UpdateInstallAction::LaunchedInstallerAndShouldExit {
            installer_path: path,
        });
    }
    #[cfg(not(windows))]
    let _ = is_installer;

    let instruction = reveal_download(&path).map_err(|err| format!("无法打开下载目录：{err}"))?;
    Ok(UpdateInstallAction::OpenedDownloadFolder {
        file_path: path,
        instruction: instruction.to_owned(),
    })
}

#[cfg(windows)]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    let mut explorer = Command::new("explorer.exe");
    if path.as_os_str().as_encoded_bytes().contains(&b',') {
        explorer.arg(path.parent().unwrap_or(path));
    } else {
        explorer.arg("/select,").arg(path);
    }
    explorer.spawn()?;
    Ok("请退出应用，解压下载的 ZIP 包，替换原便携版文件后运行 workbench.exe。")
}

#[cfg(target_os = "macos")]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    if !Command::new("open").arg("-R").arg(path).status()?.success() {
        return Err(std::io::Error::other("Finder 未能显示更新包"));
    }
    if path.extension().is_some_and(|ext| ext == "zip") {
        Ok("请退出应用，解压后将 SchrodingerBox.app 拖入“应用程序”并替换旧版。")
    } else {
        Ok("请退出应用，解压下载的压缩包并替换旧版可执行文件。")
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn reveal_download(path: &Path) -> std::io::Result<&'static str> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("找不到下载目录"))?;
    if !Command::new("xdg-open").arg(parent).status()?.success() {
        return Err(std::io::Error::other("xdg-open 未能打开下载目录"));
    }
    if path.extension().is_some_and(|ext| ext == "deb") {
        Ok("请退出应用，双击下载的 .deb 安装包并按提示升级。")
    } else {
        Ok("请退出应用，解压后在新目录中运行 ./install.sh 完成升级。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parses_release_tags_and_rejects_invalid_versions() {
        assert_eq!(parse_semver("v0.1.0"), parse_semver("0.1.0"));
        assert_eq!(
            parse_semver("v1.2.3-rc.1+build.9"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                prerelease: Some("rc.1".into()),
            })
        );
        assert!(is_version_newer("dev-7e20a7f", "v0.1.0"));
        for bad in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-rc..1",
            "1.2.3-01",
            "1.2.3+",
        ] {
            assert_eq!(parse_semver(bad), None);
            assert!(!is_version_newer(bad, "v2.0.0"));
            assert!(!is_version_newer("v1.0.0", bad));
        }
    }

    #[test]
    fn compares_semver_precedence_ignoring_build_metadata() {
        let versions = [
            "1.9.9",
            "2.0.0-alpha",
            "2.0.0-alpha.1",
            "2.0.0-alpha.beta",
            "2.0.0-rc.2",
            "2.0.0-rc.10",
            "v2.0.0",
            "2.0.1",
            "2.1.0",
            "10.0.0",
        ];
        for pair in versions.windows(2) {
            assert!(is_version_newer(pair[0], pair[1]));
            assert!(!is_version_newer(pair[1], pair[0]));
        }
        assert!(!is_version_newer("v1.2.3+1", "1.2.3+2"));
    }

    fn asset(name: &str) -> ReleaseAssetInfo {
        ReleaseAssetInfo {
            name: name.into(),
            download_url: format!("https://example.org/{name}"),
            size_bytes: 3,
        }
    }

    #[test]
    fn windows_prefers_setup_then_exe_then_zip() {
        let zip = asset("sb-windows-x64-v1.zip");
        let exe = asset("sb-windows-x64-v1.exe");
        let setup = asset("sb-windows-x64-v1-setup.exe");
        let assets = [zip.clone(), exe.clone(), setup.clone()];
        let select = |items: &[ReleaseAssetInfo]| select_platform_asset(items, "windows", "x86_64");
        assert_eq!(select(&assets), (Some(setup), true));
        assert_eq!(select(&assets[..2]), (Some(exe), true));
        assert_eq!(select(&assets[..1]), (Some(zip), false));
        assert_eq!(
            select_platform_asset(&assets, "windows", "aarch64"),
            (None, false)
        );
    }

    #[test]
    fn macos_prefers_zip_for_the_requested_architecture() {
        let tar = asset("sb-macos-arm64-v1.tar.gz");
        let intel = asset("sb-macos-x64-v1.zip");
        let arm = asset("sb-macos-arm64-v1.zip");
        let assets = [tar.clone(), intel.clone(), arm.clone()];
        assert_eq!(
            select_platform_asset(&assets, "macos", "aarch64"),
            (Some(arm), false)
        );
        assert_eq!(
            select_platform_asset(&assets[..2], "macos", "aarch64"),
            (Some(tar), false)
        );
        assert_eq!(
            select_platform_asset(&assets, "macos", "x86_64"),
            (Some(intel), false)
        );
    }

    #[test]
    fn linux_prefers_either_deb_naming_scheme_to_tar() {
        let tar = asset("sb-linux-x64-v1.tar.gz");
        for name in ["sb_1.0.0_amd64.deb", "sb-linux-x64-v1.deb"] {
            let deb = asset(name);
            let assets = [tar.clone(), deb.clone()];
            assert_eq!(
                select_platform_asset(&assets, "linux", "x86_64"),
                (Some(deb), false)
            );
        }
        assert_eq!(
            select_platform_asset(std::slice::from_ref(&tar), "linux", "x86_64"),
            (Some(tar), false)
        );
    }

    #[test]
    fn parses_github_release_and_locates_checksums() {
        let json = r#"{
            "tag_name":"v1.2.3", "name":"SB", "body":"notes", "html_url":"https://example.org",
            "published_at":"2026-01-01T00:00:00Z",
            "assets":[
                {"name":"SHA256SUMS.txt","browser_download_url":"https://example.org/SHA256SUMS.txt","size":3},
                {"name":"sb-windows-x64-v1.2.3-setup.exe","browser_download_url":"https://example.org/sb-windows-x64-v1.2.3-setup.exe","size":3}
            ]
        }"#;
        let info = parse_github_release_json(json, "windows", "x86_64").unwrap();
        assert_eq!(info.tag_name, "v1.2.3");
        assert_eq!(info.body, "notes");
        assert_eq!(
            info.target_asset,
            Some(asset("sb-windows-x64-v1.2.3-setup.exe"))
        );
        assert!(info.is_installer);
        assert_eq!(info.checksums_asset, Some(asset("SHA256SUMS.txt")));
        assert!(parse_github_release_json("{}", "linux", "x86_64").is_err());
    }

    #[test]
    fn parses_text_and_binary_checksums_with_exact_names() {
        let sums = format!(
            "{}  SB.zip\r\n{ABC_SHA256} *setup.exe\n",
            ABC_SHA256.to_uppercase()
        );
        for name in ["sb.zip", "setup.exe"] {
            assert_eq!(
                parse_sha256sums_for_file(&sums, name).as_deref(),
                Some(ABC_SHA256)
            );
        }
        assert_eq!(parse_sha256sums_for_file(&sums, "up.exe"), None);
        assert_eq!(
            parse_sha256sums_for_file(&format!("{}  x", "z".repeat(64)), "x"),
            None
        );
        assert_eq!(parse_sha256sums_for_file("abc  x", "x"), None);
    }

    #[test]
    fn rejects_missing_or_unsafe_assets_before_downloading() {
        let mut info = parse_github_release_json(
            r#"{"tag_name":"v1.0.0","name":null,"body":null,"assets":[]}"#,
            "linux",
            "x86_64",
        )
        .unwrap();
        assert_eq!(info.name, "v1.0.0");
        assert!(info.target_asset.is_none());
        assert!(info.checksums_asset.is_none());
        let dest = std::env::temp_dir();
        assert!(
            download_and_verify_release(&info, &dest)
                .unwrap_err()
                .contains("当前平台")
        );
        for name in ["../sb.zip", r"..\sb.zip", "C:sb.zip"] {
            info.target_asset = Some(asset(name));
            assert!(
                download_and_verify_release(&info, &dest)
                    .unwrap_err()
                    .contains("文件名")
            );
        }
    }

    #[test]
    fn publishes_verified_file_and_discards_tampered_download() {
        let dir = std::env::temp_dir().join(format!("sb-update-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("sb.zip");
        let save = |data: &[u8]| {
            stage_download(&path, Some(ABC_SHA256), |mut file| {
                file.write_all(data).map_err(|err| err.to_string())
            })
        };
        save(b"abc").unwrap();
        assert_eq!(compute_file_sha256_hex(&path).unwrap(), ABC_SHA256);
        assert!(save(b"abd").unwrap_err().contains("SHA-256"));
        let interrupted = stage_download(&path, None, |mut file| {
            file.write_all(b"incomplete").unwrap();
            Err("interrupted".into())
        });
        assert_eq!(interrupted, Err("interrupted".into()));
        assert_eq!(fs::read(&path).unwrap().as_slice(), b"abc");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap(); // Fails if any partial file was left behind.
    }

    #[test]
    fn extracts_release_tag_from_web_redirect_headers() {
        let proxy_headers = concat!(
            "HTTP/1.1 200 Connection established\r\n\r\n",
            "HTTP/1.1 302 Found\r\n",
            "Location: https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2\r\n",
            "Content-Length: 0\r\n"
        );
        assert_eq!(
            extract_release_tag_from_headers(proxy_headers).as_deref(),
            Ok("v0.1.2")
        );

        let http2_headers = "HTTP/2 302\nlocation: https://github.com/biground/SchrodingerBox/releases/tag/v1.2.3-rc.1/?ref=latest#notes\n";
        assert_eq!(
            extract_release_tag_from_headers(http2_headers).as_deref(),
            Ok("v1.2.3-rc.1")
        );

        let relative_headers = "HTTP/1.1 302 Found\r\nLocation: /biground/SchrodingerBox/releases/tag/v0.2.0/\r\n";
        assert_eq!(
            extract_release_tag_from_headers(relative_headers).as_deref(),
            Ok("v0.2.0")
        );

        let multi_hop = concat!(
            "HTTP/1.1 301 Moved Permanently\r\n",
            "Location: https://github.com/biground/SchrodingerBox/releases/latest\r\n\r\n",
            "HTTP/1.1 302 Found\r\n",
            "Location: https://github.com/biground/SchrodingerBox/releases/tag/v0.3.0\r\n"
        );
        assert_eq!(
            extract_release_tag_from_headers(multi_hop).as_deref(),
            Ok("v0.3.0")
        );

        assert!(extract_release_tag_from_headers("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n").is_err());

        for bad_location in [
            "https://evil.com/biground/SchrodingerBox/releases/tag/v0.1.2",
            "https://github.com.evil.com/biground/SchrodingerBox/releases/tag/v0.1.2",
            "http://github.com/biground/SchrodingerBox/releases/tag/v0.1.2",
            "https://github.com/other/repo/releases/tag/v0.1.2",
            "https://github.com/biground/SchrodingerBox/releases",
            "https://github.com/biground/SchrodingerBox/releases/tag/",
            "https://github.com/biground/SchrodingerBox/releases/tag/..",
            "https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2/extra",
            "https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2//",
            r"https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2\..\x",
            "https://github.com/biground/SchrodingerBox/releases/tag/not-semver",
            "https://github.com/biground/SchrodingerBox/releases/tag/ v0.1.2",
            "https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2\t?x=1",
        ] {
            assert_eq!(
                extract_release_tag_from_location(bad_location),
                None,
                "expected rejection for {bad_location:?}"
            );
        }
    }

    #[test]
    fn parses_sha256sums_entries_and_filters_unsafe_filenames() {
        let sums = format!(
            "{}  sb-windows-x64-v0.1.2-setup.exe\r\n\
             {ABC_SHA256} *sb-windows-x64-v0.1.2.zip\n\
             {ABC_SHA256}  \n\
             {ABC_SHA256}   leading-space.zip\n\
             {ABC_SHA256}  .\n\
             {ABC_SHA256}  ..\n\
             {ABC_SHA256}  ../evil.zip\n\
             {ABC_SHA256}  ..\\evil.zip\n\
             {ABC_SHA256}  dir/nested.zip\n\
             {ABC_SHA256}  C:drive.zip\n\
             {ABC_SHA256}  nul\0byte.zip\n\
             {ABC_SHA256}  tab\tchar.zip\n\
             short  valid.zip\n\
             {}  nonhex.zip\n",
            ABC_SHA256.to_uppercase(),
            "g".repeat(64),
        );
        let entries = parse_sha256sums_entries(&sums);
        assert_eq!(
            entries,
            vec![
                (
                    ABC_SHA256.to_owned(),
                    "sb-windows-x64-v0.1.2-setup.exe".to_owned(),
                ),
                (
                    ABC_SHA256.to_owned(),
                    "sb-windows-x64-v0.1.2.zip".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn builds_release_info_from_sha256sums_fallback() {
        let sums = format!(
            "{ABC_SHA256}  sb-linux-x64-v0.1.2.tar.gz\n\
             {ABC_SHA256}  sb-windows-x64-v0.1.2-setup.exe\n\
             {ABC_SHA256}  sb-windows-x64-v0.1.2.zip\n\
             {ABC_SHA256}  sb_0.1.2_amd64.deb\n"
        );

        let win = parse_release_from_sha256sums("v0.1.2", &sums, "windows", "x86_64").unwrap();
        assert_eq!(win.tag_name, "v0.1.2");
        assert_eq!(win.name, "v0.1.2");
        assert_eq!(win.body, "");
        assert_eq!(win.published_at, "");
        assert_eq!(
            win.html_url,
            "https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2"
        );
        assert!(win.is_installer);
        assert_eq!(
            win.target_asset,
            Some(ReleaseAssetInfo {
                name: "sb-windows-x64-v0.1.2-setup.exe".into(),
                download_url: "https://github.com/biground/SchrodingerBox/releases/download/v0.1.2/sb-windows-x64-v0.1.2-setup.exe".into(),
                size_bytes: 0,
            })
        );
        assert_eq!(
            win.checksums_asset,
            Some(ReleaseAssetInfo {
                name: "SHA256SUMS.txt".into(),
                download_url: "https://github.com/biground/SchrodingerBox/releases/download/v0.1.2/SHA256SUMS.txt".into(),
                size_bytes: 0,
            })
        );

        let linux = parse_release_from_sha256sums("v0.1.2", &sums, "linux", "x86_64").unwrap();
        assert!(!linux.is_installer);
        assert_eq!(
            linux.target_asset.as_ref().map(|a| a.name.as_str()),
            Some("sb_0.1.2_amd64.deb")
        );

        let mac = parse_release_from_sha256sums("v0.1.2", &sums, "macos", "aarch64").unwrap();
        assert_eq!(mac.target_asset, None);
        assert!(!mac.is_installer);
        assert!(mac.checksums_asset.is_some());

        assert!(parse_release_from_sha256sums("../v0.1.2", &sums, "windows", "x86_64").is_err());
        assert!(parse_release_from_sha256sums("v0.1.2", "<html>not sums</html>", "windows", "x86_64").is_err());
    }

    #[test]
    fn resolves_latest_release_with_fallback_and_merged_errors() {
        let api_release = UpdateReleaseInfo {
            tag_name: "v0.1.2".into(),
            name: "v0.1.2".into(),
            body: "release notes".into(),
            html_url: "https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2".into(),
            published_at: "2026-12-22T00:00:00Z".into(),
            target_asset: None,
            checksums_asset: None,
            is_installer: false,
        };
        let fallback_release = UpdateReleaseInfo {
            body: String::new(),
            published_at: String::new(),
            ..api_release.clone()
        };

        let ok = resolve_latest_release(
            || Ok(api_release.clone()),
            || unreachable!("fallback should not run when API succeeds"),
        )
        .unwrap();
        assert_eq!(ok, api_release);

        let recovered = resolve_latest_release(
            || Err("请求更新失败（exit code: 22）：curl: (22) The requested URL returned error: 403".into()),
            || Ok(fallback_release.clone()),
        )
        .unwrap();
        assert_eq!(recovered, fallback_release);

        let rate_limit_both_failed = resolve_latest_release(
            || Err("请求更新失败（exit code: 22）：curl: (22) The requested URL returned error: 403".into()),
            || Err("请求更新失败（exit code: 28）：timeout".into()),
        )
        .unwrap_err();
        assert!(rate_limit_both_failed.contains("403"));
        assert!(rate_limit_both_failed.contains("限流"));
        assert!(rate_limit_both_failed.contains("timeout"));

        let network_both_failed = resolve_latest_release(
            || Err("dns failure".into()),
            || Err("connection refused".into()),
        )
        .unwrap_err();
        assert!(network_both_failed.contains("dns failure"));
        assert!(network_both_failed.contains("connection refused"));
        assert!(!network_both_failed.contains("限流"));
    }
}
