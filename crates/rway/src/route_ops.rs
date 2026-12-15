//! Atomic role promotion (`rway route promote`) and rollback (`rway route rollback`) (Astra §二.4).
//!
//! Guarantees:
//! - P7 fail-closed preflight via [`crate::route::resolve`] with `candidate_override = Some(alias)`
//!   against all static role constraints (`require`, `modalities`, `minContextTokens`, `maxCost`,
//!   `maxPrice`, and `autoEscalate == Some(true)` whenever referenced by `review.highRiskModel` or
//!   `review.reworkModel`).
//! - Idempotent when `<alias>` is already the primary candidate (no file writes, existing rollback
//!   snapshot untouched).
//! - Single rollback snapshot (`<config_dir>/route-rollback.json`) written atomically before
//!   updating `config.json` via sibling temp file + `fsync` + `rename` + parent dir `fsync`.
//! - Concurrent-edit protection on rollback: refuses to overwrite `config.json` whenever the
//!   current on-disk `config_digest` differs from the snapshot's recorded `afterDigest`.
//! - In-flight runs remain completely isolated because their resolved decisions are already
//!   persisted in per-run `meta.json`.

use crate::common::{cli_name, epoch, format_epoch, now_ns, Res};
use crate::models::{self, ModelOrRoleRef, RolePrefer};
use crate::route::{
    self, NoEligibleModel, RouteAvailability, RouteDecision, RoutePurpose, RouteRequest,
    RouteTarget,
};
use crate::{config, has, parse_simple, value};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Single-slot rollback snapshot filename stored beside `config.json`.
pub const ROLLBACK_SNAPSHOT_FILE: &str = "route-rollback.json";
const SNAPSHOT_VERSION: u64 = 1;

/// Compute the rollback snapshot path alongside a target `config.json`.
pub fn rollback_snapshot_path(config_path: &Path) -> PathBuf {
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(ROLLBACK_SNAPSHOT_FILE)
}

/// Structured fail-closed error returned by [`plan_promote`], [`apply_promote`],
/// [`plan_rollback`], and [`apply_rollback`].
#[derive(Debug, Clone)]
pub struct RouteOpError {
    pub code: String,
    pub message: String,
    pub details: Value,
}

impl RouteOpError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Value::Null,
        }
    }

    fn with_details(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Value,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details,
        }
    }

    fn from_no_eligible(err: &NoEligibleModel) -> Self {
        Self {
            code: err.code.clone(),
            message: route::format_no_eligible_error(err),
            details: json!({
                "routeError": err.to_value(),
                "evaluations": err.evaluations.iter().map(route::CandidateEvaluation::to_value).collect::<Vec<_>>(),
            }),
        }
    }

    pub fn to_json(&self, config_path: &Path, snapshot_path: &Path) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "error": self.message,
            "configPath": config_path.display().to_string(),
            "snapshotPath": snapshot_path.display().to_string(),
        });
        if let (Some(dst), Some(src)) = (obj.as_object_mut(), self.details.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        obj
    }
}

/// Validated plan for `rway route promote <role> <alias>`.
#[derive(Debug, Clone)]
pub struct PromotePlan {
    pub config_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub role: String,
    pub alias: String,
    pub already_primary: bool,
    pub before_candidates: Vec<String>,
    pub after_candidates: Vec<String>,
    pub before_digest: String,
    pub after_digest: String,
    pub require_auto_escalate: bool,
    pub auto_escalate_refs: Vec<String>,
    pub prefer_cheapest_note: Option<String>,
    pub decision: RouteDecision,
    pub previous_config: Value,
    pub previous_raw: String,
    pub next_config: Value,
}

/// Validated plan for `rway route rollback`.
#[derive(Debug, Clone)]
pub struct RollbackPlan {
    pub config_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub before_digest: String,
    pub after_digest: String,
    pub created_at: Option<String>,
    pub operation: Value,
    pub previous_config: Value,
    pub restore_bytes: Vec<u8>,
}

fn read_config_raw_and_json(path: &Path) -> Result<(String, Value), RouteOpError> {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RouteOpError::new(
                "config_missing",
                format!("配置文件不存在：{}", path.display()),
            ));
        }
        Err(e) => {
            return Err(RouteOpError::new(
                "config_read_error",
                format!("读取配置文件失败 {}：{e}", path.display()),
            ));
        }
    };
    let doc: Value = serde_json::from_str(&raw).map_err(|e| {
        RouteOpError::new(
            "config_invalid_json",
            format!("配置文件 JSON 解析失败 {}：{e}", path.display()),
        )
    })?;
    if !doc.is_object() {
        return Err(RouteOpError::new(
            "config_invalid_json",
            format!("配置文件根节点必须是 JSON 对象：{}", path.display()),
        ));
    }
    Ok((raw, doc))
}

/// Collect any `review.highRiskModel` / `review.reworkModel` references that target `role`.
fn role_auto_escalate_refs(config_doc: &Value, role: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let Some(review_map) = config_doc.get("review").and_then(Value::as_object) else {
        return refs;
    };
    for field in ["highRiskModel", "reworkModel"] {
        if let Some(val) = review_map.get(field) {
            if let Ok(ModelOrRoleRef::Role(target_role)) =
                ModelOrRoleRef::from_value(val, &format!("review.{field}"))
            {
                if target_role == role {
                    refs.push(format!("review.{field}"));
                }
            }
        }
    }
    refs
}

/// Pure planning & fail-closed preflight for `rway route promote <role> <alias>`.
pub fn plan_promote(
    config_path: &Path,
    role: &str,
    alias: &str,
) -> Result<PromotePlan, RouteOpError> {
    let snapshot_path = rollback_snapshot_path(config_path);
    let (previous_raw, previous_config) = read_config_raw_and_json(config_path)?;

    let roles_map = previous_config.get("roles").and_then(Value::as_object);
    let Some(role_val) = roles_map.and_then(|m| m.get(role)) else {
        return Err(RouteOpError::new(
            "role_not_found",
            format!("角色 '{role}' 未在顶层 roles 中定义（配置文件：{}）", config_path.display()),
        ));
    };

    let models_map = previous_config.get("models").and_then(Value::as_object);
    if !models_map.is_some_and(|m| m.contains_key(alias)) {
        let hint = if roles_map.is_some_and(|r| r.contains_key(alias)) {
            "（该名称是 role 而非模型别名，不支持角色嵌套）"
        } else {
            ""
        };
        return Err(RouteOpError::new(
            "model_not_found",
            format!(
                "模型别名 '{alias}' 未在顶层 models 中注册{hint}（配置文件：{}）",
                config_path.display()
            ),
        ));
    }

    // Parse RoleSpec to inspect current candidates & prefer policy cleanly.
    let role_spec = models::RoleSpec::from_value(role, role_val).map_err(|e| {
        RouteOpError::new(
            "invalid_role_spec",
            format!("角色 roles.{role} 定义非法：{e}"),
        )
    })?;

    // Check whether this role is referenced by high-risk or rework escalation review policies.
    let auto_escalate_refs = role_auto_escalate_refs(&previous_config, role);
    let require_auto_escalate = !auto_escalate_refs.is_empty();
    let purpose = if auto_escalate_refs.iter().any(|r| r == "review.highRiskModel") {
        RoutePurpose::HighRiskReview
    } else if auto_escalate_refs.iter().any(|r| r == "review.reworkModel") {
        RoutePurpose::ReworkEscalation
    } else {
        RoutePurpose::Launch
    };

    // P7 fail-closed eligibility preflight via unified `route::resolve()` with `candidate_override`.
    let mut req = RouteRequest::new(
        purpose,
        RouteTarget::ModelOrRole(ModelOrRoleRef::Role(role.to_string())),
    );
    req.require_auto_escalate = require_auto_escalate;
    req.candidate_override = Some(alias.to_string());

    let decision = route::resolve(&req, &previous_config, &RouteAvailability::default())
        .map_err(|err| RouteOpError::from_no_eligible(&err))?;

    let before_candidates = role_spec.candidates.clone();
    let mut after_candidates = Vec::with_capacity(before_candidates.len() + 1);
    after_candidates.push(alias.to_string());
    for existing in &before_candidates {
        if existing != alias {
            after_candidates.push(existing.clone());
        }
    }
    let already_primary = after_candidates == before_candidates;

    let mut next_config = previous_config.clone();
    if !already_primary {
        if let Some(role_obj) = next_config
            .get_mut("roles")
            .and_then(Value::as_object_mut)
            .and_then(|m| m.get_mut(role))
            .and_then(Value::as_object_mut)
        {
            role_obj.insert("candidates".to_string(), json!(after_candidates));
        } else {
            return Err(RouteOpError::new(
                "invalid_role_spec",
                format!("角色 roles.{role} 必须是 JSON 对象"),
            ));
        }
    }

    // Full config schema & cross-reference validation before any write.
    config::validate(&next_config, config_path, false).map_err(|e| {
        RouteOpError::new(
            "invalid_config",
            format!("变更后配置校验失败（已拒绝写入）：{e}"),
        )
    })?;
    config::validate_role_references(&next_config).map_err(|e| {
        RouteOpError::new(
            "invalid_config",
            format!("变更后角色引用校验失败（已拒绝写入）：{e}"),
        )
    })?;

    let before_digest = route::config_digest(&previous_config);
    let after_digest = route::config_digest(&next_config);
    let prefer_cheapest_note = (role_spec.prefer == RolePrefer::Cheapest).then(|| {
        format!(
            "提示：角色 '{role}' 使用 prefer=cheapest，运行时仍按参考最低价择优（candidates 首位仅作同价平手优先）。"
        )
    });

    Ok(PromotePlan {
        config_path: config_path.to_path_buf(),
        snapshot_path,
        role: role.to_string(),
        alias: alias.to_string(),
        already_primary,
        before_candidates,
        after_candidates,
        before_digest,
        after_digest,
        require_auto_escalate,
        auto_escalate_refs,
        prefer_cheapest_note,
        decision,
        previous_config,
        previous_raw,
        next_config,
    })
}

fn write_file_fsync(path: &Path, bytes: &[u8]) -> Result<(), RouteOpError> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            RouteOpError::new(
                "io_error",
                format!("创建临时文件失败 {}：{e}", path.display()),
            )
        })?;
    f.write_all(bytes).map_err(|e| {
        RouteOpError::new(
            "io_error",
            format!("写入临时文件失败 {}：{e}", path.display()),
        )
    })?;
    f.sync_all().map_err(|e| {
        RouteOpError::new(
            "io_error",
            format!("fsync 临时文件失败 {}：{e}", path.display()),
        )
    })?;
    Ok(())
}

fn sync_parent_dir(path: &Path) {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// Atomically write `bytes` to `target_path` via sibling temp file + `fsync` + `rename` + parent dir `fsync`.
fn atomic_write_file(
    target_path: &Path,
    bytes: &[u8],
    preserve_perms: Option<&Permissions>,
) -> Result<(), RouteOpError> {
    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.route-op-{}-{}.tmp",
        std::process::id(),
        now_ns()
    ));

    if let Err(err) = write_file_fsync(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if let Some(perms) = preserve_perms {
        let _ = fs::set_permissions(&tmp_path, perms.clone());
    }
    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RouteOpError::new(
            "io_error",
            format!(
                "原子重命名失败 {} -> {}：{err}",
                tmp_path.display(),
                target_path.display()
            ),
        ));
    }
    sync_parent_dir(target_path);
    Ok(())
}

/// Persist the single rollback snapshot and atomically write the promoted `config.json`.
/// Idempotent no-op when `plan.already_primary == true`.
pub fn apply_promote(plan: &PromotePlan) -> Result<(), RouteOpError> {
    if plan.already_primary {
        return Ok(());
    }

    let original_perms = fs::metadata(&plan.config_path).ok().map(|m| m.permissions());
    let created_at = format_epoch(epoch() as i64, false, "%Y-%m-%dT%H:%M:%SZ");

    let snapshot = json!({
        "version": SNAPSHOT_VERSION,
        "active": true,
        "createdAt": created_at,
        "configPath": plan.config_path.display().to_string(),
        "operation": {
            "kind": "promote",
            "role": plan.role,
            "alias": plan.alias,
            "beforeCandidates": plan.before_candidates,
            "afterCandidates": plan.after_candidates,
        },
        "beforeDigest": plan.before_digest,
        "afterDigest": plan.after_digest,
        "previousRaw": plan.previous_raw,
        "previousConfig": plan.previous_config,
    });
    let mut snapshot_payload = serde_json::to_string_pretty(&snapshot).map_err(|e| {
        RouteOpError::new(
            "serialize_error",
            format!("序列化回滚快照失败：{e}"),
        )
    })?;
    snapshot_payload.push('\n');

    // 1. Atomically write rollback snapshot first so config.json is never mutated without a valid snapshot.
    atomic_write_file(
        &plan.snapshot_path,
        snapshot_payload.as_bytes(),
        original_perms.as_ref(),
    )?;

    // 2. Atomically write promoted config.json.
    let mut config_payload = serde_json::to_string_pretty(&plan.next_config).map_err(|e| {
        RouteOpError::new(
            "serialize_error",
            format!("序列化新配置失败：{e}"),
        )
    })?;
    config_payload.push('\n');

    atomic_write_file(
        &plan.config_path,
        config_payload.as_bytes(),
        original_perms.as_ref(),
    )?;

    Ok(())
}

/// Load & validate the single rollback snapshot and verify `config_digest` against current disk config.
pub fn plan_rollback(config_path: &Path) -> Result<RollbackPlan, RouteOpError> {
    let snapshot_path = rollback_snapshot_path(config_path);
    let raw_snapshot = match fs::read_to_string(&snapshot_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RouteOpError::new(
                "snapshot_missing",
                format!(
                    "未找到回滚快照：{}（尚未执行过 route promote 或快照已消费）",
                    snapshot_path.display()
                ),
            ));
        }
        Err(e) => {
            return Err(RouteOpError::new(
                "snapshot_corrupt",
                format!("读取回滚快照失败 {}：{e}", snapshot_path.display()),
            ));
        }
    };

    let snap: Value = serde_json::from_str(&raw_snapshot).map_err(|e| {
        RouteOpError::new(
            "snapshot_corrupt",
            format!("回滚快照 JSON 损坏 {}：{e}", snapshot_path.display()),
        )
    })?;
    let Some(snap_obj) = snap.as_object() else {
        return Err(RouteOpError::new(
            "snapshot_corrupt",
            format!("回滚快照根节点必须是 JSON 对象：{}", snapshot_path.display()),
        ));
    };

    if snap_obj.get("version").and_then(Value::as_u64) != Some(SNAPSHOT_VERSION) {
        return Err(RouteOpError::new(
            "snapshot_corrupt",
            format!(
                "回滚快照版本不受支持（预期 version={SNAPSHOT_VERSION}）：{}",
                snapshot_path.display()
            ),
        ));
    }

    if snap_obj.get("active").and_then(Value::as_bool) == Some(false) {
        return Err(RouteOpError::new(
            "snapshot_consumed",
            format!(
                "回滚快照已消费，不能重复回滚：{}",
                snapshot_path.display()
            ),
        ));
    }

    let before_digest = snap_obj
        .get("beforeDigest")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("sha256:") && s.len() > 7)
        .ok_or_else(|| {
            RouteOpError::new(
                "snapshot_corrupt",
                format!("回滚快照缺少合法的 beforeDigest：{}", snapshot_path.display()),
            )
        })?
        .to_string();

    let after_digest = snap_obj
        .get("afterDigest")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("sha256:") && s.len() > 7)
        .ok_or_else(|| {
            RouteOpError::new(
                "snapshot_corrupt",
                format!("回滚快照缺少合法的 afterDigest：{}", snapshot_path.display()),
            )
        })?
        .to_string();

    let previous_config = snap_obj
        .get("previousConfig")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| {
            RouteOpError::new(
                "snapshot_corrupt",
                format!("回滚快照缺少合法的 previousConfig：{}", snapshot_path.display()),
            )
        })?;

    // Verify internal integrity of snapshot before inspecting or modifying disk config.
    let prev_computed_digest = route::config_digest(&previous_config);
    if prev_computed_digest != before_digest {
        return Err(RouteOpError::with_details(
            "snapshot_corrupt",
            format!(
                "回滚快照内部校验失败：previousConfig 摘要 ({prev_computed_digest}) 与 beforeDigest ({before_digest}) 不一致"
            ),
            json!({
                "beforeDigest": before_digest,
                "computedPreviousDigest": prev_computed_digest,
            }),
        ));
    }

    // Read current disk config and enforce strict concurrent-edit protection via `config_digest`.
    let (_current_raw, current_config) = read_config_raw_and_json(config_path)?;
    let current_digest = route::config_digest(&current_config);
    if current_digest != after_digest {
        return Err(RouteOpError::with_details(
            "config_digest_mismatch",
            format!(
                "检测到配置文件在 promote 后已被外部修改（configDigest 漂移：期望 {after_digest}，当前 {current_digest}），已拒绝覆盖以防丢失并发编辑；请先备份当前 {} 并人工合并。",
                config_path.display()
            ),
            json!({
                "expectedDigest": after_digest,
                "currentDigest": current_digest,
                "beforeDigest": before_digest,
            }),
        ));
    }

    // Validate `previousConfig` schema & role references before restoring.
    config::validate(&previous_config, config_path, false).map_err(|e| {
        RouteOpError::new(
            "invalid_previous_config",
            format!("回滚快照中的 previousConfig 校验失败（已拒绝恢复）：{e}"),
        )
    })?;
    config::validate_role_references(&previous_config).map_err(|e| {
        RouteOpError::new(
            "invalid_previous_config",
            format!("回滚快照中的 previousConfig 角色引用校验失败（已拒绝恢复）：{e}"),
        )
    })?;

    // Prefer exact original formatting when `previousRaw` matches `before_digest`.
    let restore_bytes = if let Some(raw_str) = snap_obj.get("previousRaw").and_then(Value::as_str) {
        if serde_json::from_str::<Value>(raw_str)
            .ok()
            .is_some_and(|v| route::config_digest(&v) == before_digest)
        {
            raw_str.as_bytes().to_vec()
        } else {
            let mut pretty = serde_json::to_string_pretty(&previous_config).map_err(|e| {
                RouteOpError::new("serialize_error", format!("序列化回滚配置失败：{e}"))
            })?;
            pretty.push('\n');
            pretty.into_bytes()
        }
    } else {
        let mut pretty = serde_json::to_string_pretty(&previous_config).map_err(|e| {
            RouteOpError::new("serialize_error", format!("序列化回滚配置失败：{e}"))
        })?;
        pretty.push('\n');
        pretty.into_bytes()
    };

    let created_at = snap_obj
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::to_string);
    let operation = snap_obj.get("operation").cloned().unwrap_or(Value::Null);

    Ok(RollbackPlan {
        config_path: config_path.to_path_buf(),
        snapshot_path,
        before_digest,
        after_digest,
        created_at,
        operation,
        previous_config,
        restore_bytes,
    })
}

/// Atomically restore `config.json` from `plan` and remove the consumed rollback snapshot.
pub fn apply_rollback(plan: &RollbackPlan) -> Result<(), RouteOpError> {
    let original_perms = fs::metadata(&plan.config_path).ok().map(|m| m.permissions());
    atomic_write_file(
        &plan.config_path,
        &plan.restore_bytes,
        original_perms.as_ref(),
    )?;

    match fs::remove_file(&plan.snapshot_path) {
        Ok(()) => sync_parent_dir(&plan.snapshot_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(RouteOpError::new(
                "io_error",
                format!(
                    "配置已恢复，但清理回滚快照失败 {}：{e}",
                    plan.snapshot_path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn emit_op_error(err: &RouteOpError, config_path: &Path, json_out: bool) -> Res<i32> {
    if json_out {
        let payload = err.to_json(config_path, &rollback_snapshot_path(config_path));
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
        Ok(1)
    } else {
        Err(err.message.clone())
    }
}

/// CLI entrypoint for `rway route promote <role> <alias> [--config <path>] [--dry-run] [--json]`.
pub fn cmd_promote(args: &[String]) -> Res<i32> {
    let cli = cli_name();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        crate::help::print(Some("route"));
        return Ok(0);
    }

    let (pos, flags, opts) = parse_simple(
        "route promote",
        args,
        &["--dry-run", "--json"],
        &["--config"],
    )?;
    if pos.len() != 2 {
        return Err(format!(
            "usage: {cli} route promote <role> <alias> [--config <path>] [--dry-run] [--json]"
        ));
    }
    let role = &pos[0];
    let alias = &pos[1];
    models::validate_role_name(role)?;
    models::validate_model(alias)?;

    let dry_run = has(&flags, "--dry-run");
    let json_out = has(&flags, "--json") || crate::output::json_enabled();
    let config_path = value(&opts, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(config::user_path);

    let plan = match plan_promote(&config_path, role, alias) {
        Ok(p) => p,
        Err(err) => return emit_op_error(&err, &config_path, json_out),
    };

    if !dry_run && !plan.already_primary {
        if let Err(err) = apply_promote(&plan) {
            return emit_op_error(&err, &config_path, json_out);
        }
    }

    let changed = !dry_run && !plan.already_primary;
    let snapshot_written = changed;

    if json_out {
        let payload = json!({
            "ok": true,
            "mode": if dry_run { "dry-run" } else { "apply" },
            "configPath": plan.config_path.display().to_string(),
            "snapshotPath": plan.snapshot_path.display().to_string(),
            "snapshotWritten": snapshot_written,
            "role": plan.role,
            "alias": plan.alias,
            "alreadyPrimary": plan.already_primary,
            "changed": changed,
            "beforeCandidates": plan.before_candidates,
            "afterCandidates": plan.after_candidates,
            "beforeDigest": plan.before_digest,
            "afterDigest": plan.after_digest,
            "requireAutoEscalate": plan.require_auto_escalate,
            "autoEscalateRefs": plan.auto_escalate_refs,
            "note": plan.prefer_cheapest_note,
            "decision": plan.decision.to_value(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
        return Ok(0);
    }

    if plan.already_primary {
        println!(
            "[{cli} route promote] 角色 '{}' 的当前首选已是 '{}'（无变更）",
            plan.role, plan.alias
        );
        println!("  配置文件：  {}", plan.config_path.display());
        println!("  候选顺序：  {}", plan.before_candidates.join(" -> "));
        println!("  配置摘要：  {}", plan.before_digest);
        if let Some(note) = &plan.prefer_cheapest_note {
            println!("  {note}");
        }
        return Ok(0);
    }

    if dry_run {
        println!(
            "[{cli} route promote] 预览模式（--dry-run，未修改文件）：角色 '{}' 首选 -> '{}'",
            plan.role, plan.alias
        );
    } else {
        println!(
            "[{cli} route promote] 已原子切流：角色 '{}' 首选 -> '{}'",
            plan.role, plan.alias
        );
    }
    println!("  配置文件：  {}", plan.config_path.display());
    println!(
        "  目标模型：  {} → {} [{}]",
        plan.decision.alias, plan.decision.model_id, plan.decision.backend
    );
    println!(
        "  候选变更：  [{}] -> [{}]",
        plan.before_candidates.join(", "),
        plan.after_candidates.join(", ")
    );
    println!("  变更前摘要：{}", plan.before_digest);
    println!("  变更后摘要：{}", plan.after_digest);
    if !plan.auto_escalate_refs.is_empty() {
        println!(
            "  升档校验：  已通过 autoEscalate=true（引用：{}）",
            plan.auto_escalate_refs.join(", ")
        );
    }
    if snapshot_written {
        println!("  回滚快照：  {}", plan.snapshot_path.display());
        println!("  隔离说明：  新启动任务立即按新配置决策；在途运行中任务保持各自已落盘决策不受影响。");
        println!("  回滚命令：  {cli} route rollback");
    } else {
        println!("  下一步：    确认无误后去掉 --dry-run 执行原子切流。");
    }
    if let Some(note) = &plan.prefer_cheapest_note {
        println!("  {note}");
    }
    Ok(0)
}

/// CLI entrypoint for `rway route rollback [--config <path>] [--dry-run] [--json]`.
pub fn cmd_rollback(args: &[String]) -> Res<i32> {
    let cli = cli_name();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        crate::help::print(Some("route"));
        return Ok(0);
    }

    let (pos, flags, opts) = parse_simple(
        "route rollback",
        args,
        &["--dry-run", "--json"],
        &["--config"],
    )?;
    if !pos.is_empty() {
        return Err(format!(
            "usage: {cli} route rollback [--config <path>] [--dry-run] [--json]"
        ));
    }

    let dry_run = has(&flags, "--dry-run");
    let json_out = has(&flags, "--json") || crate::output::json_enabled();
    let config_path = value(&opts, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(config::user_path);

    let plan = match plan_rollback(&config_path) {
        Ok(p) => p,
        Err(err) => return emit_op_error(&err, &config_path, json_out),
    };

    if !dry_run {
        if let Err(err) = apply_rollback(&plan) {
            return emit_op_error(&err, &config_path, json_out);
        }
    }

    let restored = !dry_run;
    if json_out {
        let payload = json!({
            "ok": true,
            "mode": if dry_run { "dry-run" } else { "apply" },
            "restored": restored,
            "snapshotConsumed": restored,
            "configPath": plan.config_path.display().to_string(),
            "snapshotPath": plan.snapshot_path.display().to_string(),
            "beforeDigest": plan.before_digest,
            "afterDigest": plan.after_digest,
            "restoredDigest": plan.before_digest,
            "snapshotCreatedAt": plan.created_at,
            "operation": plan.operation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
        return Ok(0);
    }

    if dry_run {
        println!(
            "[{cli} route rollback] 预览模式（--dry-run，未修改文件）：可安全回滚 {}",
            plan.config_path.display()
        );
    } else {
        println!(
            "[{cli} route rollback] 已原子回滚配置：{}",
            plan.config_path.display()
        );
    }
    if let Some(op) = plan.operation.as_object() {
        if let (Some(role), Some(alias)) = (
            op.get("role").and_then(Value::as_str),
            op.get("alias").and_then(Value::as_str),
        ) {
            println!("  撤销操作：  promote {role} -> {alias}");
        }
    }
    println!("  回滚前摘要：{}", plan.after_digest);
    println!("  恢复后摘要：{}", plan.before_digest);
    if restored {
        println!("  回滚快照：  已消费并清理（{}）", plan.snapshot_path.display());
        println!("  隔离说明：  新启动任务立即恢复旧配置；在途运行中任务不受影响。");
    } else {
        println!("  下一步：    确认无误后去掉 --dry-run 执行原子回滚。");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rway-route-ops-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_config() -> Value {
        json!({
            "thinking": "medium",
            "models": {
                "m-primary": {
                    "model": "p/primary",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": { "input": 3.0, "output": 12.0 },
                    "autoEscalate": true
                },
                "m-next": {
                    "model": "p/next",
                    "cost": "main",
                    "capabilities": ["code", "deep", "design"],
                    "modalities": ["text", "image"],
                    "contextTokens": 256000,
                    "price": { "input": 2.5, "output": 10.0 },
                    "autoEscalate": true
                },
                "m-brand-new": {
                    "model": "p/brand-new",
                    "cost": "low",
                    "capabilities": ["code", "deep", "design"],
                    "modalities": ["text", "image"],
                    "contextTokens": 256000,
                    "price": { "input": 1.5, "output": 6.0 },
                    "autoEscalate": true
                },
                "m-no-deep": {
                    "model": "p/no-deep",
                    "cost": "low",
                    "capabilities": ["code"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": { "input": 1.0, "output": 4.0 },
                    "autoEscalate": true
                },
                "m-expensive": {
                    "model": "p/expensive",
                    "cost": "high",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": { "input": 20.0, "output": 80.0 },
                    "autoEscalate": true
                },
                "m-no-escalate": {
                    "model": "p/no-escalate",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": { "input": 2.0, "output": 8.0 },
                    "autoEscalate": false
                }
            },
            "roles": {
                "deep-work": {
                    "candidates": ["m-primary", "m-next"],
                    "require": ["deep"],
                    "modalities": ["image"],
                    "minContextTokens": 128000,
                    "maxCost": "main",
                    "prefer": "ordered"
                },
                "high-risk-audit": {
                    "candidates": ["m-primary"],
                    "require": ["deep"],
                    "maxCost": "main",
                    "prefer": "ordered"
                }
            },
            "tiers": {
                "scout": "m-primary",
                "review": "m-primary",
                "write": "m-primary"
            },
            "classModels": {
                "hard": { "role": "deep-work" }
            },
            "review": {
                "enabled": true,
                "highRiskModel": { "role": "high-risk-audit" }
            }
        })
    }

    fn write_cfg(dir: &Path, doc: &Value) -> PathBuf {
        let p = dir.join("config.json");
        let raw = format!("{}\n", serde_json::to_string_pretty(doc).unwrap());
        fs::write(&p, raw).unwrap();
        p
    }

    #[test]
    fn promote_existing_and_new_candidate_then_rollback_restores_exact_state() {
        let dir = temp_dir("promote-rollback");
        let cfg_path = write_cfg(&dir, &sample_config());
        let raw_before = fs::read_to_string(&cfg_path).unwrap();

        // 1. Dry-run is strictly read-only and creates no snapshot.
        let plan_dry = plan_promote(&cfg_path, "deep-work", "m-next").unwrap();
        assert!(!plan_dry.already_primary);
        assert_eq!(plan_dry.before_candidates, vec!["m-primary", "m-next"]);
        assert_eq!(plan_dry.after_candidates, vec!["m-next", "m-primary"]);
        assert_eq!(
            cmd_promote(&[
                "deep-work".into(),
                "m-next".into(),
                "--config".into(),
                cfg_path.display().to_string(),
                "--dry-run".into(),
            ])
            .unwrap(),
            0
        );
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), raw_before);
        assert!(!rollback_snapshot_path(&cfg_path).exists());

        // 2. Apply promote for an existing candidate (`m-next` moves to index 0, deduped).
        apply_promote(&plan_dry).unwrap();
        let after1: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(after1["roles"]["deep-work"]["candidates"], json!(["m-next", "m-primary"]));
        assert!(rollback_snapshot_path(&cfg_path).exists());
        let snap1_bytes = fs::read_to_string(rollback_snapshot_path(&cfg_path)).unwrap();

        // 3. Re-promoting `m-next` is idempotent and MUST NOT overwrite the existing snapshot.
        let plan_idem = plan_promote(&cfg_path, "deep-work", "m-next").unwrap();
        assert!(plan_idem.already_primary);
        apply_promote(&plan_idem).unwrap();
        assert_eq!(
            fs::read_to_string(rollback_snapshot_path(&cfg_path)).unwrap(),
            snap1_bytes,
            "idempotent promote must not overwrite existing rollback snapshot"
        );

        // 4. Rollback restores exact original config and cleans up snapshot.
        let rb_plan = plan_rollback(&cfg_path).unwrap();
        apply_rollback(&rb_plan).unwrap();
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), raw_before);
        assert!(!rollback_snapshot_path(&cfg_path).exists());

        // 5. Second rollback fails closed because snapshot was consumed/cleaned.
        let rb2 = plan_rollback(&cfg_path).unwrap_err();
        assert_eq!(rb2.code, "snapshot_missing");

        // 6. Promoting a brand-new candidate not previously in `candidates` inserts at index 0.
        let plan_new = plan_promote(&cfg_path, "deep-work", "m-brand-new").unwrap();
        assert_eq!(
            plan_new.after_candidates,
            vec!["m-brand-new", "m-primary", "m-next"]
        );
        apply_promote(&plan_new).unwrap();
        let after_new: Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(
            after_new["roles"]["deep-work"]["candidates"],
            json!(["m-brand-new", "m-primary", "m-next"])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_fail_closed_on_ineligible_candidates_and_leaves_config_untouched() {
        let dir = temp_dir("fail-closed");
        let cfg_path = write_cfg(&dir, &sample_config());
        let raw_before = fs::read_to_string(&cfg_path).unwrap();

        // Missing capability (`deep`)
        let err_cap = plan_promote(&cfg_path, "deep-work", "m-no-deep").unwrap_err();
        assert_eq!(err_cap.code, "no_eligible_candidate");
        assert!(err_cap.message.contains("missing_capability"));

        // Exceeds role maxCost (`high` > `main`)
        let err_cost = plan_promote(&cfg_path, "deep-work", "m-expensive").unwrap_err();
        assert_eq!(err_cost.code, "no_eligible_candidate");
        assert!(err_cost.message.contains("exceeds_max_cost"));

        // High-risk role requires `autoEscalate == Some(true)`
        let err_esc = plan_promote(&cfg_path, "high-risk-audit", "m-no-escalate").unwrap_err();
        assert_eq!(err_esc.code, "auto_escalate_denied");
        assert!(err_esc.message.contains("auto_escalate_not_allowed"));

        // Unknown role & unknown model alias
        assert_eq!(
            plan_promote(&cfg_path, "nonexistent-role", "m-next")
                .unwrap_err()
                .code,
            "role_not_found"
        );
        assert_eq!(
            plan_promote(&cfg_path, "deep-work", "nonexistent-model")
                .unwrap_err()
                .code,
            "model_not_found"
        );

        // Config bytes unchanged and no rollback snapshot created.
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), raw_before);
        assert!(!rollback_snapshot_path(&cfg_path).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_refuses_overwrite_on_concurrent_config_edit() {
        let dir = temp_dir("concurrent-edit");
        let cfg_path = write_cfg(&dir, &sample_config());

        let plan = plan_promote(&cfg_path, "deep-work", "m-next").unwrap();
        apply_promote(&plan).unwrap();

        // Simulate external concurrent edit to `config.json`.
        let mut edited: Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        edited["thinking"] = json!("high");
        let edited_raw = format!("{}\n", serde_json::to_string_pretty(&edited).unwrap());
        fs::write(&cfg_path, &edited_raw).unwrap();

        let err = plan_rollback(&cfg_path).unwrap_err();
        assert_eq!(err.code, "config_digest_mismatch");
        assert!(err.message.contains("configDigest 漂移"));

        // Edited config and rollback snapshot must remain completely intact.
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), edited_raw);
        assert!(rollback_snapshot_path(&cfg_path).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_rejects_corrupt_snapshot() {
        let dir = temp_dir("corrupt-snap");
        let cfg_path = write_cfg(&dir, &sample_config());
        let snap_path = rollback_snapshot_path(&cfg_path);
        fs::write(&snap_path, "{not valid json").unwrap();

        let err = plan_rollback(&cfg_path).unwrap_err();
        assert_eq!(err.code, "snapshot_corrupt");

        let _ = fs::remove_dir_all(&dir);
    }
}
