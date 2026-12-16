//! Pure, GPUI-free domain model for native thread forking (`V3-19`, Schema v12).
//!
//! Enforces the v3 fork contract:
//! - Independent fork lineage (`forked_from_*`, `fork_mode`) strictly separate from delegation
//!   (`parent_thread_id` / `delegation_request_id` are never reused).
//! - Explicit distinction between native harness fork (`ForkMode::Native`) and degraded
//!   excerpt-based creation (`ForkMode::ExcerptFallback`,「摘录新建」).
//! - Clear disk disclaimer (`FORK_DISK_DISCLAIMER`) and remote-thread refusal message.

use serde::{Deserialize, Serialize};

use crate::store::truncate_utf8_bytes;

/// Mandatory UI disclaimer reminding users that thread forking only branches conversation state.
pub const FORK_DISK_DISCLAIMER: &str = "分叉不会还原硬盘代码改动";

/// Explicit error returned when a user attempts to fork a remote peer host thread.
pub const REMOTE_FORK_UNSUPPORTED_MESSAGE: &str =
    "暂不支持跨机分叉远端会话，请仅对本机工作区会话执行分叉";

/// Maximum UTF-8 byte budget for the excerpt context prefix attached to degraded excerpt forks.
pub const DEFAULT_FORK_EXCERPT_MAX_BYTES: usize = 6 * 1024;

/// Maximum number of recent user/assistant messages sampled when building an excerpt fallback.
pub const DEFAULT_FORK_EXCERPT_MAX_MESSAGES: usize = 8;

/// How a forked thread was created relative to its underlying harness runtime (`V3-19`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkMode {
    /// Native harness protocol fork succeeded (`thread/fork`, Pi `clone`/`fork`, ACP `session/fork`).
    #[default]
    Native,
    /// Harness did not support native fork (or lacked a native session ID), so Workbench created
    /// a fresh session seeded with an explicit excerpt context prefix（「摘录新建」）.
    ExcerptFallback,
}

impl ForkMode {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::ExcerptFallback => "excerpt_fallback",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native" => Some(Self::Native),
            "excerpt_fallback" | "excerpt" => Some(Self::ExcerptFallback),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "原生分叉",
            Self::ExcerptFallback => "摘录新建",
        }
    }

    pub const fn is_fallback(self) -> bool {
        matches!(self, Self::ExcerptFallback)
    }
}

/// Persisted lightweight fork origin reference bound to a forked thread (`Schema v12`, `V3-19`).
///
/// Stored in dedicated `threads.forked_from_*` / `threads.fork_mode` columns — NEVER in
/// `parent_thread_id` or `delegation_request_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadForkInfo {
    /// Source local thread ID (set to `None` if the source thread was later deleted via `ON DELETE SET NULL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_thread_id: Option<String>,
    /// Optional SQLite `item_seq` in the source thread at which the fork branched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_item_seq: Option<i64>,
    /// Snapshot of the source thread title captured at fork time so the origin bar stays readable
    /// even if the source thread is later renamed or deleted.
    pub forked_from_title: String,
    /// Whether this fork used native harness fork or degraded to explicit excerpt creation.
    pub fork_mode: ForkMode,
    /// Optional runtime explanation populated when `fork_mode == ForkMode::ExcerptFallback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// Builds a concise, deduplicated title for a newly forked thread.
pub fn format_fork_thread_title(source_title: &str) -> String {
    let trimmed = source_title.trim();
    let base = if trimmed.is_empty() {
        "新会话"
    } else {
        trimmed
            .strip_suffix(" (分叉)")
            .or_else(|| trimmed.strip_suffix("（分叉）"))
            .unwrap_or(trimmed)
            .trim()
    };
    let clean_base = if base.is_empty() { "新会话" } else { base };
    let (short, _) = truncate_utf8_bytes(clean_base, 64);
    format!("{short} (分叉)")
}

/// Formats the clickable origin summary shown in the top fork strip of a forked thread.
pub fn format_fork_origin_summary(info: &ThreadForkInfo) -> String {
    let title = if info.forked_from_title.trim().is_empty() {
        "原会话"
    } else {
        info.forked_from_title.trim()
    };
    match info.forked_from_item_seq {
        Some(seq) if seq > 0 => format!("分叉自：{title} · 节点 #{seq}"),
        _ => format!("分叉自：{title}"),
    }
}

/// Formats the explicit context excerpt prefix prefilled into the new thread's composer draft
/// when native fork is unavailable (`ForkMode::ExcerptFallback`,「摘录新建」).
pub fn build_fork_excerpt_context_prefix(
    source_title: &str,
    fork_item_seq: Option<i64>,
    fallback_reason: Option<&str>,
    excerpt_messages: &[(String, String)],
    max_bytes: usize,
) -> String {
    let max_bytes = max_bytes.max(512);
    let title = if source_title.trim().is_empty() {
        "原会话"
    } else {
        source_title.trim()
    };
    let seq_suffix = match fork_item_seq {
        Some(seq) if seq > 0 => format!("（节点 #{seq}）"),
        _ => String::new(),
    };
    let mut out = String::new();
    out.push_str(&format!("[摘录新建 · 来源于会话「{title}」{seq_suffix}]\n"));
    if let Some(reason) = fallback_reason.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("[降级说明：{reason}]\n"));
    }
    out.push_str(&format!("[提示：{FORK_DISK_DISCLAIMER}]\n"));

    if !excerpt_messages.is_empty() {
        out.push_str("\n以下是分叉点之前的对话摘录，请在此基础上继续：\n");
        let per_msg_budget = (max_bytes / excerpt_messages.len().max(1)).clamp(200, 1200);
        for (role, content) in excerpt_messages {
            let role_label = match role.as_str() {
                "user" => "用户",
                "assistant" => "助手",
                other => other,
            };
            let cleaned = content.trim();
            if cleaned.is_empty() {
                continue;
            }
            let (snippet, truncated) = truncate_utf8_bytes(cleaned, per_msg_budget);
            let line = if truncated {
                format!("- {role_label}：{snippet}…\n")
            } else {
                format!("- {role_label}：{snippet}\n")
            };
            if out.len().saturating_add(line.len()) > max_bytes {
                out.push_str("…（更早摘录已省略）\n");
                break;
            }
            out.push_str(&line);
        }
    }
    out.push_str("\n---\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_mode_round_trips_codes_and_labels() {
        assert_eq!(ForkMode::from_code(ForkMode::Native.code()), Some(ForkMode::Native));
        assert_eq!(
            ForkMode::from_code(ForkMode::ExcerptFallback.code()),
            Some(ForkMode::ExcerptFallback)
        );
        assert_eq!(ForkMode::Native.label(), "原生分叉");
        assert_eq!(ForkMode::ExcerptFallback.label(), "摘录新建");
        assert!(!ForkMode::Native.is_fallback());
        assert!(ForkMode::ExcerptFallback.is_fallback());
    }

    #[test]
    fn format_fork_title_avoids_duplicate_suffix() {
        assert_eq!(format_fork_thread_title("排查鉴权问题"), "排查鉴权问题 (分叉)");
        assert_eq!(
            format_fork_thread_title("排查鉴权问题 (分叉)"),
            "排查鉴权问题 (分叉)"
        );
        assert_eq!(format_fork_thread_title("   "), "新会话 (分叉)");
    }

    #[test]
    fn excerpt_prefix_includes_origin_reason_disclaimer_and_messages() {
        let prefix = build_fork_excerpt_context_prefix(
            "修复路由冲突",
            Some(12),
            Some("当前 agy 进程未开放 session/fork"),
            &[
                ("user".to_string(), "帮我定位路由冲突".to_string()),
                ("assistant".to_string(), "已定位到 router.rs 第 42 行".to_string()),
            ],
            2048,
        );
        assert!(prefix.contains("摘录新建"));
        assert!(prefix.contains("修复路由冲突"));
        assert!(prefix.contains("节点 #12"));
        assert!(prefix.contains("当前 agy 进程未开放 session/fork"));
        assert!(prefix.contains(FORK_DISK_DISCLAIMER));
        assert!(prefix.contains("router.rs 第 42 行"));
    }
}
