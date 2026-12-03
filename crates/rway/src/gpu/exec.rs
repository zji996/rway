//! `rway gpu exec [--gpu <id|tag|auto>] -- <cmd...>`:
//! Direct single-card GPU execution (analogous to `rway lane <cmd>`) reusing W535's
//! per-card flock lane, PCI Bus ID verification, `CUDA_DEVICE_ORDER=PCI_BUS_ID` +
//! `CUDA_VISIBLE_DEVICES` injection, and local/remote `systemd-run --slice` isolation.

use crate::common::*;
use crate::gpu::config::{
    effective_exec_options, load_nodes_and_prefs, repo_remote_bridge, GpuNodeConfig,
};
use crate::gpu::probe;
use crate::gpu::router::{
    build_local_systemd_env, colab_fallback_hint, select_gpu, systemd_run_supports_no_expand,
    wait_child_cancellable, PickRequest,
};
use crate::gpu::{evaluate_nodes, gpu_lane_dir, load_admin_state, AdminMode};
use serde_json::json;
use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn take_arg(args: &[String], i: &mut usize, key: &str, inline: Option<&str>) -> Res<String> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("argument {key}: expected one argument"))
}

fn is_single_shell_cmd(words: &[String]) -> bool {
    if words.len() != 1 {
        return false;
    }
    let w = &words[0];
    w.chars()
        .any(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '$' | '`' | '>' | '<' | '(' | ')' | '\n'))
}

pub fn exec_cmd(args: &[String]) -> Res<i32> {
    let mut req = PickRequest {
        allow_busy_pinned: true,
        ..PickRequest::default()
    };
    let mut stdin_inherit = false;
    let mut custom_label: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') {
            break;
        }
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        match key {
            "-h" | "--help" => {
                crate::help::print(Some("gpu"));
                return Ok(0);
            }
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
                    .map_err(|_| {
                        format!("invalid --min-vram value '{raw}' (expected GB integer)")
                    })?;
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
            "--no-remote" => req.local_only = true,
            "--stdin-inherit" => stdin_inherit = true,
            "--label" => custom_label = Some(take_arg(args, &mut i, "--label", inline)?),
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
                        "--no-remote",
                        "--stdin-inherit",
                        "--label",
                    ],
                    &format!("{} gpu exec", cli_name()),
                ));
            }
        }
        i += 1;
    }

    let words = &args[i..];
    if words.is_empty() {
        return Err(format!(
            "usage: {} gpu exec [--gpu <id|tag|auto>] [--tag T] [--min-vram GB] [--allow-shared] [--no-remote] [--stdin-inherit] -- <cmd...>",
            cli_name()
        ));
    }

    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let top = git_top(&cwd);
    let (nodes, repo_prefs) = load_nodes_and_prefs(top.as_deref())?;
    if nodes.is_empty() {
        eprintln!(
            "{cli} gpu exec: 未在用户配置 ({}) 中配置 gpus[]\n{}",
            crate::config::user_path().display(),
            colab_fallback_hint(),
            cli = cli_name()
        );
        return Ok(1);
    }

    if req.spec.is_none() {
        if let Some(ref def) = repo_prefs.default_spec {
            if !matches!(def.as_str(), "off" | "none" | "") {
                req.spec = Some(def.clone());
            }
        }
    }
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

    // Fail clearly if user pinned a remote node AND passed `--no-remote`.
    if req.local_only {
        if let Some(ref spec) = req.spec {
            if let Some(n) = nodes.iter().find(|n| &n.id == spec) {
                if !n.is_local() {
                    return Err(format!(
                        "--no-remote cannot be combined with remote GPU node '{spec}' (host: {})",
                        n.host
                    ));
                }
            }
        }
    }

    let now = epoch() as i64;
    let (views, _) = evaluate_nodes(&nodes, false, now);
    let outcome = select_gpu(&views, &req);
    let Some(chosen) = outcome.selected else {
        eprintln!("{}", outcome.format_failure());
        return Ok(1);
    };

    let cmd_preview = clip(&words.join(" "), 60);
    let label = custom_label.unwrap_or_else(|| format!("exec:{}: {cmd_preview}", cwd.display()));
    let bridge = repo_remote_bridge(top.as_deref());
    let (_, _, _, forward_env) = effective_exec_options(&chosen.config, &repo_prefs, bridge.as_ref());

    crate::lane::install_signals();

    if chosen.config.is_local() {
        exec_local(&chosen.config, words, &cwd, &label, stdin_inherit)
    } else {
        exec_remote(
            &chosen.config,
            outcome.pinned,
            &outcome.same_host_siblings,
            words,
            &cwd,
            top.as_deref(),
            &label,
            &forward_env,
            stdin_inherit,
        )
    }
}

fn exec_local(
    node: &GpuNodeConfig,
    words: &[String],
    cwd: &Path,
    label: &str,
    stdin_inherit: bool,
) -> Res<i32> {
    let mut shown = false;
    let _lane = crate::lane::acquire_gpu_lane(
        &gpu_lane_dir(&node.id),
        &node.id,
        node.max_concurrent,
        label,
        None,
        |ahead, _| {
            if !shown {
                eprintln!(
                    "{cli} gpu exec ({}): queued behind {ahead}",
                    node.id,
                    cli = cli_name()
                );
                shown = true;
            }
        },
    )?;

    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }

    // Mandatory PCI Bus ID verification (fail-closed exit 75).
    if let Some(ref exp_pci) = node.pci_bus_id {
        if let Err(err) = probe::verify_local_pci_slot(node.gpu_index, exp_pci) {
            eprintln!("{cli} gpu exec ({}): {err}", node.id, cli = cli_name());
            return Ok(75);
        }
    }

    eprintln!(
        "{cli} gpu exec: {} ({}) · CUDA_VISIBLE_DEVICES={}",
        node.id,
        node.host_display(),
        node.gpu_index,
        cli = cli_name()
    );

    let stdin_cfg = || {
        if stdin_inherit {
            Stdio::inherit()
        } else {
            Stdio::null()
        }
    };

    if node.has_resource_limits() {
        let unit = format!("delegate-gpu-exec-{}-{}", std::process::id(), now_ns());
        let flag_dir = state_dir().join("gpu");
        let _ = fs::create_dir_all(&flag_dir);
        let flag_path = flag_dir.join(format!(".exec-sd-{}-{}", std::process::id(), now_ns()));
        let _ = fs::remove_file(&flag_path);

        let sd_bin = probe::resolve_systemd_run_bin();
        let mut sd = Command::new(&sd_bin);
        sd.args(["--user", &format!("--unit={unit}")]);
        if let Some(ref sl) = node.slice {
            sd.arg(format!("--slice={sl}"));
        }
        if let Some(ref mm) = node.memory_max {
            sd.arg(format!("--property=MemoryMax={mm}"));
            sd.arg("--property=MemorySwapMax=0");
        }
        if let Some(ref cq) = node.cpu_quota {
            sd.arg(format!("--property=CPUQuota={cq}"));
        }
        sd.args([
            "--wait",
            "--pipe",
            "--collect",
            "--quiet",
            &format!("--working-directory={}", cwd.display()),
        ]);
        if systemd_run_supports_no_expand(&sd_bin) {
            sd.arg("--expand-environment=no");
        }
        let empty_meta = json!({});
        for (k, v) in build_local_systemd_env(&empty_meta, &node.id, node.gpu_index) {
            sd.args(["-E", &format!("{k}={v}")]);
        }
        let payload = if is_single_shell_cmd(words) {
            format!(
                "touch {} && exec sh -c {}",
                shell_quote(&flag_path.to_string_lossy()),
                shell_quote(&words[0])
            )
        } else {
            let quoted_exec = words
                .iter()
                .map(|w| shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "touch {} && exec {quoted_exec}",
                shell_quote(&flag_path.to_string_lossy())
            )
        };
        sd.args(["--", "sh", "-c", &payload]);
        sd.stdin(stdin_cfg())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        group(&mut sd);

        let mut child = match sd.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "{cli} gpu exec ({}): systemd-run failed to start ({e}); refusing to run without slice/resource limits",
                    node.id,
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
            eprintln!(
                "{cli} gpu exec ({}): systemd-run failed (exit {}); refusing to run without slice/resource limits",
                node.id,
                status.code().unwrap_or(1),
                cli = cli_name()
            );
            return Ok(75);
        }
        return Ok(status.code().unwrap_or(1));
    }

    let mut cmd = if is_single_shell_cmd(words) {
        let mut c = Command::new("sh");
        c.args(["-c", &words[0]]);
        c
    } else {
        let mut c = Command::new(&words[0]);
        c.args(&words[1..]);
        c
    };
    cmd.current_dir(cwd)
        .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
        .env("CUDA_VISIBLE_DEVICES", node.gpu_index.to_string())
        .env("DELEGATE_GPU_NODE", &node.id)
        .env("DELEGATE_GPU_LANE_HELD", &node.id)
        .stdin(stdin_cfg())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("{}: command not found", words[0]);
            return Ok(127);
        }
        Err(e) => return Err(e.to_string()),
    };
    let status = wait_child_cancellable(&mut child, None)?;
    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }
    Ok(status.code().unwrap_or(1))
}

fn acquire_remote_exec_slot<'a>(
    primary: &'a GpuNodeConfig,
    pinned: bool,
    siblings: &'a [GpuNodeConfig],
    label: &str,
) -> Res<(crate::lane::Slot, &'a GpuNodeConfig)> {
    if pinned || siblings.is_empty() {
        let admin = load_admin_state(epoch() as i64);
        if admin
            .get(&primary.id)
            .is_some_and(|e| e.mode == AdminMode::Disabled)
        {
            return Err(format!("GPU {} 当前已停用 (disabled)，拒绝执行", primary.id));
        }
        let mut shown = false;
        let slot = crate::lane::acquire_gpu_lane(
            &gpu_lane_dir(&primary.id),
            &primary.id,
            primary.max_concurrent,
            label,
            None,
            |ahead, _| {
                if !shown {
                    eprintln!(
                        "{cli} gpu exec ({}): queued behind {ahead}",
                        primary.id,
                        cli = cli_name()
                    );
                    shown = true;
                }
            },
        )?;
        return Ok((slot, primary));
    }

    let mut notified = false;
    loop {
        if crate::lane::stopped() {
            return Err("stopped while queued for GPU lane".into());
        }
        let admin = load_admin_state(epoch() as i64);
        let primary_ok = !admin
            .get(&primary.id)
            .is_some_and(|e| matches!(e.mode, AdminMode::Disabled | AdminMode::Draining));
        if primary_ok {
            if let Some(slot) = crate::lane::try_acquire_gpu_lane(
                &gpu_lane_dir(&primary.id),
                &primary.id,
                primary.max_concurrent,
                label,
                None,
            )? {
                return Ok((slot, primary));
            }
        }
        let mut any_sib_ok = false;
        for sib in siblings {
            let sib_ok = !admin
                .get(&sib.id)
                .is_some_and(|e| matches!(e.mode, AdminMode::Disabled | AdminMode::Draining));
            if !sib_ok {
                continue;
            }
            any_sib_ok = true;
            if let Some(slot) = crate::lane::try_acquire_gpu_lane(
                &gpu_lane_dir(&sib.id),
                &sib.id,
                sib.max_concurrent,
                label,
                None,
            )? {
                eprintln!(
                    "{cli} gpu exec: {} 忙，同机改用空闲槽 {}",
                    primary.id,
                    sib.id,
                    cli = cli_name()
                );
                return Ok((slot, sib));
            }
        }
        if !primary_ok && !any_sib_ok {
            return Err(format!(
                "GPU {} 及同机候选槽均已停用/排空，失败关闭",
                primary.id
            ));
        }
        if !notified {
            eprintln!(
                "{cli} gpu exec: {} 及同机槽均忙，排队等待中",
                primary.id,
                cli = cli_name()
            );
            notified = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_remote(
    primary: &GpuNodeConfig,
    pinned: bool,
    siblings: &[GpuNodeConfig],
    words: &[String],
    cwd: &Path,
    repo_top: Option<&Path>,
    label: &str,
    forward_env: &[String],
    stdin_inherit: bool,
) -> Res<i32> {
    let (_lane_slot, node) = match acquire_remote_exec_slot(primary, pinned, siblings, label) {
        Ok(x) => x,
        Err(err) => {
            if crate::lane::stopped() {
                return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
            }
            eprintln!("{cli} gpu exec: {err}", cli = cli_name());
            return Ok(75);
        }
    };

    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }

    // Mandatory remote PCI Bus ID verification (fail-closed exit 75).
    if let Some(ref exp_pci) = node.pci_bus_id {
        if let Err(err) = probe::verify_remote_pci_slot(&node.host, node.gpu_index, exp_pci) {
            eprintln!("{cli} gpu exec ({}): {err}", node.id, cli = cli_name());
            return Ok(75);
        }
    }

    let top = repo_top
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.to_path_buf());
    let relative_cwd = cwd.strip_prefix(&top).unwrap_or(Path::new(""));
    let top_hash = sha1_smol::Sha1::from(top.to_string_lossy().as_bytes())
        .digest()
        .to_string();
    let dest = format!("{}/gpu-exec/{}", node.root, &top_hash[..12]);
    let host = node.host.as_str();

    // Serialize warm slot sync/execute/download for this workspace on `host`.
    let locks = state_dir().join("lane-remote/slots");
    fs::create_dir_all(&locks).map_err(|e| e.to_string())?;
    let lock_name = sha1_smol::Sha1::from(format!("{host}:{dest}"))
        .digest()
        .to_string();
    let _slot_lock = loop {
        match crate::locks::try_acquire(
            crate::locks::LockKind::Lane,
            &locks.join(lock_name.as_str()),
            true,
        ) {
            Ok(f) => break f,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && !crate::lane::stopped() => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }

    let absolute = match crate::remote::output(crate::remote::ssh(
        host,
        &format!(
            "mkdir -p \"$HOME\"/{d} && cd \"$HOME\"/{d} && pwd -P",
            d = shell_quote(&dest)
        ),
    )) {
        Ok(p) if p.starts_with('/') && !p.contains('\n') => p,
        Ok(_) => {
            eprintln!(
                "{cli} gpu exec ({}): invalid remote slot path",
                node.id,
                cli = cli_name()
            );
            return Ok(75);
        }
        Err(e) => {
            eprintln!(
                "{cli} gpu exec ({}): remote {host} unreachable ({e})",
                node.id,
                cli = cli_name()
            );
            return Ok(75);
        }
    };

    if let Err(e) = crate::remote::sync(host, &top, &absolute, false, &[]) {
        eprintln!(
            "{cli} gpu exec ({}): rsync upload to {host} failed ({e})",
            node.id,
            cli = cli_name()
        );
        return Ok(75);
    }
    if crate::lane::stopped() {
        return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
    }

    eprintln!(
        "{cli} gpu exec: {} ({}) · CUDA_VISIBLE_DEVICES={}",
        node.id,
        node.host_display(),
        node.gpu_index,
        cli = cli_name()
    );

    let id = format!("delegate-gpu-exec-{}-{}", std::process::id(), now_ns());
    let pidfile = format!("{absolute}/.{id}.pid");
    let marker = format!("__{id}_exit=");
    let sd_marker_str = format!("__{id}_sd_ok");
    let sd_started = Arc::new(AtomicBool::new(false));
    let workdir = Path::new(&absolute)
        .join(relative_cwd)
        .to_string_lossy()
        .into_owned();

    let mut env_pairs: Vec<String> = Vec::new();
    for key in forward_env {
        if let Ok(val) = env::var(key) {
            if !val.contains('\0') {
                env_pairs.push(format!("{key}={val}"));
            }
        }
    }
    env_pairs.push("CUDA_DEVICE_ORDER=PCI_BUS_ID".into());
    env_pairs.push(format!("CUDA_VISIBLE_DEVICES={}", node.gpu_index));
    env_pairs.push(format!("DELEGATE_GPU_NODE={}", node.id));
    env_pairs.push(format!("DELEGATE_GPU_LANE_HELD={}", node.id));

    let mut cmd_words = vec!["env".to_string()];
    cmd_words.extend(env_pairs.iter().cloned());
    if is_single_shell_cmd(words) {
        cmd_words.push("sh".into());
        cmd_words.push("-c".into());
        cmd_words.push(words[0].clone());
    } else {
        cmd_words.extend_from_slice(words);
    }
    let invocation = cmd_words
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");

    let profile = match &node.profile {
        Some(prof) => {
            let root = Path::new(&absolute)
                .parent()
                .and_then(Path::parent)
                .ok_or("invalid remote root")?;
            format!(
                ". {} && ",
                shell_quote(&root.join(prof).to_string_lossy())
            )
        }
        None => String::new(),
    };

    let has_limits = node.has_resource_limits();
    let wrapped = if has_limits {
        let mut sd_words = vec![
            "systemd-run".to_string(),
            "--user".into(),
            format!("--unit={id}"),
        ];
        if let Some(ref sl) = node.slice {
            sd_words.push(format!("--slice={sl}"));
        }
        if let Some(ref mm) = node.memory_max {
            sd_words.push(format!("--property=MemoryMax={mm}"));
            sd_words.push("--property=MemorySwapMax=0".into());
        }
        if let Some(ref cq) = node.cpu_quota {
            sd_words.push(format!("--property=CPUQuota={cq}"));
        }
        sd_words.extend([
            "--wait".into(),
            "--pipe".into(),
            "--collect".into(),
            "--quiet".into(),
            format!("--working-directory={workdir}"),
        ]);
        for var in &env_pairs {
            sd_words.extend(["-E".into(), var.clone()]);
        }
        format!(
            "{} sh -c {}",
            sd_words
                .iter()
                .map(|s| shell_quote(s))
                .collect::<Vec<_>>()
                .join(" "),
            shell_quote(&format!(
                "printf '%s\\n' {} >&2; {profile}exec {invocation}",
                shell_quote(&sd_marker_str)
            ))
        )
    } else {
        invocation
    };

    let outer_profile = if has_limits { "" } else { profile.as_str() };
    let inner = format!(
        "echo $$ > {pid}; test ! -e {cancel} || exit 143; cd {} && {outer_profile}exec {wrapped}",
        shell_quote(&workdir),
        pid = shell_quote(&pidfile),
        cancel = shell_quote(&format!("{pidfile}.cancel"))
    );
    let script = format!(
        "setsid --wait sh -c {}; rc=$?; rm -f {} {} ; printf '%s%s\\n' {} \"$rc\" >&2",
        shell_quote(&inner),
        shell_quote(&pidfile),
        shell_quote(&format!("{pidfile}.cancel")),
        shell_quote(&marker)
    );

    let inherit_stdin = stdin_inherit || crate::remote::stdin_is_data_source();
    let mut c = crate::remote::ssh_cmd(host, &script, !inherit_stdin);
    c.stdin(if inherit_stdin {
        Stdio::inherit()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    group(&mut c);

    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            eprintln!(
                "{cli} gpu exec ({}): ssh spawn failed ({e})",
                node.id,
                cli = cli_name()
            );
            return Ok(75);
        }
    };

    let code = Arc::new(AtomicI32::new(-1));
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let abs_a = absolute.clone();
    let top_a = top.to_string_lossy().into_owned();
    let m_a = marker.clone();
    let c_a = code.clone();
    let stdout_h =
        std::thread::spawn(move || crate::remote::relay(out, false, abs_a, top_a, m_a, c_a, None, None));

    let sd_arg = has_limits.then(|| (sd_marker_str, sd_started.clone()));
    let abs_b = absolute.clone();
    let top_b = top.to_string_lossy().into_owned();
    let c_b = code.clone();
    let stderr_h =
        std::thread::spawn(move || crate::remote::relay(err, true, abs_b, top_b, marker, c_b, sd_arg, None));

    let status = loop {
        if crate::lane::stopped() {
            crate::remote::stop(host, &id, &pidfile, has_limits);
            end_group(child.id() as i32, 1.0);
            let _ = child.wait();
            let _ = stdout_h.join();
            let _ = stderr_h.join();
            let _ = crate::remote::sync(host, &top, &absolute, true, &[]);
            return Ok(128 + crate::lane::SIGNAL.load(Ordering::SeqCst));
        }
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = stdout_h.join();
    let _ = stderr_h.join();
    let exit_code = code.load(Ordering::SeqCst);
    if !status.success() || exit_code < 0 {
        crate::remote::stop(host, &id, &pidfile, has_limits);
        eprintln!(
            "{cli} gpu exec ({}): ssh exited {} without completion",
            node.id,
            status.code().unwrap_or(255),
            cli = cli_name()
        );
        return Ok(75);
    }
    if has_limits && !sd_started.load(Ordering::SeqCst) {
        crate::remote::stop(host, &id, &pidfile, has_limits);
        eprintln!(
            "{cli} gpu exec ({}): systemd-run failed (exit {exit_code}); refusing to run without slice/resource limits",
            node.id,
            cli = cli_name()
        );
        return Ok(75);
    }
    if let Err(e) = crate::remote::sync(host, &top, &absolute, true, &[]) {
        eprintln!(
            "{cli} gpu exec ({}): rsync download from {host} failed ({e})",
            node.id,
            cli = cli_name()
        );
        return Ok(75);
    }
    Ok(exit_code)
}
