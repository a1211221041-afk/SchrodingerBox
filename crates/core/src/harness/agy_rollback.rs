//! Lossless native `agy` SQLite conversation database cloning and step-boundary truncation (`WO-029`).
//!
//! Aligned with the verified native Antigravity adapter implementation (`fork.ts` / `rollback.ts`):
//! - Never mutates the source `<conversations_dir>/<source_session_id>.db` file (opens strictly
//!   read-only inside a read transaction snapshot and uses `rusqlite::backup::Backup` so committed
//!   WAL pages are included safely).
//! - Clones into a freshly generated UUID v4 `<conversations_dir>/<new_session_id>.db` file.
//! - Locates the `keep_user_turns_before`-th 0-based `USER_INPUT` (`step_type = 14`) step boundary,
//!   removes `steps` at `idx >= boundary`, rewrites `trajectory_meta.cascade_id` and
//!   `trajectory_metadata_blob`, and prunes ordinal-indexed protobuf metadata tables
//!   (`gen_metadata`, `executor_metadata`, `parent_references`, `battle_mode_infos`) using their
//!   embedded protobuf step indices.
//! - Best-effort registers the derived idle summary row in sibling `conversation_summaries.db`
//!   when present.
//! - Fail-closed: cleans up any newly created `.db` (`-wal`/`-shm`) files on error.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::backup::Backup;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};

use crate::harness::HarnessError;
use crate::harness::agy_background::{default_agy_home_dir, is_valid_native_session_id};

const USER_INPUT_STEP_TYPE: i64 = 14;
const DEFAULT_CLI_PROJECT_ID: &str = "default-cli-project";
const MAX_PROTO_FIELDS: usize = 10_000;

/// Resolves the `agy` native `conversations` directory (`<home>/.gemini/antigravity-cli/conversations`).
pub fn agy_conversations_dir(override_home: Option<&Path>) -> PathBuf {
    let home = override_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_agy_home_dir);
    home.join(".gemini")
        .join("antigravity-cli")
        .join("conversations")
}

/// Removes a derived `agy` conversation `.db` (plus `-wal` and `-shm`) best-effort.
pub fn remove_derived_agy_db(conversations_dir: &Path, session_id: &str) {
    if !is_valid_native_session_id(session_id) {
        return;
    }
    let main_path = conversations_dir.join(format!("{session_id}.db"));
    let wal_path = conversations_dir.join(format!("{session_id}.db-wal"));
    let shm_path = conversations_dir.join(format!("{session_id}.db-shm"));
    let _ = fs::remove_file(main_path);
    let _ = fs::remove_file(wal_path);
    let _ = fs::remove_file(shm_path);
}

/// Clones `<conversations_dir>/<source_session_id>.db` into a brand-new UUID v4 `.db` and truncates
/// all native steps and auxiliary metadata starting from the `keep_user_turns_before`-th (0-based)
/// `USER_INPUT` (`step_type = 14`) step boundary.
///
/// - The source `.db` is opened strictly read-only and is NEVER modified.
/// - Fails closed if the source `.db` does not exist, lacks enough `step_type = 14` boundaries,
///   or contains invalid protobuf metadata; any partially created target files are deleted.
pub fn clone_and_truncate_agy_native_db(
    conversations_dir: &Path,
    source_session_id: &str,
    keep_user_turns_before: usize,
) -> Result<String, HarnessError> {
    if !is_valid_native_session_id(source_session_id) {
        return Err(HarnessError::new(format!(
            "无效的 agy 原生会话 ID：{source_session_id}"
        )));
    }
    let source_path = conversations_dir.join(format!("{source_session_id}.db"));
    if !source_path.is_file() {
        return Err(HarnessError::new(format!(
            "未找到 agy 原生会话库文件：{}",
            source_path.display()
        )));
    }

    let derived_id = generate_uuid_v4()?;
    let target_path = conversations_dir.join(format!("{derived_id}.db"));

    let mut owned_target = false;
    let outcome: Result<(), HarnessError> = (|| {
        // 1. Open source strictly read-only in a consistent read snapshot and validate boundary.
        let cutoff_idx: i64 = {
            let source = Connection::open_with_flags(
                &source_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| HarnessError::new(format!("只读打开 agy 原生会话库失败：{e}")))?;
            let _ = source.busy_timeout(Duration::from_millis(500));
            source
                .execute_batch("BEGIN")
                .map_err(|e| HarnessError::new(format!("开启 agy 原生会话只读快照失败：{e}")))?;

            let user_step_count: i64 = source
                .query_row(
                    "SELECT COUNT(*) FROM steps WHERE step_type = ?1",
                    params![USER_INPUT_STEP_TYPE],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    HarnessError::new(format!("读取 agy 原生 steps 用户输入计数失败：{e}"))
                })?;

            let keep_i64 = i64::try_from(keep_user_turns_before)
                .map_err(|_| HarnessError::new("回退轮次序号超出范围"))?;
            if keep_i64 >= user_step_count {
                return Err(HarnessError::new(format!(
                    "无法在 agy 原生会话库中定位第 {} 轮用户输入边界（原生库仅包含 {} 轮用户输入）",
                    keep_user_turns_before + 1,
                    user_step_count
                )));
            }

            let cutoff = if keep_user_turns_before == 0 {
                0_i64
            } else {
                source
                    .query_row(
                        "SELECT idx FROM steps WHERE step_type = ?1 ORDER BY idx ASC LIMIT 1 OFFSET ?2",
                        params![USER_INPUT_STEP_TYPE, keep_i64],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()
                    .map_err(|e| {
                        HarnessError::new(format!("定位 agy 原生回退步骤边界失败：{e}"))
                    })?
                    .ok_or_else(|| {
                        HarnessError::new(format!(
                            "未在 agy 原生会话库中找到第 {} 轮用户输入步骤边界",
                            keep_user_turns_before + 1
                        ))
                    })?
            };

            // Reserve unique destination file atomically and run WAL-safe online SQLite backup.
            fs::create_dir_all(conversations_dir).map_err(|e| {
                HarnessError::new(format!("创建 agy 会话目录失败：{e}"))
            })?;
            {
                let _reservation = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target_path)
                    .map_err(|e| {
                        HarnessError::new(format!("创建目标 agy 会话库文件失败：{e}"))
                    })?;
            }
            owned_target = true;

            let mut dest = Connection::open(&target_path).map_err(|e| {
                HarnessError::new(format!("打开目标 agy 会话库失败：{e}"))
            })?;
            let backup = Backup::new(&source, &mut dest).map_err(|e| {
                HarnessError::new(format!("初始化 agy 原生库在线备份失败：{e}"))
            })?;
            backup
                .run_to_completion(100, Duration::from_millis(10), None)
                .map_err(|e| HarnessError::new(format!("执行 agy 原生库在线备份失败：{e}")))?;

            cutoff
        };

        // 2. Rewrite identity metadata and truncate steps + ordinal metadata tables in target DB.
        {
            let target = Connection::open(&target_path).map_err(|e| {
                HarnessError::new(format!("重新打开克隆 agy 会话库失败：{e}"))
            })?;
            let _ = target.busy_timeout(Duration::from_millis(500));
            target
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(|e| HarnessError::new(format!("开启目标库裁剪事务失败：{e}")))?;

            let truncate_res: Result<(), HarnessError> = (|| {
                if sqlite_table_exists(&target, "trajectory_meta")? {
                    target
                        .execute(
                            "UPDATE trajectory_meta SET cascade_id = ?1",
                            params![derived_id],
                        )
                        .map_err(|e| {
                            HarnessError::new(format!("更新 trajectory_meta.cascade_id 失败：{e}"))
                        })?;
                }

                if sqlite_table_exists(&target, "trajectory_metadata_blob")? {
                    let existing_blob: Option<Vec<u8>> = target
                        .query_row(
                            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                            [],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|e| {
                            HarnessError::new(format!(
                                "读取 trajectory_metadata_blob 失败：{e}"
                            ))
                        })?;
                    let rewritten = match existing_blob {
                        Some(raw) => rewrite_trajectory_metadata_cascade_id(&raw, &derived_id)
                            .ok_or_else(|| {
                                HarnessError::new("agy 原生 trajectory_metadata_blob 格式无效")
                            })?,
                        None => minimal_trajectory_metadata_blob(&derived_id, DEFAULT_CLI_PROJECT_ID),
                    };
                    target
                        .execute(
                            "INSERT OR REPLACE INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
                            params![rewritten],
                        )
                        .map_err(|e| {
                            HarnessError::new(format!("写回 trajectory_metadata_blob 失败：{e}"))
                        })?;
                }

                target
                    .execute("DELETE FROM steps WHERE idx >= ?1", params![cutoff_idx])
                    .map_err(|e| HarnessError::new(format!("裁剪 steps 表失败：{e}")))?;

                truncate_gen_metadata_table(&target, cutoff_idx)?;
                truncate_step_indexed_table(&target, "executor_metadata", &[3], cutoff_idx)?;
                truncate_step_indexed_table(&target, "parent_references", &[2], cutoff_idx)?;
                truncate_step_indexed_table(&target, "battle_mode_infos", &[3, 4], cutoff_idx)?;

                Ok(())
            })();

            match truncate_res {
                Ok(()) => {
                    target.execute_batch("COMMIT").map_err(|e| {
                        HarnessError::new(format!("提交目标库裁剪事务失败：{e}"))
                    })?;
                }
                Err(err) => {
                    let _ = target.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        }

        // 3. Best-effort register derived summary in sibling `conversation_summaries.db` if present.
        if let Some(cli_root) = conversations_dir.parent() {
            let _ = register_derived_summary_if_present(
                cli_root,
                source_session_id,
                &derived_id,
                &target_path,
            );
        }

        Ok(())
    })();

    if let Err(err) = outcome {
        if owned_target {
            remove_derived_agy_db(conversations_dir, &derived_id);
        }
        return Err(err);
    }

    Ok(derived_id)
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> Result<bool, HarnessError> {
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| HarnessError::new(format!("检查表 {table} 是否存在失败：{e}")))?;
    Ok(exists.is_some())
}

fn truncate_gen_metadata_table(target: &Connection, cutoff_idx: i64) -> Result<(), HarnessError> {
    if !sqlite_table_exists(target, "gen_metadata")? {
        return Ok(());
    }
    if cutoff_idx <= 0 {
        target
            .execute("DELETE FROM gen_metadata", [])
            .map_err(|e| HarnessError::new(format!("清空 gen_metadata 失败：{e}")))?;
        return Ok(());
    }

    let rows: Vec<(i64, Vec<u8>)> = {
        let mut stmt = target
            .prepare("SELECT idx, data FROM gen_metadata ORDER BY idx ASC")
            .map_err(|e| HarnessError::new(format!("查询 gen_metadata 失败：{e}")))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| HarnessError::new(format!("迭代 gen_metadata 失败：{e}")))?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(
                row.map_err(|e| HarnessError::new(format!("读取 gen_metadata 行失败：{e}")))?,
            );
        }
        out
    };

    let mut last_kept: i64 = -1;
    let cutoff_u64 = cutoff_idx as u64;
    for (idx, data) in rows {
        let fields = read_proto_fields(&data)
            .ok_or_else(|| HarnessError::new("agy 原生 gen_metadata protobuf 解析失败"))?;
        let indices = generator_step_indices(&fields)
            .ok_or_else(|| HarnessError::new("agy 原生 gen_metadata step_indices 无效"))?;
        if indices.iter().any(|&step| step >= cutoff_u64) {
            break;
        }
        // Invocations without steps belong to the prefix only before a retained invocation.
        if !indices.is_empty() {
            last_kept = idx;
        }
    }

    target
        .execute("DELETE FROM gen_metadata WHERE idx > ?1", params![last_kept])
        .map_err(|e| HarnessError::new(format!("裁剪 gen_metadata 失败：{e}")))?;
    Ok(())
}

fn truncate_step_indexed_table(
    target: &Connection,
    table: &str,
    step_fields: &[u32],
    cutoff_idx: i64,
) -> Result<(), HarnessError> {
    if !sqlite_table_exists(target, table)? {
        return Ok(());
    }
    if cutoff_idx <= 0 {
        target
            .execute(&format!("DELETE FROM {table}"), [])
            .map_err(|e| HarnessError::new(format!("清空 {table} 失败：{e}")))?;
        return Ok(());
    }

    let rows: Vec<(i64, Vec<u8>)> = {
        let mut stmt = target
            .prepare(&format!("SELECT idx, data FROM {table} ORDER BY idx ASC"))
            .map_err(|e| HarnessError::new(format!("查询 {table} 失败：{e}")))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| HarnessError::new(format!("迭代 {table} 失败：{e}")))?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row.map_err(|e| HarnessError::new(format!("读取 {table} 行失败：{e}")))?);
        }
        out
    };

    let mut delete_stmt = target
        .prepare(&format!("DELETE FROM {table} WHERE idx = ?1"))
        .map_err(|e| HarnessError::new(format!("准备删除 {table} 语句失败：{e}")))?;
    let mut move_stmt = target
        .prepare(&format!("UPDATE {table} SET idx = ?1 WHERE idx = ?2"))
        .map_err(|e| HarnessError::new(format!("准备重排 {table} 语句失败：{e}")))?;

    let mut next_idx: i64 = 0;
    for (idx, data) in rows {
        let fields = read_proto_fields(&data)
            .ok_or_else(|| HarnessError::new(format!("agy 原生 {table} protobuf 解析失败")))?;
        let outside_prefix = fields.iter().any(|field| {
            step_fields.contains(&field.number)
                && matches!(field.value, ProtoValue::Varint(v) if i64::from(v as i32) >= cutoff_idx)
        });
        if outside_prefix {
            delete_stmt
                .execute(params![idx])
                .map_err(|e| HarnessError::new(format!("删除 {table} 越界行失败：{e}")))?;
        } else {
            if idx != next_idx {
                move_stmt
                    .execute(params![next_idx, idx])
                    .map_err(|e| HarnessError::new(format!("重排 {table} 序号失败：{e}")))?;
            }
            next_idx += 1;
        }
    }

    Ok(())
}

fn register_derived_summary_if_present(
    cli_root: &Path,
    source_id: &str,
    derived_id: &str,
    derived_db_path: &Path,
) -> Result<(), HarnessError> {
    let summary_path = cli_root.join("conversation_summaries.db");
    if !summary_path.is_file() {
        return Ok(());
    }
    let summaries = Connection::open(&summary_path)
        .map_err(|e| HarnessError::new(format!("打开 conversation_summaries.db 失败：{e}")))?;
    let _ = summaries.busy_timeout(Duration::from_millis(500));
    if !sqlite_table_exists(&summaries, "conversation_summaries")? {
        return Ok(());
    }

    let columns: Vec<String> = {
        let mut stmt = summaries
            .prepare("PRAGMA table_info(conversation_summaries)")
            .map_err(|e| HarnessError::new(format!("读取 conversation_summaries 表结构失败：{e}")))?;
        let mapped = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| HarnessError::new(format!("解析 conversation_summaries 列名失败：{e}")))?;
        let mut cols = Vec::new();
        for c in mapped {
            cols.push(c.map_err(|e| HarnessError::new(format!("读取列名失败：{e}")))?);
        }
        cols
    };
    if columns.is_empty() {
        return Ok(());
    }

    let quoted_cols: Vec<String> = columns
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect();
    let select_sql = format!(
        "SELECT {} FROM conversation_summaries WHERE conversation_id = ?1",
        quoted_cols.join(",")
    );
    let template_values: Option<Vec<SqlValue>> = summaries
        .query_row(&select_sql, params![source_id], |row| {
            let mut vals = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                vals.push(row.get::<_, SqlValue>(i)?);
            }
            Ok(vals)
        })
        .optional()
        .map_err(|e| HarnessError::new(format!("查询源会话摘要失败：{e}")))?;
    let Some(mut values) = template_values else {
        return Ok(());
    };

    // Inspect derived DB for updated step_count, last_user_input_step_index, timestamp, and raw_summary.
    let (step_count, last_input_idx, last_input_ms, trajectory_id, metadata_blob) = {
        let derived = Connection::open_with_flags(
            derived_db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| HarnessError::new(format!("只读打开派生会话库失败：{e}")))?;
        let step_count: i64 = derived
            .query_row("SELECT COUNT(*) FROM steps", [], |row| row.get(0))
            .unwrap_or(0);
        let has_step_metadata: bool = derived
            .prepare("PRAGMA table_info(steps)")
            .ok()
            .and_then(|mut s| {
                s.query_map([], |row| row.get::<_, String>(1))
                    .ok()
                    .map(|rows| rows.flatten().any(|name| name == "metadata"))
            })
            .unwrap_or(false);
        let (last_input_idx, last_input_ms) = if has_step_metadata {
            derived
                .query_row(
                    "SELECT idx, metadata FROM steps WHERE step_type = ?1 ORDER BY idx DESC LIMIT 1",
                    params![USER_INPUT_STEP_TYPE],
                    |row| {
                        let idx = row.get::<_, i64>(0)?;
                        let meta: Option<Vec<u8>> = row.get(1)?;
                        let ms = meta.as_deref().and_then(native_step_created_at_ms);
                        Ok((idx, ms))
                    },
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or((-1, None))
        } else {
            derived
                .query_row(
                    "SELECT idx FROM steps WHERE step_type = ?1 ORDER BY idx DESC LIMIT 1",
                    params![USER_INPUT_STEP_TYPE],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .ok()
                .flatten()
                .map_or((-1, None), |idx| (idx, None))
        };
        let trajectory_id: Option<String> = if sqlite_table_exists(&derived, "trajectory_meta")? {
            derived
                .query_row(
                    "SELECT trajectory_id FROM trajectory_meta LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
        } else {
            None
        };
        let metadata_blob: Option<Vec<u8>> =
            if sqlite_table_exists(&derived, "trajectory_metadata_blob")? {
                derived
                    .query_row(
                        "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
            } else {
                None
            };
        (
            step_count,
            last_input_idx,
            last_input_ms,
            trajectory_id,
            metadata_blob,
        )
    };

    let now_iso = format_utc_iso8601_ms(now_epoch_ms());
    let last_input_iso = last_input_ms
        .map(format_utc_iso8601_ms)
        .unwrap_or_else(|| "0001-01-01T00:00:00Z".to_string());

    for (col, val) in columns.iter().zip(values.iter_mut()) {
        match col.as_str() {
            "conversation_id" => *val = SqlValue::Text(derived_id.to_string()),
            "status" => *val = SqlValue::Text("CASCADE_RUN_STATUS_IDLE".to_string()),
            "step_count" => *val = SqlValue::Integer(step_count),
            "last_user_input_step_index" => *val = SqlValue::Integer(last_input_idx),
            "last_user_input_time" => *val = SqlValue::Text(last_input_iso.clone()),
            "not_fully_idle" => *val = SqlValue::Integer(0),
            "killed" => *val = SqlValue::Integer(0),
            "last_modified_time" => *val = SqlValue::Text(now_iso.clone()),
            "raw_summary" => {
                if let (Some(ref tid), Some(ref meta)) = (&trajectory_id, &metadata_blob) {
                    *val = SqlValue::Blob(minimal_raw_summary_blob(tid, meta));
                }
            }
            _ => {}
        }
    }

    let placeholders: Vec<&str> = (0..columns.len()).map(|_| "?").collect();
    let insert_sql = format!(
        "INSERT OR REPLACE INTO conversation_summaries ({}) VALUES ({})",
        quoted_cols.join(","),
        placeholders.join(",")
    );
    summaries
        .execute(&insert_sql, params_from_iter(values))
        .map_err(|e| HarnessError::new(format!("写入派生会话摘要失败：{e}")))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded protobuf wire-format helpers (1:1 port of fork.ts / native-protobuf.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ProtoValue<'a> {
    Varint(u64),
    Fixed,
    Bytes(&'a [u8]),
}

#[derive(Debug, Clone)]
struct ProtoField<'a> {
    number: u32,
    wire: u8,
    value: ProtoValue<'a>,
}

fn decode_varint(buf: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for i in 0..10 {
        let byte = *buf.get(start + i)?;
        if i == 9 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << (i * 7);
        if (byte & 0x80) == 0 {
            return Some((value, start + i + 1));
        }
    }
    None
}

fn read_proto_fields(blob: &[u8]) -> Option<Vec<ProtoField<'_>>> {
    let mut fields = Vec::new();
    let mut offset = 0usize;
    while offset < blob.len() {
        if fields.len() >= MAX_PROTO_FIELDS {
            return None;
        }
        let (tag, after_tag) = decode_varint(blob, offset)?;
        if tag < 8 || tag > u64::from(u32::MAX) {
            return None;
        }
        offset = after_tag;
        let number = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        match wire {
            0 => {
                let (val, next) = decode_varint(blob, offset)?;
                fields.push(ProtoField {
                    number,
                    wire,
                    value: ProtoValue::Varint(val),
                });
                offset = next;
            }
            1 | 5 => {
                let len = if wire == 1 { 8 } else { 4 };
                let end = offset.checked_add(len)?;
                if end > blob.len() {
                    return None;
                }
                fields.push(ProtoField {
                    number,
                    wire,
                    value: ProtoValue::Fixed,
                });
                offset = end;
            }
            2 => {
                let (len, after_len) = decode_varint(blob, offset)?;
                let len_usize = usize::try_from(len).ok()?;
                let end = after_len.checked_add(len_usize)?;
                if end > blob.len() {
                    return None;
                }
                fields.push(ProtoField {
                    number,
                    wire,
                    value: ProtoValue::Bytes(&blob[after_len..end]),
                });
                offset = end;
            }
            _ => return None,
        }
    }
    Some(fields)
}

fn generator_step_indices(fields: &[ProtoField<'_>]) -> Option<Vec<u64>> {
    let mut result = Vec::new();
    for item in fields.iter().filter(|f| f.number == 2) {
        match (&item.value, item.wire) {
            (ProtoValue::Varint(v), 0) => {
                if *v > u64::from(u32::MAX) {
                    return None;
                }
                result.push(*v);
            }
            (ProtoValue::Bytes(packed), 2) => {
                let mut offset = 0usize;
                while offset < packed.len() {
                    let (v, next) = decode_varint(packed, offset)?;
                    if v > u64::from(u32::MAX) {
                        return None;
                    }
                    result.push(v);
                    offset = next;
                }
            }
            _ => return None,
        }
    }
    Some(result)
}

fn native_step_created_at_ms(blob: &[u8]) -> Option<i64> {
    let fields = read_proto_fields(blob)?;
    let mut ts_matches = fields.iter().filter(|f| f.number == 1);
    let ts_field = ts_matches.next()?;
    if ts_matches.next().is_some() {
        return None;
    }
    let ProtoValue::Bytes(ts_bytes) = ts_field.value else {
        return None;
    };
    let ts_fields = read_proto_fields(ts_bytes)?;
    let seconds = proto_unsigned_single(&ts_fields, 1)?;
    let nanos = proto_unsigned_single(&ts_fields, 2)?;
    if nanos >= 1_000_000_000 {
        return None;
    }
    let ms = seconds
        .checked_mul(1000)?
        .checked_add(nanos / 1_000_000)?;
    i64::try_from(ms).ok()
}

fn proto_unsigned_single(fields: &[ProtoField<'_>], number: u32) -> Option<u64> {
    let mut matches = fields.iter().filter(|f| f.number == number);
    let Some(first) = matches.next() else {
        return Some(0);
    };
    if matches.next().is_some() {
        return None;
    }
    match first.value {
        ProtoValue::Varint(v) if first.wire == 0 => Some(v),
        _ => None,
    }
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn encode_length_delimited(field_number: u32, payload: &[u8], out: &mut Vec<u8>) {
    encode_varint((u64::from(field_number) << 3) | 2, out);
    encode_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

fn minimal_trajectory_metadata_blob(cascade_id: &str, project_id: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_length_delimited(6, cascade_id.as_bytes(), &mut out);
    encode_length_delimited(18, project_id.as_bytes(), &mut out);
    out
}

fn minimal_raw_summary_blob(trajectory_id: &str, metadata_blob: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_length_delimited(4, trajectory_id.as_bytes(), &mut out);
    out.extend_from_slice(&[0x28, 0x01]);
    encode_length_delimited(17, metadata_blob, &mut out);
    out.extend_from_slice(&[0xb0, 0x01, 0x04]);
    out
}

fn rewrite_trajectory_metadata_cascade_id(blob: &[u8], cascade_id: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(blob.len() + cascade_id.len() + 32);
    let mut offset = 0usize;
    let mut wrote_cascade_id = false;
    let mut has_project_id = false;

    while offset < blob.len() {
        let field_start = offset;
        let (tag, after_tag) = decode_varint(blob, offset)?;
        if tag < 8 || tag > u64::from(u32::MAX) {
            return None;
        }
        let field_number = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        if field_number == 6 && wire_type != 2 {
            return None;
        }
        offset = after_tag;
        match wire_type {
            0 => {
                let (_, next) = decode_varint(blob, offset)?;
                offset = next;
            }
            1 => {
                offset = offset.checked_add(8)?;
                if offset > blob.len() {
                    return None;
                }
            }
            2 => {
                let (len, after_len) = decode_varint(blob, offset)?;
                let len_usize = usize::try_from(len).ok()?;
                offset = after_len.checked_add(len_usize)?;
                if offset > blob.len() {
                    return None;
                }
                if field_number == 6 {
                    if !wrote_cascade_id {
                        encode_length_delimited(6, cascade_id.as_bytes(), &mut out);
                        wrote_cascade_id = true;
                    }
                    continue;
                }
                if field_number == 18 {
                    has_project_id = true;
                }
            }
            5 => {
                offset = offset.checked_add(4)?;
                if offset > blob.len() {
                    return None;
                }
            }
            _ => return None,
        }
        out.extend_from_slice(&blob[field_start..offset]);
    }

    if !wrote_cascade_id {
        encode_length_delimited(6, cascade_id.as_bytes(), &mut out);
    }
    if !has_project_id {
        encode_length_delimited(18, DEFAULT_CLI_PROJECT_ID.as_bytes(), &mut out);
    }
    Some(out)
}

fn generate_uuid_v4() -> Result<String, HarnessError> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| HarnessError::new("生成新 agy 会话 UUID 失败"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn format_utc_iso8601_ms(epoch_ms: i64) -> String {
    if epoch_ms <= 0 {
        return "0001-01-01T00:00:00Z".to_string();
    }
    let total_secs = epoch_ms.div_euclid(1000);
    let millis = epoch_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint_field(field_number: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint(u64::from(field_number) << 3, &mut out);
        encode_varint(value, &mut out);
        out
    }

    fn encode_packed_gen_metadata(step_indices: &[u64]) -> Vec<u8> {
        let mut packed = Vec::new();
        for &idx in step_indices {
            encode_varint(idx, &mut packed);
        }
        let mut out = Vec::new();
        encode_length_delimited(2, &packed, &mut out);
        out
    }

    fn encode_battle_mode_info(start_step: u64, end_step: u64) -> Vec<u8> {
        let mut out = encode_varint_field(3, start_step);
        out.extend_from_slice(&encode_varint_field(4, end_step));
        out
    }

    fn create_sample_agy_conversation_db(conversations_dir: &Path, session_id: &str) -> PathBuf {
        fs::create_dir_all(conversations_dir).unwrap();
        let db_path = conversations_dir.join(format!("{session_id}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE trajectory_meta (cascade_id TEXT, trajectory_id TEXT);
             CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE parent_references (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE battle_mode_infos (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO trajectory_meta (cascade_id, trajectory_id) VALUES (?1, ?2)",
            params![session_id, "traj-wo029-1"],
        )
        .unwrap();
        let meta_blob = minimal_trajectory_metadata_blob(session_id, "test-project");
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            params![meta_blob],
        )
        .unwrap();

        // 3 user turns (step_type = 14 at idx 0, 2, 4) with interleaved assistant steps (idx 1, 3, 5).
        for (idx, step_type) in [(0, 14), (1, 15), (2, 14), (3, 15), (4, 14), (5, 15)] {
            conn.execute(
                "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, ?2, NULL)",
                params![idx, step_type],
            )
            .unwrap();
        }

        // gen_metadata: invocation 0 covers [1], invocation 1 covers [3], invocation 2 covers [5]
        for (idx, steps) in [(0, vec![1_u64]), (1, vec![3_u64]), (2, vec![5_u64])] {
            conn.execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
                params![idx, encode_packed_gen_metadata(&steps)],
            )
            .unwrap();
        }

        // executor_metadata: field 3 = last_step_idx
        for (idx, last_step) in [(0, 1_u64), (1, 3_u64), (2, 5_u64)] {
            conn.execute(
                "INSERT INTO executor_metadata (idx, data) VALUES (?1, ?2)",
                params![idx, encode_varint_field(3, last_step)],
            )
            .unwrap();
        }

        // parent_references: field 2 = step_index
        for (idx, step_idx) in [(0, 0_u64), (1, 2_u64), (2, 4_u64)] {
            conn.execute(
                "INSERT INTO parent_references (idx, data) VALUES (?1, ?2)",
                params![idx, encode_varint_field(2, step_idx)],
            )
            .unwrap();
        }

        // battle_mode_infos: fields 3/4 = start/end step_index
        for (idx, (start_s, end_s)) in [(0, (0_u64, 1_u64)), (1, (2_u64, 3_u64)), (2, (4_u64, 5_u64))] {
            conn.execute(
                "INSERT INTO battle_mode_infos (idx, data) VALUES (?1, ?2)",
                params![idx, encode_battle_mode_info(start_s, end_s)],
            )
            .unwrap();
        }

        db_path
    }

    #[test]
    fn wo029_agy_native_db_clone_and_truncate_preserves_prefix_and_source_db() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo029-agy-rollback-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let conversations_dir = dir.join("conversations");
        let source_id = "agy-src-session-001";
        let source_path = create_sample_agy_conversation_db(&conversations_dir, source_id);
        let source_bytes_before = fs::read(&source_path).unwrap();

        // Case 1: rollback to turn 2 (keep 1 turn before -> cutoff at idx 2, keep idx 0..2).
        let derived_turn2 =
            clone_and_truncate_agy_native_db(&conversations_dir, source_id, 1).unwrap();
        assert_ne!(derived_turn2, source_id);
        let derived_turn2_path = conversations_dir.join(format!("{derived_turn2}.db"));
        assert!(derived_turn2_path.is_file());

        {
            let conn = Connection::open(&derived_turn2_path).unwrap();
            let step_idxs: Vec<i64> = {
                let mut stmt = conn.prepare("SELECT idx FROM steps ORDER BY idx ASC").unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            assert_eq!(step_idxs, vec![0, 1]);

            let cascade_id: String = conn
                .query_row("SELECT cascade_id FROM trajectory_meta LIMIT 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(cascade_id, derived_turn2);

            let meta_blob: Vec<u8> = conn
                .query_row(
                    "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let fields = read_proto_fields(&meta_blob).unwrap();
            let rewritten_cascade = fields
                .iter()
                .find(|f| f.number == 6)
                .and_then(|f| match f.value {
                    ProtoValue::Bytes(b) => std::str::from_utf8(b).ok(),
                    _ => None,
                });
            assert_eq!(rewritten_cascade, Some(derived_turn2.as_str()));

            for table in [
                "gen_metadata",
                "executor_metadata",
                "parent_references",
                "battle_mode_infos",
            ] {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 1, "expected 1 prefix row in {table} for turn 2 rollback");
            }
        }

        // Case 2: rollback to turn 3 (keep 2 turns before -> cutoff at idx 4, keep idx 0..4).
        let derived_turn3 =
            clone_and_truncate_agy_native_db(&conversations_dir, source_id, 2).unwrap();
        assert_ne!(derived_turn3, source_id);
        assert_ne!(derived_turn3, derived_turn2);
        let derived_turn3_path = conversations_dir.join(format!("{derived_turn3}.db"));
        assert!(derived_turn3_path.is_file());

        {
            let conn = Connection::open(&derived_turn3_path).unwrap();
            let step_idxs: Vec<i64> = {
                let mut stmt = conn.prepare("SELECT idx FROM steps ORDER BY idx ASC").unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            assert_eq!(step_idxs, vec![0, 1, 2, 3]);

            for table in [
                "gen_metadata",
                "executor_metadata",
                "parent_references",
                "battle_mode_infos",
            ] {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 2, "expected 2 prefix rows in {table} for turn 3 rollback");
            }
        }

        // Case 3: out-of-range boundary fails closed and leaves no leftover DB file.
        let before_files = fs::read_dir(&conversations_dir).unwrap().count();
        let err = clone_and_truncate_agy_native_db(&conversations_dir, source_id, 3)
            .expect_err("out-of-range user turn boundary must fail closed");
        assert!(err.message.contains("定位"));
        let after_files = fs::read_dir(&conversations_dir).unwrap().count();
        assert_eq!(before_files, after_files);

        // Source DB must remain byte-for-byte identical.
        let source_bytes_after = fs::read(&source_path).unwrap();
        assert_eq!(source_bytes_before, source_bytes_after);

        let _ = fs::remove_dir_all(&dir);
    }
}
