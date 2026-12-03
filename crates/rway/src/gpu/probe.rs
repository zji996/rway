//! Local & SSH `nvidia-smi` probing, CSV parsing, PCI Bus ID verification, and `gpu check`.

use crate::common::*;
use crate::gpu::config::{normalize_pci_bus_id, GpuNodeConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

const GPU_QUERY_FIELDS: &str =
    "index,pci.bus_id,uuid,name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,power.limit";
const APPS_QUERY_FIELDS: &str = "gpu_uuid,pid,process_name,used_gpu_memory";
const COMBINED_SEP: &str = "__RWAY_GPU_APPS__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedProcess {
    pub gpu_uuid: String,
    pub pid: u32,
    pub name: String,
    pub used_mib: u64,
}

impl ProbedProcess {
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "name": self.name,
            "usedMiB": self.used_mib,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedGpu {
    pub index: u32,
    pub pci_bus_id_raw: String,
    pub pci_bus_id: Option<String>,
    pub uuid: String,
    pub name: String,
    pub mem_total_mib: Option<u64>,
    pub mem_used_mib: Option<u64>,
    pub util_pct: Option<u32>,
    pub temp_c: Option<u32>,
    pub power_w: Option<u32>,
    pub power_limit_w: Option<u32>,
    pub processes: Vec<ProbedProcess>,
}

#[derive(Debug, Clone)]
pub struct HostProbeResult {
    pub host: String,
    pub ok: bool,
    pub gpus: Vec<ProbedGpu>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NodeCheckResult {
    pub id: String,
    pub host: String,
    pub is_local: bool,
    pub gpu_index: u32,
    pub skipped: bool,
    pub ok: bool,
    pub nvidia_smi_ok: bool,
    pub pci_ok: bool,
    pub expected_pci: Option<String>,
    pub actual_pci: Option<String>,
    pub gpu_name: Option<String>,
    pub transport_ok: bool,
    pub programs_ok: bool,
    pub systemd_checked: bool,
    pub systemd_ok: bool,
    pub errors: Vec<String>,
}

impl NodeCheckResult {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "host": self.host,
            "local": self.is_local,
            "gpuIndex": self.gpu_index,
            "skipped": self.skipped,
            "ok": self.ok,
            "nvidiaSmiOk": self.nvidia_smi_ok,
            "pciOk": self.pci_ok,
            "expectedPciBusId": self.expected_pci,
            "actualPciBusId": self.actual_pci,
            "gpuName": self.gpu_name,
            "transportOk": self.transport_ok,
            "programsOk": self.programs_ok,
            "systemdChecked": self.systemd_checked,
            "systemdOk": self.systemd_ok,
            "errors": self.errors,
        })
    }
}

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

fn parse_opt_u32(raw: &str) -> Option<u32> {
    let t = raw.trim();
    if t.is_empty() || t.starts_with('[') || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let clean = t
        .trim_end_matches('%')
        .trim_end_matches('W')
        .trim_end_matches('C')
        .trim();
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u32)
}

fn parse_opt_u64(raw: &str) -> Option<u64> {
    let t = raw.trim();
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

/// Parse CSV output of:
/// `nvidia-smi --query-gpu=index,pci.bus_id,uuid,name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,power.limit --format=csv,noheader,nounits`
pub fn parse_nvidia_smi_gpus(raw: &str) -> Vec<ProbedGpu> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 7 {
            continue;
        }
        let Ok(index) = cols[0].parse::<u32>() else {
            continue;
        };
        let pci_bus_id_raw = cols[1].to_string();
        let pci_bus_id = normalize_pci_bus_id(&pci_bus_id_raw);
        let uuid = cols[2].to_string();
        let name = cols[3].to_string();
        let mem_total_mib = parse_opt_u64(cols[4]);
        let mem_used_mib = parse_opt_u64(cols[5]);
        let util_pct = parse_opt_u32(cols[6]);
        let temp_c = cols.get(7).and_then(|c| parse_opt_u32(c));
        let power_w = cols.get(8).and_then(|c| parse_opt_u32(c));
        let power_limit_w = cols.get(9).and_then(|c| parse_opt_u32(c));
        out.push(ProbedGpu {
            index,
            pci_bus_id_raw,
            pci_bus_id,
            uuid,
            name,
            mem_total_mib,
            mem_used_mib,
            util_pct,
            temp_c,
            power_w,
            power_limit_w,
            processes: Vec::new(),
        });
    }
    out
}

/// Parse CSV output of:
/// `nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_gpu_memory --format=csv,noheader,nounits`
pub fn parse_nvidia_smi_apps(raw: &str) -> Vec<ProbedProcess> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // `process_name` rarely contains commas; split into at most 4 parts from left,
        // or take first 2 + last 1 to stay robust.
        let mut parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if parts.len() < 4 {
            continue;
        }
        let gpu_uuid = parts.remove(0).to_string();
        let pid_s = parts.remove(0);
        let used_s = parts.pop().unwrap_or("");
        let name = parts.join(", ");
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let used_mib = parse_opt_u64(used_s).unwrap_or(0);
        if gpu_uuid.is_empty() || gpu_uuid.eq_ignore_ascii_case("gpu_uuid") {
            continue;
        }
        out.push(ProbedProcess {
            gpu_uuid,
            pid,
            name,
            used_mib,
        });
    }
    out
}

pub fn attach_processes(gpus: &mut [ProbedGpu], apps: Vec<ProbedProcess>) {
    for app in apps {
        if let Some(gpu) = gpus.iter_mut().find(|g| !g.uuid.is_empty() && g.uuid == app.gpu_uuid) {
            gpu.processes.push(app);
        }
    }
}

pub fn parse_combined_probe(raw: &str) -> Vec<ProbedGpu> {
    let (gpu_part, apps_part) = match raw.split_once(COMBINED_SEP) {
        Some((g, a)) => (g, a),
        None => (raw, ""),
    };
    let mut gpus = parse_nvidia_smi_gpus(gpu_part);
    let apps = parse_nvidia_smi_apps(apps_part);
    attach_processes(&mut gpus, apps);
    gpus
}

pub fn resolve_nvidia_smi_bin() -> PathBuf {
    env::var_os("DELEGATE_GPU_NVIDIA_SMI_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvidia-smi"))
}

pub fn resolve_ssh_bin() -> PathBuf {
    env::var_os("DELEGATE_GPU_SSH_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ssh"))
}

pub fn resolve_systemd_run_bin() -> PathBuf {
    env::var_os("DELEGATE_GPU_SYSTEMD_RUN_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("systemd-run"))
}

/// Run a command in its own process group with a hard timeout and `/dev/null` stdin.
pub fn run_cmd_timeout(mut cmd: Command, timeout: Duration) -> Res<String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let child_pid = child.id() as i32;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_h = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });
    let err_h = thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    killpg(child_pid, libc::SIGKILL);
                    let _ = child.wait();
                    break Err(format!("超时 (>{}s)", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                killpg(child_pid, libc::SIGKILL);
                let _ = child.wait();
                break Err(e.to_string());
            }
        }
    };
    let stdout = out_h.join().unwrap_or_default();
    let stderr = err_h.join().unwrap_or_default();
    let st = status?;
    if !st.success() {
        let msg = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("command failed")
            .to_string();
        return Err(msg);
    }
    Ok(stdout)
}

fn probe_localhost_once(timeout: Duration) -> HostProbeResult {
    let bin = resolve_nvidia_smi_bin();
    let mut gpu_cmd = Command::new(&bin);
    gpu_cmd
        .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
        .args([
            &format!("--query-gpu={GPU_QUERY_FIELDS}"),
            "--format=csv,noheader,nounits",
        ]);
    let gpu_out = match run_cmd_timeout(gpu_cmd, timeout) {
        Ok(s) => s,
        Err(e) => {
            return HostProbeResult {
                host: "localhost".into(),
                ok: false,
                gpus: Vec::new(),
                error: Some(format!("nvidia-smi: {e}")),
            };
        }
    };
    let mut gpus = parse_nvidia_smi_gpus(&gpu_out);
    if gpus.is_empty() {
        return HostProbeResult {
            host: "localhost".into(),
            ok: false,
            gpus: Vec::new(),
            error: Some("nvidia-smi 返回空 GPU 列表".into()),
        };
    }
    let mut apps_cmd = Command::new(&bin);
    apps_cmd
        .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
        .args([
            &format!("--query-compute-apps={APPS_QUERY_FIELDS}"),
            "--format=csv,noheader,nounits",
        ]);
    if let Ok(apps_out) = run_cmd_timeout(apps_cmd, timeout) {
        let apps = parse_nvidia_smi_apps(&apps_out);
        attach_processes(&mut gpus, apps);
    }
    HostProbeResult {
        host: "localhost".into(),
        ok: true,
        gpus,
        error: None,
    }
}

fn ssh_probe_command(host: &str, script: &str) -> Command {
    let mut cmd = Command::new(resolve_ssh_bin());
    cmd.args([
        "-n",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=3",
        host,
        script,
    ]);
    cmd
}

fn probe_remote_host_once(host: &str, timeout: Duration) -> HostProbeResult {
    let script = format!(
        "CUDA_DEVICE_ORDER=PCI_BUS_ID nvidia-smi --query-gpu={GPU_QUERY_FIELDS} --format=csv,noheader,nounits && printf '%s\\n' {sep} && (CUDA_DEVICE_ORDER=PCI_BUS_ID nvidia-smi --query-compute-apps={APPS_QUERY_FIELDS} --format=csv,noheader,nounits 2>/dev/null || true)",
        sep = shell_quote(COMBINED_SEP),
    );
    match run_cmd_timeout(ssh_probe_command(host, &script), timeout) {
        Ok(raw) => {
            let gpus = parse_combined_probe(&raw);
            if gpus.is_empty() {
                HostProbeResult {
                    host: host.to_string(),
                    ok: false,
                    gpus: Vec::new(),
                    error: Some("nvidia-smi 返回空 GPU 列表".into()),
                }
            } else {
                HostProbeResult {
                    host: host.to_string(),
                    ok: true,
                    gpus,
                    error: None,
                }
            }
        }
        Err(e) => HostProbeResult {
            host: host.to_string(),
            ok: false,
            gpus: Vec::new(),
            error: Some(e),
        },
    }
}

/// Concurrently probe all unique hosts referenced by `nodes`.
/// `localhost` runs local `nvidia-smi` directly (no SSH); each remote host uses 1 SSH round-trip.
pub fn probe_hosts(nodes: &[GpuNodeConfig]) -> BTreeMap<String, HostProbeResult> {
    let unique_hosts: Vec<String> = nodes
        .iter()
        .map(|n| n.host.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if unique_hosts.is_empty() {
        return BTreeMap::new();
    }
    let results: Vec<HostProbeResult> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(unique_hosts.len());
        for host in &unique_hosts {
            let h = host.clone();
            handles.push(scope.spawn(move || {
                if h == "localhost" {
                    probe_localhost_once(LOCAL_PROBE_TIMEOUT)
                } else {
                    probe_remote_host_once(&h, REMOTE_PROBE_TIMEOUT)
                }
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| HostProbeResult {
                    host: String::new(),
                    ok: false,
                    gpus: Vec::new(),
                    error: Some("probe thread panicked".into()),
                })
            })
            .collect()
    });
    let mut map = BTreeMap::new();
    for r in results {
        if !r.host.is_empty() {
            map.insert(r.host.clone(), r);
        }
    }
    map
}

/// Fast PCI Bus ID verification for a local GPU slot before `_gpu` executes a command.
pub fn verify_local_pci_slot(gpu_index: u32, expected_pci: &str) -> Res<String> {
    let expected = normalize_pci_bus_id(expected_pci)
        .ok_or_else(|| format!("invalid expected pciBusId: {expected_pci}"))?;
    let mut cmd = Command::new(resolve_nvidia_smi_bin());
    cmd.env("CUDA_DEVICE_ORDER", "PCI_BUS_ID").args([
        "--query-gpu=index,pci.bus_id",
        "--format=csv,noheader,nounits",
    ]);
    let raw = run_cmd_timeout(cmd, LOCAL_PROBE_TIMEOUT)
        .map_err(|e| format!("nvidia-smi PCI verification failed on localhost: {e}"))?;
    verify_pci_from_csv(&raw, "localhost", gpu_index, &expected)
}

/// PCI Bus ID verification for a remote GPU slot before `_remote` executes a command.
pub fn verify_remote_pci_slot(host: &str, gpu_index: u32, expected_pci: &str) -> Res<String> {
    let expected = normalize_pci_bus_id(expected_pci)
        .ok_or_else(|| format!("invalid expected pciBusId: {expected_pci}"))?;
    let script =
        "CUDA_DEVICE_ORDER=PCI_BUS_ID nvidia-smi --query-gpu=index,pci.bus_id --format=csv,noheader,nounits";
    let raw = run_cmd_timeout(ssh_probe_command(host, script), REMOTE_PROBE_TIMEOUT)
        .map_err(|e| format!("nvidia-smi PCI verification failed on {host}: {e}"))?;
    verify_pci_from_csv(&raw, host, gpu_index, &expected)
}

pub fn verify_pci_from_csv(
    raw: &str,
    host: &str,
    gpu_index: u32,
    expected_norm: &str,
) -> Res<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 2 {
            continue;
        }
        let Ok(idx) = cols[0].parse::<u32>() else {
            continue;
        };
        if idx == gpu_index {
            let actual = normalize_pci_bus_id(cols[1]).ok_or_else(|| {
                format!("{host}:{gpu_index}: invalid nvidia-smi pci.bus_id '{}'", cols[1])
            })?;
            if actual != expected_norm {
                return Err(format!(
                    "PCI Bus ID mismatch on {host}:{gpu_index}: expected {expected_norm}, actual {actual} (refusing to run)"
                ));
            }
            return Ok(actual);
        }
    }
    Err(format!(
        "GPU index {gpu_index} not found in nvidia-smi output on {host}"
    ))
}

fn build_systemd_probe_args(
    unit: &str,
    slice: Option<&str>,
    memory_max: Option<&str>,
    cpu_quota: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "--user".to_string(),
        format!("--unit={unit}"),
    ];
    if let Some(sl) = slice.filter(|s| !s.is_empty()) {
        args.push(format!("--slice={sl}"));
    }
    if let Some(mem) = memory_max.filter(|s| !s.is_empty()) {
        args.push(format!("--property=MemoryMax={mem}"));
        args.push("--property=MemorySwapMax=0".to_string());
    }
    if let Some(cpu) = cpu_quota.filter(|s| !s.is_empty()) {
        args.push(format!("--property=CPUQuota={cpu}"));
    }
    args.extend([
        "--wait".to_string(),
        "--pipe".to_string(),
        "--collect".to_string(),
        "--quiet".to_string(),
        "--".to_string(),
        "true".to_string(),
    ]);
    args
}

/// Run full connectivity, PCI Bus ID, transport/programs, and systemd-run cgroup probe for one node.
pub fn check_node(
    node: &GpuNodeConfig,
    programs: &[String],
    host_probe: Option<&HostProbeResult>,
) -> NodeCheckResult {
    let mut res = NodeCheckResult {
        id: node.id.clone(),
        host: node.host.clone(),
        is_local: node.is_local(),
        gpu_index: node.gpu_index,
        skipped: false,
        ok: false,
        nvidia_smi_ok: false,
        pci_ok: false,
        expected_pci: node.pci_bus_id.clone(),
        actual_pci: None,
        gpu_name: None,
        transport_ok: node.is_local(),
        programs_ok: node.is_local(),
        systemd_checked: node.has_resource_limits(),
        systemd_ok: !node.has_resource_limits(),
        errors: Vec::new(),
    };

    // 1. nvidia-smi + GPU index + PCI Bus ID verification
    let owned_probe;
    let probe = match host_probe {
        Some(p) => p,
        None => {
            owned_probe = if node.is_local() {
                probe_localhost_once(LOCAL_PROBE_TIMEOUT)
            } else {
                probe_remote_host_once(&node.host, REMOTE_PROBE_TIMEOUT)
            };
            &owned_probe
        }
    };
    if !probe.ok {
        res.errors.push(format!(
            "nvidia-smi 探测失败: {}",
            probe.error.as_deref().unwrap_or("unknown error")
        ));
    } else if let Some(gpu) = probe.gpus.iter().find(|g| g.index == node.gpu_index) {
        res.nvidia_smi_ok = true;
        res.gpu_name = Some(gpu.name.clone());
        res.actual_pci = gpu.pci_bus_id.clone();
        match (&node.pci_bus_id, &gpu.pci_bus_id) {
            (Some(exp), Some(act)) if exp == act => {
                res.pci_ok = true;
            }
            (Some(exp), Some(act)) => {
                res.errors.push(format!(
                    "PCI Bus ID 失配: 期望 {exp}，实测 {act}"
                ));
            }
            (Some(exp), None) => {
                res.errors.push(format!(
                    "PCI Bus ID 失配: 期望 {exp}，实测值无效 ({})",
                    gpu.pci_bus_id_raw
                ));
            }
            (None, _) => {
                res.pci_ok = true;
            }
        }
    } else {
        res.nvidia_smi_ok = true;
        res.errors.push(format!(
            "主机 {} 上未找到 gpuIndex={}（仅见 {} 张卡）",
            node.host,
            node.gpu_index,
            probe.gpus.len()
        ));
    }

    // 2. Remote rsync + profile + programs check
    if !node.is_local() {
        let dir = state_dir().join(format!(
            "gpu-check-{}-{}-{}",
            node.id,
            std::process::id(),
            now_ns()
        ));
        let dest = format!(
            "{}/.gpu-check-{}-{}",
            node.root,
            std::process::id(),
            now_ns()
        );
        if fs::create_dir_all(&dir).is_ok() {
            let prep_script = format!(
                "mkdir -p \"$HOME\"/{d} && cd \"$HOME\"/{d} && pwd -P",
                d = shell_quote(&dest)
            );
            match run_cmd_timeout(ssh_probe_command(&node.host, &prep_script), CHECK_TIMEOUT) {
                Ok(abs_raw) => {
                    let abs = abs_raw.trim().to_string();
                    if abs.starts_with('/') && !abs.contains('\n') {
                        // Quick rsync round-trip test
                        let mut rsync = Command::new("rsync");
                        rsync
                            .args([
                                "-a",
                                "--protect-args",
                                "-e",
                                "ssh -o BatchMode=yes -o ConnectTimeout=3",
                            ])
                            .arg(format!("{}/", dir.display()))
                            .arg(format!("{}:{abs}/", node.host));
                        match run_cmd_timeout(rsync, CHECK_TIMEOUT) {
                            Ok(_) => {
                                res.transport_ok = true;
                            }
                            Err(e) => {
                                res.errors.push(format!("rsync 失败: {e}"));
                            }
                        }
                        // Profile + programs check
                        let root_parent = Path::new(&abs)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let profile_prefix = match &node.profile {
                            Some(prof) if !root_parent.is_empty() => {
                                format!(
                                    ". {} && ",
                                    shell_quote(
                                        &Path::new(&root_parent)
                                            .join(prof)
                                            .to_string_lossy()
                                    )
                                )
                            }
                            _ => String::new(),
                        };
                        if programs.is_empty() {
                            if !profile_prefix.is_empty() {
                                let pscript = format!("{profile_prefix}true");
                                match run_cmd_timeout(
                                    ssh_probe_command(&node.host, &pscript),
                                    CHECK_TIMEOUT,
                                ) {
                                    Ok(_) => res.programs_ok = true,
                                    Err(e) => res.errors.push(format!("profile 失败: {e}")),
                                }
                            } else {
                                res.programs_ok = true;
                            }
                        } else {
                            let mut checks = Vec::new();
                            for prog in programs {
                                checks.push(format!(
                                    "(command -v {q} >/dev/null 2>&1 || {{ printf 'missing:%s\\n' {q} >&2; exit 1; }})",
                                    q = shell_quote(prog)
                                ));
                            }
                            let pscript = format!("{profile_prefix}{}", checks.join(" && "));
                            match run_cmd_timeout(
                                ssh_probe_command(&node.host, &pscript),
                                CHECK_TIMEOUT,
                            ) {
                                Ok(_) => res.programs_ok = true,
                                Err(e) => res.errors.push(format!("远端程序/profile 校验失败: {e}")),
                            }
                        }
                    } else {
                        res.errors.push("远端 root 路径无效".into());
                    }
                }
                Err(e) => {
                    res.errors.push(format!("SSH 准备目录失败: {e}"));
                }
            }
            let _ = run_cmd_timeout(
                ssh_probe_command(
                    &node.host,
                    &format!("rm -rf -- \"$HOME\"/{}", shell_quote(&dest)),
                ),
                Duration::from_secs(3),
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    // 3. systemd-run cgroup probe when slice / memoryMax / cpuQuota configured
    if node.has_resource_limits() {
        let unit = format!("delegate-gpu-check-{}-{}", std::process::id(), now_ns());
        let sd_args = build_systemd_probe_args(
            &unit,
            node.slice.as_deref(),
            node.memory_max.as_deref(),
            node.cpu_quota.as_deref(),
        );
        let sd_res = if node.is_local() {
            let mut c = Command::new(resolve_systemd_run_bin());
            c.args(&sd_args);
            run_cmd_timeout(c, CHECK_TIMEOUT)
        } else {
            let quoted = std::iter::once("systemd-run".to_string())
                .chain(sd_args)
                .map(|w| shell_quote(&w))
                .collect::<Vec<_>>()
                .join(" ");
            run_cmd_timeout(ssh_probe_command(&node.host, &quoted), CHECK_TIMEOUT)
        };
        match sd_res {
            Ok(_) => res.systemd_ok = true,
            Err(e) => {
                res.systemd_ok = false;
                res.errors
                    .push(format!("systemd-run 限额探针失败: {e}"));
            }
        }
    }

    res.ok = res.nvidia_smi_ok
        && res.pci_ok
        && res.transport_ok
        && res.programs_ok
        && res.systemd_ok
        && res.errors.is_empty();
    res
}
