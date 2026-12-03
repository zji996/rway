//! Configuration model, validation, and PCI Bus ID normalization for `rway gpu`.

use crate::common::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path};

pub const DEFAULT_GPU_PROGRAMS: &[&str] = &["uv", "python", "python3", "pytest", "torchrun"];
pub const DEFAULT_MAX_CONCURRENT: usize = 1;
pub const DEFAULT_TEMP_WARN_C: u32 = 85;
pub const DEFAULT_MAX_LIGHT: usize = 4;

const RESERVED_NODE_IDS: &[&str] = &["auto", "none", "off", "local", "remote", "all"];

#[derive(Debug, Clone, PartialEq)]
pub struct GpuNodeConfig {
    pub id: String,
    pub host: String,
    pub gpu_index: u32,
    pub pci_bus_id: Option<String>,
    pub name: String,
    pub vram_gb: Option<u64>,
    pub tflops_bf16: Option<f64>,
    pub tags: Vec<String>,
    pub max_concurrent: usize,
    pub temp_warn_c: u32,
    pub power_limit_w: Option<u32>,
    pub slice: Option<String>,
    pub memory_max: Option<String>,
    pub cpu_quota: Option<String>,
    pub root: String,
    pub profile: Option<String>,
    pub programs: Option<Vec<String>>,
    pub light: Option<Vec<Value>>,
    pub max_light: Option<usize>,
    pub forward_env: Option<Vec<String>>,
    pub enabled: bool,
    pub note: Option<String>,
    /// Zero-based position in `config.json` `gpus[]` (default tie-breaker priority).
    pub config_order: usize,
}

impl GpuNodeConfig {
    pub fn is_local(&self) -> bool {
        self.host == "localhost"
    }

    pub fn host_display(&self) -> String {
        if self.is_local() {
            format!("local:{}", self.gpu_index)
        } else {
            format!("{}:{}", crate::remote::host_alias(&self.host), self.gpu_index)
        }
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        let target = tag.trim();
        if target.is_empty() {
            return false;
        }
        if target.eq_ignore_ascii_case("local") && self.is_local() {
            return true;
        }
        if target.eq_ignore_ascii_case("remote") && !self.is_local() {
            return true;
        }
        self.tags.iter().any(|t| t.eq_ignore_ascii_case(target))
    }

    pub fn has_resource_limits(&self) -> bool {
        self.slice.is_some() || self.memory_max.is_some() || self.cpu_quota.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoGpuConfig {
    pub disabled: bool,
    pub default_spec: Option<String>,
    pub min_vram_gb: Option<u64>,
    pub require_tags: Vec<String>,
    pub prefer_tags: Vec<String>,
    pub programs: Option<Vec<String>>,
    pub light: Option<Vec<Value>>,
    pub max_light: Option<usize>,
    pub forward_env: Option<Vec<String>>,
}

/// Normalize a PCI Bus ID such as `00000000:C4:00.0` or `0000:c4:00.0` into
/// canonical lowercase `dddd:bb:dd.f` (4-hex-digit domain when `<= 0xffff`,
/// else 8-hex-digit domain). Returns `None` for invalid strings.
pub fn normalize_pci_bus_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let (dom_s, bus_s, dev_func_s) = (parts[0], parts[1], parts[2]);
    if dom_s.is_empty()
        || dom_s.len() > 8
        || !dom_s.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    if bus_s.is_empty()
        || bus_s.len() > 2
        || !bus_s.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let (dev_s, func_s) = dev_func_s.split_once('.')?;
    if dev_s.is_empty()
        || dev_s.len() > 2
        || !dev_s.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    if func_s.len() != 1 || !func_s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let dom = u32::from_str_radix(dom_s, 16).ok()?;
    let bus = u8::from_str_radix(bus_s, 16).ok()?;
    let dev = u8::from_str_radix(dev_s, 16).ok()?;
    let func = u8::from_str_radix(func_s, 16).ok()?;
    if func > 7 {
        return None;
    }
    let dom_fmt = if dom <= 0xffff {
        format!("{dom:04x}")
    } else {
        format!("{dom:08x}")
    };
    Some(format!("{dom_fmt}:{bus:02x}:{dev:02x}.{func:x}"))
}

pub fn valid_node_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(b))
    {
        return false;
    }
    !RESERVED_NODE_IDS.contains(&id)
}

fn valid_host(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.contains(['\0', '\n', '\r', ' ', '\t'])
}

fn valid_relative(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(['\0', '\n', '\r'])
        && Path::new(s)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn valid_slice(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn valid_memory_max(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".%".contains(&b))
}

fn valid_cpu_quota(s: &str) -> bool {
    if !s.ends_with('%') || s.len() < 2 {
        return false;
    }
    let num = &s[..s.len() - 1];
    num.parse::<f64>()
        .ok()
        .is_some_and(|v| v.is_finite() && v > 0.0)
}

fn valid_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-:".contains(&b))
}

fn valid_program(s: &str) -> bool {
    valid_relative(s)
        && !s.contains('/')
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn valid_env_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn validate_programs_array(v: &Value, field: &str) -> Res<()> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of program names"))?;
    for item in arr {
        if !item.as_str().is_some_and(valid_program) {
            return Err(format!("invalid entry in {field}"));
        }
    }
    Ok(())
}

fn validate_light_array(v: &Value, field: &str) -> Res<()> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of command patterns"))?;
    for item in arr {
        if crate::remote::parse_light_entry(item).is_none() {
            return Err(format!("invalid entry in {field}"));
        }
    }
    Ok(())
}

fn validate_forward_env_array(v: &Value, field: &str) -> Res<()> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of env var names"))?;
    for item in arr {
        if !item.as_str().is_some_and(valid_env_name) {
            return Err(format!("invalid entry in {field}"));
        }
    }
    Ok(())
}

fn validate_tags_array(v: &Value, field: &str) -> Res<()> {
    let arr = v
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of tag strings"))?;
    for item in arr {
        if !item.as_str().is_some_and(valid_tag) {
            return Err(format!("invalid tag in {field}"));
        }
    }
    Ok(())
}

/// Validate user-only `gpus[]` configuration.
/// Rejects `"gpus"` in repository `.delegate.json` (causes exit code 2).
pub fn validate_gpus(value: Option<&Value>, repo: bool) -> Res<()> {
    let Some(v) = value else {
        return Ok(());
    };
    if repo {
        return Err(
            "gpus is forbidden in repository config; define GPU nodes in user config (~/.config/delegate/config.json) and use repository `gpu` preferences instead"
                .into(),
        );
    }
    if v.is_null() {
        return Ok(());
    }
    let arr = v
        .as_array()
        .ok_or("gpus must be an array of GPU node objects")?;
    let mut seen_ids = HashSet::new();
    for (idx, item) in arr.iter().enumerate() {
        let prefix = format!("gpus[{idx}]");
        let map = item
            .as_object()
            .ok_or_else(|| format!("{prefix} must be an object"))?;
        let id = map
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{prefix}.id is required and must be a string"))?;
        if !valid_node_id(id) {
            return Err(format!(
                "{prefix}.id '{id}' is invalid (expected ^[a-z0-9][a-z0-9._-]{{0,31}}$ and not a reserved keyword)"
            ));
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(format!("{prefix}.id '{id}' is duplicated"));
        }
        let host = map
            .get("host")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{prefix}.host is required and must be a string"))?;
        if !valid_host(host) {
            return Err(format!("{prefix}.host '{host}' is invalid"));
        }
        let gpu_idx = map
            .get("gpuIndex")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("{prefix}.gpuIndex is required and must be a non-negative integer"))?;
        let _ = gpu_idx;

        for (k, val) in map {
            match k.as_str() {
                "id" | "host" | "gpuIndex" => {}
                "pciBusId" => {
                    if !val.is_null()
                        && !val
                            .as_str()
                            .is_some_and(|s| normalize_pci_bus_id(s).is_some())
                    {
                        return Err(format!(
                            "{prefix}.pciBusId must be a valid PCI Bus ID (e.g. '0000:c4:00.0')"
                        ));
                    }
                }
                "name" => {
                    if !val
                        .as_str()
                        .is_some_and(|s| !s.contains(['\0', '\n', '\r']))
                    {
                        return Err(format!("{prefix}.name must be a single-line string"));
                    }
                }
                "vramGb" => {
                    if !val.as_u64().is_some_and(|n| n > 0) {
                        return Err(format!("{prefix}.vramGb must be a positive integer"));
                    }
                }
                "tflopsBf16" => {
                    if !val
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && n >= 0.0)
                    {
                        return Err(format!("{prefix}.tflopsBf16 must be a non-negative number"));
                    }
                }
                "tags" => validate_tags_array(val, &format!("{prefix}.tags"))?,
                "maxConcurrent" => {
                    if !val
                        .as_u64()
                        .is_some_and(|n| n >= 1 && usize::try_from(n).is_ok())
                    {
                        return Err(format!("{prefix}.maxConcurrent must be an integer >= 1"));
                    }
                }
                "tempWarnC" => {
                    if !val.as_u64().is_some_and(|n| (1..=150).contains(&n)) {
                        return Err(format!("{prefix}.tempWarnC must be an integer in 1..=150"));
                    }
                }
                "powerLimitW" => {
                    if !val
                        .as_u64()
                        .is_some_and(|n| n >= 1 && u32::try_from(n).is_ok())
                    {
                        return Err(format!("{prefix}.powerLimitW must be a positive integer"));
                    }
                }
                "slice" => {
                    if !val.is_null() && !val.as_str().is_some_and(valid_slice) {
                        return Err(format!("invalid {prefix}.slice"));
                    }
                }
                "memoryMax" => {
                    if !val.is_null() && !val.as_str().is_some_and(valid_memory_max) {
                        return Err(format!("invalid {prefix}.memoryMax"));
                    }
                }
                "cpuQuota" => {
                    if !val.is_null() && !val.as_str().is_some_and(valid_cpu_quota) {
                        return Err(format!("invalid {prefix}.cpuQuota (expected e.g. '1600%')"));
                    }
                }
                "root" | "profile" => {
                    if !val.is_null() && !val.as_str().is_some_and(valid_relative) {
                        return Err(format!("invalid {prefix}.{k} (must be a safe relative path)"));
                    }
                }
                "programs" => validate_programs_array(val, &format!("{prefix}.programs"))?,
                "light" => validate_light_array(val, &format!("{prefix}.light"))?,
                "maxLight" => {
                    if !val.as_u64().is_some_and(|n| usize::try_from(n).is_ok()) {
                        return Err(format!("{prefix}.maxLight must be a non-negative integer"));
                    }
                }
                "forwardEnv" => validate_forward_env_array(val, &format!("{prefix}.forwardEnv"))?,
                "enabled" => {
                    if !val.is_boolean() {
                        return Err(format!("{prefix}.enabled must be a boolean"));
                    }
                }
                "note" => {
                    if !val.is_null() && !val.as_str().is_some_and(|s| !s.contains('\0')) {
                        return Err(format!("{prefix}.note must be a string without NUL"));
                    }
                }
                other => {
                    return Err(format!("{prefix}: unknown field '{other}'"));
                }
            }
        }
    }
    Ok(())
}

/// Validate repository-level (or user default) `gpu` preference object.
pub fn validate_repo_gpu(value: Option<&Value>) -> Res<()> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.is_null() || v == &json!(false) {
        return Ok(());
    }
    let map = v
        .as_object()
        .ok_or("gpu must be an object or false")?;
    for (k, val) in map {
        match k.as_str() {
            "default" => {
                if val == &json!(false) {
                    continue;
                }
                let ok = val.as_str().is_some_and(|s| {
                    !s.trim().is_empty()
                        && !s.contains(['\0', '\n', '\r', ' ', '\t'])
                        && !s.starts_with('-')
                });
                if !ok {
                    return Err("gpu.default must be 'off', 'auto', a node id/tag, or false".into());
                }
            }
            "minVramGb" => {
                if !val.is_null() && !val.as_u64().is_some_and(|n| n > 0) {
                    return Err("gpu.minVramGb must be a positive integer".into());
                }
            }
            "requireTags" => validate_tags_array(val, "gpu.requireTags")?,
            "preferTags" => validate_tags_array(val, "gpu.preferTags")?,
            "programs" => validate_programs_array(val, "gpu.programs")?,
            "light" => validate_light_array(val, "gpu.light")?,
            "maxLight" => {
                if !val.as_u64().is_some_and(|n| usize::try_from(n).is_ok()) {
                    return Err("gpu.maxLight must be a non-negative integer".into());
                }
            }
            "forwardEnv" => validate_forward_env_array(val, "gpu.forwardEnv")?,
            other => {
                return Err(format!("gpu: unknown field '{other}'"));
            }
        }
    }
    Ok(())
}

/// Parse validated `gpus[]` JSON value into typed `GpuNodeConfig` records preserving array order.
pub fn parse_nodes(value: &Value) -> Vec<GpuNodeConfig> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(map) = item.as_object() else {
            continue;
        };
        let Some(id) = map.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let Some(host) = map.get("host").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let Some(gpu_index) = map
            .get("gpuIndex")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        else {
            continue;
        };
        let pci_bus_id = map
            .get("pciBusId")
            .and_then(Value::as_str)
            .and_then(normalize_pci_bus_id);
        let name = map
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let vram_gb = map.get("vramGb").and_then(Value::as_u64).filter(|&n| n > 0);
        let tflops_bf16 = map
            .get("tflopsBf16")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0);
        let tags = map
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let max_concurrent = map
            .get("maxConcurrent")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_MAX_CONCURRENT);
        let temp_warn_c = map
            .get("tempWarnC")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_TEMP_WARN_C);
        let power_limit_w = map
            .get("powerLimitW")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1);
        let slice = map
            .get("slice")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let memory_max = map
            .get("memoryMax")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let cpu_quota = map
            .get("cpuQuota")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let root = map
            .get("root")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("delegate")
            .to_string();
        let profile = map
            .get("profile")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let programs = map.get("programs").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
        let light = map.get("light").and_then(Value::as_array).cloned();
        let max_light = map
            .get("maxLight")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let forward_env = map.get("forwardEnv").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
        let enabled = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let note = map
            .get("note")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        out.push(GpuNodeConfig {
            id,
            host,
            gpu_index,
            pci_bus_id,
            name,
            vram_gb,
            tflops_bf16,
            tags,
            max_concurrent,
            temp_warn_c,
            power_limit_w,
            slice,
            memory_max,
            cpu_quota,
            root,
            profile,
            programs,
            light,
            max_light,
            forward_env,
            enabled,
            note,
            config_order: idx,
        });
    }
    out
}

pub fn parse_repo_gpu(value: &Value) -> RepoGpuConfig {
    if value == &json!(false) {
        return RepoGpuConfig {
            disabled: true,
            ..Default::default()
        };
    }
    let Some(map) = value.as_object() else {
        return RepoGpuConfig::default();
    };
    let default_spec = match map.get("default") {
        Some(Value::Bool(false)) => Some("off".to_string()),
        Some(Value::String(s)) => Some(s.trim().to_string()),
        _ => None,
    };
    let min_vram_gb = map.get("minVramGb").and_then(Value::as_u64).filter(|&n| n > 0);
    let require_tags = map
        .get("requireTags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let prefer_tags = map
        .get("preferTags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let programs = map.get("programs").and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    });
    let light = map.get("light").and_then(Value::as_array).cloned();
    let max_light = map
        .get("maxLight")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    let forward_env = map.get("forwardEnv").and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    });
    RepoGpuConfig {
        disabled: false,
        default_spec,
        min_vram_gb,
        require_tags,
        prefer_tags,
        programs,
        light,
        max_light,
        forward_env,
    }
}

/// Zero-subprocess reader of configured GPU node IDs from user `config.json` (for shell completion).
pub fn list_node_ids_for_completion() -> Vec<String> {
    let Ok(Some(doc)) = crate::config::read_file(&crate::config::user_path()) else {
        return Vec::new();
    };
    parse_nodes(&doc["gpus"]).into_iter().map(|n| n.id).collect()
}

/// Load user-configured GPU nodes and optional repo `gpu` preferences (with validation).
pub fn load_nodes_and_prefs(top: Option<&Path>) -> Res<(Vec<GpuNodeConfig>, RepoGpuConfig)> {
    let cfg = crate::config::load(top)?;
    let nodes = parse_nodes(&cfg.value["gpus"]);
    let prefs = parse_repo_gpu(&cfg.value["gpu"]);
    Ok((nodes, prefs))
}

/// Read raw repo `.delegate.json` `remote` fields (programs/light/maxLight/forwardEnv) as a
/// zero-migration bridge when a repo has `.delegate.json` `remote` settings but no `gpu` block.
pub fn repo_remote_bridge(top: Option<&Path>) -> Option<Value> {
    let root = top.filter(|p| !p.as_os_str().is_empty())?;
    let path = crate::config::repo_config_path(root);
    let doc = crate::config::read_file(&path).ok()??;
    let rem = doc.get("remote")?;
    rem.is_object().then(|| rem.clone())
}

/// Resolve effective programs / light / maxLight / forwardEnv for a bound GPU node,
/// following precedence: repo `gpu.*` > node `gpus[].*` > repo `remote.*` bridge > built-in defaults.
pub fn effective_exec_options(
    node: &GpuNodeConfig,
    repo_prefs: &RepoGpuConfig,
    repo_remote: Option<&Value>,
) -> (Vec<String>, Vec<Value>, usize, Vec<String>) {
    let programs = repo_prefs
        .programs
        .clone()
        .or_else(|| node.programs.clone())
        .or_else(|| {
            repo_remote
                .and_then(|r| r.get("programs"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
        })
        .unwrap_or_else(|| {
            DEFAULT_GPU_PROGRAMS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        });

    let light = repo_prefs
        .light
        .clone()
        .or_else(|| node.light.clone())
        .or_else(|| {
            repo_remote
                .and_then(|r| r.get("light"))
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default();

    let max_light = repo_prefs
        .max_light
        .or(node.max_light)
        .or_else(|| {
            repo_remote
                .and_then(|r| r.get("maxLight"))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        })
        .unwrap_or(DEFAULT_MAX_LIGHT);

    let mut forward_env: Vec<String> = Vec::new();
    let mut push_unique = |list: &[String]| {
        for item in list {
            if !forward_env.contains(item) {
                forward_env.push(item.clone());
            }
        }
    };
    if let Some(ref f) = node.forward_env {
        push_unique(f);
    }
    if let Some(ref f) = repo_prefs.forward_env {
        push_unique(f);
    } else if let Some(arr) = repo_remote
        .and_then(|r| r.get("forwardEnv"))
        .and_then(Value::as_array)
    {
        let bridge: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        push_unique(&bridge);
    }

    (programs, light, max_light, forward_env)
}
