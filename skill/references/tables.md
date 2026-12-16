# 外挂表协议（`tables` v1：仓库级与用户级只读映射）

让外部业务队列（GPU 训练队列、发版表、跨仓提案等）保持单一写入口，同时复用 `rway` 零锁 Stop Hook、`status`、`board --resume` 与 `rway table` 渐进式查表。

## 1. 声明来源与优先级

### 1.1 仓库级 `.delegate.json` `"tables"`

```json
{"tables": [{"id": "gpu-queue", "title": "GPU 训练队列",
  "snapshotPath": ".local/run/training-queue-state.json",
  "healthPath": ".local/run/training-queue-health.json",
  "refreshCmd": "uv run python scripts/train_queue.py sync-snapshot",
  "refreshHint": "uv run python scripts/train_queue.py sync-snapshot",
  "hook": "high"}]}
```

- `id`（必填）：`^[a-z0-9][a-z0-9_-]{0,31}$`，同仓唯一（≤8 张，避开 `refresh`/`snooze`）。
- `title`（必填）：非空短标题（建议 ≤24 字）。
- `snapshotPath`（必填）：原子写入的只读 JSON 路径；支持 `~/...`、绝对或仓库相对路径（拒 `..` 与 `\0`）。
- `healthPath`（可选）：只读健康状态 JSON 路径（同 `snapshotPath` 路径校验）。
- `refreshCmd`（可选，仅仓库级允许）：仅显式 `rway table refresh [<id>]` / `table <id> --refresh` 在仓库根执行（默认 15s 超时）；`hook`/`status`/`board` 严禁派生子进程。
- `refreshHint`（可选）：人类可读的手动刷新命令提示。
- `hook`（可选，默认 `"normal"`）：`"off" | "normal" | "high"`，限定最高 Stop Hook 级别（`"normal"` 将 `high` 封顶降为 `normal`）。

### 1.2 用户级只读映射 `<state>/user-tables.d/*.json`

由外部同步工具（如 `repoctl proposal sync`）写入，按文件名排序读取（验普通文件且单文件上限 `256 KiB`，坏 JSON/缺目录绝不令 `hook`/`board`/`status`/`tui` 崩溃）：

```json
{
  "version": 1,
  "source": "repoctl-proposals",
  "refreshHint": "repoctl proposal sync",
  "repos": {
    "/abs/canonical/main/repo/path": [
      {
        "id": "proposals",
        "title": "跨仓提案",
        "snapshotPath": "/abs/path/to/snapshot.json",
        "healthPath": "/abs/path/to/health.json",
        "hook": "normal"
      }
    ]
  }
}
```

- **匹配与覆盖**：按 `repo_scope` 归一化后的**规范主仓路径**匹配（同仓 linked worktree 共享主仓条目，git submodule 作为独立仓库匹配自身路径）；**仓内 `.delegate.json` 同 `id` 优先**覆盖用户级条目。
- **安全红线**：用户级映射**仅允许静态快照与提醒配置**，严禁接受或执行 `refreshCmd`（若出现该字段将忽略并拒绝执行 `table refresh`）。

## 2. 只读快照 Schema（`version: 1`，硬上限 `256 KiB`）

```json
{"version": 1, "updatedAt": "2026-12-01T20:20:00Z", "staleAfterSeconds": 900,
 "summary": "在训 1 · 待训 3 (P0×1)",
 "alerts": [{"id": "8.18-idle-p0", "severity": "high", "message": "8.18 空闲，P0 就绪待派",
   "next": "uv run python scripts/train_queue.py dispatch --next",
   "workId": "W416", "detailPath": ".local/run/job.yaml", "cooldownSeconds": 1800}],
 "rows": [{"id": "T042", "title": "qwen3-rerank-v2", "state": "ready", "focus": "P0 · ≥24G",
   "next": "uv run python scripts/train_queue.py dispatch T042",
   "workId": "W416", "detail": "lr=2e-5, bs=64", "detailPath": "configs/qwen3.yaml"}]}
```

- 根字段：`version`（`1`）、`updatedAt`（RFC3339）、`summary`（空串静默）、可选 `staleAfterSeconds`（默认 `3600`，`0` 永不过期）、可选 `alerts[]`/`rows[]`。
- `alerts[]`：`id`/`message`/`next` 非空、`severity` 仅 `"high" | "normal"`，可选 `workId`/`detailPath`/`cooldownSeconds`。
- `rows[]`：`state` 复用 7 态 `attention | ready | active | verify | blocked | deferred | done`；`detail` ≤1000 字符；`detailPath` 在 L2 打印 `原文：<detailPath>`。

## 3. 安全红线、Stop Hook 与 CLI

- **绝不回写 `snapshotPath` / `healthPath`**：冷却、暂缓与健康态指纹仅写 `<state>/table-remind.json`。读取前验普通文件（拒 FIFO/目录）与 `256 KiB` 上限；缺失/坏 JSON/超限不令 `hook`/`status`/`board` 崩溃。
- **过旧抑制与断更可见（P10 / P20）**：`now - updatedAt > staleAfterSeconds` 时继续自动静默 Stop Hook 与 `status` 的业务 `alerts[]`；对用户级表或声明了 `healthPath` 的表，在 `missing`/`stale`/`invalid`/`sync_error`（`healthPath` `lastError` 非空）状态跃迁时于 `board --resume` 尾部追加**一次性**警告与 `refreshHint`（同异常态不重复刷屏，恢复正常时追加一次性恢复提示），`rway table` L0/L1 清晰标出 `(缺失)` / `(过旧)` / `(同步失败)` 与刷新提示。
- **排位与隔离**：`high` 排 Tier 3（卡链后、未读交付与 `waiter` 前，冷却 30m），`normal` 排 Tier 8（6h）。未用过 `delegate` 的会话静默放行；`hook check` 默认隔离他仓表（绑定本会话 `workId` 除外）；`alert.workId` 有 `work claim` 自动豁免。
- **命令**：`rway table [--json]`（L0）、`table <id> [--all] [--state <态>] [--refresh] [--json]`（L1，折 `blocked/deferred/done`）、`table <id> <row_id> [--json]`（L2）、`table refresh [<id>] [--timeout SECS]`、`table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason "…"`（无永久 `ack`，接入 `hook stats` 归因）。
- **看板与 `snapshot`**：`rway snapshot` 零锁导出 `tables[]` 并将活跃 `high` 告警汇入 `pulse`/`alerts`；`rway-tui` 维持现有 4 页签，在 `1 总览`「需要关注」展示活跃告警（无告警零占位），在 `2 工作` 底部提供「外挂表」折叠分组与右侧 Markdown/摘要详情（空表隐藏、严禁执行 `refreshCmd`）。
