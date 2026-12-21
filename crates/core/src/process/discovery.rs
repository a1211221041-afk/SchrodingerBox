//! Automatic locators for local Harness binaries (`codex.exe` for `M1-03`, `pi` for `M2-01`,
//! and `agy.EXE` for `M3-01`).
//!
//! Codex resolution precedence:
//! 1. Explicit override path (`--codex-path` / config override)
//! 2. `WORKBENCH_CODEX_PATH` environment variable
//! 3. `PATH` lookup for `codex.exe`
//! 4. WindowsApps Store packages `OpenAI.Codex_*\app\resources\codex.exe` (highest version first),
//!    discovered via zero-subprocess Win32 AppModel Registry enumeration (since standard user tokens
//!    lack directory-listing ACLs on `C:\Program Files\WindowsApps`) plus direct directory scan
//! 5. `%USERPROFILE%\.codex\plugins\.plugin-appserver\codex.exe`
//!
//! Pi resolution precedence (`M2-01`):
//! 1. Explicit override path (`--pi-path` / config override)
//! 2. `WORKBENCH_PI_PATH` environment variable
//! 3. `PATH` lookup for `pi.exe` / `pi.cmd` / `pi.bat` (or `pi` on non-Windows)
//! 4. `%APPDATA%\npm\pi.cmd` / `pi.exe`
//! 5. `%USERPROFILE%\.local\bin\pi.exe` / `pi.cmd`
//!
//! agy resolution precedence (`M3-01`):
//! 1. Explicit override path (`--agy-path` / config override)
//! 2. `WORKBENCH_AGY_PATH` environment variable
//! 3. `PATH` lookup for `agy.EXE` / `agy.exe` / `agy.cmd` / `agy.bat` (or `agy` on non-Windows)
//! 4. `%LOCALAPPDATA%\agy\bin\agy.EXE` / `agy.exe`
//! 5. `%USERPROFILE%\.local\bin\agy.exe` / `agy.EXE`

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// GUI launches on macOS often inherit only the system directories.
pub(crate) fn harness_search_path() -> Option<std::ffi::OsString> {
    let path = std::env::var_os("PATH");
    #[cfg(target_os = "macos")]
    let path = macos_search_path(path.as_deref(), std::env::home_dir().as_deref()).or(path);
    path
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn extra_macos_bin_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = home {
        dirs.extend(
            [
                ".npm-global/bin",
                "Library/pnpm",
                ".volta/bin",
                ".bun/bin",
                ".local/bin",
                "bin",
            ]
            .map(|dir| home.join(dir)),
        );
    }
    dirs
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_search_path(
    path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<std::ffi::OsString> {
    let mut dirs: Vec<_> = path
        .filter(|value| !value.is_empty())
        .into_iter()
        .flat_map(std::env::split_paths)
        .collect();
    let standard = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from);
    for dir in extra_macos_bin_dirs(home).into_iter().chain(standard) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()
}

/// Origin describing how a `codex.exe` binary was located.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexBinarySource {
    ExplicitOverride,
    EnvOverride,
    PathLookup,
    WindowsApps,
    PluginAppServer,
    #[cfg(unix)]
    UserLocalBin,
}

impl CodexBinarySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "override",
            Self::EnvOverride => "WORKBENCH_CODEX_PATH",
            Self::PathLookup => "PATH",
            Self::WindowsApps => "WindowsApps",
            Self::PluginAppServer => "plugin-appserver",
            #[cfg(unix)]
            Self::UserLocalBin => "~/.local/bin",
        }
    }
}

/// Discovered `codex.exe` path paired with its resolution source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCodexBinary {
    pub path: PathBuf,
    pub source: CodexBinarySource,
}

/// Discovers the best available local `codex.exe` binary according to M1-03 precedence.
pub fn discover_codex_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    discover_codex_binary_detailed(override_path).map(|found| found.path)
}

/// Discovers the best available local `codex.exe` binary together with its discovery source.
pub fn discover_codex_binary_detailed(
    override_path: Option<&Path>,
) -> Option<DiscoveredCodexBinary> {
    let env_override = std::env::var_os("WORKBENCH_CODEX_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_var = harness_search_path();
    let user_profile = std::env::home_dir();

    #[cfg(windows)]
    let windows_apps_roots = windows_registry::enumerate_openai_codex_package_roots();
    #[cfg(not(windows))]
    let windows_apps_roots = Vec::new();
    let windows_apps_dir = cfg!(windows).then(|| Path::new(r"C:\Program Files\WindowsApps"));

    discover_with_inputs(
        override_path,
        env_override.as_deref(),
        path_var.as_deref(),
        &windows_apps_roots,
        windows_apps_dir,
        user_profile.as_deref(),
    )
}

fn discover_with_inputs(
    override_path: Option<&Path>,
    env_override: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    registry_package_roots: &[(String, PathBuf)],
    windows_apps_dir: Option<&Path>,
    user_profile: Option<&Path>,
) -> Option<DiscoveredCodexBinary> {
    // 1a. Explicit override (`--codex-path` / config)
    if let Some(p) = override_path
        && executable_file(p)
    {
        return Some(DiscoveredCodexBinary {
            path: p.to_path_buf(),
            source: CodexBinarySource::ExplicitOverride,
        });
    }

    // 1b. `WORKBENCH_CODEX_PATH`
    if let Some(p) = env_override
        && executable_file(p)
    {
        return Some(DiscoveredCodexBinary {
            path: p.to_path_buf(),
            source: CodexBinarySource::EnvOverride,
        });
    }

    // 2. `PATH` lookup
    if let Some(found) = find_in_path(path_var) {
        return Some(DiscoveredCodexBinary {
            path: found,
            source: CodexBinarySource::PathLookup,
        });
    }

    // 3. WindowsApps `OpenAI.Codex_*\app\resources\codex.exe` (highest version first)
    if let Some(found) = find_latest_windows_apps_codex(registry_package_roots, windows_apps_dir) {
        return Some(DiscoveredCodexBinary {
            path: found,
            source: CodexBinarySource::WindowsApps,
        });
    }

    // 4. `%USERPROFILE%\.codex\plugins\.plugin-appserver\codex.exe`
    if let Some(home) = user_profile {
        #[cfg(unix)]
        {
            let path = home.join(".local/bin/codex");
            if executable_file(&path) {
                return Some(DiscoveredCodexBinary {
                    path,
                    source: CodexBinarySource::UserLocalBin,
                });
            }
        }
        let plugin_candidate = home
            .join(".codex")
            .join("plugins")
            .join(".plugin-appserver")
            .join(codex_exe_name());
        if executable_file(&plugin_candidate) {
            return Some(DiscoveredCodexBinary {
                path: plugin_candidate,
                source: CodexBinarySource::PluginAppServer,
            });
        }
    }

    None
}

/// Origin describing how a local `pi` binary was located.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiBinarySource {
    ExplicitOverride,
    EnvOverride,
    PathLookup,
    AppDataNpm,
    UserLocalBin,
}

impl PiBinarySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "override",
            Self::EnvOverride => "WORKBENCH_PI_PATH",
            Self::PathLookup => "PATH",
            Self::AppDataNpm => "%APPDATA%\\npm",
            Self::UserLocalBin => {
                if cfg!(windows) {
                    r"%USERPROFILE%\.local\bin"
                } else {
                    "~/.local/bin"
                }
            }
        }
    }
}

/// Discovered `pi` executable path paired with its resolution source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPiBinary {
    pub path: PathBuf,
    pub source: PiBinarySource,
}

/// Discovers the best available local `pi` binary according to M2-01 precedence.
pub fn discover_pi_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    discover_pi_binary_detailed(override_path).map(|found| found.path)
}

/// Discovers the best available local `pi` binary together with its discovery source.
pub fn discover_pi_binary_detailed(override_path: Option<&Path>) -> Option<DiscoveredPiBinary> {
    let env_override = std::env::var_os("WORKBENCH_PI_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_var = harness_search_path();
    let appdata = std::env::var_os("APPDATA")
        .filter(|v| cfg!(windows) && !v.is_empty())
        .map(PathBuf::from);
    let user_profile = std::env::home_dir();

    discover_pi_with_inputs(
        override_path,
        env_override.as_deref(),
        path_var.as_deref(),
        appdata.as_deref(),
        user_profile.as_deref(),
    )
}

fn discover_pi_with_inputs(
    override_path: Option<&Path>,
    env_override: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    appdata: Option<&Path>,
    user_profile: Option<&Path>,
) -> Option<DiscoveredPiBinary> {
    // 1. Explicit override (`--pi-path` / config)
    if let Some(p) = override_path
        && executable_file(p)
    {
        return Some(DiscoveredPiBinary {
            path: p.to_path_buf(),
            source: PiBinarySource::ExplicitOverride,
        });
    }

    // 2. `WORKBENCH_PI_PATH`
    if let Some(p) = env_override
        && executable_file(p)
    {
        return Some(DiscoveredPiBinary {
            path: p.to_path_buf(),
            source: PiBinarySource::EnvOverride,
        });
    }

    // 3. `PATH` lookup (`pi.exe`, `pi.cmd`, `pi.bat` on Windows; `pi` on Unix)
    if let Some(found) = find_any_in_path(path_var, pi_path_candidates()) {
        return Some(DiscoveredPiBinary {
            path: found,
            source: PiBinarySource::PathLookup,
        });
    }

    // 4. `%APPDATA%\npm\pi.cmd` / `pi.exe`
    if let Some(appdata_dir) = appdata {
        let npm_dir = appdata_dir.join("npm");
        for name in pi_npm_candidates() {
            let candidate = npm_dir.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredPiBinary {
                    path: candidate,
                    source: PiBinarySource::AppDataNpm,
                });
            }
        }
    }

    // 5. `%USERPROFILE%\.local\bin\pi.exe` / `pi.cmd`
    if let Some(home) = user_profile {
        let local_bin = home.join(".local").join("bin");
        for name in pi_path_candidates() {
            let candidate = local_bin.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredPiBinary {
                    path: candidate,
                    source: PiBinarySource::UserLocalBin,
                });
            }
        }
    }

    None
}

fn pi_path_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["pi.exe", "pi.cmd", "pi.bat"]
    } else {
        &["pi"]
    }
}

fn pi_npm_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["pi.cmd", "pi.exe", "pi.bat"]
    } else {
        &["pi"]
    }
}

/// Origin describing how a local `agy` binary was located (`M3-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyBinarySource {
    ExplicitOverride,
    EnvOverride,
    PathLookup,
    LocalAppData,
    UserLocalBin,
}

impl AgyBinarySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "override",
            Self::EnvOverride => "WORKBENCH_AGY_PATH",
            Self::PathLookup => "PATH",
            Self::LocalAppData => "%LOCALAPPDATA%\\agy\\bin",
            Self::UserLocalBin => {
                if cfg!(windows) {
                    r"%USERPROFILE%\.local\bin"
                } else {
                    "~/.local/bin"
                }
            }
        }
    }
}

/// Discovered `agy` executable path paired with its resolution source (`M3-01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAgyBinary {
    pub path: PathBuf,
    pub source: AgyBinarySource,
}

/// Discovers the best available local `agy` binary according to M3-01 precedence.
pub fn discover_agy_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    discover_agy_binary_detailed(override_path).map(|found| found.path)
}

/// Discovers the best available local `agy` binary together with its discovery source.
pub fn discover_agy_binary_detailed(override_path: Option<&Path>) -> Option<DiscoveredAgyBinary> {
    let env_override = std::env::var_os("WORKBENCH_AGY_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_var = harness_search_path();
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| cfg!(windows) && !v.is_empty())
        .map(PathBuf::from);
    let user_profile = std::env::home_dir();

    discover_agy_with_inputs(
        override_path,
        env_override.as_deref(),
        path_var.as_deref(),
        local_appdata.as_deref(),
        user_profile.as_deref(),
    )
}

fn discover_agy_with_inputs(
    override_path: Option<&Path>,
    env_override: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    local_appdata: Option<&Path>,
    user_profile: Option<&Path>,
) -> Option<DiscoveredAgyBinary> {
    // 1. Explicit override (`--agy-path` / config)
    if let Some(p) = override_path
        && executable_file(p)
    {
        return Some(DiscoveredAgyBinary {
            path: p.to_path_buf(),
            source: AgyBinarySource::ExplicitOverride,
        });
    }

    // 2. `WORKBENCH_AGY_PATH`
    if let Some(p) = env_override
        && executable_file(p)
    {
        return Some(DiscoveredAgyBinary {
            path: p.to_path_buf(),
            source: AgyBinarySource::EnvOverride,
        });
    }

    // 3. `PATH` lookup
    if let Some(found) = find_any_in_path(path_var, agy_path_candidates()) {
        return Some(DiscoveredAgyBinary {
            path: found,
            source: AgyBinarySource::PathLookup,
        });
    }

    // 4. `%LOCALAPPDATA%\agy\bin\agy.EXE` / `agy.exe`
    if let Some(local_dir) = local_appdata {
        let bin_dir = local_dir.join("agy").join("bin");
        for name in agy_local_appdata_candidates() {
            let candidate = bin_dir.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredAgyBinary {
                    path: candidate,
                    source: AgyBinarySource::LocalAppData,
                });
            }
        }
    }

    // 5. `%USERPROFILE%\.local\bin\agy.EXE` / `agy.exe`
    if let Some(home) = user_profile {
        let local_bin = home.join(".local").join("bin");
        for name in agy_path_candidates() {
            let candidate = local_bin.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredAgyBinary {
                    path: candidate,
                    source: AgyBinarySource::UserLocalBin,
                });
            }
        }
    }

    None
}

fn agy_path_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["agy.EXE", "agy.exe", "agy.cmd", "agy.bat"]
    } else {
        &["agy"]
    }
}

fn agy_local_appdata_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["agy.EXE", "agy.exe"]
    } else {
        &["agy"]
    }
}

fn find_any_in_path(
    path_var: Option<&std::ffi::OsStr>,
    candidates: &[&str],
) -> Option<PathBuf> {
    let raw = path_var?;
    for dir in std::env::split_paths(raw) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in candidates {
            let candidate = dir.join(name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn codex_exe_name() -> &'static str {
    if cfg!(windows) { "codex.exe" } else { "codex" }
}

fn find_in_path(path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    find_any_in_path(path_var, &[codex_exe_name()])
}

/// Path candidates on Unix need an execute bit, including npm script shims.
pub fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_latest_windows_apps_codex(
    registry_package_roots: &[(String, PathBuf)],
    windows_apps_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();

    for (pkg_name, root_dir) in registry_package_roots {
        if let Some(version) = parse_openai_codex_package_version(pkg_name) {
            let exe = root_dir.join("app").join("resources").join(codex_exe_name());
            if exe.is_file() {
                candidates.push((version, pkg_name.clone(), exe));
            }
        }
    }

    if let Some(apps_dir) = windows_apps_dir
        && let Ok(entries) = std::fs::read_dir(apps_dir)
    {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(version) = parse_openai_codex_package_version(&name) {
                let exe = entry
                    .path()
                    .join("app")
                    .join("resources")
                    .join(codex_exe_name());
                if exe.is_file()
                    && !candidates
                        .iter()
                        .any(|(_, _, existing)| existing.eq(&exe))
                {
                    candidates.push((version, name, exe));
                }
            }
        }
    }

    candidates.sort_by(|a, b| compare_version_vecs(&b.0, &a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().next().map(|(_, _, path)| path)
}

/// Parses the dotted numeric version from an AppX package full name matching
/// `OpenAI.Codex_<v1>.<v2>.<v3>.<v4>_...` (case-insensitive prefix).
///
/// Rejects unrelated sibling packages such as `OpenAI.CodexPrimaryRuntime...`.
pub(crate) fn parse_openai_codex_package_version(package_full_name: &str) -> Option<Vec<u64>> {
    const PREFIX: &str = "openai.codex_";
    let lower = package_full_name.to_ascii_lowercase();
    if !lower.starts_with(PREFIX) {
        return None;
    }
    let rest = &package_full_name[PREFIX.len()..];
    let version_part = rest.split('_').next()?;
    if version_part.is_empty() {
        return None;
    }
    let parts: Option<Vec<u64>> = version_part
        .split('.')
        .map(|seg| seg.parse::<u64>().ok())
        .collect();
    parts.filter(|v| !v.is_empty())
}

fn compare_version_vecs(a: &[u64], b: &[u64]) -> Ordering {
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

#[cfg(windows)]
mod windows_registry {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};

    const HKEY_CURRENT_USER: isize = -2147483647_isize; // 0x80000001
    const HKEY_LOCAL_MACHINE: isize = -2147483646_isize; // 0x80000002
    const KEY_READ: u32 = 0x0002_0019;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_NO_MORE_ITEMS: i32 = 259;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegEnumKeyExW(
            h_key: isize,
            dw_index: u32,
            lp_name: *mut u16,
            lpcch_name: *mut u32,
            lp_reserved: *mut u32,
            lp_class: *mut u16,
            lpcch_class: *mut u32,
            lpft_last_write_time: *mut u64,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
    }

    struct RegKeyGuard(isize);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Queries Windows AppModel package registry keys (readable by standard non-elevated users)
    /// to resolve `(PackageFullName, PackageRootFolder)` pairs for `OpenAI.Codex_*` packages.
    pub(super) fn enumerate_openai_codex_package_roots() -> Vec<(String, PathBuf)> {
        let mut results = Vec::new();
        let sources = [
            (
                HKEY_CURRENT_USER,
                r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages",
            ),
            (
                HKEY_LOCAL_MACHINE,
                r"SOFTWARE\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\PackageRepository\Packages",
            ),
        ];

        for (hive, subkey) in sources {
            collect_from_registry_key(hive, subkey, &mut results);
        }
        results
    }

    fn collect_from_registry_key(hive: isize, subkey: &str, out: &mut Vec<(String, PathBuf)>) {
        let wide_sub = to_wide_null(subkey);
        let mut raw_key: isize = 0;
        let status = unsafe { RegOpenKeyExW(hive, wide_sub.as_ptr(), 0, KEY_READ, &mut raw_key) };
        if status != ERROR_SUCCESS || raw_key == 0 {
            return;
        }
        let parent = RegKeyGuard(raw_key);

        let mut index = 0u32;
        let mut name_buf = vec![0u16; 512];
        loop {
            let mut name_len = name_buf.len() as u32;
            let enum_status = unsafe {
                RegEnumKeyExW(
                    parent.0,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            index = index.saturating_add(1);
            if enum_status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if enum_status != ERROR_SUCCESS {
                continue;
            }

            let pkg_name = OsString::from_wide(&name_buf[..name_len as usize])
                .to_string_lossy()
                .into_owned();
            if !pkg_name.to_ascii_lowercase().starts_with("openai.codex_") {
                continue;
            }
            if out.iter().any(|(existing, _)| existing.eq_ignore_ascii_case(&pkg_name)) {
                continue;
            }

            let root_folder = query_package_root_folder(parent.0, &pkg_name).unwrap_or_else(|| {
                PathBuf::from(r"C:\Program Files\WindowsApps").join(&pkg_name)
            });
            out.push((pkg_name, root_folder));
        }
    }

    fn query_package_root_folder(parent_key: isize, child_name: &str) -> Option<PathBuf> {
        let wide_child = to_wide_null(child_name);
        let mut child_key: isize = 0;
        let open_status =
            unsafe { RegOpenKeyExW(parent_key, wide_child.as_ptr(), 0, KEY_READ, &mut child_key) };
        if open_status != ERROR_SUCCESS || child_key == 0 {
            return None;
        }
        let guard = RegKeyGuard(child_key);

        let value_name = to_wide_null("PackageRootFolder");
        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let size_status = unsafe {
            RegQueryValueExW(
                guard.0,
                value_name.as_ptr(),
                null_mut(),
                &mut reg_type,
                null_mut(),
                &mut byte_len,
            )
        };
        if size_status != ERROR_SUCCESS
            || byte_len == 0
            || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
        {
            return None;
        }

        let mut data = vec![0u16; (byte_len as usize).div_ceil(2)];
        let mut actual_bytes = (data.len() * 2) as u32;
        let read_status = unsafe {
            RegQueryValueExW(
                guard.0,
                value_name.as_ptr(),
                null_mut(),
                &mut reg_type,
                data.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if read_status != ERROR_SUCCESS {
            return None;
        }

        let wide_len = (actual_bytes as usize) / 2;
        let slice = &data[..wide_len.min(data.len())];
        let trimmed_len = slice
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(slice.len());
        let path_str = OsString::from_wide(&slice[..trimmed_len]);
        let _ = null::<u16>();
        (!path_str.is_empty()).then(|| PathBuf::from(path_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn touch_file(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn macos_search_path_preserves_priority_and_appends_missing_bins_once() {
        let path = std::env::join_paths(["/custom", "/usr/local/bin"]).unwrap();
        let home = Path::new("/Users/example");
        let expanded = macos_search_path(Some(&path), Some(home)).unwrap();
        let dirs: Vec<_> = std::env::split_paths(&expanded).collect();
        assert_eq!(
            dirs,
            [
                "/custom",
                "/usr/local/bin",
                "/opt/homebrew/bin",
                "/Users/example/.npm-global/bin",
                "/Users/example/Library/pnpm",
                "/Users/example/.volta/bin",
                "/Users/example/.bun/bin",
                "/Users/example/.local/bin",
                "/Users/example/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
            .map(PathBuf::from)
        );
        let fallback = macos_search_path(None, None).unwrap();
        assert_eq!(std::env::split_paths(&fallback).count(), 6);
    }

    #[test]
    fn codex_discovery_follows_strict_precedence_and_numeric_windows_apps_version_order() {
        let root = std::env::temp_dir().join(format!(
            "gpui-workbench-codex-discovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let override_exe = root.join("override").join(codex_exe_name());
        let env_exe = root.join("env").join(codex_exe_name());
        let path_dir = root.join("path_bin");
        let path_exe = path_dir.join(codex_exe_name());
        let apps_dir = root.join("WindowsApps");
        let old_pkg = apps_dir
            .join("OpenAI.Codex_26.900.100.0_x64__2p2nqsd0c76g0")
            .join("app")
            .join("resources")
            .join(codex_exe_name());
        let mid_pkg = apps_dir
            .join("OpenAI.Codex_26.1209.999.0_x64__2p2nqsd0c76g0")
            .join("app")
            .join("resources")
            .join(codex_exe_name());
        let new_pkg = apps_dir
            .join("OpenAI.Codex_26.1209.2433.0_x64__2p2nqsd0c76g0")
            .join("app")
            .join("resources")
            .join(codex_exe_name());
        let runtime_pkg = apps_dir
            .join("OpenAI.CodexPrimaryRuntime.v26-1209-1414-0_99.9999.9999.0_x64__abc")
            .join("app")
            .join("resources")
            .join(codex_exe_name());
        let profile_dir = root.join("userprofile");
        let plugin_exe = profile_dir
            .join(".codex")
            .join("plugins")
            .join(".plugin-appserver")
            .join(codex_exe_name());

        for p in [
            &override_exe,
            &env_exe,
            &path_exe,
            &old_pkg,
            &mid_pkg,
            &new_pkg,
            &runtime_pkg,
            &plugin_exe,
        ] {
            touch_file(p);
        }

        let path_env = OsString::from(path_dir.as_os_str());

        // 1. Explicit override wins over everything.
        let r1 = discover_with_inputs(
            Some(&override_exe),
            Some(&env_exe),
            Some(&path_env),
            &[],
            Some(&apps_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r1.source, CodexBinarySource::ExplicitOverride);
        assert_eq!(r1.path, override_exe);

        // 2. Env override wins over PATH / WindowsApps / plugin.
        let r2 = discover_with_inputs(
            None,
            Some(&env_exe),
            Some(&path_env),
            &[],
            Some(&apps_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r2.source, CodexBinarySource::EnvOverride);
        assert_eq!(r2.path, env_exe);

        // 3. PATH wins over WindowsApps / plugin.
        let r3 = discover_with_inputs(
            None,
            None,
            Some(&path_env),
            &[],
            Some(&apps_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r3.source, CodexBinarySource::PathLookup);
        assert_eq!(r3.path, path_exe);

        // 4. WindowsApps picks numerically highest `OpenAI.Codex_*` version (ignoring PrimaryRuntime).
        let r4 = discover_with_inputs(
            None,
            None,
            None,
            &[],
            Some(&apps_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r4.source, CodexBinarySource::WindowsApps);
        assert_eq!(r4.path, new_pkg);

        // 5. Fallback to `%USERPROFILE%\.codex\plugins\.plugin-appserver\codex.exe`.
        let r5 = discover_with_inputs(None, None, None, &[], None, Some(&profile_dir)).unwrap();
        assert_eq!(r5.source, CodexBinarySource::PluginAppServer);
        assert_eq!(r5.path, plugin_exe);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn package_version_parser_extracts_numeric_segments_and_rejects_non_codex_packages() {
        assert_eq!(
            parse_openai_codex_package_version("OpenAI.Codex_26.1209.2433.0_x64__2p2nqsd0c76g0"),
            Some(vec![26, 1209, 2433, 0])
        );
        assert_eq!(
            parse_openai_codex_package_version(
                "OpenAI.CodexPrimaryRuntime.v26-1209-1414-0_26.1209.1414.0_x64__3k8sg7r9htsxt"
            ),
            None
        );
        assert_eq!(parse_openai_codex_package_version("OpenAI.Codex_invalid"), None);
    }

    #[test]
    fn pi_discovery_follows_strict_precedence_override_env_path_and_appdata_npm() {
        let root = std::env::temp_dir().join(format!(
            "gpui-workbench-pi-discovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let override_bin = root.join("override").join("pi.exe");
        let env_bin = root.join("env").join("pi.cmd");
        let path_dir = root.join("path_bin");
        let path_bin = path_dir.join(if cfg!(windows) { "pi.cmd" } else { "pi" });
        let appdata_dir = root.join("AppData");
        let npm_cmd = appdata_dir
            .join("npm")
            .join(if cfg!(windows) { "pi.cmd" } else { "pi" });
        let npm_exe = appdata_dir.join("npm").join("pi.exe");
        let profile_dir = root.join("UserProfile");
        let local_bin = profile_dir
            .join(".local")
            .join("bin")
            .join(if cfg!(windows) { "pi.exe" } else { "pi" });

        for p in [
            &override_bin,
            &env_bin,
            &path_bin,
            &npm_cmd,
            &npm_exe,
            &local_bin,
        ] {
            touch_file(p);
        }

        let path_env = OsString::from(path_dir.as_os_str());

        let r1 = discover_pi_with_inputs(
            Some(&override_bin),
            Some(&env_bin),
            Some(&path_env),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r1.source, PiBinarySource::ExplicitOverride);
        assert_eq!(r1.path, override_bin);

        let r2 = discover_pi_with_inputs(
            None,
            Some(&env_bin),
            Some(&path_env),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r2.source, PiBinarySource::EnvOverride);
        assert_eq!(r2.path, env_bin);

        let r3 = discover_pi_with_inputs(
            None,
            None,
            Some(&path_env),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r3.source, PiBinarySource::PathLookup);
        assert_eq!(r3.path, path_bin);

        let r4 = discover_pi_with_inputs(
            None,
            None,
            None,
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r4.source, PiBinarySource::AppDataNpm);
        assert_eq!(r4.path, npm_cmd);

        let r5 = discover_pi_with_inputs(None, None, None, None, Some(&profile_dir)).unwrap();
        assert_eq!(r5.source, PiBinarySource::UserLocalBin);
        assert_eq!(r5.path, local_bin);

        assert!(discover_pi_with_inputs(None, None, None, None, None).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_discovery_follows_strict_precedence_override_env_path_and_localappdata() {
        let root = std::env::temp_dir().join(format!(
            "gpui-workbench-agy-discovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let override_bin = root.join("override").join("agy.EXE");
        let env_bin = root.join("env").join("agy.EXE");
        let path_dir = root.join("path_bin");
        let path_bin = path_dir.join(if cfg!(windows) { "agy.EXE" } else { "agy" });
        let local_appdata = root.join("LocalAppData");
        let local_agy = local_appdata
            .join("agy")
            .join("bin")
            .join(if cfg!(windows) { "agy.EXE" } else { "agy" });
        let profile_dir = root.join("UserProfile");
        let user_local_bin = profile_dir
            .join(".local")
            .join("bin")
            .join(if cfg!(windows) { "agy.EXE" } else { "agy" });

        for p in [
            &override_bin,
            &env_bin,
            &path_bin,
            &local_agy,
            &user_local_bin,
        ] {
            touch_file(p);
        }

        let path_env = OsString::from(path_dir.as_os_str());

        let r1 = discover_agy_with_inputs(
            Some(&override_bin),
            Some(&env_bin),
            Some(&path_env),
            Some(&local_appdata),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r1.source, AgyBinarySource::ExplicitOverride);
        assert_eq!(r1.path, override_bin);

        let r2 = discover_agy_with_inputs(
            None,
            Some(&env_bin),
            Some(&path_env),
            Some(&local_appdata),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r2.source, AgyBinarySource::EnvOverride);
        assert_eq!(r2.path, env_bin);

        let r3 = discover_agy_with_inputs(
            None,
            None,
            Some(&path_env),
            Some(&local_appdata),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r3.source, AgyBinarySource::PathLookup);
        assert_eq!(r3.path, path_bin);

        let r4 = discover_agy_with_inputs(
            None,
            None,
            None,
            Some(&local_appdata),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r4.source, AgyBinarySource::LocalAppData);
        assert_eq!(r4.path, local_agy);

        let r5 = discover_agy_with_inputs(None, None, None, None, Some(&profile_dir)).unwrap();
        assert_eq!(r5.source, AgyBinarySource::UserLocalBin);
        assert_eq!(r5.path, user_local_bin);

        assert!(discover_agy_with_inputs(None, None, None, None, None).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn live_machine_discovery_finds_installed_agy_binary() {
        let found = discover_agy_binary_detailed(None);
        assert!(
            found.is_some(),
            "expected local Windows machine to discover installed agy.EXE"
        );
        let found = found.unwrap();
        assert!(found.path.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn live_machine_discovery_finds_installed_codex_binary() {
        let found = discover_codex_binary_detailed(None);
        assert!(
            found.is_some(),
            "expected local Windows machine to discover installed codex.exe"
        );
        let found = found.unwrap();
        assert!(found.path.is_file());
        // If WindowsApps OpenAI.Codex is installed on this host, verify registry lookup resolved it.
        if found.source == CodexBinarySource::WindowsApps {
            assert!(
                found
                    .path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("openai.codex_"),
                "unexpected WindowsApps path: {:?}",
                found.path
            );
        }
    }
}
