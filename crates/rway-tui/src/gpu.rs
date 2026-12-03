//! Unified GPU node telemetry consumer for `rway-tui`.
//!
//! Strictly adheres to:
//! - W538 P1-1 (single source of truth): NEVER spawns `ssh` or `nvidia-smi` directly and NEVER
//!   duplicates NVML CSV parsing. Always consumes either W535's `~/.cache/delegate/gpu-status.json`
//!   (or `rway snapshot --json` `"gpus"`) or invokes `<rway> gpu status --json` in a background worker.
//! - P7: silently hidden (`None`) when `gpus[]` is unconfigured.
//! - P13: sparse background polling (5 min idle / 30 s active task, 10 s hard timeout),
//!   never blocking the UI render thread; `--dump-html` performs zero GPU subprocesses.

use crate::model::parse_iso_utc_epoch;
use crate::width::truncate;
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const GPU_IDLE_POLL_SECS: u64 = 300;
pub const GPU_ACTIVE_POLL_SECS: u64 = 30;
pub const GPU_CMD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GpuNodeState {
    #[default]
    Ready,
    Active,
    External,
    Draining,
    Attention,
    Disabled,
}

impl GpuNodeState {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Self::Active,
            "external" => Self::External,
            "draining" => Self::Draining,
            "attention" => Self::Attention,
            "disabled" => Self::Disabled,
            _ => Self::Ready,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Ready => "空闲",
            Self::Active => "使用中",
            Self::External => "外部占用",
            Self::Draining => "排空中",
            Self::Attention => "异常",
            Self::Disabled => "已停用",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Ready => "○",
            Self::Active => "⚡",
            Self::External => "◆",
            Self::Draining => "◇",
            Self::Attention => "⚠",
            Self::Disabled => "×",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct GpuProcess {
    pub pid: u32,
    pub name: String,
    pub used_mib: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct GpuTicket {
    pub pid: Option<u32>,
    pub run: String,
    pub work_id: String,
    pub label: String,
    pub since: String,
    pub running: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct GpuDevice {
    pub id: String,
    pub host: String,
    pub local: bool,
    pub gpu_index: Option<u32>,
    pub pci_bus_id: Option<String>,
    pub actual_pci_bus_id: Option<String>,
    pub pci_mismatch: bool,
    pub uuid: Option<String>,
    pub name: String,
    pub short_name: String,
    pub vram_gb: Option<u64>,
    pub tags: Vec<String>,
    pub max_concurrent: usize,
    pub temp_warn_c: Option<u32>,
    pub slice: Option<String>,
    pub memory_max: Option<String>,
    pub cpu_quota: Option<String>,
    pub state: GpuNodeState,
    pub state_label: String,
    pub admin_mode: String,
    pub admin_reason: Option<String>,
    pub admin_until: Option<String>,
    pub online: bool,
    pub stale: bool,
    pub overheat: bool,
    pub probe_error: Option<String>,
    pub probed_at: Option<String>,
    pub util_pct: Option<u32>,
    pub mem_used_mib: Option<u64>,
    pub mem_total_mib: Option<u64>,
    pub mem_free_mib: Option<u64>,
    pub temp_c: Option<u32>,
    pub power_w: Option<u32>,
    pub power_limit_w: Option<u32>,
    pub active_count: usize,
    pub queued_count: usize,
    pub external_used_mib: u64,
    pub external_heavy: bool,
    pub processes: Vec<GpuProcess>,
    pub tickets: Vec<GpuTicket>,
    pub note: Option<String>,
}

fn short_run_slug(run: &str) -> &str {
    // Strip `YYYYMMDD-HHMMSS-` prefix when present so run tails stay readable in tight columns.
    let bytes = run.as_bytes();
    if bytes.len() > 16
        && bytes[8] == b'-'
        && bytes[15] == b'-'
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[9..15].iter().all(u8::is_ascii_digit)
    {
        &run[16..]
    } else {
        run
    }
}

fn process_basename(raw: &str) -> &str {
    Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(raw)
}

impl GpuDevice {
    pub fn is_managed(&self) -> bool {
        !self.id.trim().is_empty()
    }

    pub fn display_id(&self) -> &str {
        if !self.id.trim().is_empty() {
            self.id.trim()
        } else if !self.short_name.trim().is_empty() {
            self.short_name.trim()
        } else if !self.name.trim().is_empty() {
            self.name.trim()
        } else {
            "GPU"
        }
    }

    pub fn default_inspect_cmd(&self) -> String {
        if self.is_managed() {
            if self.state == GpuNodeState::Attention {
                format!("rway gpu check {}", self.id)
            } else {
                format!("rway gpu show {}", self.id)
            }
        } else {
            "rway gpu status".to_string()
        }
    }

    pub fn host_display(&self) -> String {
        let host = if self.local || self.host == "localhost" || self.host.trim().is_empty() {
            "local"
        } else {
            self.host.trim()
        };
        match self.gpu_index {
            Some(idx) => format!("{host}:{idx}"),
            None => host.to_string(),
        }
    }

    pub fn mem_compact(&self) -> Option<String> {
        if let (Some(used), Some(total)) = (self.mem_used_mib, self.mem_total_mib) {
            if total > 0 {
                return Some(format!(
                    "{}/{}G",
                    mib_to_gib_rounded(used),
                    mib_to_gib_rounded(total)
                ));
            }
        }
        self.vram_gb.map(|g| format!("{g}G"))
    }

    pub fn occupant_label(&self, wide: bool) -> String {
        match self.state {
            GpuNodeState::Disabled => {
                if wide {
                    if let Some(ref r) = self.admin_reason {
                        format!("停用({})", truncate(r, 12))
                    } else {
                        "已停用".to_string()
                    }
                } else {
                    "停用".to_string()
                }
            }
            GpuNodeState::Draining => {
                if self.active_count > 0 {
                    format!("排空({})", self.active_count)
                } else {
                    "排空".to_string()
                }
            }
            GpuNodeState::Attention => {
                if self.pci_mismatch {
                    "PCI错".to_string()
                } else if self.overheat {
                    "超温".to_string()
                } else if !self.online {
                    "离线".to_string()
                } else {
                    "异常".to_string()
                }
            }
            GpuNodeState::Active => {
                let first = self
                    .tickets
                    .iter()
                    .find(|t| t.running)
                    .or_else(|| self.tickets.first());
                let base = match first {
                    Some(t) if !t.work_id.is_empty() => {
                        if wide && !t.run.is_empty() {
                            format!("{}/{}", t.work_id, truncate(short_run_slug(&t.run), 12))
                        } else {
                            t.work_id.clone()
                        }
                    }
                    Some(t) if !t.run.is_empty() => {
                        truncate(short_run_slug(&t.run), if wide { 16 } else { 8 })
                    }
                    Some(t) if !t.label.is_empty() => {
                        truncate(&t.label, if wide { 16 } else { 8 })
                    }
                    _ => format!("在跑{}", self.active_count.max(1)),
                };
                if self.queued_count > 0 {
                    format!("{base}+{}", self.queued_count)
                } else {
                    base
                }
            }
            GpuNodeState::External => {
                if let Some(p) = self.processes.iter().max_by_key(|p| p.used_mib) {
                    let pname = process_basename(&p.name);
                    if wide {
                        format!("[外部 {}]", truncate(pname, 12))
                    } else {
                        format!("外:{}", truncate(pname, 8))
                    }
                } else if wide {
                    "[外部占用]".to_string()
                } else {
                    "外占".to_string()
                }
            }
            GpuNodeState::Ready => "空闲".to_string(),
        }
    }

    /// Adaptive node-table row for `ui_compute.rs` across 24..100 column cards.
    pub fn format_node_row(&self, max_w: usize) -> String {
        if !self.is_managed() {
            return self.summary_line();
        }
        let id = self.id.trim();
        let mem = self.mem_compact().unwrap_or_else(|| "--".to_string());
        let temp_wide = self.temp_c.map(|t| {
            if self.overheat {
                format!("{t}°C!")
            } else {
                format!("{t}°C")
            }
        });
        let temp_short = self.temp_c.map(|t| {
            if self.overheat {
                format!("{t}°!")
            } else {
                format!("{t}°")
            }
        });
        let util = self.util_pct.map(|u| format!("{u}%"));

        if self.state == GpuNodeState::Disabled {
            let occ = self.occupant_label(max_w >= 46);
            return format!("× {id} {mem} {occ}");
        }
        if !self.online && self.state == GpuNodeState::Attention {
            let err = self
                .probe_error
                .as_deref()
                .map(|e| format!(" ({})", truncate(e, 14)))
                .unwrap_or_default();
            if max_w >= 42 {
                return format!("⚠ {id} 离线{err}");
            }
            return format!("⚠ {id} 离线");
        }

        if max_w >= 54 {
            let mut parts = vec![format!("{} {:<14}", self.state.icon(), truncate(id, 14))];
            parts.push(format!("{mem:<6}"));
            if let Some(ref u) = util {
                parts.push(format!("{u:>4}"));
            }
            if let Some(ref t) = temp_wide {
                parts.push(format!("{t:>5}"));
            }
            parts.push(self.occupant_label(true));
            return parts.join(" ");
        }

        if max_w >= 36 {
            let mut parts = vec![format!("{} {}", self.state.icon(), truncate(id, 14))];
            parts.push(mem);
            if let Some(ref t) = temp_short {
                parts.push(t.clone());
            } else if let Some(ref u) = util {
                parts.push(u.clone());
            }
            parts.push(self.occupant_label(max_w >= 44));
            return parts.join(" ");
        }

        // Ultra-compact (< 36 cols, e.g. 120-col combined compute card left half ≈ 26 cols):
        // Keep full node ID + VRAM + temp + concise status/occupant.
        let mut parts = vec![truncate(id, 11)];
        parts.push(mem);
        if let Some(ref t) = temp_short {
            parts.push(t.clone());
        }
        let tag = match self.state {
            GpuNodeState::Ready => "空".to_string(),
            GpuNodeState::External => "外".to_string(),
            GpuNodeState::Draining => "排".to_string(),
            GpuNodeState::Attention => "⚠".to_string(),
            GpuNodeState::Disabled => "停".to_string(),
            GpuNodeState::Active => self.occupant_label(false),
        };
        parts.push(tag);
        parts.join(" ")
    }

    /// Compact legacy metrics string like `5090 · 42% · 12/32G · 180W`.
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        let model = if !self.short_name.trim().is_empty() {
            self.short_name.trim().to_string()
        } else {
            shorten_gpu_name(&self.name)
        };
        parts.push(model);
        if let Some(u) = self.util_pct {
            parts.push(format!("{u}%"));
        }
        if let (Some(used), Some(total)) = (self.mem_used_mib, self.mem_total_mib) {
            if total > 0 {
                parts.push(format!(
                    "{}/{}G",
                    mib_to_gib_rounded(used),
                    mib_to_gib_rounded(total)
                ));
            }
        }
        if let Some(p) = self.power_w {
            parts.push(format!("{p}W"));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuCounts {
    pub total: usize,
    pub enabled: usize,
    pub ready: usize,
    pub active: usize,
    pub external: usize,
    pub draining: usize,
    pub attention: usize,
    pub disabled: usize,
    pub queued_runs: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct GpuState {
    pub devices: Vec<GpuDevice>,
    pub updated_at_epoch: Option<i64>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub status_file: Option<String>,
}

impl GpuState {
    pub fn is_managed_table(&self) -> bool {
        self.devices.iter().any(GpuDevice::is_managed)
    }

    pub fn counts(&self) -> GpuCounts {
        let mut c = GpuCounts {
            total: self.devices.len(),
            ..GpuCounts::default()
        };
        for d in &self.devices {
            c.queued_runs += d.queued_count;
            match d.state {
                GpuNodeState::Ready => c.ready += 1,
                GpuNodeState::Active => c.active += 1,
                GpuNodeState::External => c.external += 1,
                GpuNodeState::Draining => c.draining += 1,
                GpuNodeState::Attention => c.attention += 1,
                GpuNodeState::Disabled => c.disabled += 1,
            }
        }
        c.enabled = c.total.saturating_sub(c.disabled);
        c
    }

    pub fn has_attention(&self) -> bool {
        self.devices.iter().any(|d| d.state == GpuNodeState::Attention)
    }

    /// Primary GPU device for top-bar capsule (active/busy highest utilization, else first).
    pub fn primary_device(&self) -> Option<&GpuDevice> {
        self.devices
            .iter()
            .filter(|d| d.state != GpuNodeState::Disabled)
            .max_by_key(|d| {
                let state_rank = match d.state {
                    GpuNodeState::Active => 3u8,
                    GpuNodeState::External => 2,
                    GpuNodeState::Draining => 1,
                    _ => 0,
                };
                (state_rank, d.util_pct.unwrap_or(0), d.mem_used_mib.unwrap_or(0))
            })
            .or_else(|| self.devices.first())
    }

    /// True if any GPU is actively running an rway task or reports >= 15% compute utilization.
    pub fn is_busy(&self) -> bool {
        self.devices.iter().any(|d| {
            d.state == GpuNodeState::Active
                || d.state == GpuNodeState::External
                || d.active_count > 0
                || d.util_pct.is_some_and(|u| u >= 15)
        })
    }
}

pub enum GpuCmd {
    Refresh { manual: bool, dedicated: bool },
    Shutdown,
}

pub enum GpuEvent {
    Refreshed {
        state: Option<GpuState>,
        manual: bool,
        dedicated: bool,
        error: Option<String>,
    },
}

/// Merge a background `rway gpu status --json` refresh into `current`.
/// Preserves snapshot-loaded `current` (marked stale) when a probe fails before worker cache warms.
/// Returns `(dirty, optional_toast)`.
pub(crate) fn merge_gpu_refresh(
    current: &mut Option<GpuState>,
    state: Option<GpuState>,
    error: Option<String>,
    manual: bool,
    dedicated: bool,
    has_colab: bool,
) -> (bool, Option<String>) {
    let mut dirty = false;
    if state.is_none() && error.is_some() {
        if let Some(existing) = current.as_mut() {
            if !existing.devices.is_empty() {
                existing.stale = true;
                existing.last_error = error.clone();
                dirty = true;
            }
        }
    } else if *current != state {
        *current = state;
        dirty = true;
    } else if manual || dedicated {
        dirty = true;
    }
    let toast = if dedicated || (manual && !has_colab) {
        match (error, current.is_some()) {
            (Some(err), true) => Some(format!("GPU 刷新失败（沿用缓存）：{err}")),
            (None, true) => Some("GPU 状态已刷新".to_string()),
            _ => None,
        }
    } else {
        None
    };
    (dirty, toast)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GpuDetailKeyOutcome {
    Close,
    Redraw,
    Refresh,
    Copy(String),
    Noop,
}

pub(crate) fn step_gpu_detail_key(
    gpu: Option<&GpuState>,
    selected: &mut usize,
    scroll: &mut usize,
    code: crossterm::event::KeyCode,
) -> GpuDetailKeyOutcome {
    use crossterm::event::KeyCode;
    let count = gpu.map_or(0, |g| g.devices.len());
    if count == 0 {
        return GpuDetailKeyOutcome::Close;
    }
    if *selected >= count {
        *selected = count - 1;
        *scroll = 0;
    }
    match code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => GpuDetailKeyOutcome::Close,
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Right | KeyCode::Char('l') => {
            if count > 1 {
                *selected = (*selected + 1) % count;
                *scroll = 0;
            } else {
                *scroll = scroll.saturating_add(1);
            }
            GpuDetailKeyOutcome::Redraw
        }
        KeyCode::Up | KeyCode::Char('k') | KeyCode::Left | KeyCode::Char('h') => {
            if count > 1 {
                *selected = if *selected == 0 { count - 1 } else { *selected - 1 };
                *scroll = 0;
            } else {
                *scroll = scroll.saturating_sub(1);
            }
            GpuDetailKeyOutcome::Redraw
        }
        KeyCode::PageDown | KeyCode::Char(' ') => {
            *scroll = scroll.saturating_add(8);
            GpuDetailKeyOutcome::Redraw
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(8);
            GpuDetailKeyOutcome::Redraw
        }
        KeyCode::Char('r') | KeyCode::Char('R') => GpuDetailKeyOutcome::Refresh,
        KeyCode::Char('y') => gpu
            .and_then(|g| g.devices.get(*selected))
            .map(|d| GpuDetailKeyOutcome::Copy(d.default_inspect_cmd()))
            .unwrap_or(GpuDetailKeyOutcome::Noop),
        _ => GpuDetailKeyOutcome::Noop,
    }
}

pub fn mib_to_gib_rounded(mib: u64) -> u64 {
    mib.saturating_add(512) / 1024
}

/// Condense verbose GPU product names into compact dashboard identifiers (fallback for v1 JSON).
pub fn shorten_gpu_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "GPU".to_string();
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let lower = tokens[idx].to_ascii_lowercase();
        if matches!(lower.as_str(), "nvidia" | "geforce" | "tesla" | "quadro") {
            idx += 1;
        } else {
            break;
        }
    }
    let rest = &tokens[idx..];
    if rest.is_empty() {
        return "GPU".to_string();
    }

    let first_lower = rest[0].to_ascii_lowercase();
    if matches!(first_lower.as_str(), "rtx" | "gtx" | "cmp") && rest.len() >= 2 {
        let model = rest[1].split('-').next().unwrap_or(rest[1]);
        let starts_num_or_a_num = model.bytes().next().is_some_and(|b| b.is_ascii_digit())
            || (model.len() >= 2
                && matches!(model.as_bytes()[0], b'A' | b'a')
                && model.as_bytes()[1].is_ascii_digit());
        if starts_num_or_a_num {
            let mut out = model.to_string();
            if let Some(next) = rest.get(2) {
                let nl = next.to_ascii_lowercase();
                if matches!(nl.as_str(), "ti" | "super" | "d") {
                    out.push_str(match nl.as_str() {
                        "ti" => "Ti",
                        "super" => "S",
                        "d" => "D",
                        _ => next,
                    });
                }
            }
            return out;
        }
    }

    let head = rest[0].split('-').next().unwrap_or(rest[0]);
    let head_is_sku = head.len() <= 8
        && head.bytes().any(|b| b.is_ascii_digit())
        && head.bytes().all(|b| b.is_ascii_alphanumeric());
    if head_is_sku {
        return head.to_string();
    }

    let joined = rest.join(" ");
    if joined.chars().count() > 14 {
        joined.chars().take(14).collect()
    } else {
        joined
    }
}

/// Format ultra-compact top-bar GPU capsule candidates from widest to narrowest.
pub fn format_gpu_capsule_candidates(state: &GpuState) -> Vec<String> {
    let Some(dev) = state.primary_device() else {
        return Vec::new();
    };
    let stale_suffix = if state.stale { "(旧)" } else { "" };

    if state.is_managed_table() {
        let c = state.counts();
        let denom = c.enabled.max(c.total);
        let mut out = Vec::new();
        if c.attention > 0 {
            let bad = state
                .devices
                .iter()
                .find(|d| d.state == GpuNodeState::Attention)
                .map(GpuDevice::display_id)
                .unwrap_or("GPU");
            out.push(format!("GPU ⚠ {bad} 异常{stale_suffix}"));
            out.push(format!("GPU ⚠ 异常 {}/{denom}", c.attention));
            out.push(format!("GPU ⚠ {}", c.attention));
            return out;
        }
        let busy_n = c.active + c.external;
        if busy_n > 0 {
            let model = if !dev.short_name.trim().is_empty() {
                dev.short_name.trim()
            } else {
                dev.display_id()
            };
            let mem_part = dev.mem_compact();
            match (dev.util_pct, &mem_part) {
                (Some(u), Some(mem)) => {
                    out.push(format!(
                        "GPU ⚡ {busy_n}/{denom} · {model} {u}% {mem}{stale_suffix}"
                    ));
                    out.push(format!("GPU ⚡ {busy_n}/{denom} · {model} {u}%{stale_suffix}"));
                }
                (Some(u), None) => {
                    out.push(format!("GPU ⚡ {busy_n}/{denom} · {model} {u}%{stale_suffix}"));
                }
                (None, Some(mem)) => {
                    out.push(format!("GPU ⚡ {busy_n}/{denom} · {model} {mem}{stale_suffix}"));
                }
                (None, None) => {}
            }
            out.push(format!("GPU ⚡ {busy_n}/{denom}{stale_suffix}"));
            return out;
        }
        out.push(format!("GPU 0/{denom} 空闲{stale_suffix}"));
        out.push(format!("GPU {}/{denom}", c.ready));
        return out;
    }

    // Legacy v1 `gpu-status.json` format (without managed node `id`).
    let model = if !dev.short_name.trim().is_empty() {
        dev.short_name.trim()
    } else {
        "GPU"
    };
    let extra = if state.devices.len() > 1 {
        format!(" +{}", state.devices.len() - 1)
    } else {
        String::new()
    };

    let mut out = Vec::new();
    let mem_part = match (dev.mem_used_mib, dev.mem_total_mib) {
        (Some(u), Some(t)) if t > 0 => {
            Some(format!("{}/{}G", mib_to_gib_rounded(u), mib_to_gib_rounded(t)))
        }
        _ => None,
    };

    if let (Some(u), Some(ref mem)) = (dev.util_pct, &mem_part) {
        out.push(format!("GPU {model} {u}% · {mem}{extra}{stale_suffix}"));
    }
    if let Some(u) = dev.util_pct {
        out.push(format!("GPU {model} {u}%{extra}{stale_suffix}"));
    } else if let Some(ref mem) = mem_part {
        out.push(format!("GPU {model} {mem}{extra}{stale_suffix}"));
    } else {
        out.push(format!("GPU {model}{extra}{stale_suffix}"));
    }
    out
}

pub fn gpu_status_override_set() -> bool {
    ["RWAY_GPU_STATUS_FILE", "DELEGATE_GPU_STATUS_FILE"]
        .into_iter()
        .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
}

pub fn gpu_status_path(home: Option<&Path>) -> Option<PathBuf> {
    for key in ["RWAY_GPU_STATUS_FILE", "DELEGATE_GPU_STATUS_FILE"] {
        if let Some(raw) = env::var_os(key) {
            let p = PathBuf::from(raw);
            if !p.as_os_str().is_empty() {
                return Some(p);
            }
        }
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("delegate").join("gpu-status.json"));
    }
    home.map(|h| h.join(".cache").join("delegate").join("gpu-status.json"))
}

/// Read-only load of `~/.cache/delegate/gpu-status.json` (or `DELEGATE_GPU_STATUS_FILE`)
/// with zero subprocesses.
pub fn load_gpu_state_from_file(home: Option<&Path>) -> Option<GpuState> {
    let path = gpu_status_path(home)?;
    let raw = fs::read_to_string(&path).ok()?;
    let mut state = parse_gpu_status_json(&raw)?;
    if state.status_file.is_none() {
        state.status_file = Some(path.to_string_lossy().into_owned());
    }
    Some(state)
}

fn parse_optional_u32(field: &str) -> Option<u32> {
    let t = field.trim();
    if t.is_empty() || t.starts_with('[') || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let clean = t.trim_end_matches(['%', 'W', 'w', 'C', 'c']).trim();
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u32)
}

fn parse_optional_u64(field: &str) -> Option<u64> {
    let t = field.trim();
    if t.is_empty() || t.starts_with('[') || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let clean = t
        .trim_end_matches("MiB")
        .trim_end_matches("MB")
        .trim();
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
}

fn json_u32(v: &Value, keys: &[&str]) -> Option<u32> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(u) = val.as_u64() {
                return u32::try_from(u).ok();
            }
            if let Some(f) = val.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                return Some(f.round() as u32);
            }
            if let Some(s) = val.as_str() {
                if let Some(parsed) = parse_optional_u32(s) {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn json_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(u) = val.as_u64() {
                return Some(u);
            }
            if let Some(f) = val.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                return Some(f.round() as u64);
            }
            if let Some(s) = val.as_str() {
                if let Some(parsed) = parse_optional_u64(s) {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn json_opt_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Parse a `Value` from `rway gpu status --json`, `rway snapshot --json` (`doc["gpus"]`),
/// or `~/.cache/delegate/gpu-status.json` (schemaVersion 2 and legacy v1).
pub fn parse_gpu_status_value(root: &Value) -> Option<GpuState> {
    if !root.is_object() {
        return None;
    }
    if root.get("configured").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let default_host = root
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let updated_at_epoch = root
        .get("updatedAt")
        .or_else(|| root.get("updated_at"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(parse_iso_utc_epoch))
        });
    let stale = root.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let last_error = json_opt_str(root, &["lastError", "last_error"]);
    let status_file = json_opt_str(root, &["statusFile", "status_file"]);

    let arr = root
        .get("gpus")
        .or_else(|| root.get("devices"))
        .and_then(Value::as_array)?;

    let mut devices = Vec::new();
    for item in arr {
        let id = json_opt_str(item, &["id"]).unwrap_or_default();
        let name = json_opt_str(item, &["name", "model"]).unwrap_or_default();
        let short_override = json_opt_str(item, &["shortName", "short_name"]);
        if id.is_empty() && name.is_empty() && short_override.is_none() {
            continue;
        }
        let host = json_opt_str(item, &["host"]).unwrap_or_else(|| default_host.clone());
        let local = item
            .get("local")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| host == "localhost");
        let gpu_index = json_u32(item, &["gpuIndex", "gpu_index", "index"]);
        let pci_bus_id = json_opt_str(item, &["pciBusId", "pci_bus_id"]);
        let actual_pci_bus_id = json_opt_str(item, &["actualPciBusId", "actual_pci_bus_id"]);
        let pci_mismatch = item
            .get("pciMismatch")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let uuid = json_opt_str(item, &["uuid"]);
        let short_name = short_override.unwrap_or_else(|| {
            if !name.is_empty() {
                shorten_gpu_name(&name)
            } else {
                id.clone()
            }
        });
        let vram_gb = json_u64(item, &["vramGb", "vram_gb"]);
        let tags: Vec<String> = item
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let max_concurrent = item
            .get("maxConcurrent")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .unwrap_or(1);
        let temp_warn_c = json_u32(item, &["tempWarnC", "temp_warn_c"]);
        let slice = json_opt_str(item, &["slice"]);
        let memory_max = json_opt_str(item, &["memoryMax", "memory_max"]);
        let cpu_quota = json_opt_str(item, &["cpuQuota", "cpu_quota"]);
        let online = item.get("online").and_then(Value::as_bool).unwrap_or(true);
        let item_stale = item.get("stale").and_then(Value::as_bool).unwrap_or(stale);
        let overheat = item
            .get("overheat")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let probe_error = json_opt_str(item, &["probeError", "probe_error"]);
        let probed_at = json_opt_str(item, &["probedAt", "probed_at"]);
        let admin_mode = json_opt_str(item, &["adminMode", "admin_mode"])
            .unwrap_or_else(|| "enabled".to_string());
        let admin_reason = json_opt_str(item, &["adminReason", "admin_reason"]);
        let admin_until = json_opt_str(item, &["adminUntil", "admin_until"]);

        let util_pct = json_u32(item, &["utilPct", "util_pct", "utilization", "util"]);
        let mem_used_mib = json_u64(
            item,
            &[
                "memUsedMiB",
                "mem_used_mib",
                "memoryUsedMiB",
                "memUsedMb",
                "memory_used",
            ],
        );
        let mem_total_mib = json_u64(
            item,
            &[
                "memTotalMiB",
                "mem_total_mib",
                "memoryTotalMiB",
                "memTotalMb",
                "memory_total",
            ],
        );
        let mem_free_mib = json_u64(item, &["memFreeMiB", "mem_free_mib"]).or_else(|| {
            match (mem_total_mib, mem_used_mib) {
                (Some(t), Some(u)) => Some(t.saturating_sub(u)),
                _ => None,
            }
        });
        let temp_c = json_u32(item, &["tempC", "temp_c", "temperature"]);
        let power_w = json_u32(item, &["powerW", "power_w", "powerDraw", "power_draw"]);
        let power_limit_w = json_u32(item, &["powerLimitW", "power_limit_w"]);
        let active_count = item
            .get("activeCount")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        let queued_count = item
            .get("queuedCount")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        let external_used_mib = json_u64(item, &["externalUsedMiB", "external_used_mib"]).unwrap_or(0);
        let external_heavy = item
            .get("externalHeavy")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut processes = Vec::new();
        if let Some(procs) = item.get("processes").and_then(Value::as_array) {
            for p in procs {
                if let Some(pid) = json_u32(p, &["pid"]) {
                    let pname = json_opt_str(p, &["name", "processName"]).unwrap_or_default();
                    let used_mib = json_u64(p, &["usedMiB", "used_mib"]).unwrap_or(0);
                    processes.push(GpuProcess {
                        pid,
                        name: pname,
                        used_mib,
                    });
                }
            }
        }

        let mut tickets = Vec::new();
        if let Some(tks) = item.get("tickets").and_then(Value::as_array) {
            for t in tks {
                tickets.push(GpuTicket {
                    pid: json_u32(t, &["pid"]),
                    run: json_opt_str(t, &["run"]).unwrap_or_default(),
                    work_id: json_opt_str(t, &["workId", "work_id"]).unwrap_or_default(),
                    label: json_opt_str(t, &["label"]).unwrap_or_default(),
                    since: json_opt_str(t, &["since"]).unwrap_or_default(),
                    running: t.get("running").and_then(Value::as_bool).unwrap_or(false),
                });
            }
        }

        let state = match item.get("state").and_then(Value::as_str) {
            Some(st) if !st.trim().is_empty() => GpuNodeState::parse(st),
            _ => {
                if admin_mode == "disabled" {
                    GpuNodeState::Disabled
                } else if !online || pci_mismatch || overheat {
                    GpuNodeState::Attention
                } else if admin_mode == "draining" {
                    GpuNodeState::Draining
                } else if active_count > 0 {
                    GpuNodeState::Active
                } else if external_heavy {
                    GpuNodeState::External
                } else {
                    GpuNodeState::Ready
                }
            }
        };
        let state_label = json_opt_str(item, &["stateLabel", "state_label"])
            .unwrap_or_else(|| state.label_zh().to_string());
        let note = json_opt_str(item, &["note"]);

        devices.push(GpuDevice {
            id,
            host,
            local,
            gpu_index,
            pci_bus_id,
            actual_pci_bus_id,
            pci_mismatch,
            uuid,
            name: if name.is_empty() {
                short_name.clone()
            } else {
                name
            },
            short_name,
            vram_gb,
            tags,
            max_concurrent,
            temp_warn_c,
            slice,
            memory_max,
            cpu_quota,
            state,
            state_label,
            admin_mode,
            admin_reason,
            admin_until,
            online,
            stale: item_stale,
            overheat,
            probe_error,
            probed_at,
            util_pct,
            mem_used_mib,
            mem_total_mib,
            mem_free_mib,
            temp_c,
            power_w,
            power_limit_w,
            active_count,
            queued_count,
            external_used_mib,
            external_heavy,
            processes,
            tickets,
            note,
        });
    }

    if devices.is_empty() {
        return None;
    }

    let eff_updated = updated_at_epoch.or_else(|| {
        devices
            .iter()
            .filter_map(|d| d.probed_at.as_deref().and_then(parse_iso_utc_epoch))
            .max()
    });

    Some(GpuState {
        devices,
        updated_at_epoch: eff_updated,
        stale,
        last_error,
        status_file,
    })
}

/// Parse JSON text from `rway gpu status --json` or `~/.cache/delegate/gpu-status.json`.
pub fn parse_gpu_status_json(raw: &str) -> Option<GpuState> {
    let root: Value = serde_json::from_str(raw).ok()?;
    parse_gpu_status_value(&root)
}

/// Execute `<rway> gpu status --json` with stdin disconnected (`/dev/null`) and a hard timeout.
fn run_command_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the child into its own
        // process group so timeouts kill `rway gpu status` and any child probes cleanly.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let kill_child_tree = |child: &mut std::process::Child| {
        #[cfg(unix)]
        if child_pid > 0 && child_pid <= i32::MAX as u32 {
            // SAFETY: child was placed in its own process group via `setpgid(0, 0)`.
            unsafe {
                libc::kill(-(child_pid as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_child_tree(&mut child);
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(format!("超时 (>{}s)", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_child_tree(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(e.to_string());
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    if status.success() {
        return Ok(stdout);
    }
    let msg = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("exit {}", status.code().unwrap_or(-1)));
    Err(msg)
}

/// Poll GPU state exclusively through `<rway> gpu status --json` (single source of truth),
/// degrading gracefully to `~/.cache/delegate/gpu-status.json` or previous cached state on error.
pub fn poll_gpu_via_cli(
    rway_bin: &Path,
    status_path: Option<&Path>,
    prev: Option<&GpuState>,
    timeout: Duration,
) -> (Option<GpuState>, Option<String>) {
    match run_command_with_timeout(rway_bin, &["gpu", "status", "--json"], timeout) {
        Ok(stdout) => {
            if let Ok(root) = serde_json::from_str::<Value>(&stdout) {
                if root.get("configured").and_then(Value::as_bool) == Some(false) {
                    if gpu_status_override_set() {
                        let fallback = status_path
                            .and_then(|p| fs::read_to_string(p).ok())
                            .and_then(|raw| parse_gpu_status_json(&raw));
                        return (fallback, None);
                    }
                    return (None, None);
                }
                if let Some(mut state) = parse_gpu_status_value(&root) {
                    if state.status_file.is_none() {
                        state.status_file =
                            status_path.map(|p| p.to_string_lossy().into_owned());
                    }
                    let err = state.last_error.clone();
                    return (Some(state), err);
                }
            }
            let err = "rway gpu status --json 返回格式无效".to_string();
            degrade_to_cache(status_path, prev, err)
        }
        Err(err) => degrade_to_cache(status_path, prev, err),
    }
}

fn degrade_to_cache(
    status_path: Option<&Path>,
    prev: Option<&GpuState>,
    err: String,
) -> (Option<GpuState>, Option<String>) {
    if let Some(p) = prev {
        if !p.devices.is_empty() {
            let mut next = p.clone();
            next.stale = true;
            next.last_error = Some(err.clone());
            return (Some(next), Some(err));
        }
    }
    if gpu_status_override_set() {
        if let Some(mut fs_state) = status_path
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| parse_gpu_status_json(&raw))
        {
            fs_state.stale = true;
            fs_state.last_error = Some(err.clone());
            return (Some(fs_state), Some(err));
        }
    }
    (None, Some(err))
}

/// Spawn background worker thread that refreshes GPU state solely by calling `<rway> gpu status --json`.
pub fn spawn_gpu_worker(
    rway_bin: PathBuf,
    home: Option<PathBuf>,
) -> (
    mpsc::Sender<GpuCmd>,
    mpsc::Receiver<GpuEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<GpuCmd>();
    let (tx_ev, rx_ev) = mpsc::channel::<GpuEvent>();
    let handle = thread::spawn(move || {
        let status_path = gpu_status_path(home.as_deref());
        let mut cached: Option<GpuState> = None;

        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                GpuCmd::Refresh { manual, dedicated } => {
                    let (state, error) = poll_gpu_via_cli(
                        &rway_bin,
                        status_path.as_deref(),
                        cached.as_ref(),
                        GPU_CMD_TIMEOUT,
                    );
                    if state.is_some() || error.is_none() {
                        cached = state.clone();
                    }
                    if tx_ev
                        .send(GpuEvent::Refreshed {
                            state,
                            manual,
                            dedicated,
                            error,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                GpuCmd::Shutdown => break,
            }
        }
    });
    (tx_cmd, rx_ev, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_gpu_names_covers_consumer_and_datacenter_models() {
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 5090"), "5090");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 5090 D"), "5090D");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 4090"), "4090");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 3090 Ti"), "3090Ti");
        assert_eq!(shorten_gpu_name("NVIDIA CMP 170HX"), "170HX");
        assert_eq!(shorten_gpu_name("NVIDIA RTX A6000"), "A6000");
        assert_eq!(shorten_gpu_name("NVIDIA A100-SXM4-80GB"), "A100");
        assert_eq!(shorten_gpu_name("NVIDIA H100 80GB HBM3"), "H100");
        assert_eq!(shorten_gpu_name("Tesla T4"), "T4");
        assert_eq!(shorten_gpu_name(""), "GPU");
    }

    #[test]
    fn parses_v2_gpu_status_json_with_tickets_processes_and_admin_state() {
        let raw = r#"{
            "schemaVersion": 2,
            "configured": true,
            "updatedAt": "2026-12-04T01:00:00Z",
            "stale": false,
            "gpus": [
                {
                    "id": "gpu-box-3080-0",
                    "host": "gpu-box",
                    "local": false,
                    "gpuIndex": 0,
                    "pciBusId": "0000:01:00.0",
                    "actualPciBusId": "0000:01:00.0",
                    "pciMismatch": false,
                    "name": "RTX 3080 20GB",
                    "shortName": "3080",
                    "vramGb": 20,
                    "tags": ["bf16", "20gb", "remote"],
                    "slice": "delegate-gpu.slice",
                    "memoryMax": "48G",
                    "cpuQuota": "1600%",
                    "state": "active",
                    "stateLabel": "使用中",
                    "adminMode": "enabled",
                    "online": true,
                    "utilPct": 82,
                    "memUsedMiB": 14336,
                    "memTotalMiB": 20480,
                    "tempC": 68,
                    "powerW": 240,
                    "activeCount": 1,
                    "queuedCount": 1,
                    "tickets": [
                        {"pid": 1234, "run": "20261204-010000-train-rl", "workId": "W536", "label": "uv run train.py", "since": "01:00:00", "running": true}
                    ]
                },
                {
                    "id": "local-170hx",
                    "host": "localhost",
                    "local": true,
                    "gpuIndex": 1,
                    "pciBusId": "0000:c4:00.0",
                    "actualPciBusId": "0000:c4:00.0",
                    "name": "NVIDIA CMP 170HX",
                    "shortName": "170HX",
                    "vramGb": 40,
                    "state": "external",
                    "adminMode": "enabled",
                    "online": true,
                    "utilPct": 99,
                    "memUsedMiB": 24576,
                    "memTotalMiB": 40960,
                    "tempC": 70,
                    "powerW": 206,
                    "externalUsedMiB": 24576,
                    "externalHeavy": true,
                    "processes": [
                        {"pid": 9001, "name": "/usr/bin/python3", "usedMiB": 24500}
                    ]
                },
                {
                    "id": "gpu-box-3080-1",
                    "host": "gpu-box",
                    "local": false,
                    "gpuIndex": 1,
                    "name": "RTX 3080 20GB",
                    "shortName": "3080",
                    "vramGb": 20,
                    "state": "draining",
                    "adminMode": "draining",
                    "adminReason": "维护",
                    "online": true,
                    "utilPct": 0,
                    "memUsedMiB": 512,
                    "memTotalMiB": 20480,
                    "tempC": 34
                }
            ]
        }"#;

        let st = parse_gpu_status_json(raw).expect("parse v2 gpu status");
        assert!(st.is_managed_table());
        assert_eq!(st.devices.len(), 3);
        let c = st.counts();
        assert_eq!(c.active, 1);
        assert_eq!(c.external, 1);
        assert_eq!(c.draining, 1);
        assert_eq!(c.queued_runs, 1);
        assert!(st.is_busy());

        let row0_wide = st.devices[0].format_node_row(60);
        assert!(row0_wide.contains("gpu-box-3080-0") && row0_wide.contains("14/20G") && row0_wide.contains("68°C") && row0_wide.contains("W536/train-rl+1"), "{row0_wide}");

        let row1_med = st.devices[1].format_node_row(40);
        assert!(row1_med.contains("local-170hx") && row1_med.contains("24/40G") && row1_med.contains("70°") && row1_med.contains("外:python3"), "{row1_med}");

        let row2_compact = st.devices[2].format_node_row(26);
        assert!(row2_compact.contains("gpu-box-30") && row2_compact.contains("34°") && row2_compact.contains("排"), "{row2_compact}");

        let caps = format_gpu_capsule_candidates(&st);
        assert!(caps[0].contains("GPU ⚡ 2/3"), "{caps:?}");
    }

    #[test]
    fn unconfigured_json_returns_none_for_p7_zero_placeholder() {
        let raw = r#"{"configured": false, "message": "未配置 GPU 节点", "gpus": []}"#;
        assert!(parse_gpu_status_json(raw).is_none());
    }

    #[test]
    fn poll_gpu_via_cli_parses_rway_json_and_degrades_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "rway-tui-gpu-cli-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let ok_bin = dir.join("fake-rway-ok");
        fs::write(
            &ok_bin,
            "#!/bin/sh\necho '{\"configured\":true,\"updatedAt\":\"2026-12-04T01:00:00Z\",\"gpus\":[{\"id\":\"local-170hx\",\"host\":\"localhost\",\"local\":true,\"gpuIndex\":1,\"name\":\"NVIDIA CMP 170HX\",\"shortName\":\"170HX\",\"state\":\"ready\",\"online\":true,\"utilPct\":0,\"memUsedMiB\":512,\"memTotalMiB\":40960,\"tempC\":35}]}'\n",
        )
        .unwrap();
        fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let (st, err) = poll_gpu_via_cli(&ok_bin, None, None, Duration::from_secs(2));
        assert!(err.is_none());
        let st = st.expect("should parse state");
        assert_eq!(st.devices.len(), 1);
        assert_eq!(st.devices[0].id, "local-170hx");

        // Timeout degrades gracefully to previous state marked stale.
        let slow_bin = dir.join("fake-rway-slow");
        fs::write(&slow_bin, "#!/bin/sh\nsleep 5\n").unwrap();
        fs::set_permissions(&slow_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let (degraded, derr) =
            poll_gpu_via_cli(&slow_bin, None, Some(&st), Duration::from_millis(120));
        assert!(derr.as_deref().is_some_and(|e| e.contains("超时")));
        let degraded = degraded.expect("should keep stale previous state");
        assert!(degraded.stale);
        assert_eq!(degraded.devices[0].id, "local-170hx");

        // Unconfigured returns None cleanly.
        let empty_bin = dir.join("fake-rway-empty");
        fs::write(&empty_bin, "#!/bin/sh\necho '{\"configured\":false,\"gpus\":[]}'\n").unwrap();
        fs::set_permissions(&empty_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let (none_st, none_err) = poll_gpu_via_cli(&empty_bin, None, Some(&st), Duration::from_secs(2));
        assert!(none_st.is_none() && none_err.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
