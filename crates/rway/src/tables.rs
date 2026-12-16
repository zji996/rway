//! Repository-level (`.delegate.json` `"tables"`) and user-level
//! (`<state>/user-tables.d/*.json`) read-only external tables.
//!
//! Strictly adheres to:
//! - P8 (single write entry): `rway` NEVER writes back to `snapshotPath` or `healthPath`.
//!   Cooldown, health transition fingerprints, and time-bounded `snooze` live exclusively
//!   in `<state>/table-remind.json`.
//! - P7 (fail-safe degradation): `fs::metadata` (`is_file()`) + `take(256 KiB)` prevents
//!   blocking on FIFOs or OOM on huge files; missing/broken/stale snapshots never crash
//!   `hook check`, `status`, or `board`.
//! - Zero subprocesses on read-only paths: `refreshCmd` is strictly forbidden on user-level
//!   tables and runs ONLY on explicit repo-level `rway table refresh [<id>]` or `--refresh`.

use crate::common::*;
use crate::config;
use crate::repo_scope;
use crate::work::{self, WorkItem};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_TABLES_PER_REPO: usize = 8;
pub const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024;
pub const DEFAULT_STALE_AFTER_SECONDS: i64 = 3600;
pub const DEFAULT_HIGH_COOLDOWN_SECONDS: i64 = 1800;
pub const DEFAULT_NORMAL_COOLDOWN_SECONDS: i64 = 6 * 3600;
pub const DEFAULT_REFRESH_TIMEOUT_SECS: u64 = 15;
pub const MAX_DETAIL_CHARS: usize = 1000;
pub const HOOK_RESOLVE_WINDOW_SECS: i64 = 3600;

pub const VALID_ROW_STATES: &[&str] = &[
    "attention",
    "ready",
    "active",
    "verify",
    "blocked",
    "deferred",
    "done",
];

pub const TABLE_SUBCOMMANDS: &[&str] = &["refresh", "snooze"];

const RESERVED_TABLE_IDS: &[&str] = &["refresh", "snooze"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookLevel {
    Off,
    Normal,
    High,
}

impl HookLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            HookLevel::Off => "off",
            HookLevel::Normal => "normal",
            HookLevel::High => "high",
        }
    }

    pub fn effective_severity(self, raw_severity: &str) -> Option<&'static str> {
        match self {
            HookLevel::Off => None,
            HookLevel::Normal => Some("normal"),
            HookLevel::High => {
                if raw_severity == "high" {
                    Some("high")
                } else {
                    Some("normal")
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableConfig {
    pub id: String,
    pub title: String,
    pub snapshot_path: String,
    pub health_path: Option<String>,
    pub refresh_cmd: Option<String>,
    pub refresh_hint: Option<String>,
    pub hook: HookLevel,
    pub is_user_level: bool,
    pub source: Option<String>,
    pub ignored_refresh_cmd: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableHealthDoc {
    pub last_attempt_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub refresh_hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableHealthStatus {
    Ok,
    Missing,
    Stale { age_seconds: i64 },
    Invalid { reason: String },
    SyncError { error: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableAlert {
    pub id: String,
    pub severity: String, // "high" | "normal"
    pub message: String,
    pub next: String,
    pub work_id: Option<String>,
    pub detail_path: Option<String>,
    pub cooldown_seconds: Option<i64>,
}

impl TableAlert {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "severity": self.severity,
            "message": self.message,
            "next": self.next,
        });
        if let Some(ref wid) = self.work_id {
            obj["workId"] = json!(wid);
        }
        if let Some(ref dp) = self.detail_path {
            obj["detailPath"] = json!(dp);
        }
        if let Some(cd) = self.cooldown_seconds {
            obj["cooldownSeconds"] = json!(cd);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub focus: String,
    pub next: String,
    pub work_id: Option<String>,
    pub detail: Option<String>,
    pub detail_path: Option<String>,
}

impl TableRow {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "title": self.title,
            "state": self.state,
            "focus": self.focus,
            "next": self.next,
        });
        if let Some(ref wid) = self.work_id {
            obj["workId"] = json!(wid);
        }
        if let Some(ref det) = self.detail {
            obj["detail"] = json!(det);
        }
        if let Some(ref dp) = self.detail_path {
            obj["detailPath"] = json!(dp);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSnapshot {
    pub version: u64,
    pub updated_at: String,
    pub updated_epoch: i64,
    pub stale_after_seconds: i64,
    pub age_seconds: i64,
    pub is_stale: bool,
    pub summary: String,
    pub alerts: Vec<TableAlert>,
    pub rows: Vec<TableRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableLoadState {
    Ok(TableSnapshot),
    Missing,
    Invalid { reason: String },
}

#[derive(Clone, Debug)]
pub struct LoadedTable {
    pub repo_root: PathBuf,
    pub repo_key: String,
    pub repo_label: String,
    pub config: TableConfig,
    pub resolved_path: PathBuf,
    pub state: TableLoadState,
    pub health: Option<TableHealthDoc>,
}

impl LoadedTable {
    pub fn table_key(&self) -> String {
        table_key(&self.repo_key, &self.config.id)
    }

    pub fn tracks_health(&self) -> bool {
        self.config.is_user_level || self.config.health_path.is_some()
    }

    pub fn effective_refresh_hint(&self) -> Option<String> {
        self.health
            .as_ref()
            .and_then(|h| h.refresh_hint.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.config
                    .refresh_hint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                self.config.refresh_cmd.as_ref().map(|_| {
                    format!("{} table refresh {}", crate::common::cli_name(), self.config.id)
                })
            })
    }

    pub fn sync_error(&self) -> Option<&str> {
        self.health
            .as_ref()
            .and_then(|h| h.last_error.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn health_status(&self) -> TableHealthStatus {
        match &self.state {
            TableLoadState::Invalid { reason } => TableHealthStatus::Invalid {
                reason: reason.clone(),
            },
            _ => {
                if let Some(err) = self.sync_error() {
                    return TableHealthStatus::SyncError {
                        error: err.to_string(),
                    };
                }
                match &self.state {
                    TableLoadState::Missing => TableHealthStatus::Missing,
                    TableLoadState::Ok(snap) if snap.is_stale => TableHealthStatus::Stale {
                        age_seconds: snap.age_seconds,
                    },
                    TableLoadState::Ok(_) => TableHealthStatus::Ok,
                    TableLoadState::Invalid { reason } => TableHealthStatus::Invalid {
                        reason: reason.clone(),
                    },
                }
            }
        }
    }

    pub fn health_status_str(&self) -> &'static str {
        match self.health_status() {
            TableHealthStatus::Ok => "ok",
            TableHealthStatus::Missing => "missing",
            TableHealthStatus::Stale { .. } => "stale",
            TableHealthStatus::Invalid { .. } => "invalid",
            TableHealthStatus::SyncError { .. } => "sync_error",
        }
    }

    pub fn health_fingerprint(&self) -> String {
        match self.health_status() {
            TableHealthStatus::Ok => "ok".to_string(),
            TableHealthStatus::Missing => "missing".to_string(),
            TableHealthStatus::Stale { .. } => "stale".to_string(),
            TableHealthStatus::Invalid { reason } => format!("invalid:{}", clean_inline(&reason)),
            TableHealthStatus::SyncError { error } => {
                format!("sync_error:{}", clean_inline(&error))
            }
        }
    }

    pub fn format_health_notice(&self, is_current: bool, recovered: bool) -> String {
        let repo_prefix = if is_current || self.repo_label.is_empty() {
            String::new()
        } else {
            format!("[{}] ", self.repo_label)
        };
        if recovered {
            return format!("✓ 外挂表 {repo_prefix}[{}] 已恢复正常", self.config.title);
        }
        let hint_suffix = self
            .effective_refresh_hint()
            .map(|h| format!("，刷新：{}", clean_inline(&h)))
            .unwrap_or_default();
        match self.health_status() {
            TableHealthStatus::SyncError { error } => format!(
                "⚠ 外挂表 {repo_prefix}[{}] 同步异常（{}）{hint_suffix}",
                self.config.title,
                clean_inline(&error)
            ),
            TableHealthStatus::Stale { age_seconds } => format!(
                "⚠ 外挂表 {repo_prefix}[{}] 快照过旧（已过期 {}）{hint_suffix}",
                self.config.title,
                format_age_compact(age_seconds)
            ),
            TableHealthStatus::Missing => format!(
                "⚠ 外挂表 {repo_prefix}[{}] 快照缺失（{}）{hint_suffix}",
                self.config.title, self.config.snapshot_path
            ),
            TableHealthStatus::Invalid { reason } => format!(
                "⚠ 外挂表 {repo_prefix}[{}] 快照损坏（{}）{hint_suffix}",
                self.config.title,
                clean_inline(&reason)
            ),
            TableHealthStatus::Ok => {
                format!("✓ 外挂表 {repo_prefix}[{}] 已恢复正常", self.config.title)
            }
        }
    }

    pub fn is_visible_in_resume(&self) -> bool {
        match &self.state {
            TableLoadState::Ok(snap) => {
                !snap.alerts.is_empty() || !snap.rows.is_empty() || snap.is_stale
            }
            TableLoadState::Missing => false,
            TableLoadState::Invalid { .. } => true,
        }
    }

    pub fn format_l0_line(&self, is_current: bool, snooze: Option<&SnoozeEntry>) -> String {
        let repo_part = if is_current || self.repo_label.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.repo_label)
        };
        let snooze_part = snooze
            .map(|sn| format!(" · 已暂缓至 {}", short_until_display(&sn.until)))
            .unwrap_or_default();
        let hint_part = self
            .effective_refresh_hint()
            .map(|h| format!(" · 刷新：{}", clean_inline(&h)))
            .unwrap_or_default();
        let sync_err_part = self
            .sync_error()
            .map(|e| format!(" (同步失败：{})", clean_inline(e)))
            .unwrap_or_default();
        match &self.state {
            TableLoadState::Ok(snap) => {
                let summary = clean_inline(&snap.summary);
                let body = if !summary.is_empty() {
                    summary
                } else if !snap.rows.is_empty() {
                    format!("{} 行", snap.rows.len())
                } else {
                    "空闲".to_string()
                };
                let alert_part = if !snap.alerts.is_empty() && !snap.is_stale {
                    format!(" · 告警 {}", snap.alerts.len())
                } else {
                    String::new()
                };
                let stale_part = if snap.is_stale {
                    let age = format_age_compact(snap.age_seconds);
                    if let Some(hint) = self.effective_refresh_hint() {
                        format!(" (过旧 {age} · 刷新：{})", clean_inline(&hint))
                    } else {
                        format!(" (过旧 {age})")
                    }
                } else {
                    String::new()
                };
                let extra_hint = if !snap.is_stale && !sync_err_part.is_empty() {
                    hint_part
                } else {
                    String::new()
                };
                format!(
                    "[{}] {}{repo_part} · {body}{alert_part}{snooze_part}{stale_part}{sync_err_part}{extra_hint} · {cli} table {}",
                    self.config.id, self.config.title, self.config.id, cli = crate::common::cli_name()
                )
            }
            TableLoadState::Missing => {
                format!(
                    "[{}] {}{repo_part} · (缺失) 快照不存在（{}）{sync_err_part}{hint_part}",
                    self.config.id, self.config.title, self.config.snapshot_path
                )
            }
            TableLoadState::Invalid { reason } => {
                format!(
                    "[{}] {}{repo_part} · ⚠ 快照异常（{}）{sync_err_part}{hint_part}",
                    self.config.id,
                    self.config.title,
                    clean_inline(reason)
                )
            }
        }
    }

    pub fn to_summary_json(&self) -> Value {
        let mut obj = json!({
            "id": self.config.id,
            "title": self.config.title,
            "repo": self.repo_key,
            "repoLabel": self.repo_label,
            "snapshotPath": self.config.snapshot_path,
            "resolvedPath": self.resolved_path.to_string_lossy(),
            "hook": self.config.hook.as_str(),
            "healthStatus": self.health_status_str(),
        });
        if let Some(ref cmd) = self.config.refresh_cmd {
            obj["refreshCmd"] = json!(cmd);
        }
        if let Some(hint) = self.effective_refresh_hint() {
            obj["refreshHint"] = json!(hint);
        }
        if self.config.is_user_level {
            obj["userLevel"] = json!(true);
        }
        if let Some(ref src) = self.config.source {
            obj["source"] = json!(src);
        }
        if let Some(err) = self.sync_error() {
            obj["syncError"] = json!(err);
        }
        if self.config.ignored_refresh_cmd {
            obj["ignoredRefreshCmd"] = json!(true);
        }
        match &self.state {
            TableLoadState::Ok(snap) => {
                obj["status"] = json!(if snap.is_stale { "stale" } else { "ok" });
                obj["updatedAt"] = json!(snap.updated_at);
                obj["staleAfterSeconds"] = json!(snap.stale_after_seconds);
                obj["ageSeconds"] = json!(snap.age_seconds);
                obj["stale"] = json!(snap.is_stale);
                obj["summary"] = json!(snap.summary);
                obj["alertCount"] = json!(snap.alerts.len());
                obj["rowCount"] = json!(snap.rows.len());
                obj["alerts"] = json!(snap
                    .alerts
                    .iter()
                    .map(TableAlert::to_json)
                    .collect::<Vec<_>>());
            }
            TableLoadState::Missing => {
                obj["status"] = json!("missing");
            }
            TableLoadState::Invalid { reason } => {
                obj["status"] = json!("invalid");
                obj["error"] = json!(reason);
            }
        }
        obj
    }

    /// Export full read-only snapshot JSON for `delegate snapshot` / `delegate-tui`.
    /// Always emits the canonical keys: `repo`, `repoLabel`, `id`, `title`, `summary`,
    /// `stale`, `error`, `updatedAt`, `alerts`, `rows`.
    pub fn to_snapshot_json(
        &self,
        remind: &TableRemindState,
        work_by_id: &HashMap<&str, &WorkItem>,
        work_items: &[WorkItem],
        now: i64,
    ) -> Value {
        let mut obj = json!({
            "repo": self.repo_key,
            "repoLabel": self.repo_label,
            "id": self.config.id,
            "title": self.config.title,
            "snapshotPath": self.config.snapshot_path,
            "hook": self.config.hook.as_str(),
            "healthStatus": self.health_status_str(),
            "summary": "",
            "stale": false,
            "error": Value::Null,
            "updatedAt": Value::Null,
            "alerts": [],
            "rows": [],
        });
        if let Some(ref cmd) = self.config.refresh_cmd {
            obj["refreshCmd"] = json!(cmd);
        }
        if let Some(hint) = self.effective_refresh_hint() {
            obj["refreshHint"] = json!(hint);
        }
        if self.config.is_user_level {
            obj["userLevel"] = json!(true);
        }
        if let Some(err) = self.sync_error() {
            obj["syncError"] = json!(err);
        }
        if let Some(sn) = remind.active_table_snooze(&self.repo_key, &self.config.id, now) {
            obj["snooze"] = sn.to_json();
        }
        match &self.state {
            TableLoadState::Ok(snap) => {
                obj["status"] = json!(if snap.is_stale { "stale" } else { "ok" });
                obj["summary"] = json!(snap.summary);
                obj["stale"] = json!(snap.is_stale);
                obj["updatedAt"] = json!(snap.updated_at);
                obj["staleAfterSeconds"] = json!(snap.stale_after_seconds);
                obj["ageSeconds"] = json!(snap.age_seconds);
                let alerts_json: Vec<Value> = snap
                    .alerts
                    .iter()
                    .map(|a| {
                        let mut av = a.to_json();
                        let snoozed = remind.is_snoozed(&self.repo_key, &self.config.id, &a.id, now);
                        let claimed = is_alert_work_claimed(
                            &self.repo_key,
                            &self.config.id,
                            a,
                            work_by_id,
                            work_items,
                            now,
                        );
                        let active = !snap.is_stale && !snoozed && !claimed;
                        av["snoozed"] = json!(snoozed);
                        av["claimed"] = json!(claimed);
                        av["active"] = json!(active);
                        av
                    })
                    .collect();
                obj["alerts"] = json!(alerts_json);
                obj["rows"] = json!(snap
                    .rows
                    .iter()
                    .map(TableRow::to_json)
                    .collect::<Vec<_>>());
            }
            TableLoadState::Missing => {
                obj["status"] = json!("missing");
            }
            TableLoadState::Invalid { reason } => {
                obj["status"] = json!("invalid");
                obj["error"] = json!(reason);
            }
        }
        obj
    }
}

/// True when `alert.work_id` points to a work item currently claimed by the controller,
/// OR when any non-done WorkItem in the same repo has `external_refs` matching
/// `"{table_id}:{alert.id}"` (P7 instant-silence fallback when sidecar sync is down).
pub fn is_alert_work_claimed<K>(
    repo_key: &str,
    table_id: &str,
    alert: &TableAlert,
    work_by_id: &HashMap<K, &WorkItem>,
    work_items: &[WorkItem],
    now: i64,
) -> bool
where
    K: std::borrow::Borrow<str> + Eq + std::hash::Hash,
{
    if alert.work_id.as_deref().is_some_and(|wid| {
        work_by_id
            .get(wid)
            .is_some_and(|w| w.active_claim_for_latest_or_item(now).is_some())
    }) {
        return true;
    }
    if table_id.is_empty() || alert.id.is_empty() {
        return false;
    }
    let target_ref = format!("{table_id}:{}", alert.id);
    work_items.iter().any(|w| {
        w.state != "done"
            && repo_scope::canonical_repo_key(&w.repo) == repo_key
            && w.external_refs.iter().any(|r| r == &target_ref)
    })
}

/// Build the `snapshot["tables"]` JSON array from already-loaded tables (zero locks, zero subprocesses).
/// Missing snapshot files are omitted silently (P7 fail-safe / zero noise on freshly cloned repos).
pub fn export_snapshot_tables_json(
    loaded: &[LoadedTable],
    remind: &TableRemindState,
    work_items: &[WorkItem],
    now: i64,
) -> Vec<Value> {
    let work_by_id: HashMap<&str, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.as_str(), w))
        .collect();
    loaded
        .iter()
        .filter(|lt| !matches!(lt.state, TableLoadState::Missing))
        .map(|lt| lt.to_snapshot_json(remind, &work_by_id, work_items, now))
        .collect()
}

// ---------------------------------------------------------------------------
// Config validation & parsing
// ---------------------------------------------------------------------------

pub fn is_valid_table_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn validate_snapshot_path(raw: &str, field_name: &str) -> Res<String> {
    if raw.contains(['\0', '\n', '\r']) {
        return Err(format!("{field_name} contains invalid control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} must be a non-empty file path"));
    }
    if trimmed == "~" || trimmed == "~/" {
        return Err(format!("{field_name} must point to a file, not '~'"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let norm = config::validate_relative_drop_path(rest, field_name)?;
        return Ok(format!("~/{norm}"));
    }
    if trimmed.starts_with('/') {
        if Path::new(trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "{field_name} must not contain '..' path segments (got '{trimmed}')"
            ));
        }
        return Ok(trimmed.to_string());
    }
    config::validate_relative_drop_path(trimmed, field_name)
}

fn parse_hook_level(v: Option<&Value>, ctx: &str) -> Res<HookLevel> {
    match v {
        None | Some(Value::Null) => Ok(HookLevel::Normal),
        Some(Value::Bool(false)) => Ok(HookLevel::Off),
        Some(Value::String(s)) => match s.trim() {
            "off" => Ok(HookLevel::Off),
            "normal" => Ok(HookLevel::Normal),
            "high" => Ok(HookLevel::High),
            other => Err(format!(
                "{ctx}.hook must be 'off', 'normal', or 'high' (got '{other}')"
            )),
        },
        Some(_) => Err(format!("{ctx}.hook must be 'off', 'normal', or 'high'")),
    }
}

pub fn validate_tables_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(arr) = val.as_array() else {
        return Err("tables must be an array of table declarations".into());
    };
    if arr.len() > MAX_TABLES_PER_REPO {
        return Err(format!(
            "tables supports at most {MAX_TABLES_PER_REPO} entries per repository (got {})",
            arr.len()
        ));
    }
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for (idx, item) in arr.iter().enumerate() {
        let ctx = format!("tables[{idx}]");
        let Some(obj) = item.as_object() else {
            return Err(format!("{ctx} must be an object"));
        };
        for key in obj.keys() {
            if ![
                "id",
                "title",
                "snapshotPath",
                "healthPath",
                "refreshCmd",
                "refreshHint",
                "hook",
            ]
            .contains(&key.as_str())
            {
                return Err(format!("{ctx}: unknown field '{key}'"));
            }
        }
        let Some(id_raw) = obj.get("id").and_then(Value::as_str) else {
            return Err(format!("{ctx}.id is required and must be a string"));
        };
        if !is_valid_table_id(id_raw) {
            return Err(format!(
                "{ctx}.id '{id_raw}' must match ^[a-z0-9][a-z0-9_-]{{0,31}}$"
            ));
        }
        if RESERVED_TABLE_IDS.contains(&id_raw) {
            return Err(format!(
                "{ctx}.id '{id_raw}' is a reserved subcommand name"
            ));
        }
        if !seen_ids.insert(id_raw.to_string()) {
            return Err(format!("tables: duplicate table id '{id_raw}'"));
        }
        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            return Err(format!("{ctx}.title is required and must be a non-empty string"));
        };
        if title_raw.contains(['\0', '\n', '\r']) || title_raw.trim().is_empty() {
            return Err(format!(
                "{ctx}.title must be a non-empty single-line string"
            ));
        }
        let Some(sp_raw) = obj.get("snapshotPath").and_then(Value::as_str) else {
            return Err(format!(
                "{ctx}.snapshotPath is required and must be a file path string"
            ));
        };
        validate_snapshot_path(sp_raw, &format!("{ctx}.snapshotPath"))?;
        match obj.get("healthPath") {
            None | Some(Value::Null) => {}
            Some(Value::String(hp)) => {
                validate_snapshot_path(hp, &format!("{ctx}.healthPath"))?;
            }
            Some(_) => {
                return Err(format!(
                    "{ctx}.healthPath must be a file path string or null"
                ));
            }
        }
        match obj.get("refreshCmd") {
            None | Some(Value::Null) => {}
            Some(Value::String(cmd)) if !cmd.trim().is_empty() && !cmd.contains('\0') => {}
            Some(_) => {
                return Err(format!(
                    "{ctx}.refreshCmd must be a non-empty command string or null"
                ));
            }
        }
        match obj.get("refreshHint") {
            None | Some(Value::Null) => {}
            Some(Value::String(h))
                if !h.trim().is_empty() && !h.contains(['\0', '\n', '\r']) => {}
            Some(_) => {
                return Err(format!(
                    "{ctx}.refreshHint must be a non-empty single-line string or null"
                ));
            }
        }
        parse_hook_level(obj.get("hook"), &ctx)?;
    }
    Ok(())
}

pub fn parse_tables_config(v: Option<&Value>) -> Vec<TableConfig> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for item in arr.iter().take(MAX_TABLES_PER_REPO) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id_raw) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_table_id(id_raw)
            || RESERVED_TABLE_IDS.contains(&id_raw)
            || !seen.insert(id_raw.to_string())
        {
            continue;
        }
        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            continue;
        };
        let title = title_raw.trim();
        if title.is_empty() || title_raw.contains(['\0', '\n', '\r']) {
            continue;
        }
        let Some(sp_raw) = obj.get("snapshotPath").and_then(Value::as_str) else {
            continue;
        };
        let Ok(snapshot_path) = validate_snapshot_path(sp_raw, "tables.snapshotPath") else {
            continue;
        };
        let health_path = obj
            .get("healthPath")
            .and_then(Value::as_str)
            .and_then(|hp| validate_snapshot_path(hp, "tables.healthPath").ok());
        let refresh_cmd = obj
            .get("refreshCmd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(str::to_string);
        let refresh_hint = obj
            .get("refreshHint")
            .and_then(Value::as_str)
            .filter(|s| !s.contains(['\0', '\n', '\r']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let hook = parse_hook_level(obj.get("hook"), "tables").unwrap_or(HookLevel::Normal);
        out.push(TableConfig {
            id: id_raw.to_string(),
            title: title.to_string(),
            snapshot_path,
            health_path,
            refresh_cmd,
            refresh_hint,
            hook,
            is_user_level: false,
            source: None,
            ignored_refresh_cmd: false,
        });
    }
    out
}

/// Read repository-level `tables` directly from `<repo_root>/.delegate.json` (zero locks, zero git).
pub fn load_repo_tables_config(repo_root: &Path) -> Vec<TableConfig> {
    if repo_root.as_os_str().is_empty() {
        return Vec::new();
    }
    let cfg_path = config::repo_config_path(repo_root);
    let Ok(Some(val)) = config::read_file(&cfg_path) else {
        return Vec::new();
    };
    parse_tables_config(val.get("tables"))
}

pub fn user_tables_dir(state: &Path) -> PathBuf {
    state.join("user-tables.d")
}

/// Safe bounded JSON file reader (P7: regular file only, <= 256 KiB, zero locks/subprocesses).
fn read_bounded_json_file(path: &Path) -> Result<Value, String> {
    let md = fs::metadata(path).map_err(|e| format!("无法访问文件：{e}"))?;
    if !md.file_type().is_file() {
        return Err("路径不是普通文件（拒绝读取管道/目录/特殊设备）".to_string());
    }
    if md.len() > MAX_SNAPSHOT_BYTES {
        return Err(format!(
            "文件超过 {} KiB 上限（当前 {}）",
            MAX_SNAPSHOT_BYTES / 1024,
            format_bytes(md.len())
        ));
    }
    let file = File::open(path).map_err(|e| format!("无法打开文件：{e}"))?;
    let mut buf = Vec::with_capacity((md.len() as usize).min(MAX_SNAPSHOT_BYTES as usize));
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文件失败：{e}"))?;
    if buf.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err(format!("文件超过 {} KiB 上限", MAX_SNAPSHOT_BYTES / 1024));
    }
    let text = String::from_utf8(buf).map_err(|e| format!("文件不是有效 UTF-8：{e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("JSON 解析失败：{e}"))
}

/// Load all user-level read-only table declarations from `<state>/user-tables.d/*.json`.
///
/// Security red lines:
/// - Regular files only, <= 256 KiB each, sorted by filename.
/// - Bad JSON or missing directory never fails/crashes callers.
/// - `refreshCmd` is NEVER accepted or stored on user-level entries (ignored with diagnostic flag).
pub fn load_user_tables_index(state: &Path) -> BTreeMap<String, Vec<TableConfig>> {
    let mut by_repo: BTreeMap<String, Vec<TableConfig>> = BTreeMap::new();
    let dir = user_tables_dir(state);
    let Ok(rd) = fs::read_dir(&dir) else {
        return by_repo;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    for path in files {
        let Ok(doc) = read_bounded_json_file(&path) else {
            continue;
        };
        let Some(obj) = doc.as_object() else {
            continue;
        };
        if obj.get("version").and_then(Value::as_u64) != Some(1) {
            continue;
        }
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.contains(['\0', '\n', '\r']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let top_refresh_hint = obj
            .get("refreshHint")
            .and_then(Value::as_str)
            .filter(|s| !s.contains(['\0', '\n', '\r']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(repos_obj) = obj.get("repos").and_then(Value::as_object) else {
            continue;
        };
        for (raw_repo, raw_entries) in repos_obj {
            let repo_key = repo_scope::canonical_repo_key(raw_repo);
            if repo_key.is_empty() {
                continue;
            }
            let Some(arr) = raw_entries.as_array() else {
                continue;
            };
            let list = by_repo.entry(repo_key).or_default();
            for item in arr {
                if list.len() >= MAX_TABLES_PER_REPO {
                    break;
                }
                let Some(entry_obj) = item.as_object() else {
                    continue;
                };
                let Some(id_raw) = entry_obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if !is_valid_table_id(id_raw)
                    || RESERVED_TABLE_IDS.contains(&id_raw)
                    || list.iter().any(|c| c.id == id_raw)
                {
                    continue;
                }
                let Some(title_raw) = entry_obj.get("title").and_then(Value::as_str) else {
                    continue;
                };
                let title = title_raw.trim();
                if title.is_empty() || title_raw.contains(['\0', '\n', '\r']) {
                    continue;
                }
                let Some(sp_raw) = entry_obj.get("snapshotPath").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(snapshot_path) = validate_snapshot_path(sp_raw, "user-tables.snapshotPath")
                else {
                    continue;
                };
                let health_path = entry_obj
                    .get("healthPath")
                    .and_then(Value::as_str)
                    .and_then(|hp| validate_snapshot_path(hp, "user-tables.healthPath").ok());
                let entry_refresh_hint = entry_obj
                    .get("refreshHint")
                    .and_then(Value::as_str)
                    .filter(|s| !s.contains(['\0', '\n', '\r']))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| top_refresh_hint.clone());
                let hook =
                    parse_hook_level(entry_obj.get("hook"), "user-tables").unwrap_or(HookLevel::Normal);
                let ignored_refresh_cmd = entry_obj
                    .get("refreshCmd")
                    .is_some_and(|v| !v.is_null());
                list.push(TableConfig {
                    id: id_raw.to_string(),
                    title: title.to_string(),
                    snapshot_path,
                    health_path,
                    refresh_cmd: None, // Security red line: NEVER accept user-level refreshCmd
                    refresh_hint: entry_refresh_hint,
                    hook,
                    is_user_level: true,
                    source: source.clone(),
                    ignored_refresh_cmd,
                });
            }
        }
    }
    by_repo
}

/// Merge repo-level `.delegate.json` tables with user-level `<state>/user-tables.d/*.json`.
/// Repo-level declarations override user-level declarations with the same `id`.
fn merge_repo_and_user_tables(
    repo_root: &Path,
    repo_key: &str,
    user_index: &BTreeMap<String, Vec<TableConfig>>,
) -> Vec<TableConfig> {
    let mut out = load_repo_tables_config(repo_root);
    let mut seen: BTreeSet<String> = out.iter().map(|c| c.id.clone()).collect();
    if let Some(user_entries) = user_index.get(repo_key) {
        for cfg in user_entries {
            if out.len() >= MAX_TABLES_PER_REPO {
                break;
            }
            if seen.insert(cfg.id.clone()) {
                out.push(cfg.clone());
            }
        }
    }
    out
}

pub fn load_repo_tables_config_in(state: &Path, repo_root: &Path) -> Vec<TableConfig> {
    if repo_root.as_os_str().is_empty() {
        return Vec::new();
    }
    let repo_key = repo_scope::canonical_repo_key(&repo_root.to_string_lossy());
    if repo_key.is_empty() {
        return Vec::new();
    }
    let canon_root = PathBuf::from(&repo_key);
    let user_index = load_user_tables_index(state);
    merge_repo_and_user_tables(&canon_root, &repo_key, &user_index)
}

pub fn resolve_snapshot_path(repo_root: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        home().join(rest)
    } else if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else if let Ok(norm) = config::validate_relative_drop_path(trimmed, "snapshotPath") {
        repo_root.join(norm)
    } else {
        repo_root.join(trimmed)
    }
}

// ---------------------------------------------------------------------------
// Safe read-only snapshot loader (P7: is_file + take(256 KiB))
// ---------------------------------------------------------------------------

fn parse_rfc3339_str(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 || !trimmed.contains('-') || !trimmed.contains(':') {
        return None;
    }
    crate::colab::parse_timestamp_str(trimmed)
}

fn clip_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_DETAIL_CHARS {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(MAX_DETAIL_CHARS.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

pub fn load_snapshot_readonly(path: &Path, now: i64) -> TableLoadState {
    let md = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return TableLoadState::Missing,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("无法访问快照文件：{e}"),
            }
        }
    };
    if !md.file_type().is_file() {
        return TableLoadState::Invalid {
            reason: "快照路径不是普通文件（拒绝读取管道/目录/特殊设备）".to_string(),
        };
    }
    if md.len() > MAX_SNAPSHOT_BYTES {
        return TableLoadState::Invalid {
            reason: format!(
                "快照超过 {} KiB 上限（当前 {}）",
                MAX_SNAPSHOT_BYTES / 1024,
                format_bytes(md.len())
            ),
        };
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return TableLoadState::Missing,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("无法打开快照文件：{e}"),
            }
        }
    };
    let mut buf = Vec::with_capacity((md.len() as usize).min(MAX_SNAPSHOT_BYTES as usize));
    if let Err(e) = file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut buf) {
        return TableLoadState::Invalid {
            reason: format!("读取快照失败：{e}"),
        };
    }
    if buf.len() as u64 > MAX_SNAPSHOT_BYTES {
        return TableLoadState::Invalid {
            reason: format!("快照超过 {} KiB 上限", MAX_SNAPSHOT_BYTES / 1024),
        };
    }
    let text = match String::from_utf8(buf) {
        Ok(t) => t,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("快照不是有效 UTF-8：{e}"),
            }
        }
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("JSON 解析失败：{e}"),
            }
        }
    };
    parse_snapshot_doc(&doc, now)
}

fn parse_snapshot_doc(doc: &Value, now: i64) -> TableLoadState {
    let Some(obj) = doc.as_object() else {
        return TableLoadState::Invalid {
            reason: "快照根节点必须为 JSON 对象".to_string(),
        };
    };
    let Some(version) = obj.get("version").and_then(Value::as_u64) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 version 字段（需为整数 1）".to_string(),
        };
    };
    if version != 1 {
        return TableLoadState::Invalid {
            reason: format!("不支持的快照版本 version={version}（当前仅支持 1）"),
        };
    }
    let Some(updated_raw) = obj.get("updatedAt").and_then(Value::as_str) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 updatedAt（需为 RFC3339 时间字符串）".to_string(),
        };
    };
    let Some(updated_epoch) = parse_rfc3339_str(updated_raw) else {
        return TableLoadState::Invalid {
            reason: format!("无法解析 updatedAt='{updated_raw}'（需为 RFC3339）"),
        };
    };
    let Some(summary_raw) = obj.get("summary").and_then(Value::as_str) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 summary 字段（需为字符串）".to_string(),
        };
    };
    let stale_after_seconds = match obj.get("staleAfterSeconds") {
        None | Some(Value::Null) => DEFAULT_STALE_AFTER_SECONDS,
        Some(v) => match v.as_i64() {
            Some(n) if n >= 0 => n,
            _ => {
                return TableLoadState::Invalid {
                    reason: "staleAfterSeconds 必须为非负整数".to_string(),
                }
            }
        },
    };
    let mut alerts = Vec::new();
    match obj.get("alerts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for item in arr {
                let Some(ao) = item.as_object() else {
                    continue;
                };
                let id = ao
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let sev = ao
                    .get("severity")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let msg = ao
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let next = ao
                    .get("next")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                // P7: skip incomplete or unknown-severity alert entries rather than crashing
                if id.is_empty()
                    || msg.is_empty()
                    || next.is_empty()
                    || !matches!(sev, "high" | "normal")
                {
                    continue;
                }
                let work_id = ao
                    .get("workId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let detail_path = ao
                    .get("detailPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let cooldown_seconds = ao
                    .get("cooldownSeconds")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0);
                alerts.push(TableAlert {
                    id: id.to_string(),
                    severity: sev.to_string(),
                    message: msg.to_string(),
                    next: next.to_string(),
                    work_id,
                    detail_path,
                    cooldown_seconds,
                });
            }
        }
        Some(_) => {
            return TableLoadState::Invalid {
                reason: "alerts 字段必须为数组".to_string(),
            }
        }
    }

    let mut rows = Vec::new();
    match obj.get("rows") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for (idx, item) in arr.iter().enumerate() {
                let Some(ro) = item.as_object() else {
                    return TableLoadState::Invalid {
                        reason: format!("rows[{idx}] 必须为对象"),
                    };
                };
                let id = ro
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if id.is_empty() {
                    return TableLoadState::Invalid {
                        reason: format!("rows[{idx}].id 不能为空"),
                    };
                }
                let state = ro
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !VALID_ROW_STATES.contains(&state) {
                    return TableLoadState::Invalid {
                        reason: format!(
                            "rows[{idx}].state='{state}' 非法（允许：{}）",
                            VALID_ROW_STATES.join("|")
                        ),
                    };
                }
                let title = ro
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let focus = ro
                    .get("focus")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let next = ro
                    .get("next")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let work_id = ro
                    .get("workId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let detail = ro
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(clip_detail)
                    .filter(|s| !s.is_empty());
                let detail_path = ro
                    .get("detailPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                rows.push(TableRow {
                    id: id.to_string(),
                    title,
                    state: state.to_string(),
                    focus,
                    next,
                    work_id,
                    detail,
                    detail_path,
                });
            }
        }
        Some(_) => {
            return TableLoadState::Invalid {
                reason: "rows 字段必须为数组".to_string(),
            }
        }
    }

    let age_seconds = (now - updated_epoch).max(0);
    let is_stale = stale_after_seconds > 0 && (now - updated_epoch) > stale_after_seconds;

    TableLoadState::Ok(TableSnapshot {
        version,
        updated_at: updated_raw.trim().to_string(),
        updated_epoch,
        stale_after_seconds,
        age_seconds,
        is_stale,
        summary: summary_raw.trim().to_string(),
        alerts,
        rows,
    })
}

fn load_health_readonly(path: &Path, repo_key: &str) -> Option<TableHealthDoc> {
    let md = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(TableHealthDoc {
                last_error: Some(format!("无法访问健康文件：{e}")),
                ..Default::default()
            });
        }
    };
    if !md.file_type().is_file() {
        return Some(TableHealthDoc {
            last_error: Some("健康文件路径不是普通文件".to_string()),
            ..Default::default()
        });
    }
    if md.len() > MAX_SNAPSHOT_BYTES {
        return Some(TableHealthDoc {
            last_error: Some(format!(
                "健康文件超过 {} KiB 上限",
                MAX_SNAPSHOT_BYTES / 1024
            )),
            ..Default::default()
        });
    }
    let doc = match read_bounded_json_file(path) {
        Ok(v) => v,
        Err(e) => {
            return Some(TableHealthDoc {
                last_error: Some(format!("健康文件解析失败：{e}")),
                ..Default::default()
            });
        }
    };
    let Some(obj) = doc.as_object() else {
        return Some(TableHealthDoc {
            last_error: Some("健康文件根节点必须为 JSON 对象".to_string()),
            ..Default::default()
        });
    };
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return Some(TableHealthDoc {
            last_error: Some("不支持的健康文件版本（需为 version=1）".to_string()),
            ..Default::default()
        });
    }
    let str_opt = |m: &Map<String, Value>, k: &str| -> Option<String> {
        m.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.contains('\0'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let single_line_opt = |m: &Map<String, Value>, k: &str| -> Option<String> {
        m.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.contains(['\0', '\n', '\r']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut out = TableHealthDoc {
        last_attempt_at: str_opt(obj, "lastAttemptAt"),
        last_success_at: str_opt(obj, "lastSuccessAt"),
        last_error: str_opt(obj, "lastError"),
        refresh_hint: single_line_opt(obj, "refreshHint"),
    };
    if let Some(repos_obj) = obj.get("repos").and_then(Value::as_object) {
        for (raw_k, raw_v) in repos_obj {
            if repo_scope::canonical_repo_key(raw_k) == repo_key {
                if let Some(ro) = raw_v.as_object() {
                    if let Some(v) = str_opt(ro, "lastAttemptAt") {
                        out.last_attempt_at = Some(v);
                    }
                    if let Some(v) = str_opt(ro, "lastSuccessAt") {
                        out.last_success_at = Some(v);
                    }
                    if ro.contains_key("lastError") {
                        out.last_error = str_opt(ro, "lastError");
                    }
                    if let Some(v) = single_line_opt(ro, "refreshHint") {
                        out.refresh_hint = Some(v);
                    }
                }
                break;
            }
        }
    }
    Some(out)
}

fn load_repo_tables_with_index(
    repo_root: &Path,
    user_index: &BTreeMap<String, Vec<TableConfig>>,
    now: i64,
) -> Vec<LoadedTable> {
    let repo_key = repo_scope::canonical_repo_key(&repo_root.to_string_lossy());
    if repo_key.is_empty() {
        return Vec::new();
    }
    let canon_root = PathBuf::from(&repo_key);
    let configs = merge_repo_and_user_tables(&canon_root, &repo_key, user_index);
    if configs.is_empty() {
        return Vec::new();
    }
    let repo_label = Path::new(&repo_key)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&repo_key)
        .to_string();
    configs
        .into_iter()
        .map(|cfg| {
            let resolved_path = resolve_snapshot_path(&canon_root, &cfg.snapshot_path);
            let state = load_snapshot_readonly(&resolved_path, now);
            let health = cfg.health_path.as_deref().and_then(|hp| {
                let hpath = resolve_snapshot_path(&canon_root, hp);
                load_health_readonly(&hpath, &repo_key)
            });
            LoadedTable {
                repo_root: canon_root.clone(),
                repo_key: repo_key.clone(),
                repo_label: repo_label.clone(),
                config: cfg,
                resolved_path,
                state,
                health,
            }
        })
        .collect()
}

pub fn load_repo_tables_readonly_in(state: &Path, repo_root: &Path, now: i64) -> Vec<LoadedTable> {
    let user_index = load_user_tables_index(state);
    load_repo_tables_with_index(repo_root, &user_index, now)
}

#[allow(dead_code)]
pub fn load_repo_tables_readonly(repo_root: &Path, now: i64) -> Vec<LoadedTable> {
    load_repo_tables_with_index(repo_root, &BTreeMap::new(), now)
}

pub fn collect_target_repos(
    state: &Path,
    work_items: &[WorkItem],
    current_repo: Option<&Path>,
    extra_repos: &[PathBuf],
) -> Vec<PathBuf> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(p) = current_repo {
        let k = repo_scope::canonical_repo_key(&p.to_string_lossy());
        if !k.is_empty() {
            set.insert(k);
        }
    }
    for p in extra_repos {
        let k = repo_scope::canonical_repo_key(&p.to_string_lossy());
        if !k.is_empty() {
            set.insert(k);
        }
    }
    for w in work_items {
        if w.state == "done" {
            continue;
        }
        let k = repo_scope::canonical_repo_key(&w.repo);
        if !k.is_empty() {
            set.insert(k);
        }
        for r in &w.repos {
            let rk = repo_scope::canonical_repo_key(r);
            if !rk.is_empty() {
                set.insert(rk);
            }
        }
    }
    // User-level mapped repos in `<state>/user-tables.d/*.json`
    for k in load_user_tables_index(state).into_keys() {
        if !k.is_empty() {
            set.insert(k);
        }
    }
    // Registered repos in `<state>/repos.json`
    let repos_doc = json(state.join("repos.json"));
    if let Some(arr) = repos_doc.as_array() {
        for item in arr {
            if let Some(p) = item.as_str() {
                let k = repo_scope::canonical_repo_key(p);
                if !k.is_empty() {
                    set.insert(k);
                }
            }
        }
    } else if let Some(inner) = repos_doc.get("repos").and_then(Value::as_object) {
        for (k_raw, entry) in inner {
            let repo_str = s(entry, "repo");
            let candidate = if !repo_str.is_empty() {
                repo_str.to_string()
            } else {
                let runs_str = s(entry, "runs");
                if !runs_str.is_empty() {
                    let rdir = Path::new(runs_str);
                    rdir.parent()
                        .and_then(Path::parent)
                        .and_then(Path::parent)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| runs_str.to_string())
                } else {
                    k_raw.clone()
                }
            };
            let k = repo_scope::canonical_repo_key(&candidate);
            if !k.is_empty() {
                set.insert(k);
            }
        }
    } else if let Some(map) = repos_doc.as_object() {
        for (k_raw, _) in map {
            let k = repo_scope::canonical_repo_key(k_raw);
            if !k.is_empty() {
                set.insert(k);
            }
        }
    }
    set.into_iter().map(PathBuf::from).collect()
}

pub fn inspect_repos_readonly(state: &Path, repos: &[PathBuf], now: i64) -> Vec<LoadedTable> {
    let user_index = load_user_tables_index(state);
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for repo in repos {
        let key = repo_scope::canonical_repo_key(&repo.to_string_lossy());
        if key.is_empty() || !seen_keys.insert(key.clone()) {
            continue;
        }
        let canon = PathBuf::from(&key);
        if config::repo_config_path(&canon).is_file() || user_index.contains_key(&key) {
            out.extend(load_repo_tables_with_index(&canon, &user_index, now));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Host-side cooldown & time-bounded snooze (`<state>/table-remind.json`)
// ---------------------------------------------------------------------------

pub fn remind_path(state: &Path) -> PathBuf {
    state.join("table-remind.json")
}

pub fn table_key(repo_key: &str, table_id: &str) -> String {
    format!("{repo_key}::{table_id}")
}

pub fn alert_key(repo_key: &str, table_id: &str, alert_id: &str) -> String {
    format!("{repo_key}::{table_id}::{alert_id}")
}

pub fn hook_token(table_id: &str, alert_id: &str) -> String {
    format!("table:{table_id}:{alert_id}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnoozeEntry {
    pub until: String,
    pub until_epoch: i64,
    pub reason: String,
    pub at: String,
}

impl SnoozeEntry {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let until = obj.get("until").and_then(Value::as_str)?.trim().to_string();
        let until_epoch = parse_rfc3339_str(&until)?;
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let at = obj
            .get("at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        Some(Self {
            until,
            until_epoch,
            reason,
            at,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "until": self.until,
            "reason": self.reason,
            "at": self.at,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct TableRemindState {
    pub reminded: BTreeMap<String, BTreeMap<String, i64>>,
    pub snoozes: BTreeMap<String, SnoozeEntry>,
    pub health_fingerprints: BTreeMap<String, String>,
}

impl TableRemindState {
    pub fn load(state: &Path) -> Self {
        let doc = json(remind_path(state));
        let mut reminded = BTreeMap::new();
        if let Some(rmap) = doc["reminded"].as_object() {
            for (k, v) in rmap {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                if let Some(inner) = v.as_object() {
                    let mut per_caller = BTreeMap::new();
                    for (ck, cv) in inner {
                        let c = ck.trim();
                        if c.is_empty() {
                            continue;
                        }
                        let ts = cv
                            .as_i64()
                            .or_else(|| cv.as_f64().map(|f| f as i64))
                            .or_else(|| cv.as_str().and_then(parse_rfc3339_str));
                        if let Some(t) = ts {
                            per_caller.insert(c.to_string(), t);
                        }
                    }
                    if !per_caller.is_empty() {
                        reminded.insert(kt.to_string(), per_caller);
                    }
                }
            }
        }
        let mut snoozes = BTreeMap::new();
        if let Some(smap) = doc["snoozes"].as_object() {
            for (k, v) in smap {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                if let Some(se) = SnoozeEntry::from_value(v) {
                    snoozes.insert(kt.to_string(), se);
                }
            }
        }
        let mut health_fingerprints = BTreeMap::new();
        if let Some(hmap) = doc["healthFingerprints"].as_object() {
            for (k, v) in hmap {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                if let Some(fp) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    health_fingerprints.insert(kt.to_string(), fp.to_string());
                }
            }
        }
        Self {
            reminded,
            snoozes,
            health_fingerprints,
        }
    }

    pub fn save(&self, state: &Path, now: i64) -> Res<()> {
        let _ = fs::create_dir_all(state);
        let cutoff = now - 7 * 86_400;
        let mut rroot = Map::new();
        for (k, per_caller) in &self.reminded {
            let mut inner = Map::new();
            for (ck, &ts) in per_caller {
                if ts >= cutoff {
                    inner.insert(
                        ck.clone(),
                        json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                    );
                }
            }
            if !inner.is_empty() {
                rroot.insert(k.clone(), Value::Object(inner));
            }
        }
        let mut sroot = Map::new();
        for (k, se) in &self.snoozes {
            if se.until_epoch > now {
                sroot.insert(k.clone(), se.to_json());
            }
        }
        let mut hroot = Map::new();
        for (k, fp) in &self.health_fingerprints {
            if !k.trim().is_empty() && !fp.trim().is_empty() {
                hroot.insert(k.clone(), json!(fp));
            }
        }
        let doc = json!({
            "reminded": Value::Object(rroot),
            "snoozes": Value::Object(sroot),
            "healthFingerprints": Value::Object(hroot),
        });
        write_json(remind_path(state), &doc)
    }

    /// Evaluate one-shot health transition notices for user-level or `healthPath`-tracked tables.
    ///
    /// - Abnormal transition (`ok`/unseen -> `missing|stale|invalid|sync_error`, or error change):
    ///   emits one warning notice and records the new fingerprint.
    /// - Same abnormal state on consecutive calls: silent (no repeat spam).
    /// - Recovery (`abnormal -> ok`): emits one recovery notice and records `"ok"`.
    pub fn evaluate_health_transitions(
        &mut self,
        tables: &[LoadedTable],
        cur_repo_key: &str,
    ) -> (Vec<String>, bool) {
        let mut notices = Vec::new();
        let mut changed = false;
        for lt in tables {
            if !lt.tracks_health() {
                continue;
            }
            let tk = lt.table_key();
            let curr = lt.health_fingerprint();
            let prev = self.health_fingerprints.get(&tk).map(String::as_str);
            let is_cur = cur_repo_key.is_empty() || lt.repo_key == cur_repo_key;
            if curr == "ok" {
                if let Some(p) = prev {
                    if p != "ok" {
                        notices.push(lt.format_health_notice(is_cur, true));
                        self.health_fingerprints.insert(tk, curr);
                        changed = true;
                    }
                }
            } else if prev != Some(curr.as_str()) {
                notices.push(lt.format_health_notice(is_cur, false));
                self.health_fingerprints.insert(tk, curr);
                changed = true;
            }
        }
        (notices, changed)
    }

    pub fn active_table_snooze(&self, repo_key: &str, table_id: &str, now: i64) -> Option<&SnoozeEntry> {
        let tk = table_key(repo_key, table_id);
        self.snoozes.get(&tk).filter(|s| s.until_epoch > now)
    }

    pub fn active_alert_snooze(
        &self,
        repo_key: &str,
        table_id: &str,
        alert_id: &str,
        now: i64,
    ) -> Option<&SnoozeEntry> {
        let ak = alert_key(repo_key, table_id, alert_id);
        self.snoozes
            .get(&ak)
            .filter(|s| s.until_epoch > now)
            .or_else(|| self.active_table_snooze(repo_key, table_id, now))
    }

    pub fn is_snoozed(&self, repo_key: &str, table_id: &str, alert_id: &str, now: i64) -> bool {
        self.active_alert_snooze(repo_key, table_id, alert_id, now)
            .is_some()
    }

    pub fn is_in_cooldown(
        &self,
        repo_key: &str,
        table_id: &str,
        alert_id: &str,
        caller_key: &str,
        cooldown_secs: i64,
        now: i64,
    ) -> bool {
        if cooldown_secs <= 0 {
            return false;
        }
        let ak = alert_key(repo_key, table_id, alert_id);
        self.reminded
            .get(&ak)
            .and_then(|m| m.get(caller_key))
            .is_some_and(|&last_ts| (now - last_ts) < cooldown_secs)
    }

    pub fn record_reminded(&mut self, full_alert_key: &str, caller_key: &str, now: i64) {
        self.reminded
            .entry(full_alert_key.to_string())
            .or_default()
            .insert(caller_key.to_string(), now);
    }

    /// Detect recently reminded alerts (<1h) whose table was freshly loaded and where the
    /// alert has now vanished from the snapshot; emit `close` hook attribution and prune
    /// the old reminder entry so a future recurrence is treated as fresh.
    pub fn reconcile_disappeared_alerts(
        &mut self,
        state: &Path,
        fresh_tables: &BTreeSet<String>,
        active_alerts: &BTreeSet<String>,
        now: i64,
    ) -> usize {
        if fresh_tables.is_empty() || self.reminded.is_empty() {
            return 0;
        }
        let mut resolved_keys: Vec<(String, String, String)> = Vec::new();
        for (full_key, callers) in &self.reminded {
            let mut parts = full_key.splitn(3, "::");
            let Some(rk) = parts.next() else { continue };
            let Some(tid) = parts.next() else { continue };
            let Some(aid) = parts.next() else { continue };
            let tk = table_key(rk, tid);
            if !fresh_tables.contains(&tk) || active_alerts.contains(full_key) {
                continue;
            }
            let recent = callers
                .values()
                .any(|&ts| ts <= now && (now - ts) <= HOOK_RESOLVE_WINDOW_SECS);
            if recent {
                resolved_keys.push((full_key.clone(), tid.to_string(), aid.to_string()));
            }
        }
        if resolved_keys.is_empty() {
            return 0;
        }
        let has_stop_log = crate::hook::stop_log_path(state).is_file();
        for (full_key, tid, aid) in &resolved_keys {
            self.reminded.remove(full_key);
            if has_stop_log {
                crate::hook::record_action_in(
                    state,
                    "close",
                    &[hook_token(tid, aid)],
                    None,
                    false,
                );
            }
        }
        let _ = self.save(state, now);
        resolved_keys.len()
    }
}

// ---------------------------------------------------------------------------
// Status & board --resume integration helpers
// ---------------------------------------------------------------------------

pub struct StatusTablesReport {
    pub warning_lines: Vec<String>,
    pub summary_json: Vec<Value>,
}

/// Strictly read-only, zero-subprocess summary for `delegate status`.
/// Produces zero warning lines when there are no active unsnoozed/unclaimed alerts and no
/// broken snapshots; missing and stale snapshots never produce alert noise.
pub fn inspect_for_status(
    state: &Path,
    repos: &[PathBuf],
    current_repo: Option<&Path>,
    work_items: &[WorkItem],
    now: i64,
) -> StatusTablesReport {
    let loaded = inspect_repos_readonly(state, repos, now);
    if loaded.is_empty() {
        return StatusTablesReport {
            warning_lines: Vec::new(),
            summary_json: Vec::new(),
        };
    }
    let remind = TableRemindState::load(state);
    let cur_key = current_repo
        .map(|p| repo_scope::canonical_repo_key(&p.to_string_lossy()))
        .unwrap_or_default();
    let work_by_id: HashMap<&str, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.as_str(), w))
        .collect();

    let mut warning_lines = Vec::new();
    let mut summary_json = Vec::new();

    for lt in &loaded {
        let is_current = cur_key.is_empty() || lt.repo_key == cur_key;
        let repo_prefix = if is_current || lt.repo_label.is_empty() {
            String::new()
        } else {
            format!("[{}] ", lt.repo_label)
        };
        summary_json.push(lt.to_summary_json());
        match &lt.state {
            TableLoadState::Missing => {}
            TableLoadState::Invalid { reason } => {
                warning_lines.push(format!(
                    "⚠ 外挂表 {repo_prefix}[{}] 快照解析失败（{}）",
                    lt.config.id,
                    clean_inline(reason)
                ));
            }
            TableLoadState::Ok(snap) => {
                if snap.is_stale {
                    continue;
                }
                for alert in &snap.alerts {
                    if remind.is_snoozed(&lt.repo_key, &lt.config.id, &alert.id, now) {
                        continue;
                    }
                    if is_alert_work_claimed(
                        &lt.repo_key,
                        &lt.config.id,
                        alert,
                        &work_by_id,
                        work_items,
                        now,
                    ) {
                        continue;
                    }
                    warning_lines.push(format!(
                        "⚠ 外挂表 {repo_prefix}[{}] {} · 下一步：{}",
                        lt.config.title,
                        clean_inline(&alert.message),
                        clean_inline(&alert.next)
                    ));
                }
            }
        }
    }

    StatusTablesReport {
        warning_lines,
        summary_json,
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn clean_inline(raw: &str) -> String {
    raw.replace(['\n', '\r'], " ").trim().to_string()
}

pub fn format_age_compact(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m > 0 && h < 6 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else {
        format!("{}d", s / 86_400)
    }
}

fn short_until_display(until_iso: &str) -> String {
    parse_rfc3339_str(until_iso)
        .map(|ts| format_epoch(ts, true, "%m-%d %H:%M"))
        .unwrap_or_else(|| until_iso.to_string())
}

fn row_state_priority(st: &str) -> u8 {
    match st {
        "attention" => 0,
        "ready" => 1,
        "verify" => 2,
        "active" => 3,
        "blocked" => 4,
        "deferred" => 5,
        "done" => 6,
        _ => 7,
    }
}

// ---------------------------------------------------------------------------
// Refresh command execution (explicit opt-in ONLY, default 15s timeout)
// ---------------------------------------------------------------------------

struct RefreshOutcome {
    table_id: String,
    ok: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    elapsed_ms: u64,
    stderr_tail: String,
    resolved_alerts: usize,
    summary_after: Option<String>,
    stale_after: Option<bool>,
}

impl RefreshOutcome {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.table_id,
            "ok": self.ok,
            "timedOut": self.timed_out,
            "elapsedMs": self.elapsed_ms,
            "resolvedAlerts": self.resolved_alerts,
        });
        if let Some(code) = self.exit_code {
            obj["exitCode"] = json!(code);
        }
        if !self.stderr_tail.is_empty() {
            obj["stderr"] = json!(self.stderr_tail);
        }
        if let Some(ref s) = self.summary_after {
            obj["summary"] = json!(s);
        }
        if let Some(st) = self.stale_after {
            obj["stale"] = json!(st);
        }
        obj
    }
}

fn run_refresh_for_table(
    repo_root: &Path,
    cfg: &TableConfig,
    state: &Path,
    timeout_secs: u64,
) -> Res<RefreshOutcome> {
    if cfg.is_user_level {
        let hint_part = cfg
            .refresh_hint
            .as_deref()
            .map(|h| format!(" (refresh manually: {h})"))
            .unwrap_or_default();
        return Err(format!(
            "table '{}' is a user-level read-only table and does not allow refreshCmd{hint_part}",
            cfg.id
        ));
    }
    let Some(ref cmd_str) = cfg.refresh_cmd else {
        return Err(format!(
            "table '{}' has no refreshCmd configured in .delegate.json",
            cfg.id
        ));
    };
    let resolved = resolve_snapshot_path(repo_root, &cfg.snapshot_path);
    let now_before = epoch() as i64;
    let before_alerts: Vec<(String, Option<String>)> =
        match load_snapshot_readonly(&resolved, now_before) {
            TableLoadState::Ok(snap) => snap
                .alerts
                .into_iter()
                .map(|a| (a.id, a.work_id))
                .collect(),
            _ => Vec::new(),
        };

    let started = Instant::now();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", cmd_str])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn refreshCmd for '{}': {e}", cfg.id))?;
    let pid = child.id() as i32;
    let deadline = started + Duration::from_secs(timeout_secs.max(1));

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    killpg(pid, libc::SIGTERM);
                    thread::sleep(Duration::from_millis(100));
                    killpg(pid, libc::SIGKILL);
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break None,
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut stderr_buf = String::new();
    if let Some(se) = child.stderr.take() {
        let _ = se.take(4096).read_to_string(&mut stderr_buf);
    }
    let stderr_tail = stderr_buf
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();

    let exit_code = status.and_then(|s| s.code());
    let ok = !timed_out && exit_code == Some(0);

    let now_after = epoch() as i64;
    let after_state = load_snapshot_readonly(&resolved, now_after);
    let (after_alert_ids, summary_after, stale_after) = match &after_state {
        TableLoadState::Ok(snap) => (
            snap.alerts.iter().map(|a| a.id.as_str()).collect::<BTreeSet<_>>(),
            Some(snap.summary.clone()),
            Some(snap.is_stale),
        ),
        _ => (BTreeSet::new(), None, None),
    };

    let mut resolved_alerts = 0usize;
    if ok && matches!(after_state, TableLoadState::Ok(_)) {
        let repo_key = repo_scope::canonical_repo_key(&repo_root.to_string_lossy());
        let mut remind = TableRemindState::load(state);
        let mut remind_changed = false;
        let has_stop_log = crate::hook::stop_log_path(state).is_file();
        for (aid, wid) in &before_alerts {
            if !after_alert_ids.contains(aid.as_str()) {
                resolved_alerts += 1;
                if remind
                    .reminded
                    .remove(&alert_key(&repo_key, &cfg.id, aid))
                    .is_some()
                {
                    remind_changed = true;
                }
                if has_stop_log {
                    crate::hook::record_action_in(
                        state,
                        "close",
                        &[hook_token(&cfg.id, aid)],
                        wid.as_deref(),
                        false,
                    );
                }
            }
        }
        if remind_changed {
            let _ = remind.save(state, now_after);
        }
    }

    Ok(RefreshOutcome {
        table_id: cfg.id.clone(),
        ok,
        exit_code,
        timed_out,
        elapsed_ms,
        stderr_tail,
        resolved_alerts,
        summary_after,
        stale_after,
    })
}

// ---------------------------------------------------------------------------
// CLI entrypoint: `delegate table ...`
// ---------------------------------------------------------------------------

fn resolve_current_repo_for_cli() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    repo_scope::main_repo_root_fast(&cwd)
}

pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return list_tables_cmd(&[]);
    };
    match first.as_str() {
        "refresh" => refresh_cmd(rest),
        "snooze" => snooze_cmd(rest),
        "--json" => list_tables_cmd(args),
        other if other.starts_with('-') => Err(unrecognized_arg(
            other,
            &["--json"],
            "delegate table [<id> [<row_id>]] [--all] [--state <态>] [--refresh] [--json] | refresh [<id>] | snooze <id>[:<alert_id>] --until <dur|ISO> --reason <text>",
        )),
        table_id => show_table_or_row_cmd(table_id, rest),
    }
}

fn list_tables_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = crate::output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            other => {
                return Err(unrecognized_arg(
                    other,
                    &["--json"],
                    "delegate table [--json]",
                ));
            }
        }
    }
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        if json_mode {
            println!("{}", json!({"repo": "", "tables": []}));
        } else {
            println!("当前不在 git 仓库中，未找到 .delegate.json 外挂表。");
        }
        return Ok(0);
    };
    let now = epoch() as i64;
    let state = state_dir();
    let loaded = load_repo_tables_readonly_in(&state, &repo_root, now);
    let remind = TableRemindState::load(&state);

    if json_mode {
        let items: Vec<Value> = loaded
            .iter()
            .map(|lt| {
                let mut v = lt.to_summary_json();
                if let Some(sn) = remind.active_table_snooze(&lt.repo_key, &lt.config.id, now) {
                    v["snooze"] = sn.to_json();
                }
                v
            })
            .collect();
        println!(
            "{}",
            json!({
                "repo": repo_scope::canonical_repo_key(&repo_root.to_string_lossy()),
                "tables": items,
            })
        );
        return Ok(0);
    }

    if loaded.is_empty() {
        println!("当前仓库未配置外挂表（可在 .delegate.json 的 \"tables\" 或 <state>/user-tables.d/*.json 中声明）。");
        return Ok(0);
    }
    println!("本仓外挂表（{} 张）：", loaded.len());
    for lt in &loaded {
        let sn = remind.active_table_snooze(&lt.repo_key, &lt.config.id, now);
        println!("  {}", lt.format_l0_line(true, sn));
    }
    Ok(0)
}

fn show_table_or_row_cmd(table_id: &str, args: &[String]) -> Res<i32> {
    let mut show_all = false;
    let mut state_filter: Option<String> = None;
    let mut do_refresh = false;
    let mut json_mode = crate::output::json_enabled();
    let mut row_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--all" => show_all = true,
            "--refresh" => do_refresh = true,
            "--json" => json_mode = true,
            "--state" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --state: expected a state name")?
                    }
                };
                if !VALID_ROW_STATES.contains(&raw.as_str()) {
                    return Err(format!(
                        "invalid --state '{raw}' (expected one of: {})",
                        VALID_ROW_STATES.join(", ")
                    ));
                }
                state_filter = Some(raw);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--all", "--state", "--refresh", "--json"],
                    "delegate table <id> [<row_id>] [--all] [--state <态>] [--refresh] [--json]",
                ));
            }
            _ => {
                if row_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                row_id = Some(a.clone());
            }
        }
        i += 1;
    }

    let repo_root = resolve_current_repo_for_cli()
        .ok_or_else(|| format!("{} table requires a git repository", crate::common::cli_name()))?;
    let state = state_dir();
    let configs = load_repo_tables_config_in(&state, &repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
        if avail.is_empty() {
            return Err(format!(
                "unknown table '{table_id}' (no tables configured for this repository)"
            ));
        }
        return Err(format!(
            "unknown table '{table_id}' (available: {})",
            avail.join(", ")
        ));
    };

    if do_refresh {
        let res = run_refresh_for_table(&repo_root, cfg, &state, DEFAULT_REFRESH_TIMEOUT_SECS)?;
        if !res.ok {
            let reason = if res.timed_out {
                format!("timed out after {DEFAULT_REFRESH_TIMEOUT_SECS}s")
            } else {
                format!(
                    "exited with {}{}",
                    res.exit_code.map_or("signal".to_string(), |c| c.to_string()),
                    if res.stderr_tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", res.stderr_tail)
                    }
                )
            };
            return Err(format!("refreshCmd failed for table '{}': {reason}", cfg.id));
        }
    }

    let now = epoch() as i64;
    let repo_key = repo_scope::canonical_repo_key(&repo_root.to_string_lossy());
    let repo_label = Path::new(&repo_key)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&repo_key)
        .to_string();
    let resolved_path = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    let load_state = load_snapshot_readonly(&resolved_path, now);
    let health = cfg.health_path.as_deref().and_then(|hp| {
        let hpath = resolve_snapshot_path(&repo_root, hp);
        load_health_readonly(&hpath, &repo_key)
    });
    let loaded_table = LoadedTable {
        repo_root: repo_root.clone(),
        repo_key: repo_key.clone(),
        repo_label: repo_label.clone(),
        config: cfg.clone(),
        resolved_path: resolved_path.clone(),
        state: load_state.clone(),
        health,
    };
    let remind = TableRemindState::load(&state);

    if let Some(ref target_row_id) = row_id {
        return render_row_detail(
            &loaded_table,
            target_row_id,
            json_mode,
        );
    }

    render_table_l1(
        &loaded_table,
        &remind,
        now,
        show_all,
        state_filter.as_deref(),
        json_mode,
    )
}

fn render_table_l1(
    lt: &LoadedTable,
    remind: &TableRemindState,
    now: i64,
    show_all: bool,
    state_filter: Option<&str>,
    json_mode: bool,
) -> Res<i32> {
    let cfg = &lt.config;
    let repo_key = lt.repo_key.as_str();
    let repo_label = lt.repo_label.as_str();
    let resolved_path = lt.resolved_path.as_path();
    let load_state = &lt.state;
    let table_snooze = remind.active_table_snooze(repo_key, &cfg.id, now);
    let refresh_hint = lt.effective_refresh_hint();
    let sync_err = lt.sync_error();
    match load_state {
        TableLoadState::Missing => {
            if json_mode {
                let mut doc = json!({
                    "id": cfg.id,
                    "title": cfg.title,
                    "repo": repo_key,
                    "snapshotPath": cfg.snapshot_path,
                    "resolvedPath": resolved_path.to_string_lossy(),
                    "hook": cfg.hook.as_str(),
                    "status": "missing",
                    "healthStatus": lt.health_status_str(),
                });
                if let Some(ref hint) = refresh_hint {
                    doc["refreshHint"] = json!(hint);
                }
                if let Some(err) = sync_err {
                    doc["syncError"] = json!(err);
                }
                println!("{doc}");
            } else {
                println!(
                    "[{}] {} (缺失) · 快照文件不存在：{}",
                    cfg.id,
                    cfg.title,
                    resolved_path.display()
                );
                if let Some(err) = sync_err {
                    println!("(同步失败：{})", clean_inline(err));
                }
                if let Some(ref hint) = refresh_hint {
                    println!("刷新：{}", clean_inline(hint));
                }
            }
            Ok(0)
        }
        TableLoadState::Invalid { reason } => {
            if json_mode {
                let mut doc = json!({
                    "id": cfg.id,
                    "title": cfg.title,
                    "repo": repo_key,
                    "snapshotPath": cfg.snapshot_path,
                    "resolvedPath": resolved_path.to_string_lossy(),
                    "hook": cfg.hook.as_str(),
                    "status": "invalid",
                    "healthStatus": lt.health_status_str(),
                    "error": reason,
                });
                if let Some(ref hint) = refresh_hint {
                    doc["refreshHint"] = json!(hint);
                }
                if let Some(err) = sync_err {
                    doc["syncError"] = json!(err);
                }
                println!("{doc}");
            } else {
                println!("⚠ 外挂表 [{}] 快照异常（{}）", cfg.id, clean_inline(reason));
                println!("路径：{}", resolved_path.display());
                if let Some(err) = sync_err {
                    println!("(同步失败：{})", clean_inline(err));
                }
                if let Some(ref hint) = refresh_hint {
                    println!("刷新：{}", clean_inline(hint));
                }
            }
            Ok(0)
        }
        TableLoadState::Ok(snap) => {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for st in VALID_ROW_STATES {
                counts.insert(st, 0);
            }
            for r in &snap.rows {
                if let Some(c) = counts.get_mut(r.state.as_str()) {
                    *c += 1;
                }
            }

            let mut indexed_rows: Vec<(usize, &TableRow)> =
                snap.rows.iter().enumerate().collect();
            indexed_rows.sort_by(|a, b| {
                row_state_priority(&a.1.state)
                    .cmp(&row_state_priority(&b.1.state))
                    .then_with(|| a.0.cmp(&b.0))
            });

            let visible: Vec<&TableRow> = indexed_rows
                .into_iter()
                .map(|(_, r)| r)
                .filter(|r| {
                    if let Some(sf) = state_filter {
                        r.state == sf
                    } else if show_all {
                        true
                    } else {
                        !matches!(r.state.as_str(), "blocked" | "deferred" | "done")
                    }
                })
                .collect();

            if json_mode {
                let alerts_json: Vec<Value> = snap
                    .alerts
                    .iter()
                    .map(|a| {
                        let mut v = a.to_json();
                        if let Some(sn) =
                            remind.active_alert_snooze(repo_key, &cfg.id, &a.id, now)
                        {
                            v["snooze"] = sn.to_json();
                        }
                        v
                    })
                    .collect();
                let mut doc = json!({
                    "id": cfg.id,
                    "title": cfg.title,
                    "repo": repo_key,
                    "snapshotPath": cfg.snapshot_path,
                    "resolvedPath": resolved_path.to_string_lossy(),
                    "hook": cfg.hook.as_str(),
                    "status": if snap.is_stale { "stale" } else { "ok" },
                    "healthStatus": lt.health_status_str(),
                    "version": snap.version,
                    "updatedAt": snap.updated_at,
                    "staleAfterSeconds": snap.stale_after_seconds,
                    "ageSeconds": snap.age_seconds,
                    "stale": snap.is_stale,
                    "summary": snap.summary,
                    "alerts": alerts_json,
                    "rows": visible.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
                    "totalRows": snap.rows.len(),
                    "counts": counts,
                });
                if let Some(ref cmd) = cfg.refresh_cmd {
                    doc["refreshCmd"] = json!(cmd);
                }
                if let Some(ref hint) = refresh_hint {
                    doc["refreshHint"] = json!(hint);
                }
                if let Some(err) = sync_err {
                    doc["syncError"] = json!(err);
                }
                if let Some(sn) = table_snooze {
                    doc["snooze"] = sn.to_json();
                }
                println!("{doc}");
                return Ok(0);
            }

            let updated_hm = format_epoch(snap.updated_epoch, true, "%H:%M");
            let summary_text = if snap.summary.is_empty() {
                format!("共 {} 行", snap.rows.len())
            } else {
                clean_inline(&snap.summary)
            };
            let stale_tag = if snap.is_stale {
                let age = format_age_compact(snap.age_seconds);
                if let Some(ref hint) = refresh_hint {
                    format!(" (过旧 {age} · 刷新：{})", clean_inline(hint))
                } else {
                    format!(" (过旧 {age})")
                }
            } else {
                format!("（更新于 {updated_hm}）")
            };
            let sync_tag = sync_err
                .map(|e| format!(" (同步失败：{})", clean_inline(e)))
                .unwrap_or_default();
            println!(
                "[{}] {} · {summary_text}{stale_tag}{sync_tag}",
                cfg.id, cfg.title
            );
            if let Some(sn) = table_snooze {
                println!(
                    "已整表暂缓至 {}（{}）",
                    short_until_display(&sn.until),
                    clean_inline(&sn.reason)
                );
            }

            if !snap.alerts.is_empty() {
                for a in &snap.alerts {
                    let snooze_tag = remind
                        .active_alert_snooze(repo_key, &cfg.id, &a.id, now)
                        .map(|sn| format!(" [已暂缓至 {}]", short_until_display(&sn.until)))
                        .unwrap_or_default();
                    let stale_muted = if snap.is_stale { " [过旧已静默]" } else { "" };
                    let wid_tag = a
                        .work_id
                        .as_deref()
                        .map(|w| format!(" [{w}]"))
                        .unwrap_or_default();
                    println!(
                        "⚠ [{}] ({}){wid_tag} {} · 下一步：{}{snooze_tag}{stale_muted}",
                        a.severity,
                        a.id,
                        clean_inline(&a.message),
                        clean_inline(&a.next)
                    );
                }
            }

            let term_w = work::detect_terminal_width();
            if visible.is_empty() {
                println!("（当前无可见行）");
            } else {
                for r in &visible {
                    println!(
                        "{}",
                        work::format_compact_table_row(
                            &r.id,
                            repo_label,
                            &clean_inline(&r.title),
                            &r.state,
                            &clean_inline(&r.focus),
                            &clean_inline(&r.next),
                            term_w,
                        )
                    );
                }
            }

            if !show_all && state_filter.is_none() {
                let mut folded = Vec::new();
                for (st, label) in [
                    ("blocked", "等待"),
                    ("deferred", "暂缓"),
                    ("done", "已完成"),
                ] {
                    let c = counts.get(st).copied().unwrap_or(0);
                    if c > 0 {
                        folded.push(format!("{label} {c}"));
                    }
                }
                if !folded.is_empty() {
                    println!(
                        "已折叠：{}（查看全部：{cli} table {} --all）",
                        folded.join(" · "),
                        cfg.id, cli = crate::common::cli_name()
                    );
                }
            }

            let mut footer = vec![
                format!("详情：{cli} table {} <行ID>", cfg.id, cli = crate::common::cli_name()),
                format!("全部：{cli} table {} --all", cfg.id, cli = crate::common::cli_name()),
            ];
            if let Some(ref hint) = refresh_hint {
                footer.push(format!("刷新：{}", clean_inline(hint)));
            }
            println!("{}", footer.join(" · "));
            Ok(0)
        }
    }
}

fn render_row_detail(
    lt: &LoadedTable,
    target_row_id: &str,
    json_mode: bool,
) -> Res<i32> {
    let cfg = &lt.config;
    let repo_key = lt.repo_key.as_str();
    let resolved_path = lt.resolved_path.as_path();
    let load_state = &lt.state;
    let snap = match load_state {
        TableLoadState::Ok(s) => s,
        TableLoadState::Missing => {
            return Err(format!(
                "table '{}' snapshot not found: {}",
                cfg.id,
                resolved_path.display()
            ));
        }
        TableLoadState::Invalid { reason } => {
            return Err(format!("table '{}' snapshot invalid: {reason}", cfg.id));
        }
    };
    let Some(row) = snap.rows.iter().find(|r| r.id == target_row_id) else {
        let preview: Vec<&str> = snap.rows.iter().take(6).map(|r| r.id.as_str()).collect();
        if preview.is_empty() {
            return Err(format!(
                "row '{target_row_id}' not found in table '{}' (table has no rows)",
                cfg.id
            ));
        }
        return Err(format!(
            "row '{target_row_id}' not found in table '{}' (rows: {})",
            cfg.id,
            preview.join(", ")
        ));
    };

    if json_mode {
        println!(
            "{}",
            json!({
                "tableId": cfg.id,
                "tableTitle": cfg.title,
                "repo": repo_key,
                "updatedAt": snap.updated_at,
                "stale": snap.is_stale,
                "row": row.to_json(),
            })
        );
        return Ok(0);
    }

    println!("[{}/{}] {}", cfg.id, row.id, clean_inline(&row.title));
    println!("状态：{}", row.state);
    if !row.focus.is_empty() {
        println!("焦点：{}", clean_inline(&row.focus));
    }
    if !row.next.is_empty() {
        println!("下一步：{}", clean_inline(&row.next));
    }
    if let Some(ref wid) = row.work_id {
        println!("关联工作项：{wid}");
    }
    if let Some(ref det) = row.detail {
        println!("详情：\n{det}");
    }
    if let Some(ref dp) = row.detail_path {
        println!("原文：{dp}");
    }
    if snap.is_stale {
        let age = format_age_compact(snap.age_seconds);
        if let Some(hint) = lt.effective_refresh_hint() {
            println!("（快照过旧 {age} · 刷新：{}）", clean_inline(&hint));
        } else {
            println!("（快照过旧 {age}）");
        }
    }
    Ok(0)
}

fn refresh_cmd(args: &[String]) -> Res<i32> {
    let mut target_id: Option<String> = None;
    let mut timeout_secs = DEFAULT_REFRESH_TIMEOUT_SECS;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--timeout" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --timeout: expected seconds")?
                    }
                };
                let secs = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout '{raw}' (expected positive integer seconds)"))?;
                if secs == 0 {
                    return Err("--timeout must be >= 1".into());
                }
                timeout_secs = secs;
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--timeout", "--json"],
                    "delegate table refresh [<id>] [--timeout SECS] [--json]",
                ));
            }
            _ => {
                if target_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                target_id = Some(a.clone());
            }
        }
        i += 1;
    }

    let repo_root = resolve_current_repo_for_cli()
        .ok_or_else(|| format!("{} table refresh requires a git repository", crate::common::cli_name()))?;
    let state = state_dir();
    let configs = load_repo_tables_config_in(&state, &repo_root);
    if configs.is_empty() {
        return Err("no tables configured for this repository".into());
    }

    let targets: Vec<&TableConfig> = if let Some(ref tid) = target_id {
        let Some(cfg) = configs.iter().find(|c| &c.id == tid) else {
            let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
            return Err(format!(
                "unknown table '{tid}' (available: {})",
                avail.join(", ")
            ));
        };
        if cfg.is_user_level {
            let hint_part = cfg
                .refresh_hint
                .as_deref()
                .map(|h| format!(" (refresh manually: {h})"))
                .unwrap_or_default();
            return Err(format!(
                "table '{tid}' is a user-level read-only table and does not allow refreshCmd{hint_part}"
            ));
        }
        if cfg.refresh_cmd.is_none() {
            return Err(format!(
                "table '{tid}' has no refreshCmd configured in .delegate.json"
            ));
        }
        vec![cfg]
    } else {
        configs
            .iter()
            .filter(|c| !c.is_user_level && c.refresh_cmd.is_some())
            .collect()
    };

    if targets.is_empty() {
        if json_mode {
            println!("{}", json!({"refreshed": []}));
        } else {
            println!("当前仓库外挂表均未配置 refreshCmd，无需刷新。");
        }
        return Ok(0);
    }

    let mut outcomes = Vec::new();
    let mut any_failed = false;
    for cfg in targets {
        let res = run_refresh_for_table(&repo_root, cfg, &state, timeout_secs)?;
        if !res.ok {
            any_failed = true;
        }
        outcomes.push(res);
    }

    if json_mode {
        println!(
            "{}",
            json!({
                "ok": !any_failed,
                "refreshed": outcomes.iter().map(RefreshOutcome::to_json).collect::<Vec<_>>(),
            })
        );
    } else {
        for r in &outcomes {
            if r.ok {
                let sum = r
                    .summary_after
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" · {}", clean_inline(s)))
                    .unwrap_or_default();
                let res_note = if r.resolved_alerts > 0 {
                    format!(" · 已消警 {}", r.resolved_alerts)
                } else {
                    String::new()
                };
                println!("[{}] 刷新成功（{}ms）{sum}{res_note}", r.table_id, r.elapsed_ms);
            } else if r.timed_out {
                println!(
                    "[{}] 刷新超时（{}s）",
                    r.table_id, timeout_secs
                );
            } else {
                let detail = if r.stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("：{}", r.stderr_tail)
                };
                println!(
                    "[{}] 刷新失败（exit {}）{detail}",
                    r.table_id,
                    r.exit_code.map_or("?".to_string(), |c| c.to_string())
                );
            }
        }
    }

    Ok(if any_failed { 1 } else { 0 })
}

fn snooze_cmd(args: &[String]) -> Res<i32> {
    let mut target: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut reason_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--until" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --until: expected duration or ISO time")?
                    }
                };
                until_raw = Some(raw);
            }
            "--reason" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected text")?
                    }
                };
                reason_raw = Some(raw);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--until", "--reason", "--json"],
                    "delegate table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason \"<原因>\" [--json]",
                ));
            }
            _ => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                target = Some(a.clone());
            }
        }
        i += 1;
    }

    let raw_target = target.ok_or_else(|| {
        format!("usage: {} table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason \"<原因>\"", crate::common::cli_name())
    })?;
    let (table_id, alert_id) = match raw_target.split_once(':') {
        Some((t, a)) => {
            if t.trim().is_empty() || a.trim().is_empty() {
                return Err(format!(
                    "invalid snooze target '{raw_target}' (expected <table_id> or <table_id>:<alert_id>)"
                ));
            }
            (t.trim().to_string(), Some(a.trim().to_string()))
        }
        None => (raw_target.trim().to_string(), None),
    };
    let until_spec = until_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(format!(
            "table snooze requires --until <4h|24h|ISO> (permanent ack is not supported; e.g. {cli} table snooze {raw_target} --until 4h --reason \"…\")", cli = crate::common::cli_name()
        ))?;
    let reason = reason_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(format!(
            "table snooze requires --reason \"<原因>\" (e.g. {cli} table snooze {raw_target} --until 4h --reason \"维护窗口\")", cli = crate::common::cli_name()
        ))?;

    let repo_root = resolve_current_repo_for_cli()
        .ok_or_else(|| format!("{} table snooze requires a git repository", crate::common::cli_name()))?;
    let state = state_dir();
    let configs = load_repo_tables_config_in(&state, &repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
        if avail.is_empty() {
            return Err(format!(
                "unknown table '{table_id}' (no tables configured for this repository)"
            ));
        }
        return Err(format!(
            "unknown table '{table_id}' (available: {})",
            avail.join(", ")
        ));
    };

    let now = epoch() as i64;
    let until_iso = work::parse_time_spec(until_spec, now)?;
    let until_epoch = parse_rfc3339_str(&until_iso)
        .ok_or_else(|| format!("failed to parse resolved timestamp '{until_iso}'"))?;
    if until_epoch <= now {
        return Err(format!(
            "--until '{until_spec}' ({until_iso}) must be in the future"
        ));
    }

    let repo_key = repo_scope::canonical_repo_key(&repo_root.to_string_lossy());
    let key = match alert_id.as_deref() {
        Some(aid) => alert_key(&repo_key, &table_id, aid),
        None => table_key(&repo_key, &table_id),
    };
    let entry = SnoozeEntry {
        until: until_iso.clone(),
        until_epoch,
        reason: reason.to_string(),
        at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
    };
    let mut remind = TableRemindState::load(&state);
    remind.snoozes.insert(key, entry);
    remind.save(&state, now)?;

    // Record hook attribution (`defer`) so `delegate hook stats` credits this snooze.
    let mut tokens: Vec<String> = Vec::new();
    let mut matched_work_id: Option<String> = None;
    let resolved = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    if let Some(ref aid) = alert_id {
        tokens.push(hook_token(&table_id, aid));
        if let TableLoadState::Ok(snap) = load_snapshot_readonly(&resolved, now) {
            if let Some(a) = snap.alerts.iter().find(|a| &a.id == aid) {
                matched_work_id = a.work_id.clone();
            }
        }
    } else {
        tokens.push(format!("table:{table_id}:"));
        if let TableLoadState::Ok(snap) = load_snapshot_readonly(&resolved, now) {
            for a in &snap.alerts {
                let tok = hook_token(&table_id, &a.id);
                if !tokens.contains(&tok) {
                    tokens.push(tok);
                }
                if matched_work_id.is_none() {
                    matched_work_id = a.work_id.clone();
                }
            }
        }
    }
    crate::hook::record_action("defer", &tokens, matched_work_id.as_deref(), false);

    if json_mode {
        let mut out = json!({
            "ok": true,
            "tableId": table_id,
            "repo": repo_key,
            "until": until_iso,
            "reason": reason,
        });
        if let Some(ref aid) = alert_id {
            out["alertId"] = json!(aid);
        }
        println!("{out}");
    } else {
        let label = match alert_id.as_deref() {
            Some(aid) => format!("{table_id}:{aid}"),
            None => table_id,
        };
        println!(
            "已暂缓外挂表告警 [{label}] 至 {}（原因：{reason}）",
            short_until_display(&until_iso)
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Completion helpers (read-only, zero-subprocess)
// ---------------------------------------------------------------------------

pub fn list_current_repo_table_ids_for_completion() -> Vec<String> {
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        return Vec::new();
    };
    let state = state_dir();
    load_repo_tables_config_in(&state, &repo_root)
        .into_iter()
        .map(|c| c.id)
        .collect()
}

pub fn list_current_repo_row_ids_for_completion(table_id: &str) -> Vec<String> {
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        return Vec::new();
    };
    let state = state_dir();
    let configs = load_repo_tables_config_in(&state, &repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        return Vec::new();
    };
    let resolved = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    match load_snapshot_readonly(&resolved, epoch() as i64) {
        TableLoadState::Ok(snap) => snap.rows.into_iter().map(|r| r.id).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delegate-tables-test-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_tables_config_enforces_schema_and_limits() {
        // Valid minimal + full
        let valid = json!([
            {
                "id": "gpu-queue",
                "title": "GPU 训练队列",
                "snapshotPath": ".local/run/training-queue-state.json",
                "refreshCmd": "uv run python scripts/train_queue.py sync-snapshot",
                "hook": "high"
            },
            {
                "id": "release_01",
                "title": "发版表",
                "snapshotPath": "~/cache/release.json"
            }
        ]);
        validate_tables_config(Some(&valid)).unwrap();
        let parsed = parse_tables_config(Some(&valid));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].hook, HookLevel::High);
        assert_eq!(parsed[1].hook, HookLevel::Normal); // default is normal

        // Invalid ID (uppercase / too long / reserved / duplicate)
        assert!(validate_tables_config(Some(&json!([
            {"id": "GPU", "title": "t", "snapshotPath": "a.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "refresh", "title": "t", "snapshotPath": "a.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "a", "title": "t1", "snapshotPath": "a.json"},
            {"id": "a", "title": "t2", "snapshotPath": "b.json"}
        ])))
        .is_err());

        // Traversal rejected in relative and ~/ paths
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "../secret.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "~/../etc/passwd"}
        ])))
        .is_err());

        // Unknown field rejected
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "a.json", "extra": 1}
        ])))
        .is_err());

        // >8 tables rejected
        let nine: Vec<Value> = (0..9)
            .map(|i| json!({"id": format!("t{i}"), "title": "t", "snapshotPath": "a.json"}))
            .collect();
        assert!(validate_tables_config(Some(&Value::Array(nine))).is_err());
    }

    #[test]
    fn load_snapshot_readonly_handles_missing_invalid_oversized_fifo_and_stale() {
        let dir = temp_dir("snapshot-safety");
        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();

        // 1. Missing file
        assert_eq!(
            load_snapshot_readonly(&dir.join("absent.json"), now),
            TableLoadState::Missing
        );

        // 2. Directory instead of file -> Invalid
        let sub = dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        assert!(matches!(
            load_snapshot_readonly(&sub, now),
            TableLoadState::Invalid { .. }
        ));

        // 3. FIFO named pipe -> rejected BEFORE open (never blocks!)
        #[cfg(unix)]
        {
            let fifo = dir.join("trap.fifo");
            let cpath = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed");
            let st = load_snapshot_readonly(&fifo, now);
            assert!(
                matches!(st, TableLoadState::Invalid { .. }),
                "FIFO must be rejected as Invalid without blocking, got {st:?}"
            );
        }

        // 4. Oversized file (> 256 KiB) -> Invalid
        let big = dir.join("big.json");
        fs::write(&big, vec![b' '; (MAX_SNAPSHOT_BYTES + 10) as usize]).unwrap();
        assert!(matches!(
            load_snapshot_readonly(&big, now),
            TableLoadState::Invalid { .. }
        ));

        // 5. Unsupported version -> Invalid
        let bad_ver = dir.join("v2.json");
        write_json(
            &bad_ver,
            &json!({"version": 2, "updatedAt": "2026-12-01T20:15:00Z", "summary": "x"}),
        )
        .unwrap();
        assert!(matches!(
            load_snapshot_readonly(&bad_ver, now),
            TableLoadState::Invalid { .. }
        ));

        // 6. Invalid row state -> Invalid
        let bad_row = dir.join("bad_row.json");
        write_json(
            &bad_row,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:15:00Z",
                "summary": "x",
                "rows": [{"id": "T1", "title": "a", "state": "running", "focus": "", "next": ""}]
            }),
        )
        .unwrap();
        assert!(matches!(
            load_snapshot_readonly(&bad_row, now),
            TableLoadState::Invalid { .. }
        ));

        // 7. Valid fresh snapshot & stale snapshot & staleAfterSeconds=0
        let fresh = dir.join("fresh.json");
        write_json(
            &fresh,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:10:00Z",
                "staleAfterSeconds": 900,
                "summary": "在训 1 · 待训 3",
                "alerts": [
                    {
                        "id": "a1",
                        "severity": "high",
                        "message": "8.18 空卡",
                        "next": "uv run dispatch",
                        "workId": "W416"
                    },
                    {
                        "id": "bad-missing-next",
                        "severity": "high",
                        "message": "缺下一步",
                        "next": ""
                    }
                ],
                "rows": [
                    {
                        "id": "T042",
                        "title": "qwen3-rerank",
                        "state": "ready",
                        "focus": "P0",
                        "next": "uv run dispatch T042",
                        "detail": "x".repeat(1200),
                        "detailPath": "configs/t042.yaml"
                    }
                ]
            }),
        )
        .unwrap();
        let TableLoadState::Ok(snap) = load_snapshot_readonly(&fresh, now) else {
            panic!("expected Ok snapshot");
        };
        assert!(!snap.is_stale);
        assert_eq!(snap.alerts.len(), 1); // malformed alert skipped
        assert_eq!(snap.alerts[0].id, "a1");
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snap.rows[0].detail.as_deref().unwrap().chars().count(), MAX_DETAIL_CHARS);

        // Stale when evaluated 20m later (>900s)
        let TableLoadState::Ok(stale_snap) = load_snapshot_readonly(&fresh, now + 400) else {
            panic!("expected Ok stale snapshot");
        };
        assert!(stale_snap.is_stale);

        // staleAfterSeconds = 0 never expires
        let eternal = dir.join("eternal.json");
        write_json(
            &eternal,
            &json!({
                "version": 1,
                "updatedAt": "2020-01-01T00:00:00Z",
                "staleAfterSeconds": 0,
                "summary": "static"
            }),
        )
        .unwrap();
        let TableLoadState::Ok(eternal_snap) = load_snapshot_readonly(&eternal, now) else {
            panic!("expected Ok eternal snapshot");
        };
        assert!(!eternal_snap.is_stale);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_remind_state_persists_cooldown_snooze_and_disappearance_attribution() {
        let dir = temp_dir("remind");
        let state = dir.join("state");
        fs::create_dir_all(&state).unwrap();
        let now = epoch() as i64;

        let mut st = TableRemindState::default();
        let ak = alert_key("/repo/a", "gpu-queue", "idle-1");
        st.record_reminded(&ak, "caller-1", now - 300);
        st.snoozes.insert(
            table_key("/repo/a", "other"),
            SnoozeEntry {
                until: format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
                until_epoch: now + 3600,
                reason: "维护".into(),
                at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
            },
        );
        st.save(&state, now).unwrap();

        let mut loaded = TableRemindState::load(&state);
        assert!(loaded.is_in_cooldown("/repo/a", "gpu-queue", "idle-1", "caller-1", 1800, now));
        assert!(!loaded.is_in_cooldown("/repo/a", "gpu-queue", "idle-1", "caller-1", 100, now));
        assert!(loaded.is_snoozed("/repo/a", "other", "any-alert", now));
        assert!(!loaded.is_snoozed("/repo/a", "other", "any-alert", now + 4000));

        // When stop-hook.jsonl exists and alert disappears from fresh table -> records `close`
        fs::write(
            crate::hook::stop_log_path(&state),
            format!(
                "{{\"ts\":\"{}\",\"hook\":\"table\",\"runs\":\"table:gpu-queue:idle-1\",\"runIds\":[\"table:gpu-queue:idle-1\"]}}\n",
                format_epoch(now - 300, false, "%Y-%m-%dT%H:%M:%SZ")
            ),
        )
        .unwrap();
        let mut fresh_tables = BTreeSet::new();
        fresh_tables.insert(table_key("/repo/a", "gpu-queue"));
        let active_alerts = BTreeSet::new();
        let n = loaded.reconcile_disappeared_alerts(&state, &fresh_tables, &active_alerts, now);
        assert_eq!(n, 1);

        let stats = crate::hook::compute_stats(&state, None);
        assert_eq!(stats["byHook"]["table"], 1);
        assert_eq!(stats["outcomes"]["closed"], 1);
        assert_eq!(stats["outcomes"]["ignored"], 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_for_status_is_silent_when_clean_stale_snoozed_or_claimed_and_warns_on_active_or_broken() {
        let dir = temp_dir("status-report");
        let state = dir.join("state");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(repo.join(".local/run")).unwrap();
        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();

        write_json(
            repo.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "gpu-queue",
                        "title": "GPU 队列",
                        "snapshotPath": ".local/run/gpu.json",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        let snap_path = repo.join(".local/run/gpu.json");
        let repos = vec![repo.clone()];

        // 1. Missing snapshot -> zero warning lines
        let r_missing = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_missing.warning_lines.is_empty());
        assert_eq!(r_missing.summary_json.len(), 1);
        assert_eq!(r_missing.summary_json[0]["status"], "missing");

        // 2. Healthy snapshot without alerts -> zero warning lines
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "summary": "在训 1",
                "alerts": []
            }),
        )
        .unwrap();
        let r_clean = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_clean.warning_lines.is_empty());

        // 3. Active alert -> 1 ⚠ warning line
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "staleAfterSeconds": 600,
                "summary": "空卡",
                "alerts": [{
                    "id": "idle-0",
                    "severity": "high",
                    "message": "8.18 空闲",
                    "next": "uv run dispatch",
                    "workId": "W416"
                }]
            }),
        )
        .unwrap();
        let r_active = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert_eq!(r_active.warning_lines.len(), 1);
        assert!(r_active.warning_lines[0].starts_with("⚠ "));
        assert!(r_active.warning_lines[0].contains("8.18 空闲"));

        // 4. Stale snapshot -> suppresses alert warning
        let r_stale = inspect_for_status(&state, &repos, Some(&repo), &[], now + 1000);
        assert!(r_stale.warning_lines.is_empty());

        // 5. Claimed workId -> suppresses alert warning
        let claimed_w = WorkItem {
            id: "W416".into(),
            state: "active".into(),
            claim_note: "手动排障".into(),
            claim_at: format_epoch(now - 60, false, "%Y-%m-%dT%H:%M:%SZ"),
            claim_until: format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
            ..Default::default()
        };
        let r_claimed = inspect_for_status(&state, &repos, Some(&repo), &[claimed_w], now);
        assert!(r_claimed.warning_lines.is_empty());

        // 6. Snoozed alert -> suppresses alert warning
        let repo_key = repo_scope::canonical_repo_key(&repo.to_string_lossy());
        let mut rem = TableRemindState::default();
        rem.snoozes.insert(
            alert_key(&repo_key, "gpu-queue", "idle-0"),
            SnoozeEntry {
                until: format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
                until_epoch: now + 3600,
                reason: "维护".into(),
                at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
            },
        );
        rem.save(&state, now).unwrap();
        let r_snoozed = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_snoozed.warning_lines.is_empty());

        // 7. Broken JSON -> emits ⚠ diagnostic line without crashing
        fs::write(&snap_path, "{broken json").unwrap();
        let r_broken = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert_eq!(r_broken.warning_lines.len(), 1);
        assert!(r_broken.warning_lines[0].contains("快照解析失败"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_refresh_executes_command_attributes_cleared_alerts_and_enforces_timeout() {
        let dir = temp_dir("refresh-exec");
        let state = dir.join("state");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();

        let snap_path = repo.join("state.json");
        let now_str = iso();
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": now_str,
                "summary": "待训 1",
                "alerts": [{
                    "id": "idle-1",
                    "severity": "high",
                    "message": "空卡",
                    "next": "dispatch"
                }]
            }),
        )
        .unwrap();
        fs::write(
            crate::hook::stop_log_path(&state),
            format!(
                "{{\"ts\":\"{now_str}\",\"hook\":\"table\",\"runs\":\"table:gpu-queue:idle-1\",\"runIds\":[\"table:gpu-queue:idle-1\"]}}\n"
            ),
        )
        .unwrap();

        let cfg = TableConfig {
            id: "gpu-queue".into(),
            title: "GPU 队列".into(),
            snapshot_path: "state.json".into(),
            health_path: None,
            refresh_cmd: Some(format!(
                "printf '{{\"version\":1,\"updatedAt\":\"{now_str}\",\"summary\":\"已派 1\",\"alerts\":[]}}' > state.json"
            )),
            refresh_hint: None,
            hook: HookLevel::High,
            is_user_level: false,
            source: None,
            ignored_refresh_cmd: false,
        };
        let out = run_refresh_for_table(&repo, &cfg, &state, 5).unwrap();
        assert!(out.ok);
        assert_eq!(out.resolved_alerts, 1);
        assert_eq!(out.summary_after.as_deref(), Some("已派 1"));

        let stats = crate::hook::compute_stats(&state, None);
        assert_eq!(stats["outcomes"]["closed"], 1);

        // Timeout enforcement
        let slow_cfg = TableConfig {
            id: "slow".into(),
            title: "Slow".into(),
            snapshot_path: "state.json".into(),
            health_path: None,
            refresh_cmd: Some("sleep 5".into()),
            refresh_hint: None,
            hook: HookLevel::Normal,
            is_user_level: false,
            source: None,
            ignored_refresh_cmd: false,
        };
        let timed = run_refresh_for_table(&repo, &slow_cfg, &state, 1).unwrap();
        assert!(!timed.ok);
        assert!(timed.timed_out);
        assert_eq!(DEFAULT_NORMAL_COOLDOWN_SECONDS, 21_600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_alert_work_claimed_silences_via_external_refs_fallback() {
        let dir = temp_dir("tables-ext-ref-silence");
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        let repo_a_key = crate::owner_drop::canonical_repo_key(&repo_a.to_string_lossy());
        let now = 1_765_000_000i64;

        let alert = TableAlert {
            id: "288".into(),
            severity: "high".into(),
            message: "Feedback #288 unresolved".into(),
            next: "rway work add ...".into(),
            work_id: None,
            detail_path: None,
            cooldown_seconds: None,
        };
        let empty_by_id: HashMap<&str, &WorkItem> = HashMap::new();

        // 1. Same repo, non-done WorkItem with matching external_refs -> silenced (true)
        let w_open = WorkItem {
            id: "W10".into(),
            repo: repo_a.to_string_lossy().into_owned(),
            state: "active".into(),
            external_refs: vec!["feedback:288".into()],
            ..Default::default()
        };
        assert!(is_alert_work_claimed(
            &repo_a_key,
            "feedback",
            &alert,
            &empty_by_id,
            &[w_open],
            now
        ));

        // 2. Same repo, done WorkItem -> NOT silenced (false)
        let w_done = WorkItem {
            id: "W11".into(),
            repo: repo_a.to_string_lossy().into_owned(),
            state: "done".into(),
            external_refs: vec!["feedback:288".into()],
            ..Default::default()
        };
        assert!(!is_alert_work_claimed(
            &repo_a_key,
            "feedback",
            &alert,
            &empty_by_id,
            &[w_done],
            now
        ));

        // 3. Different repo, non-done WorkItem -> NOT silenced (false)
        let w_other_repo = WorkItem {
            id: "W12".into(),
            repo: repo_b.to_string_lossy().into_owned(),
            state: "ready".into(),
            external_refs: vec!["feedback:288".into()],
            ..Default::default()
        };
        assert!(!is_alert_work_claimed(
            &repo_a_key,
            "feedback",
            &alert,
            &empty_by_id,
            &[w_other_repo],
            now
        ));

        // 4. Same repo, different external_ref -> NOT silenced (false)
        let w_other_ref = WorkItem {
            id: "W13".into(),
            repo: repo_a.to_string_lossy().into_owned(),
            state: "ready".into(),
            external_refs: vec!["feedback:289".into()],
            ..Default::default()
        };
        assert!(!is_alert_work_claimed(
            &repo_a_key,
            "feedback",
            &alert,
            &empty_by_id,
            &[w_other_ref],
            now
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_tables_d_loads_shares_worktree_overrides_by_id_and_forbids_refresh_cmd() {
        let dir = temp_dir("user-tables-d");
        let state = dir.join("state");
        let main_repo = dir.join("main-repo");
        let wt_repo = dir.join("wt-repo");
        let sub_repo = main_repo.join("submod");
        fs::create_dir_all(state.join("user-tables.d")).unwrap();
        fs::create_dir_all(main_repo.join(".git/worktrees/wt1")).unwrap();
        fs::create_dir_all(main_repo.join(".git/modules/submod")).unwrap();
        fs::create_dir_all(&wt_repo).unwrap();
        fs::create_dir_all(&sub_repo).unwrap();
        fs::write(
            wt_repo.join(".git"),
            format!("gitdir: {}\n", main_repo.join(".git/worktrees/wt1").display()),
        )
        .unwrap();
        fs::write(main_repo.join(".git/worktrees/wt1/commondir"), "../..\n").unwrap();
        fs::write(
            sub_repo.join(".git"),
            format!("gitdir: {}\n", main_repo.join(".git/modules/submod").display()),
        )
        .unwrap();

        let snap_path = dir.join("proposals.json");
        let health_path = dir.join("health.json");
        let main_canon = repo_scope::canonical_repo_key(&main_repo.to_string_lossy());
        let sub_canon = repo_scope::canonical_repo_key(&sub_repo.to_string_lossy());

        // Bad JSON file + valid user-tables.d file (with forbidden refreshCmd)
        fs::write(state.join("user-tables.d/00-broken.json"), "{not-json").unwrap();
        write_json(
            state.join("user-tables.d/10-proposals.json"),
            &json!({
                "version": 1,
                "source": "repoctl-proposals",
                "refreshHint": "repoctl proposal sync",
                "repos": {
                    main_canon.clone(): [
                        {
                            "id": "proposals",
                            "title": "跨仓提案",
                            "snapshotPath": snap_path.to_string_lossy(),
                            "healthPath": health_path.to_string_lossy(),
                            "refreshCmd": "touch SHOULD_NEVER_RUN",
                            "hook": "normal"
                        },
                        {
                            "id": "override-me",
                            "title": "用户级默认",
                            "snapshotPath": snap_path.to_string_lossy()
                        }
                    ],
                    sub_canon.clone(): [
                        {
                            "id": "sub-only",
                            "title": "子模块表",
                            "snapshotPath": snap_path.to_string_lossy()
                        }
                    ]
                }
            }),
        )
        .unwrap();

        // Repo-level .delegate.json overrides `override-me`
        write_json(
            main_repo.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "override-me",
                        "title": "仓内优先覆盖",
                        "snapshotPath": snap_path.to_string_lossy(),
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        // Linked worktree resolves to main repo and inherits both tables
        let wt_cfgs = load_repo_tables_config_in(&state, &wt_repo);
        assert_eq!(wt_cfgs.len(), 2);
        let ov = wt_cfgs.iter().find(|c| c.id == "override-me").unwrap();
        assert_eq!(ov.title, "仓内优先覆盖");
        assert!(!ov.is_user_level);

        let prop = wt_cfgs.iter().find(|c| c.id == "proposals").unwrap();
        assert!(prop.is_user_level);
        assert_eq!(prop.refresh_cmd, None);
        assert!(prop.ignored_refresh_cmd);
        assert_eq!(prop.refresh_hint.as_deref(), Some("repoctl proposal sync"));

        // Explicit refresh on user-level table is rejected (never spawns subprocess)
        let err = run_refresh_for_table(&main_repo, prop, &state, 5)
            .err()
            .expect("user-level table refresh must be rejected");
        assert!(err.contains("user-level"), "{err}");
        assert!(err.contains("repoctl proposal sync"), "{err}");
        assert!(!main_repo.join("SHOULD_NEVER_RUN").exists());

        // Submodule matches only its own table, not main repo's
        let sub_cfgs = load_repo_tables_config_in(&state, &sub_repo);
        assert_eq!(sub_cfgs.len(), 1);
        assert_eq!(sub_cfgs[0].id, "sub-only");

        // collect_target_repos discovers repos declared solely in user-tables.d
        let discovered = collect_target_repos(&state, &[], None, &[]);
        assert!(discovered.iter().any(|p| p == Path::new(&main_canon)));
        assert!(discovered.iter().any(|p| p == Path::new(&sub_canon)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_doc_and_l0_formatting_surface_missing_stale_and_sync_error() {
        let dir = temp_dir("health-l0");
        let state = dir.join("state");
        let repo = dir.join("alpha");
        fs::create_dir_all(state.join("user-tables.d")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let repo_canon = repo_scope::canonical_repo_key(&repo.to_string_lossy());
        let snap_path = dir.join("proposals.json");
        let health_path = dir.join("health.json");
        let now = parse_rfc3339_str("2026-12-16T12:00:00Z").unwrap();

        write_json(
            state.join("user-tables.d/proposals.json"),
            &json!({
                "version": 1,
                "source": "repoctl-proposals",
                "refreshHint": "repoctl proposal sync",
                "repos": {
                    repo_canon.clone(): [{
                        "id": "proposals",
                        "title": "跨仓提案",
                        "snapshotPath": snap_path.to_string_lossy(),
                        "healthPath": health_path.to_string_lossy(),
                        "hook": "normal"
                    }]
                }
            }),
        )
        .unwrap();

        // 1. Missing snapshot
        let loaded = inspect_repos_readonly(&state, std::slice::from_ref(&repo), now);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].health_status(), TableHealthStatus::Missing);
        let l0_missing = loaded[0].format_l0_line(true, None);
        assert!(l0_missing.contains("(缺失)"), "{l0_missing}");
        assert!(l0_missing.contains("repoctl proposal sync"), "{l0_missing}");

        // 2. Sync error from health.json per-repo override
        write_json(
            &health_path,
            &json!({
                "version": 1,
                "lastError": null,
                "refreshHint": "repoctl proposal sync",
                "repos": {
                    repo_canon.clone(): {
                        "lastError": "SSH connection refused"
                    }
                }
            }),
        )
        .unwrap();
        let loaded_err = inspect_repos_readonly(&state, std::slice::from_ref(&repo), now);
        assert_eq!(
            loaded_err[0].health_status(),
            TableHealthStatus::SyncError {
                error: "SSH connection refused".into()
            }
        );
        let l0_err = loaded_err[0].format_l0_line(true, None);
        assert!(l0_err.contains("(同步失败：SSH connection refused)"), "{l0_err}");

        // 2b. Per-repo explicit `lastError: null` overrides a top-level summary error from another repo
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-16T11:59:00Z",
                "staleAfterSeconds": 900,
                "summary": "待分诊 0"
            }),
        )
        .unwrap();
        write_json(
            &health_path,
            &json!({
                "version": 1,
                "lastError": "other-repo: HTTP 403",
                "refreshHint": "repoctl proposal sync",
                "repos": {
                    repo_canon.clone(): {
                        "lastError": null
                    }
                }
            }),
        )
        .unwrap();
        let loaded_repo_ok = inspect_repos_readonly(&state, std::slice::from_ref(&repo), now);
        assert_eq!(loaded_repo_ok[0].health_status(), TableHealthStatus::Ok);

        // 3. Stale snapshot (health cleared)
        write_json(
            &health_path,
            &json!({"version": 1, "lastError": null, "refreshHint": "repoctl proposal sync"}),
        )
        .unwrap();
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-16T08:00:00Z",
                "staleAfterSeconds": 900,
                "summary": "待分诊 2",
                "alerts": [{"id": "p1", "severity": "high", "message": "stale alert", "next": "check"}]
            }),
        )
        .unwrap();
        let loaded_stale = inspect_repos_readonly(&state, std::slice::from_ref(&repo), now);
        assert!(matches!(
            loaded_stale[0].health_status(),
            TableHealthStatus::Stale { .. }
        ));
        let l0_stale = loaded_stale[0].format_l0_line(true, None);
        assert!(l0_stale.contains("(过旧"), "{l0_stale}");
        assert!(l0_stale.contains("repoctl proposal sync"), "{l0_stale}");

        // Stale business alerts stay silent in inspect_for_status
        let st_rep = inspect_for_status(&state, std::slice::from_ref(&repo), Some(&repo), &[], now);
        assert!(st_rep.warning_lines.is_empty(), "{:?}", st_rep.warning_lines);

        let _ = fs::remove_dir_all(&dir);
    }
}
