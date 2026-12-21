use std::path::PathBuf;

use gpui::{App, AppContext as _, Entity, Global};
use workbench_core::updater::{
    UpdateCheckOutcome, UpdateInstallAction, UpdateReleaseInfo, check_latest_release,
    download_and_verify_release, launch_downloaded_update,
};

pub fn current_app_version() -> &'static str {
    env!("SB_APP_VERSION")
}

pub enum AppUpdateStatus {
    Idle,
    Checking,
    UpToDate {
        latest: String,
    },
    Available {
        release: UpdateReleaseInfo,
    },
    Downloading {
        release: UpdateReleaseInfo,
    },
    ReadyToOpen {
        release: UpdateReleaseInfo,
        file_path: PathBuf,
        instruction: String,
    },
    Installing {
        release: UpdateReleaseInfo,
    },
    Failed {
        message: String,
        retry_release: Option<UpdateReleaseInfo>,
    },
}

impl AppUpdateStatus {
    fn can_check(&self, silent: bool) -> bool {
        // A manual action during the startup delay takes precedence.
        match self {
            Self::Idle => true,
            Self::Checking | Self::Downloading { .. } | Self::Installing { .. } => false,
            _ => !silent,
        }
    }
}

struct AppUpdateModel {
    status: AppUpdateStatus,
}

pub struct AppUpdateGlobal(Entity<AppUpdateModel>);
impl Global for AppUpdateGlobal {}

pub fn init_app_updater(cx: &mut App) {
    let model = cx.new(|_| AppUpdateModel {
        status: AppUpdateStatus::Idle,
    });
    cx.set_global(AppUpdateGlobal(model));
}

pub fn update_status(cx: &App) -> &AppUpdateStatus {
    cx.try_global::<AppUpdateGlobal>()
        .map_or(&AppUpdateStatus::Idle, |global| &global.0.read(cx).status)
}

fn set_status(status: AppUpdateStatus, cx: &mut App) {
    let model = cx.global::<AppUpdateGlobal>().0.clone();
    model.update(cx, |model, cx| {
        model.status = status;
        cx.notify();
    });
    // Both windows read the model without rendering it as a view.
    cx.refresh_windows();
}

fn check_status(result: Result<UpdateCheckOutcome, String>, silent: bool) -> AppUpdateStatus {
    match result {
        Ok(UpdateCheckOutcome::UpToDate { latest, .. }) => AppUpdateStatus::UpToDate { latest },
        Ok(UpdateCheckOutcome::UpdateAvailable { release, .. }) => {
            AppUpdateStatus::Available { release }
        }
        Err(_) if silent => AppUpdateStatus::Idle,
        Err(message) => AppUpdateStatus::Failed {
            message,
            retry_release: None,
        },
    }
}

pub fn trigger_update_check(silent: bool, cx: &mut App) {
    if !update_status(cx).can_check(silent) {
        return;
    }
    set_status(AppUpdateStatus::Checking, cx);
    let task = cx
        .background_executor()
        .spawn(async { check_latest_release(current_app_version()) });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| set_status(check_status(result, silent), cx));
    })
    .detach();
}

// Core allows downloads without a checksum manifest. In-app installation requires verification.
pub fn download_issue(release: &UpdateReleaseInfo) -> Option<&'static str> {
    if release.target_asset.is_none() {
        Some("此版本暂未提供适用于当前系统的更新包。")
    } else if release.checksums_asset.is_none() {
        Some("发布页缺少 SHA256SUMS.txt，暂时无法校验更新包。请稍后重新检查。")
    } else {
        None
    }
}

pub fn trigger_update_download_and_install(cx: &mut App) {
    let release = match update_status(cx) {
        AppUpdateStatus::Available { release }
        | AppUpdateStatus::Failed {
            retry_release: Some(release),
            ..
        } if download_issue(release).is_none() => release.clone(),
        _ => return,
    };
    set_status(
        AppUpdateStatus::Downloading {
            release: release.clone(),
        },
        cx,
    );
    let task = cx.background_executor().spawn(async move {
        let dest_dir = std::env::temp_dir().join("schrodingerbox-updates");
        let result = download_and_verify_release(&release, &dest_dir)
            .and_then(|file_path| launch_downloaded_update(&file_path, release.is_installer));
        match result {
            Ok(UpdateInstallAction::LaunchedInstallerAndShouldExit { .. }) => {
                AppUpdateStatus::Installing { release }
            }
            Ok(UpdateInstallAction::OpenedDownloadFolder {
                file_path,
                instruction,
            }) => AppUpdateStatus::ReadyToOpen {
                release,
                file_path,
                instruction,
            },
            Err(message) => AppUpdateStatus::Failed {
                message,
                retry_release: Some(release),
            },
        }
    });
    cx.spawn(async move |cx| {
        let status = task.await;
        cx.update(|cx| {
            let installing = matches!(status, AppUpdateStatus::Installing { .. });
            set_status(status, cx);
            if installing {
                // Flush drafts and shut down the background host before cx.quit().
                crate::request_explicit_app_exit(cx);
            }
        });
    })
    .detach();
}

pub fn summarize_release_notes(body: &str, max_lines: usize) -> String {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(max_lines)
        .map(|line| {
            let mut chars = line.chars();
            let mut text: String = chars.by_ref().take(120).collect();
            if chars.next().is_some() {
                text.pop();
                text.push('…');
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_update_pill_label(status: &AppUpdateStatus) -> Option<String> {
    match status {
        AppUpdateStatus::Available { release } | AppUpdateStatus::ReadyToOpen { release, .. } => {
            Some(format!(
                "更新 v{}",
                release.tag_name.trim_start_matches('v')
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> UpdateReleaseInfo {
        UpdateReleaseInfo {
            tag_name: "v1.2.3".into(),
            name: String::new(),
            body: String::new(),
            html_url: String::new(),
            published_at: String::new(),
            target_asset: None,
            checksums_asset: None,
            is_installer: false,
        }
    }

    #[test]
    fn release_summary_skips_blank_lines_and_limits_rows() {
        let body = "  第一项 \r\n\n  第二项\n第三项";
        assert_eq!(summarize_release_notes(body, 2), "第一项\n第二项");
        assert_eq!(summarize_release_notes(body, 0), "");
        assert_eq!(summarize_release_notes(" \n\t", 3), "");
    }

    #[test]
    fn release_summary_truncates_long_unicode_lines() {
        let summary = summarize_release_notes(&"新".repeat(500), 1);
        assert!(summary.ends_with('…'));
        assert!(summary.chars().count() <= 120);
    }

    #[test]
    fn update_pill_only_shows_available_or_downloaded_releases() {
        use AppUpdateStatus::*;
        for status in [
            Available { release: release() },
            ReadyToOpen {
                release: release(),
                file_path: "update.zip".into(),
                instruction: String::new(),
            },
        ] {
            assert_eq!(
                format_update_pill_label(&status).as_deref(),
                Some("更新 v1.2.3")
            );
        }
        for status in [
            Idle,
            Checking,
            UpToDate {
                latest: "v1.2.3".into(),
            },
            Downloading { release: release() },
            Installing { release: release() },
            Failed {
                message: "失败".into(),
                retry_release: Some(release()),
            },
        ] {
            assert_eq!(format_update_pill_label(&status), None);
        }
    }

    #[test]
    fn only_silent_check_suppresses_errors() {
        assert!(matches!(
            check_status(Err("离线".into()), true),
            AppUpdateStatus::Idle
        ));
        assert!(matches!(
            check_status(Err("离线".into()), false),
            AppUpdateStatus::Failed { message, retry_release: None } if message == "离线"
        ));
    }

    #[test]
    fn download_requires_platform_package_and_checksum_manifest() {
        use workbench_core::updater::ReleaseAssetInfo;
        let mut info = release();
        assert!(download_issue(&info).is_some());
        info.target_asset = Some(ReleaseAssetInfo {
            name: "update.zip".into(),
            download_url: String::new(),
            size_bytes: 1,
        });
        assert!(download_issue(&info).is_some());
        info.checksums_asset = Some(ReleaseAssetInfo {
            name: "SHA256SUMS.txt".into(),
            download_url: String::new(),
            size_bytes: 1,
        });
        assert_eq!(download_issue(&info), None);
    }

    #[test]
    fn startup_check_never_overwrites_manual_work() {
        use AppUpdateStatus::*;
        assert!(Idle.can_check(true));
        for busy in [
            Checking,
            Downloading { release: release() },
            Installing { release: release() },
        ] {
            assert!(!busy.can_check(true));
            assert!(!busy.can_check(false));
        }
        let available = Available { release: release() };
        assert!(!available.can_check(true));
        assert!(available.can_check(false));
    }
}
