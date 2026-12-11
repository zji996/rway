use super::*;
use crate::gpu::config::*;
use crate::gpu::probe::*;
use crate::gpu::router::*;
use serde_json::json;
use std::path::Path;

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/nvidia-smi-615.71.09")
        .join(rel)
}

#[test]
fn pci_bus_id_normalization_handles_8_digit_uppercase_and_rejects_invalid() {
    assert_eq!(
        normalize_pci_bus_id("00000000:C4:00.0").as_deref(),
        Some("0000:c4:00.0")
    );
    assert_eq!(
        normalize_pci_bus_id("0000:c4:00.0").as_deref(),
        Some("0000:c4:00.0")
    );
    assert_eq!(
        normalize_pci_bus_id("  00000000:81:00.0  ").as_deref(),
        Some("0000:81:00.0")
    );
    assert_eq!(
        normalize_pci_bus_id("0:1:2.3").as_deref(),
        Some("0000:01:02.3")
    );
    assert_eq!(normalize_pci_bus_id(""), None);
    assert_eq!(normalize_pci_bus_id("0000:zz:00.0"), None);
    assert_eq!(normalize_pci_bus_id("0000:c4:00.9"), None);
    assert_eq!(normalize_pci_bus_id("not-a-pci"), None);
}

#[test]
fn parses_recorded_nvidia_smi_615_71_09_fixtures_and_attaches_compute_apps() {
    let gpu_csv = fs::read_to_string(fixture_path("query-gpu.csv")).expect("read query-gpu.csv");
    let apps_csv = fs::read_to_string(fixture_path("query-compute-apps.csv"))
        .expect("read query-compute-apps.csv");

    let mut gpus = parse_nvidia_smi_gpus(&gpu_csv);
    let apps = parse_nvidia_smi_apps(&apps_csv);
    attach_processes(&mut gpus, apps);

    assert_eq!(gpus.len(), 2);

    assert_eq!(gpus[0].index, 0);
    assert_eq!(gpus[0].pci_bus_id_raw, "00000000:81:00.0");
    assert_eq!(gpus[0].pci_bus_id.as_deref(), Some("0000:81:00.0"));
    assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 3080");
    assert_eq!(gpus[0].mem_total_mib, Some(20480));
    assert_eq!(gpus[0].mem_used_mib, Some(12241));
    assert_eq!(gpus[0].util_pct, Some(0));
    assert_eq!(gpus[0].temp_c, Some(31));
    assert_eq!(gpus[0].power_w, Some(10));
    assert_eq!(gpus[0].power_limit_w, Some(320));
    assert_eq!(gpus[0].processes.len(), 2);
    assert_eq!(gpus[0].processes[1].name, "VLLM::EngineCore");
    assert_eq!(gpus[0].processes[1].used_mib, 11548);

    assert_eq!(gpus[1].index, 1);
    assert_eq!(gpus[1].pci_bus_id_raw, "00000000:C4:00.0");
    assert_eq!(gpus[1].pci_bus_id.as_deref(), Some("0000:c4:00.0"));
    assert_eq!(gpus[1].name, "NVIDIA CMP 170HX");
    assert_eq!(shorten_gpu_name(&gpus[1].name), "170HX");
    assert_eq!(gpus[1].mem_total_mib, Some(40960));
    assert_eq!(gpus[1].mem_used_mib, Some(24918));
    assert_eq!(gpus[1].util_pct, Some(99));
    assert_eq!(gpus[1].temp_c, Some(70));
    assert_eq!(gpus[1].power_w, Some(206));
    assert_eq!(gpus[1].power_limit_w, Some(230));
    assert_eq!(gpus[1].processes.len(), 1);
    assert_eq!(gpus[1].processes[0].used_mib, 24906);

    // Verify `[N/A]` and `[Not Supported]` optional telemetry cells parse as None without dropping rows.
    let na_csv =
        fs::read_to_string(fixture_path("query-gpu-na.csv")).expect("read query-gpu-na.csv");
    let na_gpus = parse_nvidia_smi_gpus(&na_csv);
    assert_eq!(na_gpus.len(), 2);
    assert_eq!(na_gpus[0].pci_bus_id.as_deref(), Some("0000:01:00.0"));
    assert_eq!(na_gpus[0].power_w, None);
    assert_eq!(na_gpus[0].power_limit_w, None);
    assert_eq!(na_gpus[1].util_pct, None);
    assert_eq!(na_gpus[1].power_w, Some(13));
}

#[test]
fn verify_pci_from_csv_accepts_normalized_match_and_rejects_mismatch() {
    let raw = "0, 00000000:81:00.0\n1, 00000000:C4:00.0\n";
    assert_eq!(
        verify_pci_from_csv(raw, "localhost", 1, "0000:c4:00.0").unwrap(),
        "0000:c4:00.0"
    );
    let err = verify_pci_from_csv(raw, "localhost", 1, "0000:81:00.0").unwrap_err();
    assert!(err.contains("PCI Bus ID mismatch"), "err={err}");
    let missing = verify_pci_from_csv(raw, "localhost", 2, "0000:c4:00.0").unwrap_err();
    assert!(missing.contains("not found"), "missing={missing}");
}

#[test]
fn validate_gpus_forbids_repo_config_and_validates_fields() {
    let sample = json!([
        {
            "id": "gpu-box-3080-0",
            "host": "gpu-box",
            "gpuIndex": 0,
            "pciBusId": "0000:01:00.0",
            "name": "RTX 3080 20GB",
            "vramGb": 20,
            "tflopsBf16": 111,
            "tags": ["bf16", "20gb", "remote"],
            "maxConcurrent": 1,
            "tempWarnC": 83,
            "slice": "delegate-gpu.slice",
            "memoryMax": "48G",
            "cpuQuota": "1600%"
        },
        {
            "id": "local-170hx",
            "host": "localhost",
            "gpuIndex": 1,
            "pciBusId": "00000000:C4:00.0",
            "vramGb": 40,
            "tags": ["bf16", "40gb", "local"]
        }
    ]);
    assert!(validate_gpus(Some(&sample), false).is_ok());
    let repo_err = validate_gpus(Some(&sample), true).unwrap_err();
    assert!(repo_err.contains("forbidden in repository config"), "err={repo_err}");

    // Reserved IDs, duplicate IDs, invalid cpuQuota, invalid PCI rejected
    assert!(validate_gpus(Some(&json!([{"id": "auto", "host": "localhost", "gpuIndex": 0}])), false).is_err());
    assert!(validate_gpus(Some(&json!([
        {"id": "g0", "host": "localhost", "gpuIndex": 0},
        {"id": "g0", "host": "localhost", "gpuIndex": 1}
    ])), false).is_err());
    assert!(validate_gpus(Some(&json!([{"id": "g0", "host": "localhost", "gpuIndex": 0, "cpuQuota": "1600"}])), false).is_err());
    assert!(validate_gpus(Some(&json!([{"id": "g0", "host": "localhost", "gpuIndex": 0, "pciBusId": "bad"}])), false).is_err());

    // Repo gpu preferences
    assert!(validate_repo_gpu(Some(&json!({
        "default": "auto",
        "minVramGb": 20,
        "requireTags": ["bf16"],
        "preferTags": ["40gb"],
        "programs": ["uv", "python"],
        "light": ["uv run --frozen pytest tests/cpu"],
        "maxLight": 4,
        "forwardEnv": ["HF_TOKEN"]
    }))).is_ok());
    assert!(validate_repo_gpu(Some(&json!({"unknownField": 1}))).is_err());
}

#[allow(clippy::too_many_arguments)]
fn make_view(
    id: &str,
    host: &str,
    gpu_index: u32,
    vram_gb: u64,
    tags: &[&str],
    order: usize,
    mem_used_mib: u64,
    util_pct: u32,
) -> GpuNodeView {
    let mem_total = vram_gb * 1024;
    let mem_free = mem_total.saturating_sub(mem_used_mib);
    let has_external_heavy = mem_used_mib >= EXTERNAL_HEAVY_MIB || mem_free * 2 < mem_total;
    GpuNodeView {
        config: GpuNodeConfig {
            id: id.into(),
            host: host.into(),
            gpu_index,
            pci_bus_id: Some(format!("0000:0{}:00.0", gpu_index + 1)),
            name: format!("GPU {id}"),
            vram_gb: Some(vram_gb),
            tflops_bf16: None,
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
            max_concurrent: 1,
            temp_warn_c: 85,
            power_limit_w: None,
            slice: None,
            memory_max: None,
            cpu_quota: None,
            root: "delegate".into(),
            profile: None,
            programs: None,
            light: None,
            max_light: None,
            forward_env: None,
            enabled: true,
            note: None,
            config_order: order,
        },
        state: if has_external_heavy {
            GpuNodeState::External
        } else {
            GpuNodeState::Ready
        },
        admin_mode: AdminMode::Enabled,
        admin_reason: None,
        admin_until: None,
        online: true,
        stale: false,
        probe_error: None,
        probed_at: Some("2026-12-04T00:00:00Z".into()),
        actual_pci_bus_id: Some(format!("0000:0{}:00.0", gpu_index + 1)),
        pci_mismatch: false,
        uuid: Some(format!("GPU-{id}")),
        detected_name: Some(format!("GPU {id}")),
        short_name: id.into(),
        util_pct: Some(util_pct),
        mem_used_mib: Some(mem_used_mib),
        mem_total_mib: Some(mem_total),
        mem_free_mib: Some(mem_free),
        temp_c: Some(40),
        power_w: Some(25),
        power_limit_w: Some(300),
        overheat: false,
        processes: Vec::new(),
        external_used_mib: mem_used_mib,
        has_external_heavy,
        tickets: Vec::new(),
        active_count: 0,
        queued_count: 0,
    }
}

#[test]
fn select_gpu_follows_config_order_and_collects_same_host_siblings() {
    let views = vec![
        make_view("gpu-box-3080-0", "gpu-box", 0, 20, &["bf16", "20gb"], 0, 200, 2),
        make_view("gpu-box-3080-1", "gpu-box", 1, 20, &["bf16", "20gb"], 1, 100, 0),
        make_view("local-170hx", "localhost", 1, 40, &["bf16", "40gb"], 2, 100, 0),
    ];

    // Default `--gpu auto` follows config.json gpus[] order -> picks gpu-box-3080-0 first
    // and records gpu-box-3080-1 as a dynamic same-host sibling.
    let out = select_gpu(&views, &PickRequest::default());
    let sel = out.selected.expect("should pick");
    assert_eq!(sel.config.id, "gpu-box-3080-0");
    assert!(!out.pinned);
    assert_eq!(out.same_host_siblings.len(), 1);
    assert_eq!(out.same_host_siblings[0].id, "gpu-box-3080-1");

    // `--prefer 40gb` or `--min-vram 32` routes directly to local-170hx
    let out_40 = select_gpu(
        &views,
        &PickRequest {
            min_vram_gb: Some(32),
            ..Default::default()
        },
    );
    assert_eq!(out_40.selected.unwrap().config.id, "local-170hx");

    // Hard-pinned exact card ID produces pinned=true and empty same_host_siblings
    let out_pin = select_gpu(
        &views,
        &PickRequest {
            spec: Some("gpu-box-3080-0".into()),
            ..Default::default()
        },
    );
    assert_eq!(out_pin.selected.unwrap().config.id, "gpu-box-3080-0");
    assert!(out_pin.pinned);
    assert!(out_pin.same_host_siblings.is_empty());
}

#[test]
fn select_gpu_avoids_external_heavy_vram_and_fails_closed_with_colab_hint() {
    let mut v0 = make_view("gpu-box-3080-0", "gpu-box", 0, 20, &["bf16"], 0, 100, 0);
    v0.active_count = 1;
    v0.state = GpuNodeState::Active;

    let v1 = make_view("local-170hx", "localhost", 1, 40, &["bf16"], 1, 24918, 99);
    assert!(v1.has_external_heavy);

    let views = vec![v0, v1];
    let fail = select_gpu(&views, &PickRequest::default());
    assert!(fail.selected.is_none());
    let msg = fail.format_failure();
    assert!(msg.contains("gpu-box-3080-0"), "msg={msg}");
    assert!(msg.contains("local-170hx"), "msg={msg}");
    assert!(msg.contains("colab pick"), "msg={msg}");

    // With `--allow-shared`, local-170hx becomes selectable
    let shared = select_gpu(
        &views,
        &PickRequest {
            allow_shared: true,
            ..Default::default()
        },
    );
    assert_eq!(shared.selected.unwrap().config.id, "local-170hx");
}

#[test]
fn reviewer_meta_clears_bound_gpu_cuda_visible_devices() {
    let author_meta = json!({
        "run": "r-1",
        "dir": "/tmp/r-1",
        "name": "train",
        "env": {
            "CUDA_DEVICE_ORDER": "PCI_BUS_ID",
            "CUDA_VISIBLE_DEVICES": "1",
            "KEEP": "yes"
        },
        "gpu": {
            "id": "local-170hx",
            "local": true,
            "gpuIndex": 1
        }
    });
    let review_cfg = json!({
        "agent": "pi",
        "tier": "review",
        "model": "test/review"
    });
    let rm = crate::review::build_reviewer_meta(
        &author_meta,
        &review_cfg,
        Path::new("/tmp/rev"),
        Path::new("/tmp/wt"),
        Path::new("/tmp/prompt.md"),
        None,
    );
    assert!(rm.get("gpu").is_none());
    assert_eq!(rm["env"]["CUDA_DEVICE_ORDER"], json!("PCI_BUS_ID"));
    assert_eq!(rm["env"]["CUDA_VISIBLE_DEVICES"], json!(""));
    assert_eq!(rm["env"]["KEEP"], json!("yes"));
}

#[test]
fn inspect_readonly_with_nodes_merges_cache_admin_and_formats_summaries() {
    let dir = std::env::temp_dir().join(format!(
        "rway-gpu-readonly-test-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    fs::create_dir_all(state.join("gpu")).unwrap();
    fs::create_dir_all(&cache).unwrap();

    let nodes = parse_nodes(&json!([
        {"id": "gpu-box-3080-0", "host": "gpu-box", "gpuIndex": 0, "vramGb": 20},
        {"id": "gpu-box-3080-1", "host": "gpu-box", "gpuIndex": 1, "vramGb": 20},
        {"id": "local-170hx", "host": "localhost", "gpuIndex": 1, "vramGb": 40}
    ]));

    // Cold cache (no gpu-status.json yet): readonly message directs to `gpu status` (not `--cached`)
    let cold = inspect_readonly_with_nodes(&nodes, &state, &cache, 1_796_000_000).unwrap();
    let cold_err = cold.views[0].probe_error.as_deref().unwrap_or("");
    assert!(cold_err.contains("gpu status"), "cold_err={cold_err}");
    assert!(!cold_err.contains("--cached"), "cold_err={cold_err}");

    write_json(
        cache.join("gpu-status.json"),
        &json!({
            "schemaVersion": 2,
            "updatedAt": "2026-12-04T01:00:00Z",
            "stale": false,
            "gpus": [
                {"id": "gpu-box-3080-0", "online": true, "memUsedMiB": 256, "memTotalMiB": 20480, "utilPct": 0, "tempC": 32},
                {"id": "gpu-box-3080-1", "online": true, "memUsedMiB": 256, "memTotalMiB": 20480, "utilPct": 0, "tempC": 33},
                {"id": "local-170hx", "online": true, "memUsedMiB": 24576, "memTotalMiB": 40960, "utilPct": 99, "tempC": 70, "processes": [{"pid": 123, "name": "python3", "usedMiB": 24500}]}
            ]
        }),
    )
    .unwrap();

    // Unconfigured nodes -> None (P7 zero placeholder)
    assert!(inspect_readonly_with_nodes(&[], &state, &cache, 1_796_000_000).is_none());

    // All ready + 1 external: status stays silent (zero idle noise), board resume shows `空闲 2/3（外占 1）`
    let snap = inspect_readonly_with_nodes(&nodes, &state, &cache, 1_796_000_000).unwrap();
    assert_eq!(snap.ready, 2);
    assert_eq!(snap.external, 1);
    assert!(!snap.should_show_in_status());
    assert!(snap.format_status_compact_line().is_none());
    assert_eq!(snap.format_resume_brief(), "空闲 2/3（外占 1）");
    assert_eq!(snap.to_snapshot_json()["gpus"].as_array().unwrap().len(), 3);

    // Mark gpu-box-3080-1 draining -> status now displays 1-line summary
    write_json(
        state.join("gpu/admin.json"),
        &json!({"gpu-box-3080-1": {"mode": "draining", "reason": "维护", "updatedAt": "2026-12-04T01:05:00Z"}}),
    )
    .unwrap();
    let snap2 = inspect_readonly_with_nodes(&nodes, &state, &cache, 1_796_000_000).unwrap();
    assert_eq!(snap2.draining, 1);
    assert!(snap2.should_show_in_status());
    let line = snap2.format_status_compact_line().unwrap();
    assert!(line.contains("排空 1"), "{line}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn evaluate_nodes_deduplicates_same_run_concurrent_gpu_tickets() {
    let dir = std::env::temp_dir().join(format!(
        "rway-gpu-dedup-count-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let lane = state.join("gpu/lanes/local-170hx");
    let run_a = dir.join("runs/run-a");
    fs::create_dir_all(&lane).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&run_a).unwrap();

    let nodes = parse_nodes(&json!([
        {"id": "local-170hx", "host": "localhost", "gpuIndex": 1, "vramGb": 40, "maxConcurrent": 1}
    ]));
    write_json(
        cache.join("gpu-status.json"),
        &json!({
            "schemaVersion": 2,
            "updatedAt": "2026-12-12T05:00:00Z",
            "stale": false,
            "gpus": [
                {"id": "local-170hx", "online": true, "memUsedMiB": 256, "memTotalMiB": 40960, "utilPct": 0, "tempC": 35}
            ]
        }),
    )
    .unwrap();

    let s1 = crate::lane::acquire_gpu_lane(&lane, "local-170hx", 1, "server", Some(&run_a), |_, _| {}).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let s2 = crate::lane::acquire_gpu_lane(&lane, "local-170hx", 1, "client", Some(&run_a), |_, _| {}).unwrap();

    let snap = inspect_readonly_with_nodes(&nodes, &state, &cache, 1_796_000_000).unwrap();
    assert_eq!(snap.views.len(), 1);
    assert_eq!(snap.views[0].active_count, 1, "same-run concurrent tickets must count as 1 active slot");
    assert_eq!(snap.views[0].queued_count, 0);

    drop(s2);
    drop(s1);
    let _ = fs::remove_dir_all(&dir);
}
