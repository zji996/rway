//! First-run onboarding and recommended preset initializer (`rway init`).
//!
//! Priority order for backend/host detection:
//!   1. `agy` (zero-API-key OAuth, supports both Gemini & Claude models)
//!   2. Controller hosts (`claude`, `codex`) paired with `agy` colleagues
//!   3. `pi` / `rpi` (optional fallback, only surfaced when `agy` is absent and Pi already has models)

use crate::agy_accounts::{self, AgyModelEntry, HostImportOutcome};
use crate::common::*;
use crate::{agents, config, fit, has, parse_simple, value};
use serde_json::{json, Value};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct PresetWriteReport {
    pub config_action: &'static str, // "written" | "reset" | "kept" | "dry_run" | "skipped"
    pub fit_action: &'static str,    // "written" | "reset" | "kept" | "dry_run" | "skipped"
    pub config_path: std::path::PathBuf,
    pub fit_path: std::path::PathBuf,
}

/// Single source of truth for the recommended `agy` routing preset.
pub const RECOMMENDED_AGY_PRESET_JSON: &str = include_str!("../../../presets/recommended-agy.json");

/// Single source of truth for the recommended dual-backend `agy-codex` routing preset.
pub const RECOMMENDED_AGY_CODEX_PRESET_JSON: &str =
    include_str!("../../../presets/recommended-agy-codex.json");

/// Parse the embedded `presets/recommended-agy.json` single source of truth.
pub fn recommended_agy_preset() -> Value {
    serde_json::from_str(RECOMMENDED_AGY_PRESET_JSON)
        .expect("presets/recommended-agy.json must be valid JSON")
}

/// Parse the embedded `presets/recommended-agy-codex.json` single source of truth.
pub fn recommended_agy_codex_preset() -> Value {
    serde_json::from_str(RECOMMENDED_AGY_CODEX_PRESET_JSON)
        .expect("presets/recommended-agy-codex.json must be valid JSON")
}

fn filter_optional_claude_models(doc: &mut Value, available_models: Option<&[AgyModelEntry]>) {
    let (include_sonnet, include_opus) = match available_models {
        Some(list) if !list.is_empty() => {
            let has_sonnet = list.iter().any(|m| {
                let id = m.id.to_ascii_lowercase();
                id.contains("claude-sonnet") || id.contains("sonnet")
            });
            let has_opus = list.iter().any(|m| {
                let id = m.id.to_ascii_lowercase();
                id.contains("claude-opus") || id.contains("opus")
            });
            (has_sonnet, has_opus)
        }
        _ => (true, true),
    };
    if let Some(models) = doc.get_mut("models").and_then(Value::as_object_mut) {
        if !include_sonnet {
            models.remove("sonnet");
        }
        if !include_opus {
            models.remove("opus");
        }
    }
}

/// Build the sanitized recommended `agy` strategy config.json from `presets/recommended-agy.json`.
/// When `available_models` is non-empty, optional `sonnet`/`opus` aliases are kept only if
/// the account's catalog exposes matching model families; core routing aliases (`neon`,
/// `neon-med`, `carbon`, `hydrogen`) are always preserved so tiers/review/classModels stay valid.
pub fn build_agy_preset_config(available_models: Option<&[AgyModelEntry]>) -> Value {
    let mut doc = recommended_agy_preset();
    filter_optional_claude_models(&mut doc, available_models);
    doc
}

/// Build the sanitized recommended dual-backend `agy-codex` strategy config.json from
/// `presets/recommended-agy-codex.json`.
pub fn build_agy_codex_preset_config(available_models: Option<&[AgyModelEntry]>) -> Value {
    let mut doc = recommended_agy_codex_preset();
    filter_optional_claude_models(&mut doc, available_models);
    doc
}

fn contains_ipv4(val: &str) -> bool {
    for token in val.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok()) {
            return true;
        }
    }
    false
}

fn is_safe_preset_str(val: &str) -> bool {
    let trimmed = val.trim();
    !trimmed.is_empty()
        && !trimmed.contains('@')
        && !trimmed.contains("://")
        && !trimmed.starts_with('/')
        && !trimmed.starts_with("~/")
        && !trimmed.contains("/home/")
        && !trimmed.contains("/Users/")
        && !trimmed.contains("/mnt/")
        && !trimmed.contains('\\')
        && !contains_ipv4(trimmed)
}

/// Export a shareable preset JSON using a strict field whitelist (never blacklist stripping),
/// ensuring `maxActive`, private aliases, accounts/emails, local paths, and machine-specific
/// blocks (`gpus`, `remote`, `agy`, `review.rubric`, etc.) can never leak.
pub fn export_sanitized_preset(source: &Value) -> Value {
    let baseline_agy = recommended_agy_preset();
    let baseline_agy_codex = recommended_agy_codex_preset();
    let mut standard_aliases: std::collections::BTreeSet<&str> = baseline_agy["models"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if let Some(m) = baseline_agy_codex["models"].as_object() {
        standard_aliases.extend(m.keys().map(String::as_str));
    }

    let mut out = serde_json::Map::new();

    // 1. `models`: strict whitelist of standard preset aliases and standard fields (`model`, `thinking`, `cost`).
    let mut exported_models = serde_json::Map::new();
    if let Some(src_models) = source.get("models").and_then(Value::as_object) {
        for (alias, spec) in src_models {
            if !standard_aliases.contains(alias.as_str()) {
                continue;
            }
            match spec {
                Value::String(model_id) if is_safe_preset_str(model_id) => {
                    exported_models.insert(alias.clone(), json!(model_id));
                }
                Value::Object(obj) => {
                    let Some(model_id) = obj.get("model").and_then(Value::as_str) else {
                        continue;
                    };
                    if !is_safe_preset_str(model_id) {
                        continue;
                    }
                    let mut entry = serde_json::Map::new();
                    entry.insert("model".into(), json!(model_id));
                    if let Some(thinking) = obj.get("thinking").and_then(Value::as_str) {
                        if is_safe_preset_str(thinking) {
                            entry.insert("thinking".into(), json!(thinking));
                        }
                    }
                    if let Some(cost) = obj.get("cost").and_then(Value::as_str) {
                        if is_safe_preset_str(cost) {
                            entry.insert("cost".into(), json!(cost));
                        }
                    }
                    exported_models.insert(alias.clone(), Value::Object(entry));
                }
                _ => {}
            }
        }
    }
    if !exported_models.is_empty() {
        out.insert("models".into(), Value::Object(exported_models.clone()));
    }

    // 2. `thinking`: top-level default thinking string.
    if let Some(thinking) = source.get("thinking").and_then(Value::as_str) {
        if is_safe_preset_str(thinking) {
            out.insert("thinking".into(), json!(thinking));
        }
    }

    // 3. `tiers`: only `scout`, `review`, `write` referencing exported standard aliases.
    if let Some(src_tiers) = source.get("tiers").and_then(Value::as_object) {
        let mut tiers_out = serde_json::Map::new();
        for tier in ["scout", "review", "write"] {
            if let Some(alias) = src_tiers.get(tier).and_then(Value::as_str) {
                if exported_models.contains_key(alias) {
                    tiers_out.insert(tier.into(), json!(alias));
                }
            }
        }
        if !tiers_out.is_empty() {
            out.insert("tiers".into(), Value::Object(tiers_out));
        }
    }

    // 4. `classModels`: only valid `fit::CLASSES` referencing exported standard aliases.
    if let Some(src_classes) = source.get("classModels").and_then(Value::as_object) {
        let mut classes_out = serde_json::Map::new();
        for cls in fit::CLASSES {
            if let Some(alias) = src_classes.get(cls).and_then(Value::as_str) {
                if exported_models.contains_key(alias) {
                    classes_out.insert(cls.into(), json!(alias));
                }
            }
        }
        if !classes_out.is_empty() {
            out.insert("classModels".into(), Value::Object(classes_out));
        }
    }

    // 5. `review`: bool or strictly whitelisted non-path review settings (never exports `rubric`).
    match source.get("review") {
        Some(Value::Bool(flag)) => {
            out.insert("review".into(), json!(*flag));
        }
        Some(Value::Object(src_rev)) => {
            let mut rev_out = serde_json::Map::new();
            if let Some(enabled) = src_rev.get("enabled").and_then(Value::as_bool) {
                rev_out.insert("enabled".into(), json!(enabled));
            }
            if let Some(tier) = src_rev.get("tier").and_then(Value::as_str) {
                if matches!(tier, "review" | "scout") {
                    rev_out.insert("tier".into(), json!(tier));
                }
            }
            if let Some(model) = src_rev.get("model").and_then(Value::as_str) {
                if exported_models.contains_key(model) {
                    rev_out.insert("model".into(), json!(model));
                }
            }
            if let Some(thinking) = src_rev.get("thinking").and_then(Value::as_str) {
                if is_safe_preset_str(thinking) {
                    rev_out.insert("thinking".into(), json!(thinking));
                }
            }
            if let Some(skip) = src_rev.get("skipSmallZeroRisk").and_then(Value::as_bool) {
                rev_out.insert("skipSmallZeroRisk".into(), json!(skip));
            }
            if let Some(max_lines) = src_rev.get("smallDiffMaxLines").and_then(Value::as_u64) {
                if max_lines > 0 {
                    rev_out.insert("smallDiffMaxLines".into(), json!(max_lines));
                }
            }
            if let Some(hm) = src_rev.get("highRiskModel").and_then(Value::as_str) {
                if exported_models.contains_key(hm) {
                    rev_out.insert("highRiskModel".into(), json!(hm));
                }
            }
            if let Some(ht) = src_rev.get("highRiskThinking").and_then(Value::as_str) {
                if is_safe_preset_str(ht) {
                    rev_out.insert("highRiskThinking".into(), json!(ht));
                }
            }
            if !rev_out.is_empty() {
                out.insert("review".into(), Value::Object(rev_out));
            }
        }
        _ => {}
    }

    // 6. `defaults`: strictly whitelisted boolean defaults only (no paths, no maxActive).
    if let Some(src_def) = source.get("defaults").and_then(Value::as_object) {
        let mut def_out = serde_json::Map::new();
        for key in ["worktree", "scoutFirst", "autoCard"] {
            if let Some(flag) = src_def.get(key).and_then(Value::as_bool) {
                def_out.insert(key.into(), json!(flag));
            }
        }
        if !def_out.is_empty() {
            out.insert("defaults".into(), Value::Object(def_out));
        }
    }

    // 7. `checkIn`: safe duration string.
    if let Some(check_in) = source.get("checkIn").and_then(Value::as_str) {
        if is_safe_preset_str(check_in) {
            out.insert("checkIn".into(), json!(check_in));
        }
    }

    Value::Object(out)
}

/// Build the baseline suitability card (`fit.json`) aligned with `presets/recommended-agy.json`
/// so `rway tiers` reports zero missing-fit hints out of the box.
pub fn build_agy_preset_fit() -> Res<Value> {
    let preset = recommended_agy_preset();
    let build_first = preset["classModels"]["build"]
        .as_str()
        .or_else(|| preset["tiers"]["write"].as_str())
        .unwrap_or("neon-med");
    let hard_first = preset["classModels"]["hard"]
        .as_str()
        .unwrap_or("neon");
    let review_first = preset["review"]["model"]
        .as_str()
        .or_else(|| preset["tiers"]["review"].as_str())
        .unwrap_or("neon-med");
    let design_first = preset["classModels"]["design"]
        .as_str()
        .unwrap_or("carbon");

    let mut card = json!({});
    fit::set(
        &mut card,
        "build",
        build_first,
        "first",
        "推荐预设：常规按规格实现、改代码与补测试默认主力（neon-med）",
        None,
    )?;
    if build_first != "neon" {
        fit::set(
            &mut card,
            "build",
            "neon",
            "ok",
            "推荐预设：高思考写手备选（复杂实现或返工升档）",
            None,
        )?;
    }
    fit::set(
        &mut card,
        "hard",
        hard_first,
        "first",
        "推荐预设：并发时序、账本与疑难根因排查显式升档首选（--class hard）",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        review_first,
        "first",
        "推荐预设：常规写任务交付自动只读审查默认模型（neon-med）",
        None,
    )?;
    if review_first != "neon" {
        fit::set(
            &mut card,
            "review",
            "neon",
            "ok",
            "推荐预设：高危规则命中或显式深度核查自动升档模型",
            None,
        )?;
    }
    fit::set(
        &mut card,
        "design",
        design_first,
        "first",
        "推荐预设：架构方案、界面与高杠杆审阅首选（--class design）",
        None,
    )?;
    fit::set(
        &mut card,
        "design",
        "neon",
        "ok",
        "推荐预设：按已定稿方案落地实现",
        None,
    )?;
    Ok(card)
}

/// Build the baseline suitability card (`fit.json`) aligned with
/// `presets/recommended-agy-codex.json` (`neon-med` workhorse + `astra` hard/design lead).
pub fn build_agy_codex_preset_fit() -> Res<Value> {
    let preset = recommended_agy_codex_preset();
    let build_first = preset["classModels"]["build"]
        .as_str()
        .or_else(|| preset["tiers"]["write"].as_str())
        .unwrap_or("neon-med");
    let hard_first = preset["classModels"]["hard"]
        .as_str()
        .unwrap_or("astra");
    let review_first = preset["review"]["model"]
        .as_str()
        .or_else(|| preset["tiers"]["review"].as_str())
        .unwrap_or("neon-med");
    let design_first = preset["classModels"]["design"]
        .as_str()
        .unwrap_or("astra");

    let mut card = json!({});
    fit::set(
        &mut card,
        "build",
        build_first,
        "first",
        "推荐预设：常规按规格实现、改代码与补测试默认主力（neon-med）",
        None,
    )?;
    if build_first != "neon" {
        fit::set(
            &mut card,
            "build",
            "neon",
            "ok",
            "推荐预设：高思考写手备选（复杂实现或返工升档）",
            None,
        )?;
    }
    fit::set(
        &mut card,
        "build",
        "astra",
        "ok",
        "关键复杂模块与3D核心实现可靠；日常批量实现交 neon",
        None,
    )?;
    fit::set(
        &mut card,
        "hard",
        hard_first,
        "first",
        "推荐预设：疑难根因、状态机并发与安全审计首选，先探路再上",
        None,
    )?;
    fit::set(
        &mut card,
        "hard",
        "neon",
        "ok",
        "推荐预设：高思考攻坚备选（常规复杂排障与返工升档）",
        None,
    )?;
    fit::set(
        &mut card,
        "design",
        design_first,
        "first",
        "推荐预设：3D/交互与复杂系统设计定案首选；纯平面排版或第二意见可备选 carbon",
        None,
    )?;
    fit::set(
        &mut card,
        "design",
        "carbon",
        "ok",
        "推荐预设：纯平面排版或异构第二意见审阅备选",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        review_first,
        "first",
        "推荐预设：常规写任务交付自动只读审查默认模型（neon-med）",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        "hydrogen",
        "ok",
        "推荐预设：低成本只读复核与轻量审查备选",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        "astra",
        "ok",
        "高危架构与安全终审参照；成本较高仅用于核心模块深度审计",
        None,
    )?;
    Ok(card)
}

fn write_preset_docs(
    cfg_doc: &Value,
    fit_doc: &Value,
    reset_preset: bool,
    dry_run: bool,
) -> Res<PresetWriteReport> {
    let cfg_path = config::user_path();
    let fit_path = fit::path();

    config::validate(cfg_doc, &cfg_path, false)?;

    let cfg_existed = cfg_path.is_file();
    let config_action = if cfg_existed && !reset_preset {
        "kept"
    } else if dry_run {
        "dry_run"
    } else {
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        if cfg_existed && reset_preset {
            let bak = cfg_path.with_file_name("config.json.bak");
            let _ = fs::copy(&cfg_path, &bak);
        }
        atomic_write(
            &cfg_path,
            format!("{}\n", serde_json::to_string_pretty(cfg_doc).unwrap()),
        )?;
        if cfg_existed {
            "reset"
        } else {
            "written"
        }
    };

    let fit_existed = fit_path.is_file();
    let fit_action = if fit_existed && !reset_preset {
        "kept"
    } else if dry_run {
        "dry_run"
    } else {
        if let Some(parent) = fit_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        atomic_write(
            &fit_path,
            format!("{}\n", serde_json::to_string_pretty(fit_doc).unwrap()),
        )?;
        if fit_existed {
            "reset"
        } else {
            "written"
        }
    };

    Ok(PresetWriteReport {
        config_action,
        fit_action,
        config_path: cfg_path,
        fit_path,
    })
}

pub fn write_agy_preset(
    reset_preset: bool,
    available_models: Option<&[AgyModelEntry]>,
    dry_run: bool,
) -> Res<PresetWriteReport> {
    let cfg_doc = build_agy_preset_config(available_models);
    let fit_doc = build_agy_preset_fit()?;
    write_preset_docs(&cfg_doc, &fit_doc, reset_preset, dry_run)
}

pub fn write_agy_codex_preset(
    reset_preset: bool,
    available_models: Option<&[AgyModelEntry]>,
    dry_run: bool,
) -> Res<PresetWriteReport> {
    let cfg_doc = build_agy_codex_preset_config(available_models);
    let fit_doc = build_agy_codex_preset_fit()?;
    write_preset_docs(&cfg_doc, &fit_doc, reset_preset, dry_run)
}

fn has_non_skills_entries(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        if entry.file_name() != "skills" {
            return true;
        }
    }
    false
}

fn has_real_gemini_state(home_dir: &Path, agy_available: bool) -> bool {
    if agy_available || home_dir.join(".gemini/config/hooks.json").is_file() {
        return true;
    }
    let gemini = home_dir.join(".gemini");
    let Ok(rd) = fs::read_dir(&gemini) else {
        return false;
    };
    for entry in rd.flatten() {
        if entry.file_name() == "config" {
            if has_non_skills_entries(&gemini.join("config")) {
                return true;
            }
            continue;
        }
        return true;
    }
    false
}

fn has_real_claude_state(home_dir: &Path) -> bool {
    home_dir.join(".claude/settings.json").is_file()
        || home_dir.join(".claude.json").is_file()
        || agents::agent_available("claude")
        || has_non_skills_entries(&home_dir.join(".claude"))
}

fn has_real_codex_state(home_dir: &Path) -> bool {
    agents::agent_available("codex") || has_non_skills_entries(&home_dir.join(".codex"))
}

fn has_configured_codex_home(home_dir: &Path) -> bool {
    let codex_dir = home_dir.join(".codex");
    codex_dir.join("config.toml").is_file() || codex_dir.join("auth.json").is_file()
}

fn detect_installed_hosts(home_dir: &Path, agy_available: bool) -> Vec<&'static str> {
    let mut hosts = Vec::new();
    if has_real_gemini_state(home_dir, agy_available) {
        hosts.push("agy");
    }
    if has_real_claude_state(home_dir) {
        hosts.push("claude");
    }
    if has_real_codex_state(home_dir) {
        hosts.push("codex");
    }
    hosts
}

fn print_init_help() {
    let cli = crate::common::cli_name();
    println!(
        "usage: {cli} init [--auto] [--yes] [--preset agy|agy-codex] [--reset-preset] [--export-preset] [--no-probe] [--dry-run] [--import-agy-swap] [--agy-bin PATH] [--json]\n\n\
         Initialize {cli} on a fresh machine with zero guesswork:\n\
         \x20 - Detect/import existing `agy` login (disk ~/.gemini or desktop Keyring/Keychain/ADC)\n\
         \x20 - Write the recommended `agy` or `agy-codex` routing preset (`config.json` + `fit.json`) without overwriting existing user config\n\
         \x20 - Never creates `~/.rpi` or requires Pi/rpi when `agy` is available\n\n\
         Options:\n\
         \x20 --auto                     Non-interactive idempotent mode (called by install.sh)\n\
         \x20 --yes                      Accept recommended defaults without prompting\n\
         \x20 --preset agy|agy-codex     Explicitly apply the pure `agy` or dual-backend `agy-codex` strategy preset\n\
         \x20 --reset-preset             Backup existing config.json to config.json.bak and rewrite preset\n\
         \x20 --export-preset            Print a strictly whitelisted, sanitized preset JSON from current user config (or built-in preset)\n\
         \x20 --no-probe                 Skip the lightweight post-init write-tier probe\n\
         \x20 --import-agy-swap          Import legacy ~/.gemini/agy-swap vault and enable auto mode when >=2 slots\n\
         \x20 --agy-bin PATH             Explicit path to executable `agy`\n\
         \x20 --dry-run                  Show planned actions without modifying any files\n\
         \x20 --json                     Print structured JSON summary"
    );
}

pub fn command(args: &[String]) -> Res<i32> {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print_init_help();
        return Ok(0);
    }

    let cli = crate::common::cli_name();
    let usage = format!(
        "{cli} init [--auto] [--yes] [--preset agy|agy-codex] [--reset-preset] [--export-preset] [--no-probe] [--dry-run] [--import-agy-swap] [--agy-bin PATH] [--json]"
    );
    let (pos, flags, kv) = parse_simple(
        &usage,
        args,
        &[
            "--auto",
            "--yes",
            "--reset-preset",
            "--export-preset",
            "--no-probe",
            "--dry-run",
            "--import-agy-swap",
            "--json",
        ],
        &["--preset", "--agy-bin"],
    )?;
    if !pos.is_empty() {
        return Err(unrecognized_arg(
            &pos.join(" "),
            &[
                "--auto",
                "--yes",
                "--preset",
                "--reset-preset",
                "--export-preset",
                "--no-probe",
                "--dry-run",
                "--import-agy-swap",
                "--agy-bin",
                "--json",
            ],
            &usage,
        ));
    }

    let auto = has(&flags, "--auto");
    let yes = has(&flags, "--yes");
    let reset_preset = has(&flags, "--reset-preset");
    let export_preset = has(&flags, "--export-preset");
    let no_probe = has(&flags, "--no-probe");
    let dry_run = has(&flags, "--dry-run");
    let import_agy_swap = has(&flags, "--import-agy-swap");
    let json_out = has(&flags, "--json") || crate::output::json_enabled();
    let preset = value(&kv, "--preset");
    if let Some(p) = preset {
        if !matches!(p, "agy" | "agy-codex") {
            return Err(format!("unknown preset {p:?} (supported: agy, agy-codex)"));
        }
    }
    if export_preset {
        let src = config::read_file(&config::user_path())?.unwrap_or_else(|| {
            if preset == Some("agy-codex") {
                recommended_agy_codex_preset()
            } else {
                recommended_agy_preset()
            }
        });
        let sanitized = export_sanitized_preset(&src);
        println!(
            "{}",
            serde_json::to_string_pretty(&sanitized).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    let agy_bin_override = value(&kv, "--agy-bin");
    let interactive = !auto
        && !yes
        && !json_out
        && !dry_run
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();

    let home_dir = home();
    let root = agy_accounts::accounts_root();
    let accounts_meta = root.join("accounts.json");
    let agy_bin = agy_accounts::resolve_agy_bin(agy_bin_override).ok();
    let agy_available = agy_bin.is_some();
    let hosts = detect_installed_hosts(&home_dir, agy_available);
    let has_agy_swap_vault = home_dir.join(".gemini/agy-swap/vault.json").is_file();

    let mut probed_models: Option<Vec<AgyModelEntry>> = None;
    let mut account_status = "none";
    let mut account_detail = String::new();
    let mut account_selected: Option<String> = None;
    let mut agy_swap_hint = false;

    let mut account_handled = false;
    if import_agy_swap {
        account_handled = true;
        if !dry_run {
            let _ = agy_accounts::command(&[
                "account".to_string(),
                "import-agy-swap".to_string(),
            ])?;
            let snap = agy_accounts::snapshot_json();
            let count = snap["accounts"].as_array().map_or(0, Vec::len);
            if count >= 2 {
                let _ = agy_accounts::command(&[
                    "account".to_string(),
                    "use".to_string(),
                    agy_accounts::AUTO_ACCOUNT_ID.to_string(),
                ])?;
            }
            let after = agy_accounts::snapshot_json();
            account_status = "imported_agy_swap";
            account_selected = after["selected"].as_str().map(str::to_string);
            account_detail = format!(
                "{} 个槽位已导入（当前：{}）",
                count,
                account_selected.as_deref().unwrap_or("无")
            );
        } else {
            account_status = "dry_run";
            account_detail = "将导入 agy-swap 槽位".to_string();
        }
    } else if accounts_meta.is_file() {
        let snap = agy_accounts::snapshot_json();
        let mode = s(&snap, "mode");
        let active = snap["active"].as_str().filter(|s| !s.is_empty());
        let count = snap["accounts"].as_array().map_or(0, Vec::len);
        if mode == agy_accounts::HOST_ACCOUNT_ID {
            account_handled = true;
            account_status = "existing";
            account_selected = Some(agy_accounts::HOST_ACCOUNT_ID.to_string());
            account_detail = "host（本机默认凭据直通）".to_string();
        } else if mode == agy_accounts::AUTO_ACCOUNT_ID {
            account_handled = true;
            account_status = "existing";
            account_selected = Some(agy_accounts::AUTO_ACCOUNT_ID.to_string());
            account_detail = format!("auto（{count} 个槽位）");
        } else if let Some(act) = active {
            account_handled = true;
            account_status = "existing";
            account_selected = Some(act.to_string());
            account_detail = format!("{act}（已配置，保持不变）");
        } else if count > 0 {
            account_handled = true;
            if interactive {
                let _ = agy_accounts::command(&["account".to_string(), "use".to_string()])?;
                let after = agy_accounts::snapshot_json();
                account_status = "selected";
                account_selected = after["selected"].as_str().map(str::to_string);
                account_detail = format!(
                    "已启用 {}",
                    account_selected.as_deref().unwrap_or("无")
                );
            } else {
                account_status = "needs_select";
                account_detail = format!("已有 {count} 个槽位但未激活，运行 `{cli} agy account use` 选号");
            }
        }
        // Empty `accounts.json` (`mode == "fixed"`, `active == null`, `accounts == {}`):
        // fall through to the unified host-credential import / keyring probe / interactive login flow.
    }

    if !account_handled {
        if agy_accounts::home_has_core_token(&home_dir) {
            if has_agy_swap_vault {
                agy_swap_hint = true;
            }
            match agy_accounts::import_host_account_in(
                &root,
                &home_dir,
                None,
                None,
                true,
                false,
                dry_run,
                agy_bin_override,
            ) {
                Ok(HostImportOutcome::ImportedSlot { id, email, .. }) => {
                    account_status = "imported";
                    account_selected = Some(id.clone());
                    let disp = if email.is_empty() {
                        "本机凭据".to_string()
                    } else {
                        agy_accounts::mask_email(&email)
                    };
                    account_detail = format!("{id}（已从 ~/.gemini 导入，{disp}）");
                }
                Ok(HostImportOutcome::DryRunSlot { id, email, .. }) => {
                    account_status = "dry_run";
                    account_selected = Some(id.clone());
                    let disp = if email.is_empty() {
                        "本机凭据".to_string()
                    } else {
                        agy_accounts::mask_email(&email)
                    };
                    account_detail = format!("将从 ~/.gemini 导入并启用 {id}（{disp}）");
                }
                _ => {
                    account_status = "needs_login";
                }
            }
        } else if let Some(ref bin) = agy_bin {
            // Disk ~/.gemini has no core token: probe host auth (Keyring / macOS Keychain / ADC / API key).
            match agy_accounts::probe_host_agy_auth(bin, &home_dir, 5) {
                Ok(models) => {
                    let model_count = models.len();
                    probed_models = Some(models);
                    if dry_run {
                        account_status = "dry_run_host";
                        account_selected = Some(agy_accounts::HOST_ACCOUNT_ID.to_string());
                        account_detail = format!("检测到宿主钥匙串/ADC 登录（{model_count} 模型），将启用 mode=\"host\"");
                    } else {
                        agy_accounts::enable_host_mode_in(&root)?;
                        account_status = "host_mode";
                        account_selected = Some(agy_accounts::HOST_ACCOUNT_ID.to_string());
                        account_detail = format!("host 直通模式（宿主钥匙串/ADC 已登录，{model_count} 模型）");
                    }
                }
                Err(_) => {
                    if interactive {
                        print!("未检测到已登录的 agy 账号。按回车启动首次 agy 登录（输入 n 跳过）：");
                        let _ = std::io::stdout().flush();
                        let mut line = String::new();
                        let _ = std::io::stdin().read_line(&mut line);
                        if !matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no") {
                            match agy_accounts::run_isolated_agy_oauth_to_slot(
                                bin,
                                &home_dir,
                                &root,
                                None,
                                None,
                                false,
                                true,
                                &[],
                                false,
                                &format!("{cli} init"),
                            ) {
                                Ok(cap) => {
                                    let _ = agy_accounts::clear_slot_auth_failed_in(&state_dir(), &cap.id);
                                    account_status = "logged_in";
                                    account_selected = Some(cap.id.clone());
                                    let disp = if cap.email.is_empty() {
                                        "已激活".to_string()
                                    } else {
                                        agy_accounts::mask_email(&cap.email)
                                    };
                                    account_detail = format!("{}（已完成首次登录并激活，{disp}）", cap.id);
                                }
                                Err(e) => {
                                    account_status = "login_failed";
                                    account_detail = e;
                                }
                            }
                        } else {
                            account_status = "needs_login";
                            account_detail = format!("跳过登录；随时运行 `{cli} init` 完成首次 agy 登录");
                        }
                    } else {
                        account_status = "needs_login";
                        account_detail = format!("已装 agy 但尚未登录；下一步运行 `{cli} init` 完成首次登录");
                    }
                }
            }
        } else {
            // agy not installed; prefer codex CLI over Pi when both are available.
            let codex_available = agents::agent_available(crate::codex::BIN);
            let pi_available = !codex_available && !agents::pi_models().is_empty();
            account_status = if codex_available {
                "codex_fallback"
            } else if pi_available {
                "pi_fallback"
            } else {
                "no_backend"
            };
            account_detail = if codex_available {
                format!("未检测到 agy，检测到本机已安装 codex；可用 `{cli} tiers --alias astra=codex/<model> --scout astra --review astra --write astra` 配置，或安装 agy 后运行 `{cli} init`")
            } else if pi_available {
                format!("未检测到 agy，检测到已配置的 Pi 模型；可用 `{cli} tiers` 配置或安装 agy 后运行 `{cli} init`")
            } else {
                format!("未检测到 agy；安装 agy 后运行 `{cli} init` 即可开箱使用")
            };
        }
    }

    // Step 2: Generate recommended config.json + fit.json when preset is explicit or agy is present.
    // Auto-select `agy-codex` only when both `codex` binary is installed AND `~/.codex` has
    // `config.toml` or `auth.json` (so an unauthenticated shell-only `codex` never breaks `--class hard/design`).
    let codex_installed = agents::agent_available(crate::codex::BIN);
    let codex_configured = codex_installed && has_configured_codex_home(&home_dir);
    let should_apply_preset = matches!(preset, Some("agy") | Some("agy-codex"))
        || agy_available
        || matches!(
            account_status,
            "imported" | "host_mode" | "dry_run_host" | "logged_in" | "existing" | "selected" | "imported_agy_swap"
        );
    let selected_preset: Option<&'static str> = if !should_apply_preset {
        None
    } else {
        match preset {
            Some("agy-codex") => Some("agy-codex"),
            Some("agy") => Some("agy"),
            _ if codex_configured => Some("agy-codex"),
            _ => Some("agy"),
        }
    };
    let preset_report = match selected_preset {
        Some("agy-codex") => {
            write_agy_codex_preset(reset_preset, probed_models.as_deref(), dry_run)?
        }
        Some("agy") => write_agy_preset(reset_preset, probed_models.as_deref(), dry_run)?,
        _ => PresetWriteReport {
            config_action: if config::user_path().is_file() {
                "kept"
            } else {
                "skipped"
            },
            fit_action: if fit::path().is_file() {
                "kept"
            } else {
                "skipped"
            },
            config_path: config::user_path(),
            fit_path: fit::path(),
        },
    };

    // Step 3: Optional lightweight write-tier probe in explicit interactive init.
    let mut probe_ok: Option<bool> = None;
    let can_probe = !auto
        && !no_probe
        && !dry_run
        && !json_out
        && agy_available
        && account_selected.is_some()
        && matches!(
            preset_report.config_action,
            "written" | "reset" | "kept"
        );
    if can_probe && interactive {
        println!("正在验证首条通路（{cli} probe --tier write）...");
        match crate::probe::command(&["--tier".to_string(), "write".to_string()]) {
            Ok(0) => probe_ok = Some(true),
            _ => probe_ok = Some(false),
        }
    }

    if json_out {
        println!(
            "{}",
            json!({
                "ok": true,
                "auto": auto,
                "dryRun": dry_run,
                "agyAvailable": agy_available,
                "agyBin": agy_bin.as_ref().map(|p| p.display().to_string()),
                "hosts": hosts,
                "account": {
                    "status": account_status,
                    "selected": account_selected,
                    "detail": account_detail,
                    "agySwapHint": agy_swap_hint,
                },
                "preset": {
                    "name": selected_preset,
                    "configAction": preset_report.config_action,
                    "fitAction": preset_report.fit_action,
                    "configPath": preset_report.config_path.display().to_string(),
                    "fitPath": preset_report.fit_path.display().to_string(),
                },
                "probeOk": probe_ok,
            })
        );
        return Ok(0);
    }

    // Concise 4-line summary.
    let hosts_line = if hosts.is_empty() {
        "未检测到宿主目录".to_string()
    } else {
        hosts.join(", ")
    };
    let acct_line = if account_detail.is_empty() {
        account_selected
            .clone()
            .unwrap_or_else(|| "未激活".to_string())
    } else {
        account_detail.clone()
    };
    let policy_line = match (selected_preset, preset_report.config_action) {
        (Some("agy-codex"), "written" | "reset") => {
            "scout/write/review=neon-med / hard=astra / design=astra（已写入 agy-codex 双后端推荐预设）"
                .to_string()
        }
        (Some("agy-codex"), "dry_run") => {
            "将写入 agy-codex 双后端推荐预设（scout/write/review=neon-med / hard=astra / design=astra）"
                .to_string()
        }
        (_, "written" | "reset") => {
            "scout/write/review=neon-med / hard=neon / design=carbon（已写入推荐预设）".to_string()
        }
        (_, "dry_run") => {
            "将写入推荐预设（scout/write/review=neon-med / hard=neon / design=carbon）".to_string()
        }
        (_, "kept") => "保留已有用户配置（未覆盖）".to_string(),
        _ => format!("暂未写入（可运行 `{cli} init --preset agy` 或 `{cli} init --preset agy-codex`）"),
    };

    println!("[{cli} init] 宿主环境：{hosts_line}");
    println!("[{cli} init] agy 账号：{acct_line}");
    println!("[{cli} init] 默认策略：{policy_line}");
    if agy_swap_hint {
        println!("[{cli} init] 发现 agy-swap 多号存量，可一键导入：{cli} init --import-agy-swap");
    }
    match account_status {
        "needs_login" => {
            println!("下一步：运行 `{cli} init` 完成首次 agy 登录（1 步激活）。");
        }
        "needs_select" => {
            println!("下一步：运行 `{cli} agy account use` 选中要启用的 agy 账号。");
        }
        "no_backend" => {
            println!("下一步：安装 `agy` 后运行 `{cli} init`（或配置其他后端 `{cli} tiers`）。");
        }
        "pi_fallback" if preset_report.config_action != "kept" => {
            println!("下一步：运行 `{cli} tiers` 配置分档，或安装 `agy` 后运行 `{cli} init`。");
        }
        "codex_fallback" if preset_report.config_action != "kept" => {
            println!("下一步：运行 `{cli} tiers --alias astra=codex/<model> --scout astra --review astra --write astra` 配置分档，或安装 `agy` 后运行 `{cli} init`。");
        }
        "login_failed" => {
            println!("下一步：登录未完成，稍后重试 `{cli} init` 或 `{cli} agy account add`。");
        }
        "dry_run" | "dry_run_host" => {
            println!("预览模式（--dry-run），未修改任何文件。");
        }
        _ if probe_ok == Some(true) => {
            println!("✓ 首条通路验证通过 · 打开面板：`{cli} tui` · 首条任务：`{cli} start --accept \"<测试命令>\" \"<目标>\"`");
        }
        _ => {
            println!("就绪：打开面板 `{cli} tui` · 首条任务 `{cli} start --accept \"<测试命令>\" \"<目标>\"`");
        }
    }
    if preset.is_none() && agy_available && selected_preset == Some("agy") {
        if codex_installed {
            println!(
                "可选升级：检测到 codex 但 ~/.codex 尚未配置登录态；登录后可运行 `{cli} init --preset agy-codex --reset-preset` 启用双后端预设（hard/design=astra）。"
            );
        } else {
            println!(
                "可选升级：安装并登录 codex 后可运行 `{cli} init --preset agy-codex --reset-preset` 启用双后端预设（hard/design=astra）。"
            );
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_installed_hosts_ignores_skills_only_dirs() {
        let tmp = std::env::temp_dir().join(format!(
            "rway-init-hosts-test-{}-{}",
            std::process::id(),
            crate::common::epoch()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".claude/skills/rway")).unwrap();
        fs::create_dir_all(tmp.join(".gemini/config/skills/rway")).unwrap();
        fs::create_dir_all(tmp.join(".codex/skills/rway")).unwrap();

        // Only skills/ directories exist: should not report agy (with agy_available=false)
        assert!(!has_real_gemini_state(&tmp, false));
        assert!(!has_non_skills_entries(&tmp.join(".claude")));
        assert!(!has_non_skills_entries(&tmp.join(".codex")));

        // Real host config files immediately count as installed
        fs::write(tmp.join(".gemini/config/hooks.json"), "{}\n").unwrap();
        assert!(has_real_gemini_state(&tmp, false));
        fs::write(tmp.join(".claude/settings.json"), "{}\n").unwrap();
        assert!(has_non_skills_entries(&tmp.join(".claude")));
        assert!(has_real_gemini_state(&tmp, true));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recommended_agy_preset_loads_and_validates() {
        let cfg = build_agy_preset_config(None);
        config::validate(&cfg, Path::new("presets/recommended-agy.json"), false)
            .expect("embedded preset must pass config::validate");
        assert_eq!(cfg["tiers"]["scout"], "neon-med");
        assert_eq!(cfg["tiers"]["write"], "neon-med");
        assert_eq!(cfg["tiers"]["review"], "neon-med");
        assert_eq!(cfg["classModels"]["build"], "neon-med");
        assert_eq!(cfg["classModels"]["hard"], "neon");
        assert_eq!(cfg["classModels"]["review"], "neon-med");
        assert_eq!(cfg["classModels"]["design"], "carbon");
        assert_eq!(cfg["review"]["enabled"], true);
        assert_eq!(cfg["review"]["model"], "neon-med");
        assert_eq!(cfg["review"]["thinking"], "medium");

        let fit_doc = build_agy_preset_fit().expect("fit card must build");
        assert_eq!(fit_doc["build"]["neon-med"]["verdict"], "first");
        assert_eq!(fit_doc["hard"]["neon"]["verdict"], "first");
        assert_eq!(fit_doc["review"]["neon-med"]["verdict"], "first");
        assert_eq!(fit_doc["design"]["carbon"]["verdict"], "first");
    }

    #[test]
    fn export_sanitized_preset_uses_strict_whitelist_without_private_leaks() {
        let dirty = json!({
            "maxActive": 8,
            "gpus": [{"id": "gpu0", "host": "10.0.0.5"}],
            "remote": {"host": "user@private-box"},
            "agy": {"account": "secret@example.com"},
            "models": {
                "neon": {"model": "agy/gemini-4-neon", "thinking": "high", "cost": "main", "apiKey": "secret-token-value"},
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"},
                "carbon": {"model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high"},
                "private_alias": {"model": "agy/gemini-4-neon", "thinking": "high", "cost": "main"},
                "local_bin": {"model": "/home/alice/bin/custom-model"}
            },
            "thinking": "medium",
            "tiers": {
                "scout": "neon-med",
                "write": "private_alias",
                "review": "neon-med"
            },
            "classModels": {
                "build": "neon-med",
                "hard": "neon",
                "design": "carbon"
            },
            "review": {
                "enabled": true,
                "model": "neon-med",
                "thinking": "medium",
                "rubric": "/home/alice/private-rubric.md",
                "skipSmallZeroRisk": true
            },
            "defaults": {
                "worktree": true,
                "workdir": "/home/alice/secret-repo"
            },
            "checkIn": "30m"
        });
        let exported = export_sanitized_preset(&dirty);
        let text = serde_json::to_string_pretty(&exported).unwrap();

        assert!(exported.get("maxActive").is_none());
        assert!(exported.get("gpus").is_none());
        assert!(exported.get("remote").is_none());
        assert!(exported.get("agy").is_none());
        assert!(exported["models"].get("private_alias").is_none());
        assert!(exported["models"].get("local_bin").is_none());
        assert!(exported["models"]["neon"].get("apiKey").is_none());
        assert!(exported["tiers"].get("write").is_none(), "private alias in tiers must not leak");
        assert_eq!(exported["tiers"]["scout"], "neon-med");
        assert!(exported["review"].get("rubric").is_none(), "local rubric path must not leak");
        assert_eq!(exported["review"]["model"], "neon-med");
        assert_eq!(exported["review"]["skipSmallZeroRisk"], true);
        assert!(exported["defaults"].get("workdir").is_none());
        assert_eq!(exported["defaults"]["worktree"], true);
        assert_eq!(exported["checkIn"], "30m");

        for forbidden in ["private_alias", "secret-token-value", "secret@example.com", "/home/alice", "10.0.0.5", "maxActive"] {
            assert!(!text.contains(forbidden), "leaked {forbidden} in exported preset: {text}");
        }
    }

    #[test]
    fn recommended_agy_codex_preset_loads_validates_and_has_zero_leaks() {
        let cfg = build_agy_codex_preset_config(None);
        config::validate(&cfg, Path::new("presets/recommended-agy-codex.json"), false)
            .expect("embedded agy-codex preset must pass config::validate");

        assert_eq!(cfg["models"]["astra"]["model"], "codex/gpt-6.3-astra");
        assert_eq!(cfg["models"]["astra"]["thinking"], "high");
        assert_eq!(cfg["models"]["astra"]["cost"], "high");
        for alias in ["neon", "neon-med", "carbon", "hydrogen", "sonnet", "opus"] {
            assert!(cfg["models"].get(alias).is_some(), "missing standard alias {alias}");
        }
        assert_eq!(cfg["tiers"]["scout"], "neon-med");
        assert_eq!(cfg["tiers"]["review"], "neon-med");
        assert_eq!(cfg["tiers"]["write"], "neon-med");
        assert_eq!(cfg["classModels"]["build"], "neon-med");
        assert_eq!(cfg["classModels"]["hard"], "astra");
        assert_eq!(cfg["classModels"]["design"], "astra");
        assert_eq!(cfg["classModels"]["review"], "neon-med");

        let agy_cfg = recommended_agy_preset();
        assert_eq!(cfg["review"], agy_cfg["review"]);
        assert_eq!(cfg["defaults"], agy_cfg["defaults"]);
        assert_eq!(cfg["checkIn"], agy_cfg["checkIn"]);

        let fit_doc = build_agy_codex_preset_fit().expect("agy-codex fit card must build");
        assert_eq!(fit_doc["build"]["neon-med"]["verdict"], "first");
        assert_eq!(fit_doc["build"]["neon"]["verdict"], "ok");
        assert_eq!(fit_doc["build"]["astra"]["verdict"], "ok");
        assert_eq!(fit_doc["hard"]["astra"]["verdict"], "first");
        assert_eq!(fit_doc["hard"]["neon"]["verdict"], "ok");
        assert_eq!(fit_doc["design"]["astra"]["verdict"], "first");
        assert_eq!(fit_doc["design"]["carbon"]["verdict"], "ok");
        assert_eq!(fit_doc["review"]["neon-med"]["verdict"], "first");
        assert_eq!(fit_doc["review"]["hydrogen"]["verdict"], "ok");
        assert_eq!(fit_doc["review"]["astra"]["verdict"], "ok");

        // Static privacy guard: zero internal IPs, local paths, emails, or URLs.
        assert!(
            !contains_ipv4(RECOMMENDED_AGY_CODEX_PRESET_JSON),
            "preset must not contain IPv4 addresses"
        );
        for forbidden in ["/home/", "/Users/", "/mnt/", "~/", "@", "://", "\\"] {
            assert!(
                !RECOMMENDED_AGY_CODEX_PRESET_JSON.contains(forbidden),
                "preset must not contain {forbidden:?}"
            );
        }
    }

    #[test]
    fn has_configured_codex_home_requires_config_or_auth() {
        let tmp = std::env::temp_dir().join(format!(
            "rway-init-codex-home-test-{}-{}",
            std::process::id(),
            crate::common::epoch()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".codex/skills/rway")).unwrap();
        assert!(!has_configured_codex_home(&tmp));

        fs::write(tmp.join(".codex/config.toml"), "model = \"gpt-6.3-astra\"\n").unwrap();
        assert!(has_configured_codex_home(&tmp));

        fs::remove_file(tmp.join(".codex/config.toml")).unwrap();
        assert!(!has_configured_codex_home(&tmp));

        fs::write(tmp.join(".codex/auth.json"), "{}\n").unwrap();
        assert!(has_configured_codex_home(&tmp));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn export_sanitized_preset_allows_astra_and_blocks_private_leaks() {
        let dirty = json!({
            "maxActive": 6,
            "gpus": [{"id": "g0", "host": "192.168.1.9"}],
            "remote": {"host": "dev@10.0.0.8"},
            "models": {
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"},
                "astra": {"model": "codex/gpt-6.3-astra", "thinking": "high", "cost": "high", "baseUrl": "http://10.0.0.8:8080"},
                "carbon": {"model": "http://192.168.1.9/private-model", "thinking": "medium", "cost": "high"},
                "private_codex": {"model": "codex/private-internal", "thinking": "high"}
            },
            "tiers": {
                "scout": "neon-med",
                "review": "neon-med",
                "write": "neon-med"
            },
            "classModels": {
                "build": "neon-med",
                "hard": "astra",
                "design": "astra",
                "review": "neon-med"
            },
            "review": {
                "enabled": true,
                "model": "neon-med",
                "thinking": "medium",
                "rubric": "/mnt/private/rubric.md"
            },
            "defaults": {
                "worktree": true,
                "workdir": "/home/bob/repo"
            },
            "checkIn": "30m"
        });
        let exported = export_sanitized_preset(&dirty);
        let text = serde_json::to_string_pretty(&exported).unwrap();

        assert_eq!(exported["models"]["astra"]["model"], "codex/gpt-6.3-astra");
        assert_eq!(exported["models"]["astra"]["thinking"], "high");
        assert_eq!(exported["models"]["astra"]["cost"], "high");
        assert!(exported["models"]["astra"].get("baseUrl").is_none());
        assert!(exported["models"].get("carbon").is_none(), "IP/URL model value must be dropped");
        assert!(exported["models"].get("private_codex").is_none());
        assert_eq!(exported["classModels"]["hard"], "astra");
        assert_eq!(exported["classModels"]["design"], "astra");

        for forbidden in ["private_codex", "192.168.1.9", "10.0.0.8", "/mnt/private", "/home/bob", "maxActive", "baseUrl"] {
            assert!(!text.contains(forbidden), "leaked {forbidden} in exported preset: {text}");
        }
    }
}
