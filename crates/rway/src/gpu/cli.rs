//! CLI entrypoints and L0/L1/L2 rendering for `rway gpu`.

use crate::common::*;
use crate::gpu::config::{
    effective_exec_options, load_nodes_and_prefs, repo_remote_bridge, GpuNodeConfig,
};
use crate::gpu::probe::{self, NodeCheckResult};
use crate::gpu::router::{select_gpu, PickOutcome, PickRequest};
use crate::gpu::{
    evaluate_nodes, live_lane_tickets, set_admin_mode, status_cache_path, AdminMode, GpuNodeState,
    GpuNodeView, GPU_SUBCOMMANDS,
};
use crate::output;
use serde_json::{json, Value};
use std::env;
use std::path::PathBuf;

pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return list_cmd(&[]);
    };
    if first == "-h" || first == "--help" {
        crate::help::print(Some("gpu"));
        return Ok(0);
    }
    if first.starts_with('-') {
        return list_cmd(args);
    }
    match first.as_str() {
        "status" | "list" | "ls" => list_cmd(rest),
        "show" => show_cmd(rest),
        "pick" => pick_cmd(rest),
        "exec" => crate::gpu::exec::exec_cmd(rest),
        "drain" => admin_set_cmd(rest, AdminMode::Draining, "drain"),
        "disable" => admin_set_cmd(rest, AdminMode::Disabled, "disable"),
        "enable" | "undrain" => enable_cmd(rest),
        "check" => check_cmd(rest),
        other => Err(format!(
            "unknown gpu subcommand '{other}' (expected: {})",
            GPU_SUBCOMMANDS.join(", ")
        )),
    }
}

fn current_repo_top() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    git_top(&cwd)
}

fn take_arg(args: &[String], i: &mut usize, key: &str, inline: Option<&str>) -> Res<String> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("argument {key}: expected one argument"))
}

fn format_metrics(v: &GpuNodeView) -> String {
    if !v.online {
        return v
            .probe_error
            .as_deref()
            .map(|e| format!("离线({})", clip(e, 24)))
            .unwrap_or_else(|| "离线".into());
    }
    let mut parts = Vec::new();
    if let (Some(used), Some(total)) = (v.mem_used_mib, v.mem_total_mib) {
        let u_g = (used as f64) / 1024.0;
        let t_g = (total as f64) / 1024.0;
        parts.push(format!("{u_g:.1}/{t_g:.0}G"));
    } else if let Some(gb) = v.effective_vram_gb() {
        parts.push(format!("{gb}G"));
    }
    if let Some(u) = v.util_pct {
        parts.push(format!("{u}%"));
    }
    if let Some(t) = v.temp_c {
        if v.overheat {
            parts.push(format!("{t}°C!"));
        } else {
            parts.push(format!("{t}°C"));
        }
    }
    if let Some(p) = v.power_w {
        parts.push(format!("{p}W"));
    }
    if parts.is_empty() {
        "—".into()
    } else {
        parts.join(" ")
    }
}

fn format_tags_slice(v: &GpuNodeView) -> String {
    let mut parts = Vec::new();
    if !v.config.tags.is_empty() {
        let shown: Vec<&str> = v.config.tags.iter().take(3).map(String::as_str).collect();
        let mut s = shown.join(",");
        if v.config.tags.len() > 3 {
            s.push('…');
        }
        parts.push(s);
    }
    if let Some(ref sl) = v.config.slice {
        parts.push(sl.clone());
    } else if let Some(ref mm) = v.config.memory_max {
        parts.push(format!("mem≤{mm}"));
    }
    if parts.is_empty() {
        "—".into()
    } else {
        parts.join(" · ")
    }
}

fn format_occupant_next(v: &GpuNodeView) -> String {
    let cli = cli_name();
    match v.state {
        GpuNodeState::Disabled => {
            let r = v.admin_reason.as_deref().unwrap_or("已停用");
            format!("停用({r}) · {cli} gpu enable {}", v.config.id)
        }
        GpuNodeState::Attention => {
            if v.pci_mismatch {
                format!("PCI 失配 · {cli} gpu check {}", v.config.id)
            } else if v.overheat {
                format!("超温 · {cli} gpu show {}", v.config.id)
            } else {
                format!("异常 · {cli} gpu check {}", v.config.id)
            }
        }
        GpuNodeState::Draining => {
            let mut msg = if v.active_count > 0 {
                format!("排空(在跑 {})", v.active_count)
            } else {
                "排空中".into()
            };
            if let Some(ref u) = v.admin_until {
                msg.push_str(&format!(" 至 {}", clip(u, 16)));
            }
            format!("{msg} · {cli} gpu enable {}", v.config.id)
        }
        GpuNodeState::Active => {
            let first = v.tickets.iter().find(|t| t.running).or_else(|| v.tickets.first());
            let who = first
                .map(|t| {
                    if !t.work_id.is_empty() {
                        format!("{}/{}", t.work_id, clip(&t.run, 18))
                    } else if !t.run.is_empty() {
                        clip(&t.run, 24)
                    } else {
                        clip(&t.label, 24)
                    }
                })
                .unwrap_or_else(|| format!("active {}", v.active_count));
            if v.queued_count > 0 {
                format!("{who} (+{}排队)", v.queued_count)
            } else {
                who
            }
        }
        GpuNodeState::External => {
            let proc_desc = v
                .processes
                .iter()
                .max_by_key(|p| p.used_mib)
                .map(|p| {
                    let base = std::path::Path::new(&p.name)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&p.name);
                    format!("外部 {} ({:.1}G)", clip(base, 14), p.used_mib as f64 / 1024.0)
                })
                .unwrap_or_else(|| format!("外部 {:.1}G", v.external_used_mib as f64 / 1024.0));
            proc_desc
        }
        GpuNodeState::Ready => {
            format!("可用 · {cli} start --gpu {}", v.config.id)
        }
    }
}

fn list_cmd(args: &[String]) -> Res<i32> {
    let mut show_all = false;
    let mut cached_only = false;
    let mut json_mode = output::json_enabled();
    let mut filter_tags: Vec<String> = Vec::new();
    let mut min_vram_gb: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        match key {
            "--all" => show_all = true,
            "--cached" => cached_only = true,
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            "--tag" => {
                let v = take_arg(args, &mut i, "--tag", inline)?;
                filter_tags.push(v);
            }
            "--min-vram" => {
                let raw = take_arg(args, &mut i, "--min-vram", inline)?;
                let parsed = raw
                    .trim_end_matches("GB")
                    .trim_end_matches("gb")
                    .trim_end_matches('G')
                    .trim_end_matches('g')
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --min-vram value '{raw}' (expected GB integer)"))?;
                min_vram_gb = Some(parsed);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--all", "--tag", "--min-vram", "--cached", "--json"],
                    &format!("{} gpu status", cli_name()),
                ));
            }
        }
        i += 1;
    }

    let top = current_repo_top();
    let (nodes, _) = load_nodes_and_prefs(top.as_deref())?;
    let cli = cli_name();

    if nodes.is_empty() {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "configured": false,
                    "message": "未配置 GPU 节点",
                    "configPath": crate::config::user_path(),
                    "statusFile": status_cache_path(),
                    "gpus": [],
                }))
                .unwrap()
            );
        } else {
            println!(
                "未配置 GPU 节点（在 {} 中添加 gpus[]；云端弹性算力见 `{cli} colab status`）",
                crate::config::user_path().display()
            );
        }
        return Ok(0);
    }

    let now = epoch() as i64;
    let (all_views, last_error) = evaluate_nodes(&nodes, cached_only, now);

    let filtered: Vec<&GpuNodeView> = all_views
        .iter()
        .filter(|v| filter_tags.iter().all(|t| v.config.has_tag(t)))
        .filter(|v| {
            min_vram_gb.is_none_or(|min| v.effective_vram_gb().is_some_and(|g| g >= min))
        })
        .collect();

    let count_state = |st: GpuNodeState| filtered.iter().filter(|v| v.state == st).count();
    let ready_n = count_state(GpuNodeState::Ready);
    let active_n = count_state(GpuNodeState::Active);
    let external_n = count_state(GpuNodeState::External);
    let draining_n = count_state(GpuNodeState::Draining);
    let attention_n = count_state(GpuNodeState::Attention);
    let disabled_n = count_state(GpuNodeState::Disabled);

    let total_vram_gb: u64 = filtered
        .iter()
        .filter(|v| v.state != GpuNodeState::Disabled)
        .filter_map(|v| v.effective_vram_gb())
        .sum();
    let free_vram_gb: u64 = filtered
        .iter()
        .filter(|v| v.state == GpuNodeState::Ready)
        .filter_map(|v| {
            v.mem_free_mib
                .map(|m| m / 1024)
                .or_else(|| v.effective_vram_gb())
        })
        .sum();

    if json_mode {
        let doc = json!({
            "configured": true,
            "cached": cached_only,
            "total": filtered.len(),
            "counts": {
                "ready": ready_n,
                "active": active_n,
                "external": external_n,
                "draining": draining_n,
                "attention": attention_n,
                "disabled": disabled_n,
            },
            "freeVramGb": free_vram_gb,
            "totalVramGb": total_vram_gb,
            "lastError": last_error,
            "statusFile": status_cache_path(),
            "gpus": filtered.iter().map(|v| v.to_json()).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        return Ok(0);
    }

    // L0 summary header
    let mut summary_parts = vec![
        format!("GPU {} 张", filtered.len()),
        format!("空闲 {ready_n}"),
        format!("使用中 {active_n}"),
    ];
    if external_n > 0 {
        summary_parts.push(format!("外部占用 {external_n}"));
    }
    if draining_n > 0 {
        summary_parts.push(format!("排空中 {draining_n}"));
    }
    if attention_n > 0 {
        summary_parts.push(format!("异常 {attention_n}"));
    }
    if disabled_n > 0 {
        summary_parts.push(format!("已停用 {disabled_n}"));
    }
    summary_parts.push(format!("可用显存 {free_vram_gb}/{total_vram_gb}G"));
    if cached_only {
        summary_parts.push("缓存只读".into());
    }
    println!("{}", summary_parts.join(" · "));

    // L1 7-column compact table (fold disabled unless --all)
    let visible: Vec<&GpuNodeView> = filtered
        .iter()
        .copied()
        .filter(|v| show_all || v.state != GpuNodeState::Disabled)
        .collect();
    let folded_disabled = filtered.len().saturating_sub(visible.len());

    if !visible.is_empty() {
        println!(
            "{:<14} {:<12} {:<14} {:<8} {:<24} {:<22} OCCUPANT·NEXT",
            "ID", "HOST:IDX", "MODEL", "STATE", "METRICS", "TAGS·SLICE"
        );
        for v in &visible {
            println!(
                "{:<14} {:<12} {:<14} {:<8} {:<24} {:<22} {}",
                clip(&v.config.id, 14),
                clip(&v.config.host_display(), 12),
                clip(&v.short_name, 14),
                v.state.label_zh(),
                clip(&format_metrics(v), 24),
                clip(&format_tags_slice(v), 22),
                format_occupant_next(v),
            );
        }
    }
    if folded_disabled > 0 {
        println!("已折叠 {folded_disabled} 张已停用卡（加 --all 展开）");
    }
    let first_id = visible
        .first()
        .or_else(|| filtered.first())
        .map(|v| v.config.id.as_str())
        .unwrap_or("<id>");
    println!(
        "下一步：详情 `{cli} gpu show {first_id}` · 选卡 `{cli} gpu pick` · 体检 `{cli} gpu check`"
    );
    Ok(0)
}

fn show_cmd(args: &[String]) -> Res<i32> {
    let mut cached_only = false;
    let mut json_mode = output::json_enabled();
    let mut id: Option<String> = None;

    for a in args {
        match a.as_str() {
            "--cached" => cached_only = true,
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--cached", "--json"],
                    &format!("{} gpu show <id>", cli_name()),
                ));
            }
            _ => {
                if id.is_some() {
                    return Err(format!("usage: {} gpu show <id> [--cached] [--json]", cli_name()));
                }
                id = Some(a.clone());
            }
        }
    }
    let Some(id) = id else {
        return Err(format!("usage: {} gpu show <id> [--cached] [--json]", cli_name()));
    };

    let top = current_repo_top();
    let (nodes, _) = load_nodes_and_prefs(top.as_deref())?;
    if !nodes.iter().any(|n| n.id == id) {
        return Err(format!("GPU node '{id}' not found in user config gpus[]"));
    }
    let now = epoch() as i64;
    let (views, _) = evaluate_nodes(&nodes, cached_only, now);
    let view = views
        .into_iter()
        .find(|v| v.config.id == id)
        .ok_or_else(|| format!("GPU node '{id}' not found"))?;

    let cli = cli_name();
    let cfg_path = crate::config::user_path();
    let cache_path = status_cache_path();

    // Find active run's remote-output.log if present for L3 pointer
    let active_log_ptr: Option<PathBuf> = view.tickets.iter().find_map(|t| {
        if t.run.is_empty() {
            return None;
        }
        crate::runs::resolve(&t.run)
            .ok()
            .map(|r| r.join("remote-output.log"))
            .filter(|p| p.is_file())
    });

    if json_mode {
        let mut doc = view.to_json();
        doc["pointers"] = json!({
            "config": cfg_path,
            "statusCache": cache_path,
            "remoteOutputLog": active_log_ptr,
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        return Ok(0);
    }

    // L2 detailed card
    println!(
        "GPU {} · {} ({}) · 状态：{}",
        view.config.id,
        view.display_name(),
        view.config.host_display(),
        view.state.label_zh()
    );
    let pci_status = match (&view.config.pci_bus_id, &view.actual_pci_bus_id) {
        (Some(exp), Some(act)) if exp == act => format!("{exp}（已核验一致）"),
        (Some(exp), Some(act)) => format!("期望 {exp} ≠ 实测 {act}（失配！）"),
        (Some(exp), None) => format!("{exp}（未实测）"),
        (None, Some(act)) => format!("{act}（未在配置锁定 pciBusId）"),
        (None, None) => "未配置".into(),
    };
    println!("  PCI Bus ID：{pci_status}");
    if let Some(ref uuid) = view.uuid {
        println!("  UUID：{uuid}");
    }
    let mut spec_parts = Vec::new();
    if let Some(gb) = view.effective_vram_gb() {
        spec_parts.push(format!("显存 {gb}GB"));
    }
    if let Some(tf) = view.config.tflops_bf16 {
        spec_parts.push(format!("BF16 {tf:.0} TFLOPS"));
    }
    spec_parts.push(format!("并发上限 {}", view.config.max_concurrent));
    spec_parts.push(format!("告警温度 {}°C", view.config.temp_warn_c));
    println!("  规格：{}", spec_parts.join(" · "));

    if !view.config.tags.is_empty() {
        println!("  标签：{}", view.config.tags.join(", "));
    }
    if view.config.has_resource_limits() {
        let mut lims = Vec::new();
        if let Some(ref sl) = view.config.slice {
            lims.push(format!("slice={sl}"));
        }
        if let Some(ref mm) = view.config.memory_max {
            lims.push(format!("MemoryMax={mm}"));
        }
        if let Some(ref cq) = view.config.cpu_quota {
            lims.push(format!("CPUQuota={cq}"));
        }
        println!("  资源保护：{}", lims.join(" · "));
    }
    if view.admin_mode != AdminMode::Enabled {
        let mut line = format!("  运维状态：{}", view.admin_mode.as_str());
        if let Some(ref r) = view.admin_reason {
            line.push_str(&format!("（原因：{r}）"));
        }
        if let Some(ref u) = view.admin_until {
            line.push_str(&format!("，自动恢复：{u}"));
        }
        println!("{line}");
    }
    if let Some(ref note) = view.config.note {
        println!("  备注：{note}");
    }

    println!("  实时指标：{}", format_metrics(&view));
    if let Some(ref err) = view.probe_error {
        println!("  探测错误：{err}");
    }
    if !view.tickets.is_empty() {
        println!(
            "  {cli} 占用（在跑 {} / 排队 {}）：",
            view.active_count, view.queued_count
        );
        for t in &view.tickets {
            let role = if t.running { "running" } else { "queued" };
            let who = if !t.run.is_empty() {
                t.run.as_str()
            } else {
                t.label.as_str()
            };
            println!("    - [{role}] {who} (since {})", t.since);
        }
    }
    if !view.processes.is_empty() {
        println!("  NVML 计算进程（{} 个）：", view.processes.len());
        for p in &view.processes {
            println!("    - pid {} · {} MiB · {}", p.pid, p.used_mib, p.name);
        }
    }
    // L3 deterministic source pointers
    let mut ptrs = vec![
        format!("配置 {}", cfg_path.display()),
        format!("缓存 {}", cache_path.display()),
    ];
    if let Some(ref lp) = active_log_ptr {
        ptrs.push(format!("日志 {}", lp.display()));
    }
    println!("原文：{}", ptrs.join(" · "));
    println!(
        "下一步：`{cli} gpu check {}` · `{cli} start --gpu {} ...`",
        view.config.id, view.config.id
    );
    Ok(0)
}

fn pick_cmd(args: &[String]) -> Res<i32> {
    let mut req = PickRequest::default();
    let mut cached_only = false;
    let mut json_mode = output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        match key {
            "--gpu" => req.spec = Some(take_arg(args, &mut i, "--gpu", inline)?),
            "--tag" => req.tags.push(take_arg(args, &mut i, "--tag", inline)?),
            "--prefer" => req.prefer_tags.push(take_arg(args, &mut i, "--prefer", inline)?),
            "--min-vram" => {
                let raw = take_arg(args, &mut i, "--min-vram", inline)?;
                let parsed = raw
                    .trim_end_matches("GB")
                    .trim_end_matches("gb")
                    .trim_end_matches('G')
                    .trim_end_matches('g')
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --min-vram value '{raw}' (expected GB integer)"))?;
                req.min_vram_gb = Some(parsed);
            }
            "--exclude" => {
                let raw = take_arg(args, &mut i, "--exclude", inline)?;
                for part in raw.split(',') {
                    let t = part.trim();
                    if !t.is_empty() {
                        req.exclude.push(t.to_string());
                    }
                }
            }
            "--allow-shared" => req.allow_shared = true,
            "--cached" => cached_only = true,
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &[
                        "--gpu",
                        "--tag",
                        "--min-vram",
                        "--prefer",
                        "--exclude",
                        "--allow-shared",
                        "--cached",
                        "--json",
                    ],
                    &format!("{} gpu pick", cli_name()),
                ));
            }
        }
        i += 1;
    }

    let top = current_repo_top();
    let (nodes, repo_prefs) = load_nodes_and_prefs(top.as_deref())?;
    // Merge repo preferences when CLI didn't explicitly supply them
    if req.min_vram_gb.is_none() {
        req.min_vram_gb = repo_prefs.min_vram_gb;
    }
    for t in &repo_prefs.require_tags {
        if !req.tags.contains(t) {
            req.tags.push(t.clone());
        }
    }
    for t in &repo_prefs.prefer_tags {
        if !req.prefer_tags.contains(t) {
            req.prefer_tags.push(t.clone());
        }
    }

    let now = epoch() as i64;
    let (views, _) = evaluate_nodes(&nodes, cached_only, now);
    let outcome: PickOutcome = select_gpu(&views, &req);

    if let Some(ref sel) = outcome.selected {
        if json_mode {
            let doc = json!({
                "ok": true,
                "pinned": outcome.pinned,
                "selected": sel.to_json(),
                "env": {
                    "CUDA_DEVICE_ORDER": "PCI_BUS_ID",
                    "CUDA_VISIBLE_DEVICES": sel.config.gpu_index.to_string(),
                },
                "rejected": outcome.rejected.iter().map(|(id, r)| json!({"id": id, "reason": r})).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        } else {
            println!("ID={}", sel.config.id);
            println!("HOST={}", sel.config.host);
            println!("LOCAL={}", sel.config.is_local());
            println!("GPU_INDEX={}", sel.config.gpu_index);
            println!(
                "PCI_BUS_ID={}",
                sel.config.pci_bus_id.as_deref().unwrap_or("")
            );
            println!("CUDA_DEVICE_ORDER=PCI_BUS_ID");
            println!("CUDA_VISIBLE_DEVICES={}", sel.config.gpu_index);
            println!("SLICE={}", sel.config.slice.as_deref().unwrap_or(""));
            if let Some(ref mm) = sel.config.memory_max {
                println!("MEMORY_MAX={mm}");
            }
            if let Some(ref cq) = sel.config.cpu_quota {
                println!("CPU_QUOTA={cq}");
            }
        }
        return Ok(0);
    }

    if json_mode {
        let doc = json!({
            "ok": false,
            "selected": Value::Null,
            "rejected": outcome.rejected.iter().map(|(id, r)| json!({"id": id, "reason": r})).collect::<Vec<_>>(),
            "colabHint": format!("{} colab pick", cli_name()),
            "message": outcome.format_failure(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
    } else {
        eprintln!("{}", outcome.format_failure());
    }
    Ok(1)
}

fn admin_set_cmd(args: &[String], mode: AdminMode, verb: &str) -> Res<i32> {
    let mut id: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut json_mode = output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        match key {
            "--reason" => reason = Some(take_arg(args, &mut i, "--reason", inline)?),
            "--until" => until_raw = Some(take_arg(args, &mut i, "--until", inline)?),
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--until", "--json"],
                    &format!("{} gpu {verb} <id>", cli_name()),
                ));
            }
            _ => {
                if id.is_some() {
                    return Err(format!(
                        "usage: {} gpu {verb} <id> --reason \"<原因>\" [--until <4h|ISO>] [--json]",
                        cli_name()
                    ));
                }
                id = Some(a.clone());
            }
        }
        i += 1;
    }

    let cli = cli_name();
    let Some(id) = id else {
        return Err(format!(
            "usage: {cli} gpu {verb} <id> --reason \"<原因>\" [--until <4h|ISO>] [--json]"
        ));
    };
    let Some(reason) = reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty()) else {
        return Err(format!(
            "gpu {verb} requires --reason \"<原因>\" (e.g. {cli} gpu {verb} {id} --reason \"维护窗口\")"
        ));
    };

    let top = current_repo_top();
    let (nodes, _) = load_nodes_and_prefs(top.as_deref())?;
    let node = nodes
        .iter()
        .find(|n| n.id == id)
        .ok_or_else(|| format!("GPU node '{id}' not found in user config gpus[]"))?;

    let now = epoch() as i64;
    let until_iso = match until_raw {
        Some(raw) => Some(crate::work::parse_time_spec(&raw, now)?),
        None => None,
    };

    let entry = set_admin_mode(&id, mode, &reason, until_iso.clone())?;
    let active_tickets = live_lane_tickets(&id, node.max_concurrent);
    let running_runs: Vec<String> = active_tickets
        .iter()
        .filter(|t| t.running && !t.run.is_empty())
        .map(|t| t.run.clone())
        .collect();

    if json_mode {
        let doc = json!({
            "ok": true,
            "id": id,
            "mode": mode.as_str(),
            "reason": reason,
            "until": until_iso,
            "entry": entry.map(|e| e.to_json()),
            "activeRuns": running_runs,
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        return Ok(0);
    }

    let verb_zh = match mode {
        AdminMode::Draining => "排空中 (draining)",
        AdminMode::Disabled => "已停用 (disabled)",
        AdminMode::Enabled => "已启用 (enabled)",
    };
    let until_note = until_iso
        .as_deref()
        .map(|u| format!("，将于 {u} 自动恢复"))
        .unwrap_or_default();
    println!("GPU {id} 已设为 {verb_zh}（原因：{reason}{until_note}）");
    if mode == AdminMode::Disabled && !running_runs.is_empty() {
        for r in &running_runs {
            println!("注意：该卡仍有在跑任务 {r}（未强制终止）；如需立即停机请执行：`{cli} stop {r}`");
        }
    }
    println!("恢复接活：`{cli} gpu enable {id}`");
    Ok(0)
}

fn enable_cmd(args: &[String]) -> Res<i32> {
    let mut id: Option<String> = None;
    let mut json_mode = output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    &format!("{} gpu enable <id>", cli_name()),
                ));
            }
            _ => {
                if id.is_some() {
                    return Err(format!("usage: {} gpu enable <id> [--json]", cli_name()));
                }
                id = Some(a.clone());
            }
        }
    }
    let Some(id) = id else {
        return Err(format!("usage: {} gpu enable <id> [--json]", cli_name()));
    };
    let top = current_repo_top();
    let (nodes, _) = load_nodes_and_prefs(top.as_deref())?;
    let node = nodes
        .iter()
        .find(|n| n.id == id)
        .ok_or_else(|| format!("GPU node '{id}' not found in user config gpus[]"))?;

    set_admin_mode(&id, AdminMode::Enabled, "", None)?;

    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "id": id,
                "mode": "enabled",
                "configEnabled": node.enabled,
            }))
            .unwrap()
        );
        return Ok(0);
    }

    if !node.enabled {
        println!(
            "GPU {id} 已清除运行态停用/排空标记，但 config.json 中仍为 enabled=false"
        );
    } else {
        println!("GPU {id} 已恢复接活 (enabled)");
    }
    Ok(0)
}

fn check_cmd(args: &[String]) -> Res<i32> {
    let mut id: Option<String> = None;
    let mut json_mode = output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    &format!("{} gpu check [<id>]", cli_name()),
                ));
            }
            _ => {
                if id.is_some() {
                    return Err(format!("usage: {} gpu check [<id>] [--json]", cli_name()));
                }
                id = Some(a.clone());
            }
        }
    }

    let top = current_repo_top();
    let (nodes, repo_prefs) = load_nodes_and_prefs(top.as_deref())?;
    let bridge = repo_remote_bridge(top.as_deref());
    let cli = cli_name();

    if nodes.is_empty() {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "configured": false,
                    "checks": [],
                }))
                .unwrap()
            );
        } else {
            println!("{cli} gpu check: 未配置 GPU 节点 (gpus[])");
        }
        return Ok(0);
    }

    let targets: Vec<&GpuNodeConfig> = if let Some(ref want) = id {
        let Some(node) = nodes.iter().find(|n| &n.id == want) else {
            return Err(format!("GPU node '{want}' not found in user config gpus[]"));
        };
        vec![node]
    } else {
        nodes.iter().collect()
    };

    let now = epoch() as i64;
    let admin = crate::gpu::load_admin_state(now);

    let active_targets: Vec<GpuNodeConfig> = targets
        .iter()
        .filter(|n| {
            id.is_some()
                || (n.enabled
                    && !admin
                        .get(&n.id)
                        .is_some_and(|e| e.mode == AdminMode::Disabled))
        })
        .map(|n| (*n).clone())
        .collect();
    let host_probes = probe::probe_hosts(&active_targets);

    let mut results: Vec<NodeCheckResult> = Vec::with_capacity(targets.len());
    for node in &targets {
        let is_disabled = !node.enabled
            || admin
                .get(&node.id)
                .is_some_and(|e| e.mode == AdminMode::Disabled);
        if id.is_none() && is_disabled {
            results.push(NodeCheckResult {
                id: node.id.clone(),
                host: node.host.clone(),
                is_local: node.is_local(),
                gpu_index: node.gpu_index,
                skipped: true,
                ok: true,
                nvidia_smi_ok: false,
                pci_ok: false,
                expected_pci: node.pci_bus_id.clone(),
                actual_pci: None,
                gpu_name: None,
                transport_ok: false,
                programs_ok: false,
                systemd_checked: false,
                systemd_ok: false,
                errors: Vec::new(),
            });
            continue;
        }
        let (programs, _, _, _) = effective_exec_options(node, &repo_prefs, bridge.as_ref());
        let hp = host_probes.get(&node.host);
        results.push(probe::check_node(node, &programs, hp));
    }

    let all_ok = results.iter().all(|r| r.ok);

    if json_mode {
        let doc = json!({
            "ok": all_ok,
            "configured": true,
            "checks": results.iter().map(NodeCheckResult::to_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
    } else {
        for r in &results {
            if r.skipped {
                println!("{cli} gpu check: {} ({}) skipped (disabled)", r.id, r.host);
                continue;
            }
            if r.ok {
                let mut tags = vec!["nvidia-smi"];
                if r.expected_pci.is_some() {
                    tags.push("pci");
                }
                if !r.is_local {
                    tags.push("ssh+rsync+programs");
                }
                if r.systemd_checked {
                    tags.push("systemd-run");
                }
                let pci_txt = r.actual_pci.as_deref().unwrap_or("—");
                println!(
                    "{cli} gpu check: {} ({}:{}) ok [{}] · PCI {pci_txt}",
                    r.id,
                    r.host,
                    r.gpu_index,
                    tags.join(" + ")
                );
            } else {
                println!(
                    "{cli} gpu check: {} ({}:{}) FAIL · {}",
                    r.id,
                    r.host,
                    r.gpu_index,
                    r.errors.join("; ")
                );
            }
        }
    }

    if all_ok {
        Ok(0)
    } else {
        Ok(75)
    }
}
