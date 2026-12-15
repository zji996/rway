---
name: rway
description: "后台多 Agent 委派编排器（原 delegate）：把可独立验收的侦察/审查/写入任务交给 Pi、agy 或 codex 同事在后台并行完成，用 work 工作表管账、按审查卡把关。需大范围只读调研、改动前要第二意见/看图审查、或有两个以上可并行且可命令验收的子任务时主动使用；按 scout（侦察）/ review（审查）/ write（写入带验收）三档派发，过程不进主控上下文，只回结论与下一步。Background multi-agent delegation orchestrator (formerly delegate): dispatch verifiable scout/review/write tasks to Pi, agy, or codex colleagues in parallel, track progress in the work table, and review by results. Use when you need parallel research, second-opinion review, or verifiable background coding."
license: MIT
compatibility: Linux x86_64 或 aarch64；入口是安装时下载的单静态二进制 bin/rway（内置 `rway tui`，同步保留 rway-tui / delegate / delegate-tui 兼容软链），不需要 Python；默认 agy 主线（开箱即用），codex 与 pi/rpi 为可选同事后端。
metadata:
  version: "7.6.0"
  binary: rway
---

# rway — 后台多 Agent 委派编排器（原 delegate）

你是主控：把边界清楚的任务交给同事（Pi、agy 或 codex），自己继续推进，回来看结果并决定是否采纳。同事不能再委派。安装默认保留 `delegate` / `delegate-tui` 兼容软链。

## 用法

```bash
D=<本技能目录>/bin/rway

$D board --resume                                             # 新会话/压缩后一屏恢复当前仓进度（跨仓全景加 --all-repos；work/status/Stop Hook 同理默认按当前仓隔离）
$D start --read-only "目标与需核实结论"                        # 只读侦察（显式档位用 --tier scout|review，看图加 --image）
$D start --worktree --accept "测试命令" --card "卡片标题" "目标与范围"  # 隔离写入并自动建卡（已有卡用 --work Wxx[,Wyy]；复用地图加 --map <run>）
$D work add "下游任务" --after-applied Wxx                    # 串起工作表 DAG，上游合入后解锁
$D work add "目标" --goal --target-probe "CMD" [--guard-probe "CMD"] [--protect PATH]  # 长程防劣化目标（子卡 --parent Wxx 自动继承 --protect；每轮 $D work probe Wxx，修订用 work amend）
$D work ask nod "问题" --rec "建议" --if-undecided "后果" --cost "成本" [--blocks Wxx]  # 登记所有者案头 Qxx（默认 nod；--blocks 原子挂阻塞；答复后 close/drop）
$D wait                                                       # 后台等结论（agy 设 WaitMsBeforeAsync=500；Codex/pi 分段 wait --max 5m；勿 sleep 轮询）
$D reply <run> "决定或修改意见"                                # 追问/答复提问/返工（运行中直接追加，结束自动续接）
$D card <run> && $D land <run> -m "提交说明"                   # 审查卡核对后一站式合入、验收、提交并清 worktree（完整 diff 用 $D diff <run>）
$D colab status                                               # Colab 多账号算力与空转检查（隔离登录 login / 导入 import / 选号 pick / 停机 stop）
```

## 规则

1. **按角色/类别委派（不硬编码具体型号）**：常规委派按 `--class build|hard|review|design` 或 `--tier scout|review|write`（让配置中的 `roles` / `classModels` / `tiers` 生效），仅在人工显式点名、复现回归或新模型试飞时传 `--model`。自动审查按分级漏斗路由（`<50` 行零风险且验收通过免 LLM 直通，高危规则命中走配置的 `review.highRiskModel` 且须满足 `autoEscalate: true`，缺合格目标严格 fail-closed 暂停交主控，绝不按行数自动升审）；试飞对照与角色切流/回滚用 `$D route explain [--candidate <别名>]`、`$D route promote <角色> <别名>`、`$D route rollback`，旧配置迁移用 `$D config migrate-models`。多行说明用 `--prompt-file -` 加 heredoc。
2. 同事看不到你的上下文：写清目标、范围、验收命令和已知事实；看到 `提问` 状态用 `reply` 回答（不算返工）。
3. `land`/`apply` 末行是结论，`FAILED（未合入）` 按提示处理，勿在旧代码上跑测试，勿套短 `timeout`。
4. 主控亲自排查某条 run/工作项时用 `$D work claim <run|Wxx> --note "<在做什么>"` 暂标「主控处理中」（免 Stop 催促，合入/续作/结项或 `work unclaim` 自动清除）。
5. **三档入表与所有者案头边界**：① 默认自推——对终态有益、符合既有原则/ADR、可单提交回退且不花钱/不占大算力/不对外不可逆的项，直接用 `$D work add` 入表并择机推进，无需逐项请示；② 参谋合议——跨模块设计、模型可见文案或小规模对照实验，经 `--tier scout` 扫事实 + `--class design` / `--class review` 审阅一致即立项自推；③ 仅触红线才上所有者案头——对外不可逆（push、发版/部署、对外兼容/协议承诺）、花钱或大算力、产品方向/大改 ADR、破坏性数据操作或与参谋有分歧，发问同时必用 `$D work ask nod "问句" --rec "…" --if-undecided "…" --cost "…" [--blocks Wxx]` 登记 `Qxx`（绝不只留聊天或误用 `work defer`），答复后即 `work close/drop Qxx`。
6. **工作表入表与 3 条护栏**：凡自发加固、商定后续要做、分阶段延后（如 Phase 1/2/3）或由侦察/审查拆出的下游工程任务，**当回合即用 `$D work add` 入表并串好前置依赖**（`--after-work` / `--after-applied` / `--after-delivered`），拆分完成后再收尾当前母项；入表必带可验证 `--done-when`、同模块微修合卡不拆碎、自发加固标清 `--kind infra|docs` 让路高优主线（详表见 [工作表](references/worktable.md)）。
7. **大小分级与省额铁律**：同模块同类微修合并一卡派发，减少冷启动开销（跨模块独立改动禁拼单）；边界清楚的常规实现直接走默认 `--class build` / `--tier write`，高价位（`cost: high`）模型仅用于显式指定或配置路由的高杠杆审阅/架构定案（只读审阅路由到 `cost:high` 模型且无 `--map`/`--image`/`--no-scout`/`--verify-fixes` 时自动前置探路并复用 24h 热图，跳过探路裸扫印 stderr 成本预警，交付材料后按需追加只读防泛扫尾部附言；修复后用 `--read-only --verify-fixes <prev-run>` 增量复审，详纲见 [高价顾问剧本](references/high-cost-playbook.md)），绝不按行数自动升审。

> 快照对象钉在 `refs/delegate/<run-id>/*`（`clean` 时移除），普通 `git gc` 安全；切勿执行 `git prune` 或 `git gc --prune=now|all`。

## 按需参考

- 命令与收结果：[命令与选项](references/commands.md)、[示例](references/recipes.md)、[收结果与状态](references/reading-results.md)、[目录与产物](references/output-and-files.md)（另见 `$D --help` / `$D help --all`）
- 路由、配置与账号：[模型路由与适配卡](references/model-routing.md)、[高价顾问剧本](references/high-cost-playbook.md)、[配置](references/configuration.md)、[运行与远端](references/runtime.md)、[agy 账号与用量](references/agy-accounts.md)
- 审查、合入与工作表：[审查卡与预合并](references/review-card.md)、[审查要点](references/review-rubric.md)、[并行合入](references/parallel-safety.md)、[合入员与 Radar](references/merge-and-radar.md)、[工作表](references/worktable.md)、[外挂表](references/tables.md)
- 运维与长跑：[清理与回收](references/cleanup.md)、[磁盘健康](references/disk-health.md)、[容量与工期](references/capacity.md)、[续接与长跑](references/practice.md)、[长时间推进](references/long-run.md)
