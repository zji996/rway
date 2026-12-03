# Recorded `nvidia-smi` 615.71.09 Fixtures

Captured on Linux with `NVIDIA-SMI version: 615.71.09` / `NVML version: 615.71` / `CUDA UMD version: 13.4`.

- `query-gpu.csv`: verbatim output of
  `nvidia-smi --query-gpu=index,pci.bus_id,uuid,name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,power.limit --format=csv,noheader,nounits`
  showing 8-digit uppercase PCI domain (`00000000:81:00.0` RTX 3080, `00000000:C4:00.0` CMP 170HX).
- `query-compute-apps.csv`: recorded output of
  `nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_gpu_memory --format=csv,noheader,nounits`
  showing external compute processes on both GPUs (username/worktree path sanitized to `/home/user/...`).
- `query-gpu-na.csv`: same CSV schema exercising `[N/A]` and `[Not Supported]` optional telemetry cells.
