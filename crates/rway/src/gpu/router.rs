//! GPU selection (`pick`), launch/reply binding, local `_gpu` execution, and
//! same-host dynamic remote GPU slot acquisition.

use crate::common::*;
use crate::gpu::config::{
    effective_exec_options, normalize_pci_bus_id, parse_nodes, parse_repo_gpu, repo_remote_bridge,
    GpuNodeConfig, DEFAULT_MAX_CONCURRENT,
};
use crate::gpu::{
    evaluate_nodes, gpu_lane_dir, load_admin_state, probe, AdminMode, GpuNodeState, GpuNodeView,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct PickRequest {
    pub spec: Option<String>,
    pub tags: Vec<String>,
    pub min_vram_gb: Option<u64>,
    pub prefer_tags: Vec<String>,
    pub exclude: Vec<String>,
    pub allow_shared: bool,
    pub local_only: bool,
    pub allow_busy_pinned: bool,
}

#[derive(Debug, Clone)]
pub struct PickOutcome {
    pub selected: Option<GpuNodeView>,
    pub pinned: bool,
    pub rejected: Vec<(String, String)>,
    pub same_host_siblings: Vec<GpuNodeConfig>,
    pub colab_hint: String,
}

impl PickOutcome {
    pub fn format_failure(&self) -> String {
        let mut lines = vec!["没有可用的自有 GPU 槽位：".to_string()];
        if self.rejected.is_empty() {
            lines.push("  (未配置任何 GPU 节点；请在用户 config.json 添加 gpus[])".into());
        } else {
            for (id, reason) in &self.rejected {
                lines.push(format!("  - {id}: {reason}"));
            }
        }
        lines.push(self.colab_hint.clone());
        lines.join("\n")
    }
}

pub fn colab_fallback_hint() -> String {
    format!("如需云端弹性算力：{} colab pick", cli_name())
}

fn check_vram_requirement(view: &GpuNodeView, min_vram_gb: u64) -> Option<String> {
    if let Some(total_gb) = view.effective_vram_gb() {
        if total_gb < min_vram_gb {
            return Some(format!("总显存不足 ({total_gb}GB < {min_vram_gb}GB)"));
        }
    }
    if let Some(free_mib) = view.mem_free_mib {
        // Allow ~5% / 512 MiB driver reserve overhead on idle cards (e.g. 20GB card with ~19.8GB free).
        let threshold_mib = min_vram_gb.saturating_mul(1024).saturating_sub(768);
        if free_mib < threshold_mib {
            return Some(format!(
                "实时剩余显存不足 ({free_mib} MiB < {min_vram_gb}GB)"
            ));
        }
    }
    None
}

/// Pure deterministic GPU selector.
/// Tie-breaker strictly respects `config.json` `gpus[]` array order (`config_order`).
pub fn select_gpu(views: &[GpuNodeView], req: &PickRequest) -> PickOutcome {
    let colab_hint = colab_fallback_hint();
    let spec_raw = req.spec.as_deref().unwrap_or("auto").trim();
    let spec = if spec_raw.is_empty() { "auto" } else { spec_raw };

    // Exact node ID match -> hard-pinned to that single card.
    let pinned = spec != "auto" && views.iter().any(|v| v.config.id == spec);

    let mut rejected: Vec<(String, String)> = Vec::new();
    let mut eligible: Vec<(&GpuNodeView, usize)> = Vec::new();

    for view in views {
        let id = &view.config.id;
        if req.exclude.iter().any(|e| e == id) {
            rejected.push((id.clone(), "在排除列表中 (--exclude)".into()));
            continue;
        }
        if pinned {
            if id != spec {
                continue;
            }
        } else if spec != "auto" && !view.config.has_tag(spec) {
            rejected.push((id.clone(), format!("不匹配目标/标签 '{spec}'")));
            continue;
        }
        if req.local_only && !view.config.is_local() {
            rejected.push((id.clone(), "--no-remote 禁用远端节点".into()));
            continue;
        }
        if view.admin_mode == AdminMode::Disabled || view.state == GpuNodeState::Disabled {
            let reason = view
                .admin_reason
                .as_deref()
                .map(|r| format!("已停用 ({r})"))
                .unwrap_or_else(|| "已停用".into());
            rejected.push((id.clone(), reason));
            continue;
        }
        if view.admin_mode == AdminMode::Draining || view.state == GpuNodeState::Draining {
            let reason = view
                .admin_reason
                .as_deref()
                .map(|r| format!("排空中 ({r})"))
                .unwrap_or_else(|| "排空中".into());
            rejected.push((id.clone(), reason));
            continue;
        }
        if !view.online {
            let err = view
                .probe_error
                .as_deref()
                .unwrap_or("离线或无法探测");
            rejected.push((id.clone(), format!("离线/探测失败: {err}")));
            continue;
        }
        if view.pci_mismatch {
            rejected.push((
                id.clone(),
                format!(
                    "PCI Bus ID 失配 (期望 {}，实测 {})",
                    view.config.pci_bus_id.as_deref().unwrap_or("?"),
                    view.actual_pci_bus_id.as_deref().unwrap_or("?")
                ),
            ));
            continue;
        }
        if view.overheat {
            rejected.push((
                id.clone(),
                format!(
                    "温度过高 ({}°C >= 阈值 {}°C)",
                    view.temp_c.unwrap_or(0),
                    view.config.temp_warn_c
                ),
            ));
            continue;
        }
        let missing_tag = req.tags.iter().find(|t| !view.config.has_tag(t));
        if let Some(tag) = missing_tag {
            rejected.push((id.clone(), format!("缺少必需标签 '{tag}'")));
            continue;
        }
        if let Some(min_gb) = req.min_vram_gb {
            if let Some(vram_err) = check_vram_requirement(view, min_gb) {
                rejected.push((id.clone(), vram_err));
                continue;
            }
        }
        if view.active_count >= view.config.max_concurrent && !(pinned && req.allow_busy_pinned) {
            rejected.push((
                id.clone(),
                format!(
                    "槽位已满 ({}/{})",
                    view.active_count, view.config.max_concurrent
                ),
            ));
            continue;
        }
        if !req.allow_shared && view.has_external_heavy {
            rejected.push((
                id.clone(),
                format!(
                    "外部进程占用显存 (已用 {} MiB / 剩余 {} MiB；加 --allow-shared 可共享)",
                    view.external_used_mib,
                    view.mem_free_mib.unwrap_or(0)
                ),
            ));
            continue;
        }

        let prefer_hits = req
            .prefer_tags
            .iter()
            .filter(|t| view.config.has_tag(t))
            .count();
        eligible.push((view, prefer_hits));
    }

    if eligible.is_empty() {
        if spec != "auto" && !pinned && views.iter().all(|v| !v.config.has_tag(spec)) && !views.is_empty() {
            rejected.insert(
                0,
                (
                    spec.to_string(),
                    format!("未找到匹配的 GPU ID 或标签 '{spec}'"),
                ),
            );
        }
        return PickOutcome {
            selected: None,
            pinned,
            rejected,
            same_host_siblings: Vec::new(),
            colab_hint,
        };
    }

    // Priority:
    // 1. Empty rway slot first (active_count == 0)
    // 2. More preferTags hits
    // 3. Coarse utilization bucket (0..9% tied -> config_order decides)
    // 4. `config.json` `gpus[]` array order (Controller Decision #1)
    eligible.sort_by(|(a, a_pref), (b, b_pref)| {
        let a_busy = usize::from(a.active_count > 0);
        let b_busy = usize::from(b.active_count > 0);
        a_busy
            .cmp(&b_busy)
            .then_with(|| b_pref.cmp(a_pref))
            .then_with(|| (a.util_pct.unwrap_or(0) / 10).cmp(&(b.util_pct.unwrap_or(0) / 10)))
            .then_with(|| a.config.config_order.cmp(&b.config.config_order))
    });

    let chosen = eligible[0].0.clone();

    // Controller Decision #2: when NOT hard-pinned to a single card ID and landed on a
    // multi-GPU remote host, collect eligible same-host sibling slots so `_remote` can
    // dynamically grab an idle sibling slot on the same host if the primary slot is busy.
    let same_host_siblings = if !pinned && !chosen.config.is_local() {
        views
            .iter()
            .filter(|v| {
                v.config.host == chosen.config.host
                    && v.config.id != chosen.config.id
                    && v.config.enabled
                    && !req.exclude.iter().any(|e| e == &v.config.id)
                    && (spec == "auto" || v.config.has_tag(spec))
                    && req.tags.iter().all(|t| v.config.has_tag(t))
                    && req
                        .min_vram_gb
                        .is_none_or(|min_gb| v.effective_vram_gb().is_none_or(|g| g >= min_gb))
            })
            .map(|v| v.config.clone())
            .collect()
    } else {
        Vec::new()
    };

    PickOutcome {
        selected: Some(chosen),
        pinned,
        rejected,
        same_host_siblings,
        colab_hint,
    }
}

#[derive(Debug, Clone)]
pub struct BoundGpu {
    pub meta_gpu: Value,
    pub meta_remote: Option<Value>,
    pub local_cuda_env: Option<(String, String)>,
    pub echo_line: String,
}

fn sibling_to_json(node: &GpuNodeConfig) -> Value {
    json!({
        "id": node.id,
        "host": node.host,
        "gpuIndex": node.gpu_index,
        "pciBusId": node.pci_bus_id,
        "maxConcurrent": node.max_concurrent,
        "slice": node.slice,
        "memoryMax": node.memory_max,
        "cpuQuota": node.cpu_quota,
    })
}

pub fn build_bound_gpu(
    node: &GpuNodeConfig,
    vram_gb: Option<u64>,
    pinned: bool,
    same_host_siblings: &[GpuNodeConfig],
    cfg_value: &Value,
    repo_top: Option<&Path>,
) -> BoundGpu {
    let repo_prefs = parse_repo_gpu(&cfg_value["gpu"]);
    let bridge = repo_remote_bridge(repo_top);
    let (programs, light, max_light, forward_env) =
        effective_exec_options(node, &repo_prefs, bridge.as_ref());

    let siblings_json: Vec<Value> = same_host_siblings.iter().map(sibling_to_json).collect();
    let vram_eff = vram_gb.or(node.vram_gb);

    let meta_gpu = json!({
        "id": node.id,
        "host": node.host,
        "local": node.is_local(),
        "gpuIndex": node.gpu_index,
        "pciBusId": node.pci_bus_id,
        "name": node.name,
        "vramGb": vram_eff,
        "maxConcurrent": node.max_concurrent,
        "slice": node.slice,
        "memoryMax": node.memory_max,
        "cpuQuota": node.cpu_quota,
        "root": node.root,
        "profile": node.profile,
        "programs": programs,
        "light": light,
        "maxLight": max_light,
        "forwardEnv": forward_env,
        "pinned": pinned,
        "sameHostSiblings": siblings_json,
    });

    let echo_tag = match (node.is_local(), vram_eff) {
        (true, Some(g)) => format!("〔本机 {g}G〕"),
        (true, None) => "〔本机〕".to_string(),
        (false, Some(g)) => format!("〔{g}G〕"),
        (false, None) => String::new(),
    };
    let echo_line = format!("GPU:{}{}", node.id, echo_tag);

    if node.is_local() {
        BoundGpu {
            meta_gpu,
            meta_remote: None,
            local_cuda_env: Some(("PCI_BUS_ID".to_string(), node.gpu_index.to_string())),
            echo_line,
        }
    } else {
        let mut rem = json!({
            "host": node.host,
            "root": node.root,
            "programs": programs,
            "maxHeavy": node.max_concurrent,
            "maxHeavyExplicit": true,
            "maxLight": max_light,
            "light": light,
            "forwardEnv": forward_env,
            "gpuNodeId": node.id,
            "gpuIndex": node.gpu_index,
            "gpuPinned": pinned,
        });
        if let Some(ref prof) = node.profile {
            rem["profile"] = json!(prof);
        }
        if let Some(ref sl) = node.slice {
            rem["slice"] = json!(sl);
        }
        if let Some(ref mm) = node.memory_max {
            rem["memoryMax"] = json!(mm);
        }
        if let Some(ref cq) = node.cpu_quota {
            rem["cpuQuota"] = json!(cq);
        }
        if let Some(ref pci) = node.pci_bus_id {
            rem["gpuPciBusId"] = json!(pci);
        }
        BoundGpu {
            meta_gpu,
            meta_remote: Some(rem),
            local_cuda_env: None,
            echo_line,
        }
    }
}

/// Resolve GPU binding at `start` / `run` launch time.
/// Returns `Ok(None)` when no GPU is requested or configured, leaving legacy `remote.host` untouched.
pub fn resolve_launch_gpu(
    cli_gpu: Option<&str>,
    no_gpu: bool,
    no_remote: bool,
    read_only: bool,
    cfg_value: &Value,
    repo_top: Option<&Path>,
) -> Res<Option<BoundGpu>> {
    let env_off = crate::common::setting_opt("GPU")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "none" | "false"));
    if no_gpu || env_off {
        return Ok(None);
    }
    if let Some(raw) = cli_gpu {
        let trimmed = raw.trim();
        if matches!(trimmed, "off" | "none") {
            return Ok(None);
        }
    }

    let repo_prefs = parse_repo_gpu(&cfg_value["gpu"]);
    let effective_spec: Option<String> = if let Some(s) = cli_gpu {
        Some(s.trim().to_string())
    } else if !read_only && !repo_prefs.disabled {
        match repo_prefs.default_spec.as_deref() {
            Some("off" | "none" | "") | None => None,
            Some(spec) => Some(spec.to_string()),
        }
    } else {
        None
    };

    let Some(spec) = effective_spec else {
        return Ok(None);
    };

    let nodes = parse_nodes(&cfg_value["gpus"]);
    if nodes.is_empty() {
        return Err(format!(
            "--gpu {spec}: 未在用户配置 (~/.config/delegate/config.json) 中配置 gpus[]\n{}",
            colab_fallback_hint()
        ));
    }

    let now = epoch() as i64;
    let (views, _) = evaluate_nodes(&nodes, false, now);

    // If the user explicitly pinned a remote node AND passed `--no-remote`, fail clearly.
    if no_remote {
        if let Some(pinned_view) = views.iter().find(|v| v.config.id == spec) {
            if !pinned_view.config.is_local() {
                return Err(format!(
                    "--no-remote cannot be combined with remote GPU node '{spec}' (host: {})",
                    pinned_view.config.host
                ));
            }
        }
    }

    let req = PickRequest {
        spec: Some(spec),
        tags: repo_prefs.require_tags.clone(),
        min_vram_gb: repo_prefs.min_vram_gb,
        prefer_tags: repo_prefs.prefer_tags.clone(),
        exclude: Vec::new(),
        allow_shared: false,
        local_only: no_remote,
        allow_busy_pinned: true,
    };
    let outcome = select_gpu(&views, &req);
    let Some(chosen) = outcome.selected else {
        return Err(outcome.format_failure());
    };

    Ok(Some(build_bound_gpu(
        &chosen.config,
        chosen.effective_vram_gb(),
        outcome.pinned,
        &outcome.same_host_siblings,
        cfg_value,
        repo_top,
    )))
}

pub enum ReplyGpuResolution {
    Disabled,
    Unchanged,
    Bound(BoundGpu),
}

/// Resolve GPU binding for `reply`:
/// - `--no-gpu`: disables GPU (restores base env)
/// - `--gpu <spec>`: explicitly migrates to new GPU
/// - omitted: inherits parent run's bound GPU (failing closed if node was removed or disabled)
pub fn resolve_reply_gpu(
    parent_meta: &Value,
    cli_gpu: Option<&str>,
    no_gpu: bool,
    no_remote: bool,
    cfg_value: &Value,
    repo_top: Option<&Path>,
) -> Res<ReplyGpuResolution> {
    let env_off = crate::common::setting_opt("GPU")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "none" | "false"));
    if no_gpu
        || env_off
        || cli_gpu.is_some_and(|s| matches!(s.trim(), "off" | "none"))
    {
        return Ok(ReplyGpuResolution::Disabled);
    }

    if let Some(spec) = cli_gpu {
        let bound = resolve_launch_gpu(Some(spec), false, no_remote, false, cfg_value, repo_top)?
            .ok_or_else(|| "failed to resolve GPU".to_string())?;
        return Ok(ReplyGpuResolution::Bound(bound));
    }

    if !parent_meta["gpu"].is_object() {
        return Ok(ReplyGpuResolution::Unchanged);
    }

    let parent_id = s(&parent_meta["gpu"], "id");
    if parent_id.is_empty() {
        return Ok(ReplyGpuResolution::Unchanged);
    }
    let parent_local = b(&parent_meta["gpu"], "local");
    if no_remote && !parent_local {
        return Err(format!(
            "--no-remote conflicts with inherited remote GPU '{parent_id}'; pass --no-gpu or --gpu local"
        ));
    }

    let nodes = parse_nodes(&cfg_value["gpus"]);
    let Some(node) = nodes.into_iter().find(|n| n.id == parent_id) else {
        return Err(format!(
            "继承的 GPU 节点 '{parent_id}' 已不在用户配置 gpus[] 中；请显式指定 `{} reply --gpu <新卡>` 或 `--no-gpu`",
            cli_name()
        ));
    };
    let now = epoch() as i64;
    let admin = load_admin_state(now);
    let disabled = !node.enabled
        || admin
            .get(&node.id)
            .is_some_and(|e| e.mode == AdminMode::Disabled);
    if disabled {
        return Err(format!(
            "继承的 GPU 节点 '{parent_id}' 当前已停用；请显式指定 `{} reply --gpu <新卡>` 或 `--no-gpu`",
            cli_name()
        ));
    }

    let pinned = b(&parent_meta["gpu"], "pinned");
    let all_nodes = parse_nodes(&cfg_value["gpus"]);
    let siblings: Vec<GpuNodeConfig> = if !pinned && !node.is_local() {
        let prev_sib_ids: Vec<String> = parent_meta["gpu"]["sameHostSiblings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        all_nodes
            .into_iter()
            .filter(|n| n.host == node.host && n.id != node.id && n.enabled && (prev_sib_ids.is_empty() || prev_sib_ids.contains(&n.id)))
            .collect()
    } else {
        Vec::new()
    };

    let bound = build_bound_gpu(
        &node,
        parent_meta["gpu"]["vramGb"].as_u64(),
        pinned,
        &siblings,
        cfg_value,
        repo_top,
    );
    Ok(ReplyGpuResolution::Bound(bound))
}

/// Programs intercepted by local `_gpu` shim when `meta["gpu"]["local"] == true`.
pub fn local_gpu_programs(meta: &Value) -> Vec<&str> {
    if !meta["gpu"].is_object() || !b(&meta["gpu"], "local") {
        return Vec::new();
    }
    meta["gpu"]["programs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

pub fn is_local_gpu_enabled(meta: &Value) -> bool {
    meta["gpu"].is_object() && b(&meta["gpu"], "local")
}

/// Effective remote GPU target chosen at command execution time (supports dynamic same-host fallback).
#[derive(Debug, Clone)]
pub struct ResolvedRemoteGpu {
    pub id: String,
    pub host: String,
    pub gpu_index: u32,
    pub pci_bus_id: Option<String>,
    pub slice: Option<String>,
    pub memory_max: Option<String>,
    pub cpu_quota: Option<String>,
    pub swapped_from: Option<String>,
}

fn gpu_candidate_from_value(v: &Value, default_host: &str) -> Option<(ResolvedRemoteGpu, usize)> {
    let id = s(v, "id").to_string();
    if id.is_empty() {
        return None;
    }
    let host = {
        let h = s(v, "host");
        if h.is_empty() {
            default_host.to_string()
        } else {
            h.to_string()
        }
    };
    let gpu_index = v["gpuIndex"].as_u64().and_then(|n| u32::try_from(n).ok())?;
    let pci_bus_id = v
        .get("pciBusId")
        .and_then(Value::as_str)
        .and_then(normalize_pci_bus_id);
    let max_concurrent = v["maxConcurrent"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_MAX_CONCURRENT);
    let slice = v
        .get("slice")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let memory_max = v
        .get("memoryMax")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cpu_quota = v
        .get("cpuQuota")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((
        ResolvedRemoteGpu {
            id,
            host,
            gpu_index,
            pci_bus_id,
            slice,
            memory_max,
            cpu_quota,
            swapped_from: None,
        },
        max_concurrent,
    ))
}

/// RAII guard for `<run>/lane-waiting-<pid>` so no error/early-return path can leak a marker.
struct LaneWaitingGuard {
    run: PathBuf,
    marker: PathBuf,
    file: Option<fs::File>,
    started: Instant,
    record_wait: bool,
}

impl LaneWaitingGuard {
    fn new(run: &Path) -> Self {
        Self {
            run: run.to_path_buf(),
            marker: run.join(format!("lane-waiting-{}", std::process::id())),
            file: None,
            started: Instant::now(),
            record_wait: false,
        }
    }

    fn ensure_marked(&mut self) -> Res<()> {
        if self.file.is_none() {
            self.file = Some(locked_file(
                &self.marker,
                &json!({"epoch": epoch()}).to_string(),
            )?);
        }
        Ok(())
    }

    fn finish_acquired(mut self) {
        self.record_wait = true;
        drop(self);
    }
}

impl Drop for LaneWaitingGuard {
    fn drop(&mut self) {
        if let Some(f) = self.file.take() {
            if self.record_wait {
                let _ = append(
                    self.run.join("lane-wait"),
                    &format!("{:.3}\n", self.started.elapsed().as_secs_f64()),
                );
            }
            drop(f);
            let _ = fs::remove_file(&self.marker);
        }
    }
}

/// Acquire a single-card lane slot for a remote GPU command (`_remote`).
/// Implements Controller Decision #2:
/// - Hard-pinned (`pinned: true`): strictly waits on the primary card's lane.
/// - Dynamic (`pinned: false`, bound via `auto` or tag) with same-host siblings:
///   if the primary card is busy and a same-host sibling is free (and not disabled/draining),
///   switches in-place to the idle sibling card immediately without cross-host resync.
/// - `drain` allows already-bound runs to finish on `primary` (skipping draining siblings for
///   new dynamic switches); if all candidates are `disabled`, fails closed immediately (exit 75).
pub fn acquire_remote_gpu_slot(
    meta: &Value,
    run: &Path,
    label: &str,
) -> Res<(crate::lane::Slot, ResolvedRemoteGpu)> {
    let gpu = &meta["gpu"];
    let default_host = s(&meta["remote"], "host");
    let (primary, primary_lim) = gpu_candidate_from_value(gpu, default_host)
        .ok_or("invalid meta.gpu configuration for remote GPU execution")?;
    let pinned = b(gpu, "pinned");

    let mut siblings: Vec<(ResolvedRemoteGpu, usize)> = Vec::new();
    if !pinned {
        if let Some(arr) = gpu["sameHostSiblings"].as_array() {
            for item in arr {
                if let Some((cand, lim)) = gpu_candidate_from_value(item, &primary.host) {
                    if cand.host == primary.host && cand.id != primary.id {
                        siblings.push((cand, lim));
                    }
                }
            }
        }
    }

    if pinned || siblings.is_empty() {
        let admin = load_admin_state(epoch() as i64);
        if admin
            .get(&primary.id)
            .is_some_and(|e| e.mode == AdminMode::Disabled)
        {
            return Err(format!(
                "GPU {} 当前已停用 (disabled)，拒绝执行新命令",
                primary.id
            ));
        }
        let mut shown = false;
        let slot = crate::lane::acquire_gpu_lane(
            &gpu_lane_dir(&primary.id),
            &primary.id,
            primary_lim,
            label,
            Some(run),
            |ahead, _| {
                if !shown {
                    eprintln!(
                        "{cli} gpu: {} queued behind {ahead}",
                        primary.id,
                        cli = cli_name()
                    );
                    shown = true;
                }
            },
        )?;
        return Ok((slot, primary));
    }

    // Dynamic same-host slot acquisition: try primary, then try idle eligible siblings,
    // and if all eligible candidates are busy wait until one frees up.
    let mut waiting = LaneWaitingGuard::new(run);
    let mut notified = false;
    loop {
        if crate::lane::stopped() {
            return Err("stopped while queued for GPU lane".into());
        }
        let admin = load_admin_state(epoch() as i64);
        // 1. Already-bound run may still finish on `primary` while `draining`; only `disabled` blocks it.
        let primary_ok = !admin
            .get(&primary.id)
            .is_some_and(|e| e.mode == AdminMode::Disabled);
        if primary_ok {
            if let Some(slot) = crate::lane::try_acquire_gpu_lane(
                &gpu_lane_dir(&primary.id),
                &primary.id,
                primary_lim,
                label,
                Some(run),
            )? {
                waiting.finish_acquired();
                return Ok((slot, primary));
            }
        }
        // 2. Dynamic fallback siblings skip both `disabled` and `draining` (draining rejects new allocations).
        let mut any_sibling_ok = false;
        for (sib, sib_lim) in &siblings {
            let sib_ok = !admin
                .get(&sib.id)
                .is_some_and(|e| matches!(e.mode, AdminMode::Disabled | AdminMode::Draining));
            if !sib_ok {
                continue;
            }
            any_sibling_ok = true;
            if let Some(slot) = crate::lane::try_acquire_gpu_lane(
                &gpu_lane_dir(&sib.id),
                &sib.id,
                *sib_lim,
                label,
                Some(run),
            )? {
                waiting.finish_acquired();
                let mut chosen = sib.clone();
                chosen.swapped_from = Some(primary.id.clone());
                eprintln!(
                    "{cli} gpu: {} 忙，同机改用空闲槽 {}",
                    primary.id,
                    chosen.id,
                    cli = cli_name()
                );
                return Ok((slot, chosen));
            }
        }
        if !primary_ok && !any_sibling_ok {
            return Err(format!(
                "GPU {} 及同机候选槽均已停用/不可用，失败关闭",
                primary.id
            ));
        }
        waiting.ensure_marked()?;
        if !notified {
            eprintln!(
                "{cli} gpu: {} 及同机槽均忙，排队等待中",
                primary.id,
                cli = cli_name()
            );
            notified = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct ActiveGpuGuard {
    path: PathBuf,
    lane_dir: PathBuf,
    run: PathBuf,
}

impl ActiveGpuGuard {
    fn start(
        run: &Path,
        lane_dir: PathBuf,
        node_id: &str,
        host: &str,
        gpu_index: u32,
        cmd: &str,
    ) -> Self {
        let path = run.join("gpu-active.json");
        let _ = write_json(
            &path,
            &json!({
                "id": node_id,
                "host": host,
                "gpuIndex": gpu_index,
                "cmd": cmd,
                "pid": std::process::id(),
                "startedEpoch": epoch() as i64,
                "since": iso(),
            }),
        );
        Self {
            path,
            lane_dir,
            run: run.to_path_buf(),
        }
    }
}

impl Drop for ActiveGpuGuard {
    fn drop(&mut self) {
        if !crate::lane::has_live_gpu_ticket_for_run(&self.lane_dir, &self.run) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn shell_status(stage: &str, executed: bool) {
    if let Some(path) = env::var_os("DELEGATE_SHELL_STATUS") {
        let _ = write_json(
            PathBuf::from(path),
            &json!({"stage": stage, "executed": executed}),
        );
    }
}

fn resolve_real_program(meta: &Value, run: &Path, program: &str, cwd: &Path) -> Option<PathBuf> {
    let orig_path: std::ffi::OsString = meta["env"]["PATH"]
        .as_str()
        .map(Into::into)
        .unwrap_or_else(|| env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
    let run_abs = std::path::absolute(run).unwrap_or_else(|_| run.to_path_buf());
    let run_canon = fs::canonicalize(run).ok();
    env::split_paths(&orig_path).find_map(|dir| {
        let dir_abs = std::path::absolute(cwd.join(&dir)).unwrap_or_else(|_| cwd.join(&dir));
        // Never resolve back into this run's own shim directories (prevents infinite recursion).
        if dir_abs.starts_with(&run_abs) {
            return None;
        }
        if let (Some(ref rc), Ok(dc)) = (&run_canon, fs::canonicalize(&dir_abs)) {
            if dc.starts_with(rc) {
                return None;
            }
        }
        let file = dir_abs.join(program);
        if fs::metadata(&file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            Some(file)
        } else {
            None
        }
    })
}

fn valid_systemd_env_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

pub(crate) fn systemd_run_supports_no_expand(bin: &Path) -> bool {
    if crate::common::setting_os("GPU_SYSTEMD_RUN_BIN").is_some() {
        return false;
    }
    static SUPPORTS: OnceLock<bool> = OnceLock::new();
    *SUPPORTS.get_or_init(|| {
        Command::new(bin)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .ok()
            .is_some_and(|out| {
                String::from_utf8_lossy(&out.stdout).contains("--expand-environment")
                    || String::from_utf8_lossy(&out.stderr).contains("--expand-environment")
            })
    })
}

/// Build the full environment map for a local `systemd-run --user` GPU invocation so
/// transient services receive all caller variables (`PATH`, `VIRTUAL_ENV`, `meta["env"]`,
/// `forwardEnv`, inline vars) while enforcing GPU isolation variables.
pub(crate) fn build_local_systemd_env(
    meta: &Value,
    node_id: &str,
    gpu_index: u32,
) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    // 1. Baseline `meta["env"]` entries (overridden by live caller env below).
    if let Some(obj) = meta["env"].as_object() {
        for (k, v) in obj {
            if let Some(val) = v.as_str() {
                if valid_systemd_env_key(k) && !val.contains('\0') {
                    vars.insert(k.clone(), val.to_string());
                }
            }
        }
    }
    // 2. Live caller environment (preserves PATH, VIRTUAL_ENV, PYTHONPATH, forwardEnv, inline vars).
    for (k, v) in env::vars() {
        if valid_systemd_env_key(&k) && !v.contains('\0') {
            vars.insert(k, v);
        }
    }
    // 3. Mandatory GPU isolation variables always win.
    vars.insert("CUDA_DEVICE_ORDER".into(), "PCI_BUS_ID".into());
    vars.insert("CUDA_VISIBLE_DEVICES".into(), gpu_index.to_string());
    vars.insert("DELEGATE_GPU_NODE".into(), node_id.to_string());
    vars.insert("DELEGATE_GPU_LANE_HELD".into(), node_id.to_string());
    vars
}

/// Entry point for `rway _gpu <run> <program> [args...]` (localhost GPU shim).
pub fn local_gpu_command(args: &[String]) -> Res<i32> {
    let run = Path::new(args.first().ok_or("_gpu needs run and program")?);
    let program = args.get(1).ok_or("_gpu needs program")?;
    let prog_args = &args[2..];
    let meta = json(run.join("meta.json"));
    if !is_local_gpu_enabled(&meta) {
        return Err("local GPU mode is not active for this run".into());
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let Some(real) = resolve_real_program(&meta, run, program, &cwd) else {
        eprintln!("{program}: not found on the original PATH");
        return Ok(127);
    };

    let gpu = &meta["gpu"];
    let node_id = s(gpu, "id");
    let gpu_index = gpu["gpuIndex"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("missing meta.gpu.gpuIndex")?;
    let pci_bus_id = gpu
        .get("pciBusId")
        .and_then(Value::as_str)
        .and_then(normalize_pci_bus_id);
    let max_concurrent = gpu["maxConcurrent"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_MAX_CONCURRENT);
    let slice = gpu
        .get("slice")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let memory_max = gpu
        .get("memoryMax")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let cpu_quota = gpu
        .get("cpuQuota")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    // Light commands bypass the GPU card lock and hide all GPUs (CUDA_VISIBLE_DEVICES="").
    if crate::remote::is_light(gpu, program, prog_args) {
        let mut cmd = Command::new(&real);
        cmd.args(prog_args)
            .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
            .env("CUDA_VISIBLE_DEVICES", "");
        let status = cmd.status().map_err(|e| e.to_string())?;
        return Ok(status.code().unwrap_or(1));
    }

    crate::lane::install_signals();
    let cmd_preview = if prog_args.is_empty() {
        program.to_string()
    } else {
        clip(&format!("{program} {}", prog_args.join(" ")), 60)
    };
    let label = format!("{}: {cmd_preview}", cwd.display());
    let lane_dir = gpu_lane_dir(node_id);
    // Declare `_active` before `_lane` so `_lane` drops first (releasing this process's
    // ticket) before `ActiveGpuGuard::drop` checks whether any sibling ticket remains.
    let mut _active: Option<ActiveGpuGuard> = None;
    let mut shown = false;
    let _lane = crate::lane::acquire_gpu_lane(
        &lane_dir,
        node_id,
        max_concurrent,
        &label,
        Some(run),
        |ahead, _| {
            if !shown {
                eprintln!(
                    "{cli} gpu ({node_id}): queued behind {ahead}",
                    cli = cli_name()
                );
                shown = true;
            }
        },
    )?;

    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }

    // Mandatory PCI Bus ID verification before running on localhost GPU (fail-closed exit 75).
    if let Some(ref exp_pci) = pci_bus_id {
        if let Err(err) = probe::verify_local_pci_slot(gpu_index, exp_pci) {
            shell_status("infrastructure", false);
            eprintln!("{cli} gpu ({node_id}): {err}", cli = cli_name());
            return Ok(75);
        }
    }

    _active = Some(ActiveGpuGuard::start(
        run,
        lane_dir,
        node_id,
        "localhost",
        gpu_index,
        &cmd_preview,
    ));
    let has_systemd_limits = slice.is_some() || memory_max.is_some() || cpu_quota.is_some();

    if has_systemd_limits {
        let unit = format!("delegate-gpu-{}-{}", std::process::id(), now_ns());
        let flag_path = run.join(format!(".gpu-sd-started-{}-{}", std::process::id(), now_ns()));
        let _ = fs::remove_file(&flag_path);

        let sd_bin = probe::resolve_systemd_run_bin();
        let mut sd = Command::new(&sd_bin);
        sd.args(["--user", &format!("--unit={unit}")]);
        if let Some(sl) = slice {
            sd.arg(format!("--slice={sl}"));
        }
        if let Some(mm) = memory_max {
            sd.arg(format!("--property=MemoryMax={mm}"));
            sd.arg("--property=MemorySwapMax=0");
        }
        if let Some(cq) = cpu_quota {
            sd.arg(format!("--property=CPUQuota={cq}"));
        }
        sd.args([
            "--wait",
            "--pipe",
            "--collect",
            "--quiet",
            &format!("--working-directory={}", cwd.display()),
        ]);
        // Avoid systemd 259 expanding `$$` or `${VAR}` inside `sh -c` arguments.
        if systemd_run_supports_no_expand(&sd_bin) {
            sd.arg("--expand-environment=no");
        }
        for (k, v) in build_local_systemd_env(&meta, node_id, gpu_index) {
            sd.args(["-E", &format!("{k}={v}")]);
        }
        // Pass inner command through `sh -c` that touches `flag_path` immediately before `exec`
        // so we can distinguish `systemd-run` infrastructure failure (exit 75) from program exit codes.
        let mut inner_words = vec![real.to_string_lossy().into_owned()];
        inner_words.extend_from_slice(prog_args);
        let quoted_exec = inner_words
            .iter()
            .map(|w| shell_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        let payload = format!(
            "touch {} && exec {quoted_exec}",
            shell_quote(&flag_path.to_string_lossy())
        );
        sd.args(["--", "sh", "-c", &payload]);
        sd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        group(&mut sd);

        let mut child = match sd.spawn() {
            Ok(c) => c,
            Err(e) => {
                shell_status("infrastructure", false);
                eprintln!(
                    "{cli} gpu ({node_id}): systemd-run failed to start ({e}); refusing to run without slice/resource limits",
                    cli = cli_name()
                );
                return Ok(75);
            }
        };
        let status = wait_child_cancellable(&mut child, Some(&unit))?;
        let started = flag_path.exists();
        let _ = fs::remove_file(&flag_path);
        if crate::lane::stopped() {
            return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
        }
        if !started {
            shell_status("infrastructure", false);
            eprintln!(
                "{cli} gpu ({node_id}): systemd-run failed (exit {}); refusing to run without slice/resource limits",
                status.code().unwrap_or(1),
                cli = cli_name()
            );
            return Ok(75);
        }
        shell_status("completed", true);
        return Ok(status.code().unwrap_or(1));
    }

    // Direct local execution (no SSH/rsync, preserving local worktree and .git).
    let mut cmd = Command::new(&real);
    cmd.args(prog_args)
        .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
        .env("CUDA_VISIBLE_DEVICES", gpu_index.to_string())
        .env("DELEGATE_GPU_NODE", node_id)
        .env("DELEGATE_GPU_LANE_HELD", node_id)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let status = wait_child_cancellable(&mut child, None)?;
    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }
    shell_status("completed", true);
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn wait_child_cancellable(
    child: &mut std::process::Child,
    systemd_unit: Option<&str>,
) -> Res<std::process::ExitStatus> {
    loop {
        if crate::lane::stopped() {
            if let Some(unit) = systemd_unit {
                let _ = Command::new("systemctl")
                    .args(["--user", "stop", unit])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            end_group(child.id() as i32, 1.0);
            return child.wait().map_err(|e| e.to_string());
        }
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(st);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
