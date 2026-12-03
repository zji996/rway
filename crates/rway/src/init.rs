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

/// Build the sanitized recommended `agy` strategy config.json.
/// When `available_models` is non-empty, optional `sonnet`/`opus` aliases are kept only if
/// the account's catalog exposes matching model families; core routing aliases (`neon`,
/// `neon-med`, `carbon`, `hydrogen`) are always preserved so tiers/review/classModels stay valid.
pub fn build_agy_preset_config(available_models: Option<&[AgyModelEntry]>) -> Value {
    let mut models = serde_json::Map::new();
    models.insert(
        "neon".into(),
        json!({"model": "agy/gemini-4-neon", "thinking": "high", "cost": "main"}),
    );
    models.insert(
        "neon-med".into(),
        json!({"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"}),
    );
    models.insert(
        "carbon".into(),
        json!({"model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high"}),
    );
    models.insert(
        "hydrogen".into(),
        json!({"model": "agy/gemini-4-hydrogen", "thinking": "high", "cost": "low"}),
    );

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
    if include_sonnet {
        models.insert(
            "sonnet".into(),
            json!({"model": "agy/claude-sonnet-5-5", "thinking": "high", "cost": "high"}),
        );
    }
    if include_opus {
        models.insert(
            "opus".into(),
            json!({"model": "agy/claude-opus-5-5", "thinking": "high", "cost": "high"}),
        );
    }

    json!({
        "models": Value::Object(models),
        "thinking": "high",
        "tiers": {
            "scout": "neon-med",
            "review": "neon",
            "write": "neon",
        },
        "classModels": {
            "design": "carbon",
        },
        "review": {
            "enabled": true,
            "model": "hydrogen",
            "thinking": "high",
        },
        "defaults": {
            "worktree": true,
        },
        "checkIn": "30m",
    })
}

/// Build the baseline suitability card (`fit.json`) matching the recommended `agy` preset
/// so `rway tiers` reports zero missing-fit hints out of the box.
pub fn build_agy_preset_fit() -> Res<Value> {
    let mut card = json!({});
    fit::set(
        &mut card,
        "build",
        "neon",
        "first",
        "推荐预设：主力按规格实现、改代码与补测试",
        None,
    )?;
    fit::set(
        &mut card,
        "hard",
        "neon",
        "first",
        "推荐预设：并发时序、账本与疑难根因排查首选",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        "hydrogen",
        "first",
        "推荐预设：写任务交付自动只读审查默认模型，高召回低消耗",
        None,
    )?;
    fit::set(
        &mut card,
        "review",
        "neon",
        "ok",
        "推荐预设：显式 review 档跨文件深度核查主力",
        None,
    )?;
    fit::set(
        &mut card,
        "design",
        "carbon",
        "first",
        "推荐预设：架构方案、界面与信息设计稿首选（--class design）",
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

pub fn write_agy_preset(
    reset_preset: bool,
    available_models: Option<&[AgyModelEntry]>,
    dry_run: bool,
) -> Res<PresetWriteReport> {
    let cfg_path = config::user_path();
    let fit_path = fit::path();

    let cfg_doc = build_agy_preset_config(available_models);
    config::validate(&cfg_doc, &cfg_path, false)?;
    let fit_doc = build_agy_preset_fit()?;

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
            format!("{}\n", serde_json::to_string_pretty(&cfg_doc).unwrap()),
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
            format!("{}\n", serde_json::to_string_pretty(&fit_doc).unwrap()),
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
        "usage: {cli} init [--auto] [--yes] [--preset agy] [--reset-preset] [--no-probe] [--dry-run] [--import-agy-swap] [--agy-bin PATH] [--json]\n\n\
         Initialize {cli} on a fresh machine with zero guesswork:\n\
         \x20 - Detect/import existing `agy` login (disk ~/.gemini or desktop Keyring/Keychain/ADC)\n\
         \x20 - Write the recommended `agy` routing preset (`config.json` + `fit.json`) without overwriting existing user config\n\
         \x20 - Never creates `~/.rpi` or requires Pi/rpi when `agy` is available\n\n\
         Options:\n\
         \x20 --auto             Non-interactive idempotent mode (called by install.sh)\n\
         \x20 --yes              Accept recommended defaults without prompting\n\
         \x20 --preset agy       Explicitly apply the recommended agy strategy preset\n\
         \x20 --reset-preset     Backup existing config.json to config.json.bak and rewrite preset\n\
         \x20 --no-probe         Skip the lightweight post-init write-tier probe\n\
         \x20 --import-agy-swap  Import legacy ~/.gemini/agy-swap vault and enable auto mode when >=2 slots\n\
         \x20 --agy-bin PATH     Explicit path to executable `agy`\n\
         \x20 --dry-run          Show planned actions without modifying any files\n\
         \x20 --json             Print structured JSON summary"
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
        "{cli} init [--auto] [--yes] [--preset agy] [--reset-preset] [--no-probe] [--dry-run] [--import-agy-swap] [--agy-bin PATH] [--json]"
    );
    let (pos, flags, kv) = parse_simple(
        &usage,
        args,
        &[
            "--auto",
            "--yes",
            "--reset-preset",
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
    let no_probe = has(&flags, "--no-probe");
    let dry_run = has(&flags, "--dry-run");
    let import_agy_swap = has(&flags, "--import-agy-swap");
    let json_out = has(&flags, "--json") || crate::output::json_enabled();
    let preset = value(&kv, "--preset");
    if let Some(p) = preset {
        if p != "agy" {
            return Err(format!("unknown preset {p:?} (supported: agy)"));
        }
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
            // agy not installed; check if Pi already has configured models as optional fallback.
            let pi_available = !agents::pi_models().is_empty();
            account_status = if pi_available { "pi_fallback" } else { "no_backend" };
            account_detail = if pi_available {
                format!("未检测到 agy，检测到已配置的 Pi 模型；可用 `{cli} tiers` 配置或安装 agy 后运行 `{cli} init`")
            } else {
                format!("未检测到 agy；安装 agy 后运行 `{cli} init` 即可开箱使用")
            };
        }
    }

    // Step 2: Generate recommended config.json + fit.json when preset=agy or agy is present.
    let should_apply_preset = preset == Some("agy")
        || agy_available
        || matches!(
            account_status,
            "imported" | "host_mode" | "dry_run_host" | "logged_in" | "existing" | "selected" | "imported_agy_swap"
        );
    let preset_report = if should_apply_preset {
        write_agy_preset(reset_preset, probed_models.as_deref(), dry_run)?
    } else {
        PresetWriteReport {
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
        }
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
    let policy_line = match preset_report.config_action {
        "written" | "reset" => {
            "write=neon / scout=neon-med / auto-review=hydrogen / design=carbon（已写入推荐预设）".to_string()
        }
        "dry_run" => {
            "将写入推荐预设（write=neon / scout=neon-med / auto-review=hydrogen / design=carbon）".to_string()
        }
        "kept" => "保留已有用户配置（未覆盖）".to_string(),
        _ => format!("暂未写入（可运行 `{cli} init --preset agy`）"),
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
}
