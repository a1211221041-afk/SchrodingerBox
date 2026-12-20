//! Local image attachment domain model, bounded validation, on-disk storage,
//! and bounded thumbnail generation (`V3-14`).
//!
//! Design invariants:
//! - Original image binaries are NEVER stored in SQLite `payload_blobs` TEXT table;
//!   they live under the local `attachments/` directory alongside the SQLite database.
//! - Hard byte/dimension/pixel/count caps prevent 4K/oversized screenshots from blowing
//!   past the desktop 100 MiB working-set budget.
//! - Thumbnails are bounded to [`THUMBNAIL_MAX_EDGE`] pixels so UI rendering never decodes
//!   full-resolution 4K bitmaps into GPUI textures.

use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::imageops::FilterType;
use image::{ImageFormat as RasterFormat, ImageReader};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

/// Single image file size cap (`8 MiB`).
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;
/// Single image max width or height (`4096 px`).
pub const MAX_IMAGE_ATTACHMENT_DIMENSION: u32 = 4096;
/// Single image max total pixel count (`4096 * 4096 = 16 MP`).
pub const MAX_IMAGE_ATTACHMENT_PIXELS: u64 = 16_777_216;
/// Maximum number of image attachments on a single message or draft.
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// Maximum aggregate byte size of all image attachments on one message or draft (`16 MiB`).
pub const MAX_TOTAL_IMAGE_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum width/height (in pixels) of generated UI thumbnails.
pub const THUMBNAIL_MAX_EDGE: u32 = 240;

static ATTACHMENT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight image attachment metadata stored in SQLite (`draft_attachments` / `message_attachments`)
/// and carried in `DraftPayload` / `TranscriptItem::UserMessage`.
///
/// Strictly metadata-only: raw image bytes live on disk under the local attachments root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub id: String,
    /// Safe relative path under the local attachments directory (e.g. `img-<sha16>.png`).
    pub rel_path: String,
    /// Normalized MIME type (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
    pub mime_type: String,
    /// Persisted file size in bytes.
    pub byte_len: u64,
    pub width: u32,
    pub height: u32,
    /// Lowercase hex SHA-256 digest of the persisted image file bytes.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

/// Lightweight local file or directory path attachment dropped into the composer (`WO-012`).
///
/// Never reads file contents into memory: displays basename + icon as a composer chip and sends
/// the verbatim full path to the harness when submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePathAttachment {
    /// Original full path as provided by the OS (preserved verbatim, never truncated or relativized).
    pub path: String,
    /// Whether the dropped path is a directory (used for folder vs. file icon rendering).
    #[serde(default)]
    pub is_dir: bool,
}

impl FilePathAttachment {
    /// Builds a [`FilePathAttachment`] from a local filesystem path without reading file contents.
    pub fn from_path(path: &Path) -> Option<Self> {
        let raw = path.to_string_lossy().into_owned();
        if raw.trim().is_empty() {
            return None;
        }
        Some(Self {
            path: raw,
            is_dir: path.is_dir(),
        })
    }

    /// Returns the basename for display inside composer attachment chips, falling back to the full
    /// path for filesystem roots such as `/` or `C:\`.
    pub fn display_name(&self) -> String {
        Path::new(&self.path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.path.clone())
    }

    /// Returns `true` when two attachments refer to the same path for composer deduplication.
    pub fn matches_same_path(&self, other: &Self) -> bool {
        Self::matches_path_str(&self.path, &other.path)
    }

    /// Compares two path strings for composer deduplication.
    pub fn matches_path_str(a: &str, b: &str) -> bool {
        if cfg!(windows) {
            a.replace('/', "\\").eq_ignore_ascii_case(&b.replace('/', "\\"))
        } else {
            a == b
        }
    }
}

/// Composes final prompt text with any attached [`FilePathAttachment`] full paths (`WO-012`).
///
/// Preserves every path verbatim (spaces, Unicode, absolute prefix) one per line, never reading
/// file contents and never truncating or relativizing paths.
pub fn compose_prompt_with_file_paths(text: &str, files: &[FilePathAttachment]) -> String {
    if files.is_empty() {
        return text.to_string();
    }
    let paths_block = files
        .iter()
        .map(|f| f.path.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        paths_block
    } else {
        format!("{}\n\n{paths_block}", text.trim_end())
    }
}

fn infer_is_dir_from_path_str(path: &str) -> bool {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty()
        || (trimmed.len() == 2
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':')
    {
        return true;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    Path::new(base).extension().is_none()
}

/// Inverse of [`compose_prompt_with_file_paths`] for transcript display only (`WO-027`).
///
/// Splits the trailing paragraph (after the last `\n\n`, or the entire content when no `\n\n`
/// exists) into [`FilePathAttachment`] chips only when every line in that trailing block is an
/// absolute Unix or Windows path. Infers `is_dir` purely from the path extension without disk I/O.
pub fn split_trailing_file_paths(content: &str) -> (&str, Vec<FilePathAttachment>) {
    let (body, tail) = match content.rfind("\n\n") {
        Some(ix) => (&content[..ix], &content[ix + 2..]),
        None => ("", content),
    };
    let is_abs = |l: &str| {
        l == "/"
            || (l.starts_with('/') && !l.starts_with("//"))
            || (l.starts_with("\\\\") && l.len() > 2)
            || (l.len() > 2
                && l.as_bytes()[0].is_ascii_alphabetic()
                && l.as_bytes()[1] == b':'
                && matches!(l.as_bytes()[2], b'\\' | b'/'))
    };
    if tail.is_empty() || !tail.lines().all(is_abs) {
        return (content, Vec::new());
    }
    let files = tail
        .lines()
        .map(|p| FilePathAttachment {
            path: p.to_string(),
            is_dir: infer_is_dir_from_path_str(p),
        })
        .collect();
    (body, files)
}

impl ImageAttachment {
    /// Human-readable display name for composer chips and message badges.
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        Path::new(&self.rel_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("截图 {}", &self.sha256[..self.sha256.len().min(8)]))
    }

    /// Compact human-readable byte size (`12.4 KB`, `1.2 MB`).
    pub fn format_size(&self) -> String {
        format_byte_size(self.byte_len)
    }

    /// Relative path of the bounded PNG thumbnail inside the attachments root.
    pub fn thumbnail_rel_path(&self) -> String {
        let prefix = &self.sha256[..self.sha256.len().min(24)];
        format!("thumbs/{prefix}.png")
    }
}

/// Formats a byte count cleanly for UI labels and error messages.
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", (bytes as f64) / (MIB as f64))
    } else if bytes >= KIB {
        format!("{:.1} KiB", (bytes as f64) / (KIB as f64))
    } else {
        format!("{bytes} B")
    }
}

/// Computes the canonical sibling `attachments/` directory for a SQLite database file path.
pub fn attachments_dir_for_db_path(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("attachments"),
        _ => PathBuf::from("attachments"),
    }
}

/// Computes lowercase hex SHA-256 for arbitrary bytes using `ring`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Computes lowercase hex SHA-256 for a file on disk.
pub fn sha256_hex_file(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|err| format!("读取本地图片附件失败（{}）：{err}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Rejects empty, absolute, drive-prefixed, or parent-traversing relative paths.
pub fn validate_relative_attachment_path(rel_path: &str) -> Result<(), String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err("图片附件相对路径不能为空".to_string());
    }
    if trimmed.contains('\0') {
        return Err("图片附件相对路径包含非法空字符".to_string());
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!("图片附件必须使用相对路径：{trimmed}"));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("图片附件路径存在非法越界片段：{trimmed}"));
            }
        }
    }
    if !has_normal {
        return Err(format!("图片附件路径无效：{trimmed}"));
    }
    Ok(())
}

/// Safely resolves a validated relative path under `attachments_root`.
pub fn resolve_attachment_path(attachments_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    validate_relative_attachment_path(rel_path)?;
    Ok(attachments_root.join(rel_path))
}

/// Normalizes supported image MIME types (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
pub fn normalize_supported_mime_type(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

/// Maps a file extension (case-insensitive) to a supported raster format hint.
pub fn is_supported_image_file_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"
    )
}

fn format_from_hint(hint: Option<&str>) -> Option<RasterFormat> {
    match hint.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("image/png") | Some("png") => Some(RasterFormat::Png),
        Some("image/jpeg") | Some("image/jpg") | Some("jpeg") | Some("jpg") => {
            Some(RasterFormat::Jpeg)
        }
        Some("image/webp") | Some("webp") => Some(RasterFormat::WebP),
        Some("image/bmp") | Some("image/x-ms-bmp") | Some("bmp") => Some(RasterFormat::Bmp),
        Some("image/gif") | Some("gif") => Some(RasterFormat::Gif),
        _ => None,
    }
}

fn format_to_mime_and_ext(fmt: RasterFormat) -> Option<(&'static str, &'static str)> {
    match fmt {
        RasterFormat::Png => Some(("image/png", "png")),
        RasterFormat::Jpeg => Some(("image/jpeg", "jpg")),
        RasterFormat::WebP => Some(("image/webp", "webp")),
        RasterFormat::Gif => Some(("image/gif", "gif")),
        _ => None,
    }
}

/// Validates image dimensions & pixel budget against hard caps.
pub fn validate_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("图片尺寸无效（宽或高为 0）".to_string());
    }
    if width > MAX_IMAGE_ATTACHMENT_DIMENSION || height > MAX_IMAGE_ATTACHMENT_DIMENSION {
        return Err(format!(
            "图片分辨率超限（{width}×{height}，单边上限 {MAX_IMAGE_ATTACHMENT_DIMENSION}px）"
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_ATTACHMENT_PIXELS {
        return Err(format!(
            "图片像素总量超限（{width}×{height}，上限 {MAX_IMAGE_ATTACHMENT_PIXELS} 像素）"
        ));
    }
    Ok(())
}

/// Validates raw clipboard/file image bytes, normalizes BMP (Windows `CF_DIB`) to PNG,
/// writes the original file into `attachments_root`, generates a bounded thumbnail under
/// `attachments_root/thumbs/`, and returns lightweight [`ImageAttachment`] metadata.
pub fn ingest_image_bytes(
    attachments_root: &Path,
    raw_bytes: &[u8],
    hinted_mime: Option<&str>,
    file_name: Option<&str>,
    now_ms: i64,
) -> Result<ImageAttachment, String> {
    if raw_bytes.is_empty() {
        return Err("剪贴板或图片文件内容为空".to_string());
    }

    // Raw uncompressed BMP from Windows `CF_DIB` can exceed 8 MiB before PNG compression
    // (e.g. a 3840x2160 32-bit DIB is ~33 MiB raw but compresses to ~1-3 MiB PNG).
    // Allow up to 64 MiB raw BMP input prior to header check + PNG re-encode, while
    // strictly enforcing `MAX_IMAGE_ATTACHMENT_BYTES` on compressed formats and final output.
    const MAX_RAW_BMP_INPUT_BYTES: usize = 64 * 1024 * 1024;
    let hinted_format = format_from_hint(hinted_mime);
    let detected_format = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| format!("识别图片格式失败：{err}"))?
        .format()
        .or(hinted_format)
        .ok_or_else(|| "不支持的图片格式（仅支持 PNG / JPEG / WebP / GIF / BMP 截图）".to_string())?;

    let is_bmp = detected_format == RasterFormat::Bmp;
    let raw_cap = if is_bmp {
        MAX_RAW_BMP_INPUT_BYTES
    } else {
        MAX_IMAGE_ATTACHMENT_BYTES
    };
    if raw_bytes.len() > raw_cap {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(raw_bytes.len() as u64),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }

    // Read dimensions from header BEFORE allocating full RGBA decode buffer (prevents OOM bomb).
    let (width, height) = ImageReader::with_format(Cursor::new(raw_bytes), detected_format)
        .into_dimensions()
        .map_err(|err| format!("读取图片尺寸失败：{err}"))?;
    validate_image_dimensions(width, height)?;

    // Decode raster once for validation, BMP->PNG normalization, and bounded thumbnail generation.
    let decoded = ImageReader::with_format(Cursor::new(raw_bytes), detected_format)
        .decode()
        .map_err(|err| format!("解码图片失败：{err}"))?;

    let (persisted_bytes, mime_type, ext) = if let Some((mime, ext)) =
        format_to_mime_and_ext(detected_format)
    {
        (raw_bytes.to_vec(), mime, ext)
    } else {
        // BMP / Windows CF_DIB -> normalize to lossless PNG on disk.
        let mut png_buf = Vec::new();
        decoded
            .write_to(&mut Cursor::new(&mut png_buf), RasterFormat::Png)
            .map_err(|err| format!("转换剪贴板位图为 PNG 失败：{err}"))?;
        (png_buf, "image/png", "png")
    };

    if persisted_bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(persisted_bytes.len() as u64),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }

    let sha256 = sha256_hex(&persisted_bytes);
    let sha_prefix = &sha256[..24.min(sha256.len())];
    let rel_path = format!("img-{sha_prefix}.{ext}");
    let target_path = resolve_attachment_path(attachments_root, &rel_path)?;

    std::fs::create_dir_all(attachments_root)
        .map_err(|err| format!("创建本地附件目录失败（{}）：{err}", attachments_root.display()))?;
    if !target_path.exists() {
        let tmp_name = format!(
            ".tmp-{}-{}.{}",
            std::process::id(),
            ATTACHMENT_ID_SEQ.fetch_add(1, Ordering::Relaxed),
            ext
        );
        let tmp_path = attachments_root.join(tmp_name);
        std::fs::write(&tmp_path, &persisted_bytes)
            .map_err(|err| format!("写入图片附件失败（{}）：{err}", target_path.display()))?;
        if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
            // Concurrent duplicate write on Windows may fail rename; clean up temp if target exists.
            let _ = std::fs::remove_file(&tmp_path);
            if !target_path.exists() {
                return Err(format!("落盘图片附件失败（{}）：{err}", target_path.display()));
            }
        }
    }

    // Generate bounded thumbnail (<= THUMBNAIL_MAX_EDGE px) so UI never decodes 4K originals.
    let thumb_rel = format!("thumbs/{sha_prefix}.png");
    let thumb_path = resolve_attachment_path(attachments_root, &thumb_rel)?;
    if !thumb_path.exists() {
        if let Some(parent) = thumb_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let thumb_bytes = encode_bounded_thumbnail_png(&decoded)?;
        let _ = std::fs::write(&thumb_path, thumb_bytes);
    }

    let id = format!(
        "img-{now_ms}-{:04}",
        ATTACHMENT_ID_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let cleaned_name = file_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| Some(format!("screenshot-{}.{}", &sha256[..8], ext)));

    Ok(ImageAttachment {
        id,
        rel_path,
        mime_type: mime_type.to_string(),
        byte_len: persisted_bytes.len() as u64,
        width,
        height,
        sha256,
        file_name: cleaned_name,
    })
}

/// Encodes a [`image::DynamicImage`] into a bounded-edge (`<= THUMBNAIL_MAX_EDGE`) PNG thumbnail.
pub fn encode_bounded_thumbnail_png(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    let resized = if img.width() > THUMBNAIL_MAX_EDGE || img.height() > THUMBNAIL_MAX_EDGE {
        img.resize(THUMBNAIL_MAX_EDGE, THUMBNAIL_MAX_EDGE, FilterType::Triangle)
    } else {
        img.clone()
    };
    let mut buf = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
        .map_err(|err| format!("生成图片缩略图失败：{err}"))?;
    Ok(buf)
}

/// Loads (or lazily generates) bounded PNG thumbnail bytes for UI display.
pub fn load_thumbnail_png_bytes(
    attachments_root: &Path,
    attachment: &ImageAttachment,
) -> Result<Vec<u8>, String> {
    let thumb_path = resolve_attachment_path(attachments_root, &attachment.thumbnail_rel_path())?;
    if thumb_path.is_file()
        && let Ok(bytes) = std::fs::read(&thumb_path)
        && !bytes.is_empty()
    {
        return Ok(bytes);
    }

    let orig_path = resolve_attachment_path(attachments_root, &attachment.rel_path)?;
    let raw = std::fs::read(&orig_path).map_err(|err| {
        format!(
            "本地图片附件文件缺失或不可读（{}）：{err}",
            attachment.rel_path
        )
    })?;
    if raw.len() > MAX_IMAGE_ATTACHMENT_BYTES {
        return Err(format!(
            "图片附件体积超限（{}）",
            format_byte_size(raw.len() as u64)
        ));
    }
    let decoded = ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .map_err(|err| format!("识别图片附件格式失败：{err}"))?
        .decode()
        .map_err(|err| format!("解码图片附件失败：{err}"))?;
    let thumb_bytes = encode_bounded_thumbnail_png(&decoded)?;
    if let Some(parent) = thumb_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&thumb_path, &thumb_bytes);
    Ok(thumb_bytes)
}

/// Validates a full batch of [`ImageAttachment`]s before persistence or Harness dispatch.
///
/// When `attachments_root` is `Some`, also verifies every file exists on disk, stays within
/// bounds, and is readable — returning a clear error so callers NEVER silently drop images.
pub fn validate_image_attachments_batch(
    attachments: &[ImageAttachment],
    attachments_root: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    if attachments.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(format!(
            "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片（当前 {} 张）",
            attachments.len()
        ));
    }

    let mut total_bytes: u64 = 0;
    let mut resolved_paths = Vec::with_capacity(attachments.len());

    for att in attachments {
        validate_relative_attachment_path(&att.rel_path)?;
        if normalize_supported_mime_type(&att.mime_type).is_none() {
            return Err(format!("不支持的图片 MIME 类型：{}", att.mime_type));
        }
        validate_image_dimensions(att.width, att.height)?;
        if att.byte_len == 0 {
            return Err(format!("图片附件 '{}' 大小为 0 字节", att.display_name()));
        }
        if att.byte_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "单张图片 '{}' 体积超限（{}，上限 {}）",
                att.display_name(),
                format_byte_size(att.byte_len),
                format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }

        let effective_len = if let Some(root) = attachments_root {
            let abs = resolve_attachment_path(root, &att.rel_path)?;
            let meta = std::fs::metadata(&abs).map_err(|_| {
                format!(
                    "本地图片附件文件缺失：{}（路径：{}）",
                    att.display_name(),
                    att.rel_path
                )
            })?;
            if !meta.is_file() {
                return Err(format!("本地图片附件不是有效文件：{}", att.rel_path));
            }
            let actual_len = meta.len();
            if actual_len == 0 {
                return Err(format!("本地图片附件文件为空：{}", att.display_name()));
            }
            if actual_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
                return Err(format!(
                    "本地图片附件 '{}' 实际体积超限（{}，上限 {}）",
                    att.display_name(),
                    format_byte_size(actual_len),
                    format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
                ));
            }
            resolved_paths.push(abs);
            actual_len
        } else {
            att.byte_len
        };

        total_bytes = total_bytes.saturating_add(effective_len);
        if total_bytes > MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "单条消息图片总大小超限（{}，上限 {}）",
                format_byte_size(total_bytes),
                format_byte_size(MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64)
            ));
        }
    }

    Ok(resolved_paths)
}

/// Checks whether adding `candidate` to `existing` stays within draft count and total byte limits.
pub fn validate_draft_image_addition(
    existing: &[ImageAttachment],
    candidate: &ImageAttachment,
) -> Result<(), String> {
    if existing.len() >= MAX_IMAGES_PER_MESSAGE {
        return Err(format!(
            "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片，请先移除已有图片"
        ));
    }
    validate_image_dimensions(candidate.width, candidate.height)?;
    if candidate.byte_len > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "单张图片体积超限（{}，上限 {}）",
            format_byte_size(candidate.byte_len),
            format_byte_size(MAX_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }
    let existing_total: u64 = existing.iter().map(|i| i.byte_len).sum();
    let new_total = existing_total.saturating_add(candidate.byte_len);
    if new_total > MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "单条消息图片总大小超限（{}，上限 {}）",
            format_byte_size(new_total),
            format_byte_size(MAX_TOTAL_IMAGE_ATTACHMENT_BYTES as u64)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn make_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, Rgba([24, 144, 255, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
            .expect("encode test png");
        buf
    }

    fn make_bmp_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, Rgba([220, 60, 80, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), RasterFormat::Bmp)
            .expect("encode test bmp");
        buf
    }

    #[test]
    fn ingest_normalizes_bmp_to_png_and_generates_bounded_thumbnail() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-bmp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let bmp = make_bmp_bytes(640, 320);
        let att = ingest_image_bytes(&dir, &bmp, Some("image/bmp"), Some("error.bmp"), 1_700_000_000_000)
            .expect("ingest bmp");
        assert_eq!(att.mime_type, "image/png");
        assert_eq!(att.width, 640);
        assert_eq!(att.height, 320);
        assert!(att.rel_path.ends_with(".png"));
        assert_eq!(att.sha256.len(), 64);
        assert!(dir.join(&att.rel_path).is_file());

        let thumb = load_thumbnail_png_bytes(&dir, &att).expect("load thumbnail");
        let (tw, th) = ImageReader::new(Cursor::new(&thumb))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(tw <= THUMBNAIL_MAX_EDGE && th <= THUMBNAIL_MAX_EDGE);
        assert_eq!(tw, THUMBNAIL_MAX_EDGE);
        assert_eq!(th, 120);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_dimensions_and_path_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-limits-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let huge_png = make_png_bytes(MAX_IMAGE_ATTACHMENT_DIMENSION + 1, 16);
        let err = ingest_image_bytes(&dir, &huge_png, Some("image/png"), None, 100)
            .expect_err("oversized dimension must fail");
        assert!(err.contains("分辨率超限"), "unexpected error: {err}");

        assert!(validate_relative_attachment_path("../secret.png").is_err());
        assert!(validate_relative_attachment_path("/abs/path.png").is_err());
        assert!(validate_relative_attachment_path("img-abc.png").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_validation_enforces_count_total_size_and_missing_file() {
        let dir = std::env::temp_dir().join(format!(
            "wb-att-test-batch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let png = make_png_bytes(64, 64);
        let att = ingest_image_bytes(&dir, &png, Some("image/png"), Some("ok.png"), 200)
            .expect("ingest png");
        assert!(validate_image_attachments_batch(std::slice::from_ref(&att), Some(&dir)).is_ok());

        // Missing file must error explicitly.
        let mut missing = att.clone();
        missing.rel_path = "img-does-not-exist.png".into();
        let err = validate_image_attachments_batch(&[missing], Some(&dir))
            .expect_err("missing file must error");
        assert!(err.contains("缺失"), "unexpected error: {err}");

        // Over count limit must error explicitly.
        let five = vec![att.clone(); MAX_IMAGES_PER_MESSAGE + 1];
        let err_count = validate_image_attachments_batch(&five, None)
            .expect_err("over count must error");
        assert!(err_count.contains("最多附加"), "unexpected error: {err_count}");

        // Over total byte limit must error explicitly.
        let mut big = att.clone();
        big.byte_len = MAX_IMAGE_ATTACHMENT_BYTES as u64;
        let three_big = vec![big.clone(), big.clone(), big];
        let err_total = validate_image_attachments_batch(&three_big, None)
            .expect_err("over total bytes must error");
        assert!(err_total.contains("总大小超限"), "unexpected error: {err_total}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo012_file_path_attachment_display_dedup_and_prompt_composition() {
        let f1 = FilePathAttachment {
            path: "/tmp/项目 目录/report final.pdf".into(),
            is_dir: false,
        };
        let f2 = FilePathAttachment {
            path: "/tmp/项目 目录/assets".into(),
            is_dir: true,
        };
        assert_eq!(f1.display_name(), "report final.pdf");
        assert_eq!(f2.display_name(), "assets");
        assert!(f1.matches_same_path(&f1.clone()));
        assert!(!f1.matches_same_path(&f2));

        let root = FilePathAttachment {
            path: "/".into(),
            is_dir: true,
        };
        assert_eq!(root.display_name(), "/");

        assert_eq!(compose_prompt_with_file_paths("原样文本", &[]), "原样文本");
        assert_eq!(
            compose_prompt_with_file_paths("   ", std::slice::from_ref(&f1)),
            "/tmp/项目 目录/report final.pdf"
        );
        assert_eq!(
            compose_prompt_with_file_paths("", &[f1.clone(), f2.clone()]),
            "/tmp/项目 目录/report final.pdf\n/tmp/项目 目录/assets"
        );
        assert_eq!(
            compose_prompt_with_file_paths("请审查这些文件  ", &[f1, f2]),
            "请审查这些文件\n\n/tmp/项目 目录/report final.pdf\n/tmp/项目 目录/assets"
        );
    }

    #[test]
    fn wo_027_split_trailing_file_paths_roundtrips_and_guards_non_paths() {
        let unix_file = FilePathAttachment {
            path: "/tmp/项目 目录/report final.pdf".into(),
            is_dir: false,
        };
        let unix_dir = FilePathAttachment {
            path: "/tmp/项目 目录/assets".into(),
            is_dir: true,
        };
        let win_file = FilePathAttachment {
            path: r"C:\Users\demo\v1.0\需求说明 v2.docx".into(),
            is_dir: false,
        };
        let win_dir = FilePathAttachment {
            path: r"C:\Users\demo\v1.0\assets".into(),
            is_dir: true,
        };
        let unc_file = FilePathAttachment {
            path: r"\\fileserver\share\spec.md".into(),
            is_dir: false,
        };

        // Round-trip body + mixed Unix / Windows / UNC paths.
        let all_files = vec![
            unix_file.clone(),
            unix_dir.clone(),
            win_file.clone(),
            win_dir.clone(),
            unc_file.clone(),
        ];
        let composed = compose_prompt_with_file_paths("按这份需求文档改一下目录结构", &all_files);
        let (body, parsed) = split_trailing_file_paths(&composed);
        assert_eq!(body, "按这份需求文档改一下目录结构");
        assert_eq!(parsed, all_files);

        // Paths-only message (empty body).
        let paths_only = compose_prompt_with_file_paths("", &[unix_file.clone(), unix_dir.clone()]);
        let (body_only, parsed_only) = split_trailing_file_paths(&paths_only);
        assert_eq!(body_only, "");
        assert_eq!(parsed_only, vec![unix_file, unix_dir]);

        // Root paths detected as directories.
        let (root_body, root_files) = split_trailing_file_paths("检查根目录\n\n/\nC:\\");
        assert_eq!(root_body, "检查根目录");
        assert_eq!(root_files.len(), 2);
        assert!(root_files[0].is_dir);
        assert!(root_files[1].is_dir);

        // Trailing paragraph with any non-path line is left untouched.
        let mixed_tail = "请看这两个：\n\n/tmp/a.rs\n不是路径的一行";
        assert_eq!(split_trailing_file_paths(mixed_tail), (mixed_tail, Vec::new()));

        // C++/Rust double-slash comments must NOT be mistaken for Unix paths.
        let comment_tail = "参考注释\n\n// TODO: refactor this";
        assert_eq!(
            split_trailing_file_paths(comment_tail),
            (comment_tail, Vec::new())
        );

        // Regular prose untouched.
        let prose = "fix\n\n此会话卡住的原因，以及修复方案";
        assert_eq!(split_trailing_file_paths(prose), (prose, Vec::new()));
    }
}
