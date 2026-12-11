//! Multi-machine single-GPU compute node table (`rway gpu`), single-card lane locks,
//! PCI Bus ID verification, and local/remote execution routing.

pub mod cli;
pub mod config;
pub mod exec;
pub mod probe;
pub mod router;

#[cfg(test)]
mod tests;

use crate::common::*;
use config::GpuNodeConfig;
use probe::{shorten_gpu_name, ProbedProcess};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const GPU_SUBCOMMANDS: &[&str] = &[
    "status", "list", "show", "pick", "exec", "drain", "disable", "enable", "undrain", "check",
];

pub const STATUS_FILE_NAME: &str = "gpu-status.json";
pub const EXTERNAL_HEAVY_MIB: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminMode {
    Enabled,
    Draining,
    Disabled,
}

impl AdminMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AdminMode::Enabled => "enabled",
            AdminMode::Draining => "draining",
            AdminMode::Disabled => "disabled",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "draining" => AdminMode::Draining,
            "disabled" => AdminMode::Disabled,
            _ => AdminMode::Enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminEntry {
    pub mode: AdminMode,
    pub reason: String,
    pub until: Option<String>,
    pub until_epoch: Option<i64>,
    pub updated_at: String,
}

impl AdminEntry {
    pub fn is_expired(&self, now: i64) -> bool {
        self.until_epoch.is_some_and(|ep| ep <= now)
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "mode": self.mode.as_str(),
            "reason": self.reason,
            "updatedAt": self.updated_at,
        });
        if let Some(ref u) = self.until {
            obj["until"] = json!(u);
        }
        obj
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuNodeState {
    Ready,
    Active,
    External,
    Draining,
    Attention,
    Disabled,
}

impl GpuNodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            GpuNodeState::Ready => "ready",
            GpuNodeState::Active => "active",
            GpuNodeState::External => "external",
            GpuNodeState::Draining => "draining",
            GpuNodeState::Attention => "attention",
            GpuNodeState::Disabled => "disabled",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            GpuNodeState::Ready => "空闲",
            GpuNodeState::Active => "使用中",
            GpuNodeState::External => "外部占用",
            GpuNodeState::Draining => "排空中",
            GpuNodeState::Attention => "异常",
            GpuNodeState::Disabled => "已停用",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaneTicketInfo {
    pub pid: Option<u32>,
    pub run: String,
    pub work_id: String,
    pub label: String,
    pub since: String,
    pub running: bool,
}

impl LaneTicketInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "run": self.run,
            "workId": self.work_id,
            "label": self.label,
            "since": self.since,
            "running": self.running,
        })
    }
}

#[derive(Debug, Clone)]
pub struct GpuNodeView {
    pub config: GpuNodeConfig,
    pub state: GpuNodeState,
    pub admin_mode: AdminMode,
    pub admin_reason: Option<String>,
    pub admin_until: Option<String>,
    pub online: bool,
    pub stale: bool,
    pub probe_error: Option<String>,
    pub probed_at: Option<String>,
    pub actual_pci_bus_id: Option<String>,
    pub pci_mismatch: bool,
    pub uuid: Option<String>,
    pub detected_name: Option<String>,
    pub short_name: String,
    pub util_pct: Option<u32>,
    pub mem_used_mib: Option<u64>,
    pub mem_total_mib: Option<u64>,
    pub mem_free_mib: Option<u64>,
    pub temp_c: Option<u32>,
    pub power_w: Option<u32>,
    pub power_limit_w: Option<u32>,
    pub overheat: bool,
    pub processes: Vec<ProbedProcess>,
    pub external_used_mib: u64,
    pub has_external_heavy: bool,
    pub tickets: Vec<LaneTicketInfo>,
    pub active_count: usize,
    pub queued_count: usize,
}

impl GpuNodeView {
    pub fn display_name(&self) -> String {
        if !self.config.name.is_empty() {
            self.config.name.clone()
        } else if let Some(ref det) = self.detected_name {
            if !det.is_empty() {
                return det.clone();
            }
            self.short_name.clone()
        } else {
            self.short_name.clone()
        }
    }

    pub fn effective_vram_gb(&self) -> Option<u64> {
        self.config
            .vram_gb
            .or_else(|| self.mem_total_mib.map(|m| m.saturating_add(512) / 1024))
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.config.id,
            "host": self.config.host,
            "local": self.config.is_local(),
            "gpuIndex": self.config.gpu_index,
            "pciBusId": self.config.pci_bus_id,
            "actualPciBusId": self.actual_pci_bus_id,
            "pciMismatch": self.pci_mismatch,
            "uuid": self.uuid,
            "name": self.display_name(),
            "shortName": self.short_name,
            "vramGb": self.effective_vram_gb(),
            "tflopsBf16": self.config.tflops_bf16,
            "tags": self.config.tags,
            "maxConcurrent": self.config.max_concurrent,
            "tempWarnC": self.config.temp_warn_c,
            "slice": self.config.slice,
            "memoryMax": self.config.memory_max,
            "cpuQuota": self.config.cpu_quota,
            "state": self.state.as_str(),
            "stateLabel": self.state.label_zh(),
            "adminMode": self.admin_mode.as_str(),
            "online": self.online,
            "stale": self.stale,
            "overheat": self.overheat,
            "utilPct": self.util_pct,
            "memUsedMiB": self.mem_used_mib,
            "memTotalMiB": self.mem_total_mib,
            "memFreeMiB": self.mem_free_mib,
            "tempC": self.temp_c,
            "powerW": self.power_w,
            "powerLimitW": self.power_limit_w.or(self.config.power_limit_w),
            "activeCount": self.active_count,
            "queuedCount": self.queued_count,
            "externalUsedMiB": self.external_used_mib,
            "externalHeavy": self.has_external_heavy,
            "processes": self.processes.iter().map(ProbedProcess::to_json).collect::<Vec<_>>(),
            "tickets": self.tickets.iter().map(LaneTicketInfo::to_json).collect::<Vec<_>>(),
        });
        if let Some(ref r) = self.admin_reason {
            obj["adminReason"] = json!(r);
        }
        if let Some(ref u) = self.admin_until {
            obj["adminUntil"] = json!(u);
        }
        if let Some(ref err) = self.probe_error {
            obj["probeError"] = json!(err);
        }
        if let Some(ref at) = self.probed_at {
            obj["probedAt"] = json!(at);
        }
        if let Some(ref note) = self.config.note {
            obj["note"] = json!(note);
        }
        obj
    }
}

pub fn gpu_state_root() -> PathBuf {
    state_dir().join("gpu")
}

pub fn gpu_admin_path() -> PathBuf {
    gpu_state_root().join("admin.json")
}

pub fn gpu_admin_lock_path() -> PathBuf {
    gpu_state_root().join(".admin.lock")
}

pub fn gpu_lane_dir(node_id: &str) -> PathBuf {
    gpu_state_root().join("lanes").join(node_id)
}

pub fn gpu_light_lane_dir(host: &str) -> PathBuf {
    let key: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let key = if key.is_empty() {
        "default".to_string()
    } else {
        key
    };
    gpu_state_root().join("lanes-light").join(key)
}

pub fn status_cache_path() -> PathBuf {
    status_cache_path_in(&cache_dir())
}

pub fn status_cache_path_in(cache: &Path) -> PathBuf {
    if let Some(raw) = crate::common::setting_os("GPU_STATUS_FILE") {
        return PathBuf::from(raw);
    }
    cache.join(STATUS_FILE_NAME)
}

pub fn load_admin_state(now: i64) -> BTreeMap<String, AdminEntry> {
    load_admin_state_in(&state_dir(), now)
}

pub fn load_admin_state_in(state: &Path, now: i64) -> BTreeMap<String, AdminEntry> {
    let path = state.join("gpu").join("admin.json");
    let doc = json(&path);
    let Some(map) = doc.as_object() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (id, val) in map {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let mode = AdminMode::from_str(s(val, "mode"));
        if mode == AdminMode::Enabled {
            continue;
        }
        let reason = s(val, "reason").to_string();
        let until = obj
            .get("until")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let until_epoch = until.as_deref().and_then(iso_epoch);
        let entry = AdminEntry {
            mode,
            reason,
            until,
            until_epoch,
            updated_at: s(val, "updatedAt").to_string(),
        };
        if !entry.is_expired(now) {
            out.insert(id.clone(), entry);
        }
    }
    out
}

pub fn set_admin_mode(
    node_id: &str,
    mode: AdminMode,
    reason: &str,
    until: Option<String>,
) -> Res<Option<AdminEntry>> {
    let root = gpu_state_root();
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::Lane,
        &gpu_admin_lock_path(),
        true,
    )
    .map_err(|e| e.to_string())?;
    let path = gpu_admin_path();
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = json!({});
    }
    let map = doc.as_object_mut().unwrap();
    let result = if mode == AdminMode::Enabled {
        map.remove(node_id);
        None
    } else {
        let entry = AdminEntry {
            mode,
            reason: reason.to_string(),
            until_epoch: until.as_deref().and_then(iso_epoch),
            until,
            updated_at: iso(),
        };
        map.insert(node_id.to_string(), entry.to_json());
        Some(entry)
    };
    atomic_write(
        &path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
        ),
    )?;
    Ok(result)
}

pub fn live_lane_tickets(node_id: &str, max_concurrent: usize) -> Vec<LaneTicketInfo> {
    live_lane_tickets_in(&state_dir(), node_id, max_concurrent, false)
}

pub fn live_lane_tickets_in(
    state: &Path,
    node_id: &str,
    max_concurrent: usize,
    readonly: bool,
) -> Vec<LaneTicketInfo> {
    let dir = state.join("gpu").join("lanes").join(node_id);
    let raw = if readonly {
        crate::lane::tickets_in_readonly(&dir)
    } else {
        crate::lane::tickets_in(&dir)
    };
    raw.into_iter()
        .enumerate()
        .map(|(i, (_, v))| {
            let run_path = s(&v, "run");
            let run_name = if run_path.is_empty() {
                String::new()
            } else {
                Path::new(run_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(run_path)
                    .to_string()
            };
            let work_id = if !run_path.is_empty() {
                let m = json(Path::new(run_path).join("meta.json"));
                s(&m, "workId").to_string()
            } else {
                String::new()
            };
            let running = b(&v, "running") || max_concurrent == 0 || i < max_concurrent;
            LaneTicketInfo {
                pid: v["pid"].as_u64().and_then(|n| u32::try_from(n).ok()),
                run: run_name,
                work_id,
                label: s(&v, "label").to_string(),
                since: s(&v, "since").to_string(),
                running,
            }
        })
        .collect()
}

/// Return `(node_id, label, since, running)` for all live GPU lane tickets across configured/active lanes.
pub fn all_gpu_lane_holders() -> Vec<(String, String, String, bool)> {
    let lanes_root = gpu_state_root().join("lanes");
    let Ok(entries) = fs::read_dir(&lanes_root) else {
        return Vec::new();
    };
    let mut node_limits: BTreeMap<String, usize> = BTreeMap::new();
    if let Ok(Some(doc)) = crate::config::read_file(&crate::config::user_path()) {
        for n in config::parse_nodes(&doc["gpus"]) {
            node_limits.insert(n.id, n.max_concurrent);
        }
    }
    let mut out = Vec::new();
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let id = e.file_name().to_str()?.to_string();
            Some((id, p))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, dir) in dirs {
        let lim = node_limits.get(&id).copied().unwrap_or(config::DEFAULT_MAX_CONCURRENT);
        for (i, (_, v)) in crate::lane::tickets_in(&dir).into_iter().enumerate() {
            let running = b(&v, "running") || lim == 0 || i < lim;
            out.push((
                id.clone(),
                s(&v, "label").to_string(),
                s(&v, "since").to_string(),
                running,
            ));
        }
    }
    out
}

/// Look up a run's active/queued GPU lane ticket (lock-free, for `runs::status`).
pub fn run_active_gpu_lane(run: &Path) -> Option<Value> {
    let lanes_root = gpu_state_root().join("lanes");
    let Ok(entries) = fs::read_dir(&lanes_root) else {
        return None;
    };
    let run_val = json!(run);
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(node_id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        for (_, v) in crate::lane::tickets_in(&dir) {
            if v["run"] == run_val || v["context"] == run_val {
                let since = s(&v, "since");
                let elapsed = v["epoch"]
                    .as_f64()
                    .map(|ep| (epoch() - ep).max(0.0) as i64)
                    .or_else(|| iso_epoch(since).map(|ep| (epoch() as i64 - ep).max(0)));
                let mut info = json!({
                    "queue": format!("gpu:{node_id}"),
                    "gpuId": node_id,
                    "running": b(&v, "running"),
                    "label": s(&v, "label"),
                });
                if !since.is_empty() {
                    info["since"] = json!(since);
                }
                if let Some(secs) = elapsed {
                    info["elapsedSeconds"] = json!(secs);
                }
                return Some(info);
            }
        }
    }
    None
}

pub fn read_status_cache_in(cache: &Path) -> Option<Value> {
    let path = status_cache_path_in(cache);
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn write_status_cache(
    views: &[GpuNodeView],
    updated_at: &str,
    last_error: Option<&str>,
) -> Res<()> {
    let path = status_cache_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let stale = views.iter().all(|v| !v.online) && !views.is_empty();
    let doc = json!({
        "schemaVersion": 2,
        "updatedAt": updated_at,
        "stale": stale,
        "lastError": last_error,
        "gpus": views.iter().map(GpuNodeView::to_json).collect::<Vec<_>>(),
    });
    atomic_write(
        &path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
        ),
    )
}

fn cached_item_for<'a>(cache: Option<&'a Value>, id: &str) -> Option<&'a Value> {
    let arr = cache?
        .get("gpus")
        .or_else(|| cache?.get("devices"))
        .and_then(Value::as_array)?;
    arr.iter().find(|item| s(item, "id") == id)
}

/// Evaluate all configured nodes by merging config, admin.json, live lane tickets,
/// and either fresh probe results (writing `gpu-status.json` v2) or cached `gpu-status.json`.
pub fn evaluate_nodes(
    nodes: &[GpuNodeConfig],
    cached_only: bool,
    now: i64,
) -> (Vec<GpuNodeView>, Option<String>) {
    let state = state_dir();
    let cache = cache_dir();
    let (views, first_error, _) =
        evaluate_nodes_core(nodes, &state, &cache, cached_only, false, now);
    (views, first_error)
}

fn count_distinct_ticket_slots<'a>(tickets: impl IntoIterator<Item = &'a LaneTicketInfo>) -> usize {
    let mut seen_runs = std::collections::HashSet::new();
    let mut count = 0usize;
    for t in tickets {
        if t.run.is_empty() || seen_runs.insert(t.run.as_str()) {
            count += 1;
        }
    }
    count
}

fn evaluate_nodes_core(
    nodes: &[GpuNodeConfig],
    state: &Path,
    cache: &Path,
    cached_only: bool,
    readonly: bool,
    now: i64,
) -> (Vec<GpuNodeView>, Option<String>, Option<Value>) {
    let admin_map = load_admin_state_in(state, now);
    let cache_doc = read_status_cache_in(cache);
    let live_probes = if cached_only || readonly || nodes.is_empty() {
        None
    } else {
        Some(probe::probe_hosts(nodes))
    };
    let now_iso = iso();
    let mut views = Vec::with_capacity(nodes.len());
    let mut first_error: Option<String> = None;

    for node in nodes {
        let admin_entry = admin_map.get(&node.id);
        let admin_mode = if !node.enabled {
            AdminMode::Disabled
        } else {
            admin_entry.map_or(AdminMode::Enabled, |e| e.mode)
        };
        let admin_reason = if !node.enabled {
            node.note.clone().or_else(|| Some("config enabled=false".into()))
        } else {
            admin_entry.map(|e| e.reason.clone()).filter(|s| !s.is_empty())
        };
        let admin_until = admin_entry.and_then(|e| e.until.clone());

        let tickets = live_lane_tickets_in(state, &node.id, node.max_concurrent, readonly);
        let active_count = count_distinct_ticket_slots(tickets.iter().filter(|t| t.running));
        let queued_count = count_distinct_ticket_slots(tickets.iter().filter(|t| !t.running));

        let mut online = false;
        let mut stale = cached_only;
        let mut probe_error: Option<String> = None;
        let mut probed_at: Option<String> = None;
        let mut actual_pci: Option<String> = None;
        let mut uuid: Option<String> = None;
        let mut detected_name: Option<String> = None;
        let mut util_pct: Option<u32> = None;
        let mut mem_used_mib: Option<u64> = None;
        let mut mem_total_mib: Option<u64> = None;
        let mut temp_c: Option<u32> = None;
        let mut power_w: Option<u32> = None;
        let mut power_limit_w: Option<u32> = None;
        let mut processes: Vec<ProbedProcess> = Vec::new();

        if let Some(ref probes) = live_probes {
            match probes.get(&node.host) {
                Some(hp) if hp.ok => {
                    if let Some(gpu) = hp.gpus.iter().find(|g| g.index == node.gpu_index) {
                        online = true;
                        stale = false;
                        probed_at = Some(now_iso.clone());
                        actual_pci = gpu.pci_bus_id.clone();
                        uuid = (!gpu.uuid.is_empty()).then(|| gpu.uuid.clone());
                        detected_name = (!gpu.name.is_empty()).then(|| gpu.name.clone());
                        util_pct = gpu.util_pct;
                        mem_used_mib = gpu.mem_used_mib;
                        mem_total_mib = gpu.mem_total_mib;
                        temp_c = gpu.temp_c;
                        power_w = gpu.power_w;
                        power_limit_w = gpu.power_limit_w;
                        processes = gpu.processes.clone();
                    } else {
                        let msg = format!(
                            "主机 {} 未返回 gpuIndex={}",
                            node.host, node.gpu_index
                        );
                        probe_error = Some(msg.clone());
                        if first_error.is_none() {
                            first_error = Some(format!("{}: {msg}", node.id));
                        }
                    }
                }
                Some(hp) => {
                    let msg = hp
                        .error
                        .clone()
                        .unwrap_or_else(|| "probe failed".to_string());
                    probe_error = Some(msg.clone());
                    if first_error.is_none() {
                        first_error = Some(format!("{}: {msg}", node.id));
                    }
                }
                None => {
                    probe_error = Some("未执行主机探测".into());
                }
            }
        } else if let Some(cached) = cached_item_for(cache_doc.as_ref(), &node.id) {
            online = cached.get("online").and_then(Value::as_bool).unwrap_or(true);
            stale = cached.get("stale").and_then(Value::as_bool).unwrap_or(false);
            probe_error = cached
                .get("probeError")
                .and_then(Value::as_str)
                .map(str::to_string);
            probed_at = cached
                .get("probedAt")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    cache_doc
                        .as_ref()
                        .and_then(|c| c.get("updatedAt"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            actual_pci = cached
                .get("actualPciBusId")
                .or_else(|| cached.get("pciBusId"))
                .and_then(Value::as_str)
                .and_then(config::normalize_pci_bus_id);
            uuid = cached
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_string);
            detected_name = cached
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string);
            util_pct = cached
                .get("utilPct")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            mem_used_mib = cached.get("memUsedMiB").and_then(Value::as_u64);
            mem_total_mib = cached.get("memTotalMiB").and_then(Value::as_u64);
            temp_c = cached
                .get("tempC")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            power_w = cached
                .get("powerW")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            power_limit_w = cached
                .get("powerLimitW")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            if let Some(arr) = cached.get("processes").and_then(Value::as_array) {
                for item in arr {
                    if let (Some(pid), Some(name)) = (
                        item.get("pid").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
                        item.get("name").and_then(Value::as_str),
                    ) {
                        processes.push(ProbedProcess {
                            gpu_uuid: uuid.clone().unwrap_or_default(),
                            pid,
                            name: name.to_string(),
                            used_mib: item.get("usedMiB").and_then(Value::as_u64).unwrap_or(0),
                        });
                    }
                }
            }
        } else if readonly {
            probe_error = Some(format!(
                "尚无缓存快照（运行 {} gpu status 刷新）",
                cli_name()
            ));
        } else {
            probe_error = Some("尚无缓存快照（去掉 --cached 实测刷新）".into());
        }

        let pci_mismatch = match (&node.pci_bus_id, &actual_pci) {
            (Some(exp), Some(act)) => exp != act,
            _ => false,
        };
        let overheat = temp_c.is_some_and(|t| t >= node.temp_warn_c);
        let mem_free_mib = match (mem_total_mib, mem_used_mib) {
            (Some(total), Some(used)) => Some(total.saturating_sub(used)),
            _ => None,
        };

        // External heavy occupancy detection:
        // If rway has no active ticket on this card, any heavy memory usage (>= 4 GiB or < 50% free)
        // indicates an unmanaged external workload occupying the GPU.
        let proc_used_sum: u64 = processes.iter().map(|p| p.used_mib).sum();
        let external_used_mib = if active_count == 0 {
            proc_used_sum.max(mem_used_mib.unwrap_or(0))
        } else {
            0
        };
        let half_mem_occupied = match (mem_total_mib, mem_free_mib) {
            (Some(total), Some(free)) if total > 0 => free.saturating_mul(2) < total,
            _ => false,
        };
        let has_external_heavy = online
            && active_count == 0
            && (external_used_mib >= EXTERNAL_HEAVY_MIB || half_mem_occupied);

        let state = if admin_mode == AdminMode::Disabled {
            GpuNodeState::Disabled
        } else if !online || pci_mismatch || overheat {
            GpuNodeState::Attention
        } else if admin_mode == AdminMode::Draining {
            GpuNodeState::Draining
        } else if active_count > 0 {
            GpuNodeState::Active
        } else if has_external_heavy {
            GpuNodeState::External
        } else {
            GpuNodeState::Ready
        };

        let short_name = shorten_gpu_name(
            detected_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(if node.name.is_empty() {
                    &node.id
                } else {
                    &node.name
                }),
        );

        views.push(GpuNodeView {
            config: node.clone(),
            state,
            admin_mode,
            admin_reason,
            admin_until,
            online,
            stale,
            probe_error,
            probed_at,
            actual_pci_bus_id: actual_pci,
            pci_mismatch,
            uuid,
            detected_name,
            short_name,
            util_pct,
            mem_used_mib,
            mem_total_mib,
            mem_free_mib,
            temp_c,
            power_w,
            power_limit_w,
            overheat,
            processes,
            external_used_mib,
            has_external_heavy,
            tickets,
            active_count,
            queued_count,
        });
    }

    if !cached_only && !readonly && !nodes.is_empty() {
        let _ = write_status_cache(&views, &now_iso, first_error.as_deref());
    }

    (views, first_error, cache_doc)
}

/// Strictly read-only (zero-lock, zero-subprocess, zero-write) GPU table summary for
/// `snapshot --json`, `status`, and `board --resume`.
#[derive(Debug, Clone)]
pub struct GpuSnapshotSummary {
    pub views: Vec<GpuNodeView>,
    pub updated_at: Option<String>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub status_file: PathBuf,
    pub ready: usize,
    pub active: usize,
    pub external: usize,
    pub draining: usize,
    pub attention: usize,
    pub disabled: usize,
    pub active_runs: usize,
    pub queued_runs: usize,
    pub free_vram_gb: u64,
    pub total_vram_gb: u64,
}

impl GpuSnapshotSummary {
    pub fn total(&self) -> usize {
        self.views.len()
    }

    pub fn enabled_total(&self) -> usize {
        self.views.len().saturating_sub(self.disabled)
    }

    /// Show 1-line summary in `rway status` only when there are active/queued GPU tasks
    /// or node anomalies (attention / draining), keeping idle output noise-free.
    pub fn should_show_in_status(&self) -> bool {
        self.active_runs > 0 || self.queued_runs > 0 || self.attention > 0 || self.draining > 0
    }

    pub fn format_status_compact_line(&self) -> Option<String> {
        if !self.should_show_in_status() {
            return None;
        }
        let cli = cli_name();
        let denom = self.enabled_total().max(self.total());
        let mut parts: Vec<String> = Vec::new();
        if self.active > 0 || self.active_runs > 0 {
            let active_ids: Vec<&str> = self
                .views
                .iter()
                .filter(|v| v.active_count > 0 || v.state == GpuNodeState::Active)
                .map(|v| v.config.id.as_str())
                .take(3)
                .collect();
            let q_note = if self.queued_runs > 0 {
                format!("，+{} 排队", self.queued_runs)
            } else {
                String::new()
            };
            if active_ids.is_empty() {
                parts.push(format!("使用中 {}/{denom}{q_note}", self.active));
            } else {
                parts.push(format!(
                    "使用中 {}/{denom}（{}{q_note}）",
                    self.active,
                    active_ids.join("、")
                ));
            }
        } else if self.queued_runs > 0 {
            parts.push(format!("排队 {}", self.queued_runs));
        }
        if self.ready > 0 {
            parts.push(format!("空闲 {}", self.ready));
        }
        if self.external > 0 {
            parts.push(format!("外占 {}", self.external));
        }
        if self.draining > 0 {
            parts.push(format!("排空 {}", self.draining));
        }
        if self.attention > 0 {
            let bad_ids: Vec<&str> = self
                .views
                .iter()
                .filter(|v| v.state == GpuNodeState::Attention)
                .map(|v| v.config.id.as_str())
                .take(2)
                .collect();
            parts.push(format!(
                "⚠ 异常 {}（{}）",
                self.attention,
                bad_ids.join("、")
            ));
        }
        Some(format!(
            "GPU：{} · 详情 {cli} gpu status",
            parts.join(" · ")
        ))
    }

    /// Compact inline GPU status for `rway board --resume` header line,
    /// e.g. `空闲 2/3（外占 1）` or `使用中 1/3 · 空闲 1（外占 1）`.
    pub fn format_resume_brief(&self) -> String {
        let denom = self.enabled_total().max(self.total());
        let mut head: Vec<String> = Vec::new();
        if self.attention > 0 {
            head.push(format!("⚠ 异常 {}", self.attention));
        }
        if self.active > 0 {
            head.push(format!("使用中 {}/{denom}", self.active));
            if self.ready > 0 {
                head.push(format!("空闲 {}", self.ready));
            }
        } else {
            head.push(format!("空闲 {}/{denom}", self.ready));
        }
        let mut notes: Vec<String> = Vec::new();
        if self.external > 0 {
            notes.push(format!("外占 {}", self.external));
        }
        if self.draining > 0 {
            notes.push(format!("排空 {}", self.draining));
        }
        if self.queued_runs > 0 {
            notes.push(format!("排队 {}", self.queued_runs));
        }
        if self.disabled > 0 {
            notes.push(format!("停用 {}", self.disabled));
        }
        let mut out = head.join(" · ");
        if !notes.is_empty() {
            out.push_str(&format!("（{}）", notes.join("，")));
        }
        out
    }

    pub fn format_resume_detail_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for v in &self.views {
            if v.state == GpuNodeState::Disabled {
                continue;
            }
            let mem = match (v.mem_used_mib, v.mem_total_mib) {
                (Some(u), Some(t)) if t > 0 => {
                    format!("{:.0}/{:.0}G", u as f64 / 1024.0, t as f64 / 1024.0)
                }
                _ => v
                    .effective_vram_gb()
                    .map(|g| format!("{g}G"))
                    .unwrap_or_else(|| "—".into()),
            };
            let temp = v
                .temp_c
                .map(|t| {
                    if v.overheat {
                        format!(" · {t}°C!")
                    } else {
                        format!(" · {t}°C")
                    }
                })
                .unwrap_or_default();
            let extra = match v.state {
                GpuNodeState::Active => {
                    let who = v
                        .tickets
                        .iter()
                        .find(|t| t.running)
                        .or_else(|| v.tickets.first())
                        .map(|t| {
                            if !t.work_id.is_empty() {
                                format!("{}/{}", t.work_id, clip(&t.run, 20))
                            } else if !t.run.is_empty() {
                                clip(&t.run, 24)
                            } else {
                                clip(&t.label, 24)
                            }
                        })
                        .unwrap_or_else(|| format!("{} 个任务", v.active_count));
                    format!(" · {who}")
                }
                GpuNodeState::External => {
                    let proc = v
                        .processes
                        .iter()
                        .max_by_key(|p| p.used_mib)
                        .map(|p| {
                            let base = Path::new(&p.name)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&p.name);
                            format!(" · 外部 {}", clip(base, 18))
                        })
                        .unwrap_or_default();
                    proc
                }
                GpuNodeState::Draining => v
                    .admin_reason
                    .as_deref()
                    .map(|r| format!(" · {}", clip(r, 24)))
                    .unwrap_or_default(),
                GpuNodeState::Attention => v
                    .probe_error
                    .as_deref()
                    .map(|e| format!(" · {}", clip(e, 32)))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            lines.push(format!(
                "{} ({}) · {} · {mem}{temp}{extra}",
                v.config.id,
                v.config.host_display(),
                v.state.label_zh()
            ));
        }
        lines
    }

    pub fn to_snapshot_json(&self) -> Value {
        json!({
            "configured": true,
            "updatedAt": self.updated_at,
            "stale": self.stale,
            "lastError": self.last_error,
            "statusFile": self.status_file,
            "total": self.total(),
            "counts": {
                "ready": self.ready,
                "active": self.active,
                "external": self.external,
                "draining": self.draining,
                "attention": self.attention,
                "disabled": self.disabled,
            },
            "activeRuns": self.active_runs,
            "queuedRuns": self.queued_runs,
            "freeVramGb": self.free_vram_gb,
            "totalVramGb": self.total_vram_gb,
            "gpus": self.views.iter().map(GpuNodeView::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn to_summary_json(&self) -> Value {
        json!({
            "configured": true,
            "updatedAt": self.updated_at,
            "stale": self.stale,
            "lastError": self.last_error,
            "total": self.total(),
            "counts": {
                "ready": self.ready,
                "active": self.active,
                "external": self.external,
                "draining": self.draining,
                "attention": self.attention,
                "disabled": self.disabled,
            },
            "activeRuns": self.active_runs,
            "queuedRuns": self.queued_runs,
            "freeVramGb": self.free_vram_gb,
            "totalVramGb": self.total_vram_gb,
            "brief": self.format_resume_brief(),
        })
    }
}

pub fn inspect_readonly_with_nodes(
    nodes: &[GpuNodeConfig],
    state: &Path,
    cache: &Path,
    now: i64,
) -> Option<GpuSnapshotSummary> {
    if nodes.is_empty() {
        return None;
    }
    let (views, _, cache_doc) = evaluate_nodes_core(nodes, state, cache, true, true, now);
    let count_state = |st: GpuNodeState| views.iter().filter(|v| v.state == st).count();
    let ready = count_state(GpuNodeState::Ready);
    let active = count_state(GpuNodeState::Active);
    let external = count_state(GpuNodeState::External);
    let draining = count_state(GpuNodeState::Draining);
    let attention = count_state(GpuNodeState::Attention);
    let disabled = count_state(GpuNodeState::Disabled);
    let active_runs: usize = views.iter().map(|v| v.active_count).sum();
    let queued_runs: usize = views.iter().map(|v| v.queued_count).sum();
    let total_vram_gb: u64 = views
        .iter()
        .filter(|v| v.state != GpuNodeState::Disabled)
        .filter_map(|v| v.effective_vram_gb())
        .sum();
    let free_vram_gb: u64 = views
        .iter()
        .filter(|v| v.state == GpuNodeState::Ready)
        .filter_map(|v| {
            v.mem_free_mib
                .map(|m| m / 1024)
                .or_else(|| v.effective_vram_gb())
        })
        .sum();
    let updated_at = cache_doc
        .as_ref()
        .and_then(|c| c.get("updatedAt").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| views.iter().find_map(|v| v.probed_at.clone()));
    let stale = cache_doc
        .as_ref()
        .and_then(|c| c.get("stale").and_then(Value::as_bool))
        .unwrap_or_else(|| views.iter().all(|v| v.stale));
    let last_error = cache_doc
        .as_ref()
        .and_then(|c| c.get("lastError").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Some(GpuSnapshotSummary {
        views,
        updated_at,
        stale,
        last_error,
        status_file: status_cache_path_in(cache),
        ready,
        active,
        external,
        draining,
        attention,
        disabled,
        active_runs,
        queued_runs,
        free_vram_gb,
        total_vram_gb,
    })
}

/// Strictly read-only (zero-lock, zero-subprocess) GPU table inspection using user config `gpus[]`.
/// Returns `None` when `gpus[]` is not configured (P7 zero placeholder).
pub fn inspect_readonly_in(state: &Path, cache: &Path, now: i64) -> Option<GpuSnapshotSummary> {
    let doc = crate::config::read_file(&crate::config::user_path()).ok()??;
    let nodes = config::parse_nodes(&doc["gpus"]);
    inspect_readonly_with_nodes(&nodes, state, cache, now)
}
