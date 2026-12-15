//! Configuration migration helper (`rway config migrate-models`).
//!
//! Translates legacy implicit model semantics (keyword-inferred `agy` quota pools,
//! implicit `autoEscalate` eligibility / `is_carbon_model` guard, and implicit
//! `review.highRiskModel` fallback) into explicit M1 schema fields.
//!
//! Legacy model-name keyword tables live EXCLUSIVELY in this migrator module.

use crate::common::*;
use crate::{agy, config, has, parse_simple, value};
use serde_json::{json, Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationChange {
    pub path: String,
    pub value: Value,
    pub reason: String,
}

impl MigrationChange {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "value": self.value,
            "reason": self.reason,
        })
    }
}

#[derive(Debug, Clone)]
pub struct MigrationPlan {
    pub migrated: Value,
    pub changes: Vec<MigrationChange>,
    pub warnings: Vec<String>,
}

impl MigrationPlan {
    pub fn is_ready(&self) -> bool {
        self.changes.is_empty()
    }
}

/// Legacy keyword mapping table — intentionally isolated to this migrator module.
fn infer_legacy_quota_pool(alias: &str, model_id: &str) -> Option<&'static str> {
    let m = model_id.trim().to_ascii_lowercase();
    let a = alias.trim().to_ascii_lowercase();
    if m.is_empty() && a.is_empty() {
        return None;
    }
    let id = m.rsplit('/').next().unwrap_or(&m);
    if ["claude", "gpt", "sonnet", "opus", "haiku", "codex"]
        .iter()
        .any(|k| id.contains(k) || m.contains(k) || a.contains(k))
    {
        return Some("claude");
    }
    if m.contains("gemini")
        || ["gemini", "neon", "carbon", "hydrogen", "flash", "pro"]
            .iter()
            .any(|k| id.contains(k) || a.contains(k))
    {
        return Some("gemini");
    }
    None
}

/// Legacy restricted / high-cost model check (replaces implicit `is_carbon_model` & cost rank).
fn is_legacy_restricted_for_auto_escalate(alias: &str, model_id: &str, cost: Option<&str>) -> bool {
    if cost == Some("high") {
        return true;
    }
    let a = alias.to_ascii_lowercase();
    let m = model_id.to_ascii_lowercase();
    ["carbon", "opus", "astra"]
        .iter()
        .any(|k| a.contains(k) || m.contains(k))
}

/// Analyze a parsed user `config.json` document and produce an idempotent migration plan.
/// Preserves all existing keys/fields and validates the migrated document with `config::validate`.
pub fn plan_migration(doc: &Value, target_path: &Path) -> Res<MigrationPlan> {
    let Some(root_map) = doc.as_object() else {
        return Err(format!("{}: config root must be a JSON object", target_path.display()));
    };

    let mut migrated = Value::Object(root_map.clone());
    let mut changes: Vec<MigrationChange> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1. Migrate `models.<alias>` entries (`quotaPool` for `agy/` models, and `autoEscalate`).
    if let Some(models_val) = migrated.get_mut("models") {
        if let Some(models_map) = models_val.as_object_mut() {
            let aliases: Vec<String> = models_map.keys().cloned().collect();
            for alias in aliases {
                let Some(entry) = models_map.get_mut(&alias) else {
                    continue;
                };
                let (model_id, was_string) = match entry {
                    Value::String(s) => (s.clone(), true),
                    Value::Object(obj) => {
                        let Some(id) = obj.get("model").and_then(Value::as_str) else {
                            continue;
                        };
                        (id.to_string(), false)
                    }
                    _ => continue,
                };

                let existing_pool = entry
                    .as_object()
                    .and_then(|o| o.get("quotaPool"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let existing_auto_escalate = entry
                    .as_object()
                    .and_then(|o| o.get("autoEscalate"))
                    .and_then(Value::as_bool);
                let existing_cost = entry
                    .as_object()
                    .and_then(|o| o.get("cost"))
                    .and_then(Value::as_str);

                let mut add_pool: Option<&'static str> = None;
                if agy::is_agy(&model_id) && existing_pool.is_none() {
                    if let Some(inferred) = infer_legacy_quota_pool(&alias, &model_id) {
                        add_pool = Some(inferred);
                    } else {
                        warnings.push(format!(
                            "models.{alias} ({model_id}): 无法按旧型号词根推断 quotaPool，请手工配置 `quotaPool` 后启用 autoSwitch"
                        ));
                    }
                }

                let mut add_auto_escalate: Option<(bool, &'static str)> = None;
                if existing_auto_escalate.is_none() {
                    if is_legacy_restricted_for_auto_escalate(&alias, &model_id, existing_cost) {
                        add_auto_escalate = Some((false, "贵价/受限模型显式禁止自动升档"));
                    } else {
                        add_auto_escalate = Some((true, "非高价主力模型显式允许自动升档"));
                    }
                }

                if add_pool.is_some() || add_auto_escalate.is_some() {
                    if was_string {
                        let mut obj = Map::new();
                        obj.insert("model".into(), json!(model_id));
                        *entry = Value::Object(obj);
                    }
                    if let Some(obj) = entry.as_object_mut() {
                        if let Some(pool) = add_pool {
                            obj.insert("quotaPool".into(), json!(pool));
                            changes.push(MigrationChange {
                                path: format!("models.{alias}.quotaPool"),
                                value: json!(pool),
                                reason: format!("按旧型号规则为 agy 模型补齐显式配额池 ({pool})"),
                            });
                        }
                        if let Some((allow, reason)) = add_auto_escalate {
                            obj.insert("autoEscalate".into(), json!(allow));
                            changes.push(MigrationChange {
                                path: format!("models.{alias}.autoEscalate"),
                                value: json!(allow),
                                reason: reason.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Migrate implicit `review.highRiskModel` when review is enabled and legacy default `neon` exists.
    let has_legacy_neon = migrated
        .get("models")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("neon"));
    if has_legacy_neon {
        match migrated.get("review") {
            Some(Value::Bool(true)) => {
                migrated["review"] = json!({
                    "enabled": true,
                    "highRiskModel": "neon",
                });
                changes.push(MigrationChange {
                    path: "review.highRiskModel".into(),
                    value: json!("neon"),
                    reason: "显式写出旧高危默认升审目标（neon）".into(),
                });
            }
            Some(Value::Object(rev)) => {
                let enabled = rev.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if enabled && rev.get("highRiskModel").is_none() {
                    if let Some(rev_mut) = migrated.get_mut("review").and_then(Value::as_object_mut)
                    {
                        rev_mut.insert("highRiskModel".into(), json!("neon"));
                        changes.push(MigrationChange {
                            path: "review.highRiskModel".into(),
                            value: json!("neon"),
                            reason: "显式写出旧高危默认升审目标（neon）".into(),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // Validate the resulting config before returning to guarantee we never emit invalid JSON.
    config::validate(&migrated, target_path, false)?;

    Ok(MigrationPlan {
        migrated,
        changes,
        warnings,
    })
}

fn build_backup_path(target: &Path) -> PathBuf {
    let stamp = format_epoch(epoch() as i64, false, "%Y%m%dT%H%M%SZ");
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let candidate = parent.join(format!("{file_name}.bak.{stamp}"));
    if !candidate.exists() {
        return candidate;
    }
    parent.join(format!(
        "{file_name}.bak.{stamp}-{}-{}",
        std::process::id(),
        now_ns()
    ))
}

fn write_file_fsync(path: &Path, bytes: &[u8]) -> Res<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync {}: {e}", path.display()))?;
    Ok(())
}

/// Apply a non-empty migration plan atomically:
/// 1. Create a timestamped backup copy of the original file (with `fsync`).
/// 2. Write pretty JSON to a sibling temporary file, preserve permissions, and `fsync`.
/// 3. Atomically rename temp file over `target_path` and `fsync` parent directory.
pub fn apply_migration(target_path: &Path, plan: &MigrationPlan) -> Res<Option<PathBuf>> {
    if plan.is_ready() {
        return Ok(None);
    }
    let original_bytes = fs::read(target_path)
        .map_err(|e| format!("read {}: {e}", target_path.display()))?;
    let original_meta = fs::metadata(target_path).ok();

    let backup_path = build_backup_path(target_path);
    write_file_fsync(&backup_path, &original_bytes)?;
    #[cfg(unix)]
    if let Some(meta) = &original_meta {
        let _ = fs::set_permissions(&backup_path, meta.permissions());
    }

    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.migrate-{}-{}.tmp",
        std::process::id(),
        now_ns()
    ));

    let mut payload = serde_json::to_string_pretty(&plan.migrated)
        .map_err(|e| format!("serialize migrated config: {e}"))?;
    payload.push('\n');

    if let Err(err) = write_file_fsync(&tmp_path, payload.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if let Some(meta) = &original_meta {
        let _ = fs::set_permissions(&tmp_path, meta.permissions());
    }
    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "atomic rename {} -> {}: {err}",
            tmp_path.display(),
            target_path.display()
        ));
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(Some(backup_path))
}

pub fn run_migrate_models_cli(args: &[String]) -> Res<i32> {
    let cli = cli_name();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: {cli} config migrate-models [--dry-run | --apply] [--config <path>] [--json]\n\n\
             Scan user config.json and migrate legacy implicit model rules to explicit M1 fields\n\
             (`models.<alias>.quotaPool`, `models.<alias>.autoEscalate`, `review.highRiskModel`).\n\n\
             Options:\n  \
               --dry-run        Preview suggested changes without modifying files (default)\n  \
               --apply          Create timestamped backup and atomically write migrated config\n  \
               --config <path>  Target config.json path (defaults to user config)\n  \
               --json           Emit machine-readable JSON output"
        );
        return Ok(0);
    }

    let (pos, flags, opts) = parse_simple(
        "config migrate-models",
        args,
        &["--dry-run", "--apply", "--json"],
        &["--config"],
    )?;
    if !pos.is_empty() {
        return Err(format!(
            "usage: {cli} config migrate-models [--dry-run | --apply] [--config <path>] [--json]"
        ));
    }
    let dry_run_flag = has(&flags, "--dry-run");
    let apply_flag = has(&flags, "--apply");
    let json_out = has(&flags, "--json");
    if dry_run_flag && apply_flag {
        return Err("cannot combine --dry-run and --apply".into());
    }
    let apply = apply_flag;

    let target_path = value(&opts, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(config::user_path);

    let Some(doc) = config::read_file(&target_path)? else {
        let msg = format!("配置文件不存在：{}", target_path.display());
        if json_out {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "configPath": target_path.display().to_string(),
                    "error": msg,
                })
            );
        }
        return Err(msg);
    };

    let plan = plan_migration(&doc, &target_path)?;
    let backup_path = if apply {
        apply_migration(&target_path, &plan)?
    } else {
        None
    };

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "mode": if apply { "apply" } else { "dry-run" },
                "configPath": target_path.display().to_string(),
                "alreadyReady": plan.is_ready(),
                "changed": !plan.is_ready() && apply,
                "backupPath": backup_path.as_ref().map(|p| p.display().to_string()),
                "changes": plan.changes.iter().map(MigrationChange::to_json).collect::<Vec<_>>(),
                "warnings": plan.warnings,
            })
        );
        return Ok(0);
    }

    if plan.is_ready() {
        println!("[{cli} config migrate-models] 无需迁移（已就绪）：{}", target_path.display());
        for w in &plan.warnings {
            println!("  ! {w}");
        }
        return Ok(0);
    }

    if apply {
        println!(
            "[{cli} config migrate-models] 已迁移并原子写入：{}（共 {} 项）",
            target_path.display(),
            plan.changes.len()
        );
        if let Some(bak) = &backup_path {
            println!("  备份文件：{}", bak.display());
        }
    } else {
        println!(
            "[{cli} config migrate-models] 预览模式（--dry-run，未修改文件）：{}（建议 {} 项变更）",
            target_path.display(),
            plan.changes.len()
        );
    }
    for ch in &plan.changes {
        println!("  + {} = {}  # {}", ch.path, ch.value, ch.reason);
    }
    for w in &plan.warnings {
        println!("  ! {w}");
    }
    if !apply {
        println!(
            "下一步：确认无误后运行 `{cli} config migrate-models --apply`（自动备份并原子写入）。"
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cfg_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rway-config-migrate-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dry_run_is_read_only_and_lists_expected_changes() {
        let dir = temp_cfg_dir("dry-run");
        let cfg_path = dir.join("config.json");
        let legacy = json!({
            "maxActive": 6,
            "models": {
                "neon": "agy/gemini-4-neon",
                "neon-med": { "model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main" },
                "carbon": { "model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high" },
                "sonnet": { "model": "agy/claude-sonnet-5-5", "thinking": "high", "cost": "high" },
                "astra": { "model": "codex/gpt-6.3-astra", "thinking": "high", "cost": "high" },
                "mystery": { "model": "agy/zephyr-9", "cost": "main" }
            },
            "tiers": { "scout": "neon-med", "review": "neon-med", "write": "neon-med" },
            "review": { "enabled": true, "model": "neon-med" }
        });
        let raw_before = format!("{}\n", serde_json::to_string_pretty(&legacy).unwrap());
        fs::write(&cfg_path, &raw_before).unwrap();

        let plan = plan_migration(&legacy, &cfg_path).unwrap();
        assert!(!plan.is_ready());
        assert_eq!(plan.migrated["models"]["neon"]["quotaPool"], "gemini");
        assert_eq!(plan.migrated["models"]["neon"]["autoEscalate"], true);
        assert_eq!(plan.migrated["models"]["neon-med"]["quotaPool"], "gemini");
        assert_eq!(plan.migrated["models"]["neon-med"]["autoEscalate"], true);
        assert_eq!(plan.migrated["models"]["carbon"]["quotaPool"], "gemini");
        assert_eq!(plan.migrated["models"]["carbon"]["autoEscalate"], false);
        assert_eq!(plan.migrated["models"]["sonnet"]["quotaPool"], "claude");
        assert_eq!(plan.migrated["models"]["sonnet"]["autoEscalate"], false);
        assert!(plan.migrated["models"]["astra"].get("quotaPool").is_none());
        assert_eq!(plan.migrated["models"]["astra"]["autoEscalate"], false);
        assert!(plan.migrated["models"]["mystery"].get("quotaPool").is_none());
        assert_eq!(plan.migrated["models"]["mystery"]["autoEscalate"], true);
        assert_eq!(plan.migrated["review"]["highRiskModel"], "neon");
        assert_eq!(plan.migrated["maxActive"], 6);
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("models.mystery"));

        // Run CLI in --dry-run mode: file bytes must remain identical and no backup created.
        let code = run_migrate_models_cli(&[
            "--dry-run".into(),
            "--config".into(),
            cfg_path.display().to_string(),
        ])
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), raw_before);
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "dry-run must not create any backup or temp files");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_creates_backup_writes_atomically_and_is_idempotent() {
        let dir = temp_cfg_dir("apply");
        let cfg_path = dir.join("config.json");
        let legacy = json!({
            "maxActive": 4,
            "defaults": { "worktree": true },
            "models": {
                "neon": { "model": "agy/gemini-4-neon", "thinking": "high", "cost": "main" },
                "carbon": { "model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high" }
            },
            "tiers": { "scout": "neon", "review": "neon", "write": "neon" },
            "review": true
        });
        let raw_before = format!("{}\n", serde_json::to_string_pretty(&legacy).unwrap());
        fs::write(&cfg_path, &raw_before).unwrap();

        let code1 = run_migrate_models_cli(&[
            "--apply".into(),
            "--config".into(),
            cfg_path.display().to_string(),
        ])
        .unwrap();
        assert_eq!(code1, 0);

        // Backup exists with exact original bytes.
        let backups: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains(".bak.")))
            .collect();
        assert_eq!(backups.len(), 1, "expected exactly 1 backup file");
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), raw_before);

        // Target config is valid, migrated, and preserves unrelated fields.
        let after_first_raw = fs::read_to_string(&cfg_path).unwrap();
        let after_first: Value = serde_json::from_str(&after_first_raw).unwrap();
        config::validate(&after_first, &cfg_path, false).unwrap();
        assert_eq!(after_first["maxActive"], 4);
        assert_eq!(after_first["defaults"]["worktree"], true);
        assert_eq!(after_first["models"]["neon"]["quotaPool"], "gemini");
        assert_eq!(after_first["models"]["neon"]["autoEscalate"], true);
        assert_eq!(after_first["models"]["carbon"]["quotaPool"], "gemini");
        assert_eq!(after_first["models"]["carbon"]["autoEscalate"], false);
        assert_eq!(after_first["review"]["enabled"], true);
        assert_eq!(after_first["review"]["highRiskModel"], "neon");

        // Second --apply MUST be idempotent: zero changes, no extra backup, identical bytes.
        let plan2 = plan_migration(&after_first, &cfg_path).unwrap();
        assert!(plan2.is_ready(), "second migration must report already ready");
        let code2 = run_migrate_models_cli(&[
            "--apply".into(),
            "--config".into(),
            cfg_path.display().to_string(),
        ])
        .unwrap();
        assert_eq!(code2, 0);
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), after_first_raw);
        let backups_after: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains(".bak.")))
            .collect();
        assert_eq!(backups_after.len(), 1, "idempotent second --apply must not create extra backups");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recommended_presets_are_already_migrated_and_ready() {
        for (name, preset) in [
            ("recommended-agy.json", crate::init::recommended_agy_preset()),
            (
                "recommended-agy-codex.json",
                crate::init::recommended_agy_codex_preset(),
            ),
        ] {
            let plan = plan_migration(&preset, Path::new(name)).unwrap();
            assert!(
                plan.is_ready(),
                "{name} must already be fully explicit (changes: {:?})",
                plan.changes
            );
            assert!(
                plan.warnings.is_empty(),
                "{name} must have zero migration warnings: {:?}",
                plan.warnings
            );
        }
    }
}
