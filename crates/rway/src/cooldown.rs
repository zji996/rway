//! Cross-backend model-level rate-limit cooldown ledger (Astra O3, P7 fail-closed).
//!
//! Persists active rate-limit cooldowns to `<state>/model-cooldowns.json` using atomic writes
//! and scoped keys `(backend, account_or_default, scope: model|pool, target)`:
//! - `codex` / `pi`: `(backend, "default", model_id)` or explicit `quotaPool`.
//! - `agy`: `(backend, account_id, quotaPool)` when `quotaPool` is explicitly configured;
//!   otherwise `(backend, account_id, model_id)` — never guesses a pool from model name substrings.
//!
//! Strictly fail-closed on classification:
//! - Only writes a cooldown on explicit rate-limit / quota-exhausted signals (`429`,
//!   `RESOURCE_EXHAUSTED`, `rate_limit`, `Too Many Requests`, explicit `Retry-After` / `reset_at`).
//! - Never writes a cooldown on unknown 500, 502/503/504, network jitter, timeout, auth,
//!   or syntax/tool errors.
//! - Respects upstream `Retry-After` seconds or reset timestamps (clamped to safe bounds),
//!   falling back to a short explicit default (`120s`) when omitted.
//! - Expired entries (`until_epoch <= now_epoch`) are filtered on read and pruned on write.

use crate::agents::BackendKind;
use crate::common::{self, Res};
use crate::locks;
use crate::runs;
use crate::transient;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const COOLDOWNS_FILE: &str = "model-cooldowns.json";
pub const COOLDOWNS_LOCK: &str = "model-cooldowns.lock";
pub const DEFAULT_ACCOUNT: &str = "default";
pub const DEFAULT_COOLDOWN_SECS: i64 = 120;
pub const MIN_COOLDOWN_SECS: i64 = 1;
pub const MAX_COOLDOWN_SECS: i64 = 86_400;

const SCHEMA_VERSION: u64 = 1;

/// Whether a cooldown applies to a single model ID or an explicit configured `quotaPool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CooldownScope {
    Model,
    Pool,
}

impl CooldownScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Pool => "pool",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "model" => Some(Self::Model),
            "pool" => Some(Self::Pool),
            _ => None,
        }
    }
}

/// Scoped cooldown identity: `(backend, account, scope, target)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CooldownKey {
    pub backend: String,
    pub account: String,
    pub scope: CooldownScope,
    pub target: String,
}

impl CooldownKey {
    /// Build a strictly scoped cooldown key. Never guesses `quotaPool` from model name substrings.
    pub fn build(
        backend: &str,
        account: Option<&str>,
        model_id: &str,
        quota_pool: Option<&str>,
    ) -> Option<Self> {
        let backend_norm = backend.trim().to_ascii_lowercase();
        if backend_norm.is_empty() {
            return None;
        }
        let account_norm = account
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .unwrap_or(DEFAULT_ACCOUNT)
            .to_string();
        if let Some(pool) = quota_pool.map(str::trim).filter(|p| !p.is_empty()) {
            return Some(Self {
                backend: backend_norm,
                account: account_norm,
                scope: CooldownScope::Pool,
                target: pool.to_ascii_lowercase(),
            });
        }
        let model_norm = model_id.trim();
        if model_norm.is_empty() {
            return None;
        }
        Some(Self {
            backend: backend_norm,
            account: account_norm,
            scope: CooldownScope::Model,
            target: model_norm.to_string(),
        })
    }
}

/// One persisted entry in `<state>/model-cooldowns.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownEntry {
    pub backend: String,
    pub account: String,
    pub scope: CooldownScope,
    pub target: String,
    pub until_epoch: i64,
    pub recorded_at_epoch: i64,
    pub retry_after_seconds: i64,
    pub reason: String,
}

impl CooldownEntry {
    pub fn key(&self) -> CooldownKey {
        CooldownKey {
            backend: self.backend.clone(),
            account: self.account.clone(),
            scope: self.scope,
            target: self.target.clone(),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "backend": self.backend,
            "account": self.account,
            "scope": self.scope.as_str(),
            "target": self.target,
            "untilEpoch": self.until_epoch,
            "recordedAtEpoch": self.recorded_at_epoch,
            "retryAfterSeconds": self.retry_after_seconds,
            "reason": self.reason,
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let backend = obj.get("backend")?.as_str()?.trim().to_ascii_lowercase();
        let account = obj
            .get("account")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ACCOUNT)
            .to_string();
        let scope = CooldownScope::parse(obj.get("scope")?.as_str()?)?;
        let raw_target = obj.get("target")?.as_str()?.trim();
        if backend.is_empty() || raw_target.is_empty() {
            return None;
        }
        let target = match scope {
            CooldownScope::Pool => raw_target.to_ascii_lowercase(),
            CooldownScope::Model => raw_target.to_string(),
        };
        let until_epoch = obj.get("untilEpoch")?.as_i64()?;
        let recorded_at_epoch = obj
            .get("recordedAtEpoch")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let retry_after_seconds = obj
            .get("retryAfterSeconds")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        Some(Self {
            backend,
            account,
            scope,
            target,
            until_epoch,
            recorded_at_epoch,
            retry_after_seconds,
            reason,
        })
    }
}

/// Active (non-expired) cooldown entry paired with its remaining seconds at evaluation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCooldown {
    pub entry: CooldownEntry,
    pub remaining_seconds: i64,
}

impl ActiveCooldown {
    /// Returns true iff this cooldown strictly applies to `(backend, account, model_id, quota_pool)`.
    /// Never matches across backends, across accounts, across different models, or onto an unknown pool.
    pub fn matches(
        &self,
        backend: &str,
        account: &str,
        model_id: &str,
        quota_pool: Option<&str>,
    ) -> bool {
        if !self.entry.backend.eq_ignore_ascii_case(backend.trim()) {
            return false;
        }
        let acct = if account.trim().is_empty() {
            DEFAULT_ACCOUNT
        } else {
            account.trim()
        };
        if self.entry.account != acct {
            return false;
        }
        match self.entry.scope {
            CooldownScope::Model => self.entry.target == model_id.trim(),
            CooldownScope::Pool => quota_pool
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .is_some_and(|p| p.eq_ignore_ascii_case(&self.entry.target)),
        }
    }

    pub fn format_reason(&self) -> String {
        let scope_label = match self.entry.scope {
            CooldownScope::Model => format!("模型 {}", self.entry.target),
            CooldownScope::Pool => format!("配额池 {}", self.entry.target),
        };
        if self.entry.reason.is_empty() {
            format!("{} 限流冷却（剩余 {}s）", scope_label, self.remaining_seconds)
        } else {
            format!(
                "{} 限流冷却（剩余 {}s；{}）",
                scope_label, self.remaining_seconds, self.entry.reason
            )
        }
    }
}

/// Result of strictly classifying an error string for rate-limit cooldown eligibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitSignal {
    pub retry_after_seconds: i64,
    pub retry_after_explicit: bool,
    pub reason: String,
}

pub fn cooldowns_path(state_dir: &Path) -> PathBuf {
    state_dir.join(COOLDOWNS_FILE)
}

fn cooldowns_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(COOLDOWNS_LOCK)
}

/// Standalone 3-digit HTTP status code check (never matches inside hex/identifiers/filenames/stack frames).
fn is_stack_frame_line_number(lower: &str, at: usize, len: usize) -> bool {
    let before = &lower[..at];
    let after = &lower[at + len..];
    if !before.ends_with(':') {
        return false;
    }
    // `file.ext:429:12`
    if after.starts_with(':')
        && after[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    {
        return true;
    }
    // `src/main.rs:429`
    let before_colon = &before[..before.len() - 1];
    let ext = before_colon
        .rsplit('.')
        .next()
        .unwrap_or("");
    matches!(
        ext,
        "rs" | "js" | "ts" | "tsx" | "jsx" | "py" | "go" | "java" | "rb" | "c" | "cpp" | "cc"
            | "h" | "hpp" | "sh" | "json" | "toml" | "yaml" | "yml" | "md"
    )
}

fn has_status_code(lower: &str, code: &str) -> bool {
    lower.match_indices(code).any(|(at, _)| {
        let prev = lower[..at].chars().next_back();
        let next = lower[at + code.len()..].chars().next();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '#' | '-' | '.')) {
            return false;
        }
        if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        if is_stack_frame_line_number(lower, at, code.len()) {
            return false;
        }
        true
    })
}

fn has_explicit_429_http_context(lower: &str, at: usize) -> bool {
    let line_start = lower[..at].rfind('\n').map_or(0, |p| p + 1);
    let prefix = lower[line_start..at]
        .trim_end_matches(|c: char| {
            c.is_ascii_whitespace() || matches!(c, ':' | '=' | '"' | '\'' | '(' | '[')
        });
    const CONTEXT_SUFFIXES: &[&str] = &[
        "http/1.1",
        "http/2",
        "http",
        "status_code",
        "statuscode",
        "status",
        "error_code",
        "errorcode",
        "errcode",
        "code",
        "api error",
        "error",
    ];
    CONTEXT_SUFFIXES.iter().any(|suffix| {
        prefix.ends_with(suffix) && {
            let cut = prefix.len() - suffix.len();
            cut == 0
                || !prefix[..cut]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        }
    })
}

/// Standalone HTTP `429` check that rejects hex/trace IDs, durations (`429ms`/`429s`),
/// filenames (`file_429.rs`), stack frames (`main.rs:429:12`), line/port/pid numbers,
/// and bare `429` tokens when mixed with non-rate-limit HTTP status codes.
fn has_http_429(lower: &str) -> bool {
    let mixed_non_rl_http = has_non_rate_limit_http_status(lower);
    let forbidden_prefix_words = [
        "line", "col", "column", "port", "pid", "bytes", "byte", "offset", "item", "step",
    ];
    lower.match_indices("429").any(|(at, _)| {
        let prev = lower[..at].chars().next_back();
        let next = lower[at + 3..].chars().next();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '#' | '-' | '.')) {
            return false;
        }
        if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        if is_stack_frame_line_number(lower, at, 3) {
            return false;
        }
        let before = lower[..at]
            .trim_end_matches(|c: char| c.is_ascii_whitespace() || c == ':' || c == '=');
        let last_word = before
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        if forbidden_prefix_words.contains(&last_word) {
            return false;
        }
        if mixed_non_rl_http && !has_explicit_429_http_context(lower, at) {
            return false;
        }
        true
    })
}

fn has_non_rate_limit_http_status(lower: &str) -> bool {
    ["400", "401", "403", "404", "422", "500", "502", "503", "504"]
        .iter()
        .any(|code| has_status_code(lower, code))
}

fn has_explicit_rate_limit_marker(lower: &str) -> bool {
    if has_http_429(lower) {
        return true;
    }
    const MARKERS: &[&str] = &[
        "resource_exhausted",
        "too many requests",
        "too_many_requests",
        "rate_limit",
        "rate limit",
        "ratelimit",
        "insufficient_quota",
        "quota exceeded",
        "quota_exceeded",
        "quota reached",
        "usage_limit_exceeded",
        "hit your usage limit",
        "usage limit reached",
        "exhausted your capacity",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

/// Parse a compound duration prefix such as `1h6m5s`, `2h15m`, `90s`, `45 seconds`, `2 minutes`, `90`.
/// Never crosses line boundaries (`\n`/`\r`) and rejects identifier-attached tokens (`m-trace-id`, `min_version`).
fn parse_duration_prefix(raw: &str) -> Option<i64> {
    let s = raw.trim_start_matches([' ', '\t']);
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    let mut total: f64 = 0.0;
    let mut matched_unit = false;

    // Try compound `NhNmNs` or `N seconds/minutes/hours` within the same line.
    while idx < bytes.len() {
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        if idx >= bytes.len() || matches!(bytes[idx], b'\n' | b'\r') {
            break;
        }
        let num_start = idx;
        let mut saw_dot = false;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_digit()
                || (!saw_dot
                    && bytes[idx] == b'.'
                    && idx > num_start
                    && idx + 1 < bytes.len()
                    && bytes[idx + 1].is_ascii_digit()))
        {
            if bytes[idx] == b'.' {
                saw_dot = true;
            }
            idx += 1;
        }
        if idx == num_start {
            break;
        }
        let num_str = &s[num_start..idx];
        let val: f64 = num_str.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        let after_num = &s[idx..];
        let ws_len = after_num
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let unit_str = &after_num[ws_len..];
        let unit_end = unit_str
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(unit_str.len());
        let unit_attached_to_ident = unit_end > 0
            && unit_str[unit_end..].starts_with(['_', '-']);
        let unit = if unit_attached_to_ident {
            String::new()
        } else {
            unit_str[..unit_end].to_ascii_lowercase()
        };
        let mult = if unit_attached_to_ident {
            None
        } else {
            match unit.as_str() {
                "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
                "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
                "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
                "ms" | "msec" | "millisecond" | "milliseconds" => Some(0.001),
                "" if !matched_unit => {
                    // Plain number with no unit (e.g. `Retry-After: 90\n...`).
                    total = val;
                    matched_unit = true;
                    break;
                }
                _ => None,
            }
        };
        if let Some(m) = mult {
            total += val * m;
            matched_unit = true;
            idx += ws_len + unit_end;
        } else if !matched_unit {
            // Plain number followed by unrelated word/identifier (e.g. `Retry-After: 90 m-trace-id`).
            total = val;
            matched_unit = true;
            break;
        } else {
            break;
        }
    }

    if !matched_unit {
        return None;
    }
    Some(total.ceil() as i64)
}

/// Extract the value token immediately following a structured key such as `Retry-After:` or `"reset_at":`.
fn find_structured_value<'a>(text: &'a str, lower: &str, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(key) {
            let start = search_from + rel;
            let after_key = start + key.len();
            // Ensure key boundary on the left.
            let left_ok = start == 0
                || !lower[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if !left_ok {
                search_from = after_key;
                continue;
            }
            let rest = &text[after_key..];
            let trimmed = rest.trim_start_matches(['"', '\'', ' ', '\t']);
            let Some(after_sep) = trimmed.strip_prefix(':').or_else(|| trimmed.strip_prefix('=')) else {
                search_from = after_key;
                continue;
            };
            let val = after_sep.trim_start_matches([' ', '\t', '"', '\'']);
            if !val.is_empty() {
                return Some(val);
            }
            search_from = after_key;
        }
    }
    None
}

fn parse_timestamp_delta(raw: &str, now_epoch: i64) -> Option<i64> {
    let token = raw
        .split(['"', '\'', ',', '}', ']', ')', '\n', '\r', ' ', '\t'])
        .next()
        .unwrap_or("")
        .trim();
    if token.is_empty() {
        return None;
    }
    // ISO-8601 timestamp (e.g. 2026-12-15T16:30:00Z)
    if token.contains('T') && token.contains('-') {
        if let Some(ep) = common::iso_epoch(token) {
            return Some((ep - now_epoch).max(MIN_COOLDOWN_SECS));
        }
    }
    // Unix epoch in milliseconds (13+ digits) or seconds (10+ digits)
    if token.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = token.parse::<i64>() {
            if n >= 1_000_000_000_000 {
                return Some(((n / 1000) - now_epoch).max(MIN_COOLDOWN_SECS));
            }
            if n >= 1_000_000_000 {
                return Some((n - now_epoch).max(MIN_COOLDOWN_SECS));
            }
        }
    }
    None
}

/// Parse an explicit `Retry-After` / `reset_at` / natural reset hint from `text`.
/// Returns `(seconds, is_structured_header_or_field)`.
fn parse_retry_after(text: &str, lower: &str, now_epoch: i64) -> Option<(i64, bool)> {
    // 1. Structured `Retry-After` / `retry_after` / `retryAfter`
    if let Some(val) = find_structured_value(
        text,
        lower,
        &[
            "retry-after",
            "retry_after_seconds",
            "retryafterseconds",
            "retry_after",
            "retryafter",
        ],
    ) {
        if let Some(delta) = parse_timestamp_delta(val, now_epoch) {
            return Some((delta, true));
        }
        if let Some(secs) = parse_duration_prefix(val) {
            return Some((secs, true));
        }
    }

    // 2. Structured `reset_at` / `resetAt` / `resets_at` / `resetsAt`
    if let Some(val) = find_structured_value(
        text,
        lower,
        &["reset_at", "resetat", "resets_at", "resetsat"],
    ) {
        if let Some(delta) = parse_timestamp_delta(val, now_epoch) {
            return Some((delta, true));
        }
    }

    // 3. Natural language reset duration hints (only valid alongside a rate-limit marker)
    const PHRASES: &[&str] = &[
        "resets in ",
        "reset in ",
        "resets after ",
        "reset after ",
        "try again in ",
        "retry in ",
        "retry after ",
    ];
    for phrase in PHRASES {
        if let Some(pos) = lower.find(phrase) {
            let tail = &text[pos + phrase.len()..];
            // Only accept if tail starts with a digit (prevents prose like "retry after fixing").
            if tail.trim_start().chars().next().is_some_and(|c| c.is_ascii_digit()) {
                if let Some(secs) = parse_duration_prefix(tail) {
                    return Some((secs, false));
                }
            }
        }
    }
    None
}

/// Strictly classify `error_text` for rate-limit cooldown eligibility.
/// Returns `None` for non-rate-limit errors (500, 502/503/504, network jitter, timeout, auth,
/// syntax/tool errors, or unknown errors).
pub fn classify_rate_limit(error_text: &str, now_epoch: i64) -> Option<RateLimitSignal> {
    let trimmed = error_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let explicit_marker = has_explicit_rate_limit_marker(&lower);
    let parsed_retry = parse_retry_after(trimmed, &lower, now_epoch);

    // Structured `Retry-After` / `reset_at` alone counts as a rate-limit signal ONLY when
    // there is no conflicting non-rate-limit HTTP status (e.g. `503 Service Unavailable`).
    let structured_only = parsed_retry.is_some_and(|(_, is_structured)| is_structured)
        && !has_non_rate_limit_http_status(&lower);

    if !explicit_marker && !structured_only {
        return None;
    }

    let (retry_after_seconds, retry_after_explicit) = match parsed_retry {
        Some((secs, _)) => (secs.clamp(MIN_COOLDOWN_SECS, MAX_COOLDOWN_SECS), true),
        None => (DEFAULT_COOLDOWN_SECS, false),
    };

    let compact = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let reason = common::clip(&compact, 200);

    Some(RateLimitSignal {
        retry_after_seconds,
        retry_after_explicit,
        reason,
    })
}

/// Read all entries from `<state>/model-cooldowns.json`.
/// Missing or empty file -> empty Vec. Corrupted JSON -> logs a diagnostic to stderr and returns empty Vec.
fn read_entries_raw(state_dir: &Path) -> Vec<CooldownEntry> {
    let path = cooldowns_path(state_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            eprintln!(
                "{cli}: warning: failed to read {}: {err} (treating as empty cooldown table)",
                path.display(),
                cli = common::cli_name()
            );
            return Vec::new();
        }
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let doc: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            eprintln!(
                "{cli}: warning: corrupted {}: {err} (treating as empty cooldown table)",
                path.display(),
                cli = common::cli_name()
            );
            return Vec::new();
        }
    };
    let Some(arr) = doc.get("entries").and_then(Value::as_array) else {
        eprintln!(
            "{cli}: warning: invalid schema in {} (missing entries array; treating as empty cooldown table)",
            path.display(),
            cli = common::cli_name()
        );
        return Vec::new();
    };
    arr.iter().filter_map(CooldownEntry::from_value).collect()
}

/// Load all currently active (non-expired) cooldowns from `<state_dir>/model-cooldowns.json`.
pub fn load_active_in(state_dir: &Path, now_epoch: i64) -> Vec<ActiveCooldown> {
    read_entries_raw(state_dir)
        .into_iter()
        .filter(|e| e.until_epoch > now_epoch)
        .map(|entry| {
            let remaining_seconds = entry.until_epoch - now_epoch;
            ActiveCooldown {
                entry,
                remaining_seconds,
            }
        })
        .collect()
}

/// Load all currently active cooldowns from the default state directory.
pub fn load_active(now_epoch: i64) -> Vec<ActiveCooldown> {
    load_active_in(&common::state_dir(), now_epoch)
}

/// Atomically upsert one cooldown entry into `<state_dir>/model-cooldowns.json`,
/// pruning any expired entries (`until_epoch <= now_epoch`).
pub fn upsert_entry_in(state_dir: &Path, entry: CooldownEntry, now_epoch: i64) -> Res<ActiveCooldown> {
    fs::create_dir_all(state_dir)
        .map_err(|e| format!("failed to create state dir {}: {e}", state_dir.display()))?;
    let lock_path = cooldowns_lock_path(state_dir);
    let _guard = locks::acquire(locks::LockKind::RunLocal, &lock_path, true)
        .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;

    let mut entries: Vec<CooldownEntry> = read_entries_raw(state_dir)
        .into_iter()
        .filter(|e| e.until_epoch > now_epoch)
        .collect();

    let key = entry.key();
    let final_entry = if let Some(existing) = entries.iter_mut().find(|e| e.key() == key) {
        // Never shorten an active longer cooldown on duplicate 429s; only update
        // retry_after_seconds when the new cooldown actually extends until_epoch.
        if entry.until_epoch > existing.until_epoch {
            existing.until_epoch = entry.until_epoch;
            existing.retry_after_seconds = entry.retry_after_seconds;
        }
        existing.recorded_at_epoch = existing.recorded_at_epoch.max(entry.recorded_at_epoch);
        if !entry.reason.is_empty() {
            existing.reason = entry.reason;
        }
        existing.clone()
    } else {
        entries.push(entry.clone());
        entry
    };

    entries.sort_by_key(CooldownEntry::key);
    let doc = json!({
        "version": SCHEMA_VERSION,
        "entries": entries.iter().map(CooldownEntry::to_value).collect::<Vec<_>>(),
    });
    common::write_json(cooldowns_path(state_dir), &doc)?;

    let remaining_seconds = (final_entry.until_epoch - now_epoch).max(0);
    Ok(ActiveCooldown {
        entry: final_entry,
        remaining_seconds,
    })
}

/// Classify `error_text` and, if it is a clear rate-limit / quota-exhausted error, record a
/// scoped cooldown in `<state_dir>/model-cooldowns.json`.
/// Returns `None` without writing anything when `error_text` is not a rate-limit error.
pub fn record_rate_limit_in(
    state_dir: &Path,
    backend: &str,
    account: Option<&str>,
    model_id: &str,
    quota_pool: Option<&str>,
    error_text: &str,
    now_epoch: i64,
) -> Option<ActiveCooldown> {
    let signal = classify_rate_limit(error_text, now_epoch)?;
    let key = CooldownKey::build(backend, account, model_id, quota_pool)?;
    let entry = CooldownEntry {
        backend: key.backend,
        account: key.account,
        scope: key.scope,
        target: key.target,
        until_epoch: now_epoch.saturating_add(signal.retry_after_seconds),
        recorded_at_epoch: now_epoch,
        retry_after_seconds: signal.retry_after_seconds,
        reason: signal.reason,
    };
    match upsert_entry_in(state_dir, entry, now_epoch) {
        Ok(active) => Some(active),
        Err(err) => {
            eprintln!(
                "{cli}: warning: failed to persist model cooldown: {err}",
                cli = common::cli_name()
            );
            None
        }
    }
}

/// Record a scoped rate-limit cooldown in the default state directory at the current wall clock.
pub fn record_rate_limit(
    backend: &str,
    account: Option<&str>,
    model_id: &str,
    quota_pool: Option<&str>,
    error_text: &str,
) -> Option<ActiveCooldown> {
    record_rate_limit_in(
        &common::state_dir(),
        backend,
        account,
        model_id,
        quota_pool,
        error_text,
        common::epoch() as i64,
    )
}

fn lookup_quota_pool_in_config(meta: &Value, model_id: &str, cfg: &Value) -> Option<String> {
    let alias = common::s(meta, "modelName").trim();
    if !alias.is_empty() {
        if let Some(pool) = crate::agy_accounts::resolve_model_quota_pool_in_config(alias, cfg) {
            return Some(pool);
        }
    }
    crate::agy_accounts::resolve_model_quota_pool_in_config(model_id, cfg)
}

fn meta_repo_path(meta: &Value) -> Option<&Path> {
    for candidate in [
        common::s(&meta["worktree"], "source"),
        common::s(meta, "top"),
        common::s(meta, "source"),
    ] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return Some(Path::new(trimmed));
        }
    }
    None
}

/// Inspect the failed `attempt` of `run` (terminal `turn_error` events first, then the attempt's
/// isolated `stderr.log` slice) and record a model-level cooldown if a clear rate-limit error
/// occurred. Never inspects `tool_error` events (a user's bash command hitting a 429 is not an
/// LLM provider rate limit).
pub fn record_run_attempt_rate_limit_in(
    state_dir: &Path,
    meta: &Value,
    run: &Path,
    attempt: i64,
    now_epoch: i64,
) -> Option<ActiveCooldown> {
    let model_id = common::s(meta, "model").trim();
    if model_id.is_empty() {
        return None;
    }
    let backend = BackendKind::from_model(model_id).bin();

    // Explicit `quotaPool` lookup ONLY (never guess from model name substrings).
    // Priority: `meta["quotaPool"]` -> `meta["tierConfig"]` snapshot -> `config::load(repo)`
    // where `repo` is resolved via `meta["worktree"]["source"]` -> `meta["top"]` -> `meta["source"]`.
    let quota_pool_owned: Option<String> = {
        let from_meta = common::s(meta, "quotaPool").trim();
        if !from_meta.is_empty() {
            Some(from_meta.to_string())
        } else if meta
            .get("tierConfig")
            .and_then(|tc| tc.get("models"))
            .is_some_and(Value::is_object)
        {
            lookup_quota_pool_in_config(meta, model_id, &meta["tierConfig"])
        } else {
            crate::config::load(meta_repo_path(meta))
                .ok()
                .and_then(|loaded| lookup_quota_pool_in_config(meta, model_id, &loaded.value))
        }
    };

    // Account scoping: `agy` uses its assigned `agyAccount` (falling back to `poolCurrent` for its
    // explicit `quotaPool`, then global active account, then `"default"`); non-`agy` uses `"default"`.
    let account_owned: Option<String> = if backend == crate::agy::BIN {
        let from_meta = common::s(meta, "agyAccount").trim();
        if !from_meta.is_empty() {
            Some(from_meta.to_string())
        } else {
            let disk = common::json(run.join("meta.json"));
            let from_disk = common::s(&disk, "agyAccount").trim();
            if !from_disk.is_empty() {
                Some(from_disk.to_string())
            } else {
                quota_pool_owned
                    .as_deref()
                    .and_then(crate::agy_accounts::classify_quota_pool_name)
                    .and_then(|qp| crate::agy_accounts::load_pool_current_in(state_dir).remove(&qp))
                    .or_else(crate::agy_accounts::active_account_id)
            }
        }
    } else {
        None
    };

    // 1. Check terminal `turn_error` events for this attempt (newest first).
    let events = runs::events(run);
    for ev in events
        .iter()
        .rev()
        .filter(|e| common::n(e, "attempt") == attempt && common::s(e, "e") == "turn_error")
    {
        let detail = common::s(ev, "detail").trim();
        if !detail.is_empty() {
            if let Some(cd) = record_rate_limit_in(
                state_dir,
                backend,
                account_owned.as_deref(),
                model_id,
                quota_pool_owned.as_deref(),
                detail,
                now_epoch,
            ) {
                return Some(cd);
            }
        }
    }

    // 2. Check this attempt's isolated `stderr.log` slice (last 4 KiB preserves multi-line
    //    `HTTP 429\nRetry-After: 90` headers together).
    let stderr = transient::attempt_stderr(run, attempt);
    let stderr_tail = if stderr.len() > 4096 {
        let mut start = stderr.len() - 4096;
        while !stderr.is_char_boundary(start) && start < stderr.len() {
            start += 1;
        }
        &stderr[start..]
    } else {
        stderr.as_str()
    };
    if !stderr_tail.trim().is_empty() {
        return record_rate_limit_in(
            state_dir,
            backend,
            account_owned.as_deref(),
            model_id,
            quota_pool_owned.as_deref(),
            stderr_tail,
            now_epoch,
        );
    }

    None
}

/// Record a rate-limit cooldown for a failed run attempt using the default state directory.
pub fn record_run_attempt_rate_limit(
    meta: &Value,
    run: &Path,
    attempt: i64,
) -> Option<ActiveCooldown> {
    record_run_attempt_rate_limit_in(&common::state_dir(), meta, run, attempt, common::epoch() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rway-cooldown-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classify_recognizes_explicit_rate_limits_and_respects_retry_after() {
        let now = 1_765_000_000;

        // HTTP 429 + Retry-After header
        let sig = classify_rate_limit("HTTP 429 Too Many Requests\nRetry-After: 90", now)
            .expect("429 with Retry-After must trigger");
        assert_eq!(sig.retry_after_seconds, 90);
        assert!(sig.retry_after_explicit);

        // RESOURCE_EXHAUSTED with resets in duration
        let sig = classify_rate_limit(
            r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h6m5s.","status":"RESOURCE_EXHAUSTED","error_code":429}"#,
            now,
        )
        .expect("RESOURCE_EXHAUSTED must trigger");
        assert_eq!(sig.retry_after_seconds, 3965);
        assert!(sig.retry_after_explicit);

        // JSON retry_after + rate_limit
        let sig = classify_rate_limit(
            r#"{"error":{"type":"rate_limit_exceeded","retry_after":45}}"#,
            now,
        )
        .expect("rate_limit_exceeded must trigger");
        assert_eq!(sig.retry_after_seconds, 45);
        assert!(sig.retry_after_explicit);

        // Structured reset_at epoch
        let sig = classify_rate_limit(
            &format!(r#"{{"error":"rate_limit","reset_at":{}}}"#, now + 300),
            now,
        )
        .expect("reset_at must trigger");
        assert_eq!(sig.retry_after_seconds, 300);
        assert!(sig.retry_after_explicit);

        // Default cooldown window (120s) when Retry-After omitted
        let sig = classify_rate_limit("429 Too Many Requests", now)
            .expect("bare 429 must trigger default window");
        assert_eq!(sig.retry_after_seconds, DEFAULT_COOLDOWN_SECS);
        assert!(!sig.retry_after_explicit);

        // Multi-line Retry-After followed by identifier starting with m-/min_/h_ must NOT cross newline
        let sig = classify_rate_limit(
            "HTTP 429 Too Many Requests\nRetry-After: 90\nm-trace-id: abc",
            now,
        )
        .expect("multiline 429 with m-trace-id must trigger");
        assert_eq!(sig.retry_after_seconds, 90);
        assert!(sig.retry_after_explicit);

        let sig = classify_rate_limit(
            "HTTP 429\nRetry-After: 90\nmin_version: 2",
            now,
        )
        .expect("multiline 429 with min_version must trigger");
        assert_eq!(sig.retry_after_seconds, 90);

        let sig = classify_rate_limit(
            "HTTP 429\nRetry-After: 90 m-trace-id: abc",
            now,
        )
        .expect("same-line identifier m-trace-id must not be parsed as minutes");
        assert_eq!(sig.retry_after_seconds, 90);

        // Upper clamp respected
        let sig = classify_rate_limit("HTTP 429\nRetry-After: 9999999", now)
            .expect("huge retry-after must clamp");
        assert_eq!(sig.retry_after_seconds, MAX_COOLDOWN_SECS);
    }

    #[test]
    fn classify_rejects_non_rate_limit_errors_zero_false_positives() {
        let now = 1_765_000_000;
        let non_rate_limit_cases = [
            "",
            "   ",
            "HTTP 500 Internal Server Error",
            "HTTP 500 Internal Server Error (trace_id=ab429ef)",
            "HTTP 500 request_id=f429a1",
            "HTTP 500 Internal Server Error; request count: 429",
            "internal_server_error: something went wrong",
            "HTTP 502 Bad Gateway",
            "HTTP 503 Service Unavailable\nRetry-After: 30",
            "HTTP 504 Gateway Timeout",
            "Connection timed out (ETIMEDOUT)",
            "ECONNRESET after 429ms",
            "timeout 429s",
            "ECONNRESET: connection reset by peer",
            "socket hang up",
            "HTTP 401 Unauthorized: invalid_api_key",
            "HTTP 403 Forbidden",
            "HTTP 404 Not Found: entity not found",
            "HTTP 400 Bad Request: context_length_exceeded",
            "SyntaxError: unexpected token at line 429",
            "at src/main.rs:429:12",
            "at /app/index.js:429:5",
            "error in file_429.rs",
            "availBytes: 42949672960",
            "failed to bind port 4290",
            "please retry after fixing the compilation error",
            "tool_error: exit code 1",
        ];
        for case in non_rate_limit_cases {
            assert_eq!(
                classify_rate_limit(case, now),
                None,
                "must NOT classify non-rate-limit error as cooldown: {case:?}"
            );
        }
    }

    #[test]
    fn persistence_roundtrip_expiry_pruning_and_corruption_safety() {
        let dir = temp_dir("persist");
        let t0 = 1_765_000_000;

        // Missing file -> empty
        assert!(load_active_in(&dir, t0).is_empty());

        // Record codex model cooldown with Retry-After: 90
        let rec = record_rate_limit_in(
            &dir,
            "codex",
            None,
            "codex/gpt-6.3-astra",
            None,
            "HTTP 429 Too Many Requests\nRetry-After: 90",
            t0,
        )
        .expect("should record codex cooldown");
        assert_eq!(rec.entry.backend, "codex");
        assert_eq!(rec.entry.account, "default");
        assert_eq!(rec.entry.scope, CooldownScope::Model);
        assert_eq!(rec.entry.target, "codex/gpt-6.3-astra");
        assert_eq!(rec.entry.until_epoch, t0 + 90);
        assert_eq!(rec.remaining_seconds, 90);

        // Duplicate shorter 429 must NOT shorten until_epoch or overwrite retryAfterSeconds
        let rec_dup = record_rate_limit_in(
            &dir,
            "codex",
            None,
            "codex/gpt-6.3-astra",
            None,
            "HTTP 429 Too Many Requests\nRetry-After: 20",
            t0 + 10,
        )
        .expect("duplicate 429 should preserve longer cooldown");
        assert_eq!(rec_dup.entry.until_epoch, t0 + 90);
        assert_eq!(rec_dup.entry.retry_after_seconds, 90);

        // Active at t0 + 30 (60s left)
        let active = load_active_in(&dir, t0 + 30);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].remaining_seconds, 60);

        // Expired at t0 + 90 -> filtered out on read
        assert!(load_active_in(&dir, t0 + 90).is_empty());

        // Writing a new entry at t0 + 100 prunes the expired codex entry
        let rec2 = record_rate_limit_in(
            &dir,
            "pi",
            None,
            "p/scout-m",
            None,
            "429 rate_limit_exceeded",
            t0 + 100,
        )
        .expect("should record pi cooldown");
        assert_eq!(rec2.entry.retry_after_seconds, DEFAULT_COOLDOWN_SECS);
        let raw_entries = read_entries_raw(&dir);
        assert_eq!(raw_entries.len(), 1);
        assert_eq!(raw_entries[0].backend, "pi");

        // Corrupted file -> treated as empty without panic
        fs::write(cooldowns_path(&dir), "{not valid json").unwrap();
        assert!(load_active_in(&dir, t0 + 100).is_empty());

        // Subsequent write recovers cleanly
        assert!(record_rate_limit_in(
            &dir,
            "pi",
            None,
            "p/scout-m",
            None,
            "HTTP 429 Retry-After: 30",
            t0 + 100,
        )
        .is_some());
        assert_eq!(load_active_in(&dir, t0 + 105).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_matching_never_leaks_across_accounts_backends_models_or_unknown_pools() {
        let dir = temp_dir("scope");
        let now = 1_765_000_000;

        // 1. agy + acct-a + explicit pool "gemini"
        let pool_cd = record_rate_limit_in(
            &dir,
            "agy",
            Some("acct-a"),
            "agy/gemini-4-neon",
            Some("gemini"),
            "429 RESOURCE_EXHAUSTED Retry-After: 180",
            now,
        )
        .unwrap();
        assert_eq!(pool_cd.entry.scope, CooldownScope::Pool);
        assert_eq!(pool_cd.entry.target, "gemini");
        // Same backend, same account, same explicit pool -> matches
        assert!(pool_cd.matches("agy", "acct-a", "agy/gemini-4-hydrogen", Some("gemini")));
        // Different account -> NO match
        assert!(!pool_cd.matches("agy", "acct-b", "agy/gemini-4-neon", Some("gemini")));
        // Different pool -> NO match
        assert!(!pool_cd.matches("agy", "acct-a", "agy/claude-opus", Some("claude_gpt")));
        // Unknown pool (None) -> NO match (never guess pool!)
        assert!(!pool_cd.matches("agy", "acct-a", "agy/gemini-4-neon", None));
        // Different backend with same pool name -> NO match
        assert!(!pool_cd.matches("pi", "acct-a", "pi/gemini-x", Some("gemini")));

        // 2. agy + acct-a + unknown pool (None) -> scoped strictly to model_id
        let unknown_pool_cd = record_rate_limit_in(
            &dir,
            "agy",
            Some("acct-a"),
            "agy/mystery-v1",
            None,
            "HTTP 429 Too Many Requests",
            now,
        )
        .unwrap();
        assert_eq!(unknown_pool_cd.entry.scope, CooldownScope::Model);
        assert_eq!(unknown_pool_cd.entry.target, "agy/mystery-v1");
        assert!(unknown_pool_cd.matches("agy", "acct-a", "agy/mystery-v1", None));
        assert!(!unknown_pool_cd.matches("agy", "acct-a", "agy/mystery-v2", None));
        assert!(!unknown_pool_cd.matches("agy", "acct-b", "agy/mystery-v1", None));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_attempt_hook_records_turn_and_stderr_429_but_ignores_tool_error_and_500() {
        let state = temp_dir("hook-state");
        let run = temp_dir("hook-run");
        let now = 1_765_000_000;

        let meta = json!({
            "model": "codex/gpt-6.3-astra",
            "modelName": "astra",
            "agent": "codex"
        });

        // 1. tool_error containing 429 must NOT cool down the LLM model
        fs::write(
            run.join("events.jsonl"),
            format!(
                "{}\n",
                json!({"e": "tool_error", "attempt": 1, "detail": "curl failed: HTTP 429 Too Many Requests"})
            ),
        )
        .unwrap();
        assert!(record_run_attempt_rate_limit_in(&state, &meta, &run, 1, now).is_none());
        assert!(load_active_in(&state, now).is_empty());

        // 2. stderr with HTTP 500 must NOT cool down
        fs::write(run.join("stderr.log"), "HTTP 500 Internal Server Error\n").unwrap();
        assert!(record_run_attempt_rate_limit_in(&state, &meta, &run, 1, now).is_none());
        assert!(load_active_in(&state, now).is_empty());

        // 3. Multi-line stderr with HTTP 429 + Retry-After: 90 records exact 90s cooldown
        fs::write(
            run.join("stderr.log"),
            "HTTP 429 Too Many Requests\nRetry-After: 90\n",
        )
        .unwrap();
        let cd = record_run_attempt_rate_limit_in(&state, &meta, &run, 1, now)
            .expect("stderr 429 must record cooldown");
        assert_eq!(cd.entry.backend, "codex");
        assert_eq!(cd.entry.account, "default");
        assert_eq!(cd.entry.scope, CooldownScope::Model);
        assert_eq!(cd.entry.target, "codex/gpt-6.3-astra");
        assert_eq!(cd.entry.retry_after_seconds, 90);
        assert_eq!(cd.remaining_seconds, 90);

        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn run_attempt_hook_resolves_repo_quota_pool_from_tier_config_worktree_source_and_top() {
        let state = temp_dir("pool-hook-state");
        let run = temp_dir("pool-hook-run");
        let repo_wt = temp_dir("pool-hook-repo-wt");
        let repo_top = temp_dir("pool-hook-repo-top");
        let now = 1_765_000_000;

        fs::write(
            run.join("stderr.log"),
            "HTTP 429 Too Many Requests\nRetry-After: 75\n",
        )
        .unwrap();

        // 1. From `meta["tierConfig"]["models"]` snapshot (highest priority over config::load)
        let meta_tc = json!({
            "model": "agy/gemini-4-neon",
            "modelName": "neon-med",
            "agyAccount": "acct-b",
            "tierConfig": {
                "models": {
                    "neon-med": {
                        "model": "agy/gemini-4-neon",
                        "quotaPool": "gemini"
                    }
                }
            }
        });
        let cd_tc = record_run_attempt_rate_limit_in(&state, &meta_tc, &run, 1, now)
            .expect("tierConfig quotaPool must record pool cooldown");
        assert_eq!(cd_tc.entry.backend, "agy");
        assert_eq!(cd_tc.entry.account, "acct-b");
        assert_eq!(cd_tc.entry.scope, CooldownScope::Pool);
        assert_eq!(cd_tc.entry.target, "gemini");

        // 2. From repo `.delegate.json` via `meta["worktree"]["source"]`
        common::write_json(
            repo_wt.join(".delegate.json"),
            &json!({
                "models": {
                    "custom-wt": {
                        "model": "p/custom-wt",
                        "quotaPool": "provider-wt"
                    }
                }
            }),
        )
        .unwrap();
        let meta_wt = json!({
            "model": "p/custom-wt",
            "modelName": "custom-wt",
            "worktree": { "source": repo_wt.to_string_lossy() }
        });
        let cd_wt = record_run_attempt_rate_limit_in(&state, &meta_wt, &run, 1, now)
            .expect("worktree.source .delegate.json quotaPool must record pool cooldown");
        assert_eq!(cd_wt.entry.backend, "pi");
        assert_eq!(cd_wt.entry.account, "default");
        assert_eq!(cd_wt.entry.scope, CooldownScope::Pool);
        assert_eq!(cd_wt.entry.target, "provider-wt");

        // 3. From repo `.delegate.json` via `meta["top"]` (read-only / non-worktree mode)
        common::write_json(
            repo_top.join(".delegate.json"),
            &json!({
                "models": {
                    "custom-top": {
                        "model": "p/custom-top",
                        "quotaPool": "provider-top"
                    }
                }
            }),
        )
        .unwrap();
        let meta_top = json!({
            "model": "p/custom-top",
            "modelName": "custom-top",
            "top": repo_top.to_string_lossy()
        });
        let cd_top = record_run_attempt_rate_limit_in(&state, &meta_top, &run, 1, now)
            .expect("meta.top .delegate.json quotaPool must record pool cooldown");
        assert_eq!(cd_top.entry.backend, "pi");
        assert_eq!(cd_top.entry.account, "default");
        assert_eq!(cd_top.entry.scope, CooldownScope::Pool);
        assert_eq!(cd_top.entry.target, "provider-top");

        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&run);
        let _ = fs::remove_dir_all(&repo_wt);
        let _ = fs::remove_dir_all(&repo_top);
    }
}
