# 高价顾问协作剧本（模型无关）

当你的配置中存在高价位（`cost: "high"`）模型用于 `--class review` / `--class design` 或高杠杆审阅时，按下面四个决策点组织工作流，既保住架构与体验上限，又避免把高价位预算耗在全仓泛扫与机械编码上。

> 本剧本完全模型无关：所有角色均按配置中的 `roles` / `classModels` / `tiers` 与 `models.<alias>.cost` 路由，不绑定任何具体型号。下文 `D=<本技能目录>/bin/rway`。

## 1. 先探路定界，再给证据包

- **代码/架构任务**：先用常规 `--tier scout` 收集关键文件路径、符号签名与可疑边界，生成可复用的侦察地图；高价只读审查路由到 `cost: "high"` 模型且未传 `--map`/`--image`/`--in`/`--no-scout`/`--verify-fixes` 时，`rway` 也会自动复用近 24h 高置信热图或前置派 `scout` 探路。
  ```bash
  $D start --tier scout --name scout-auth "定位鉴权中间件、会话刷新与错误码边界，列出文件:行号与关键签名"
  # 侦察完成后直接复用地图起高价只读评审：
  $D start --read-only --class design --map <scout-run-id> "基于地图评审鉴权改造方案的边界与风险"
  ```
- **视觉/前端任务**：先由主控或常规写手截取能证明不同状态（桌面/移动、亮/暗、空态/错误态/交互态）的关键截图，以 **6–8 张作为经验参考**（不设硬上限，原则是每张图都能证伪或证实一个明确状态），再连同 `--image`（需要源码对照时可同时附 `--map`）一并交付给高价顾问：
  ```bash
  $D start --read-only --class design --map <scout-run-id> \
    --image desktop-home.png --image mobile-home.png --image error-state.png \
    "审阅首屏层级、移动端断点与错误态反馈，按严重度列出阻塞项与验收标准"
  ```
- **避免高价裸扫**：若对 `cost: "high"` 只读任务主动传 `--no-scout`（或配置 `scoutFirst: false`）且未附 `--map`/`--image`/`--in`/`--verify-fixes`，`rway` 会在 `stderr` 给出一次性成本预警，提示恢复自动前置探路或先跑 `--tier scout` 后用 `--map` 复用。

## 2. 高价顾问只做高杠杆决策（只读评审先行，定稿后分卡）

- 高价只读评审聚焦四类高杠杆产出：**架构取舍**、**交互/视觉蓝图**、**风险与边界判断**、**可机检验收标准**。
- 当 `rway` 确认最终落地模型满足 `cost: "high"` 且已实际向模型交付定位材料（地图、截图或 `--verify-fixes` 增量）时，supervisor 会在 prompt 尾部动态追加极短护栏附言，提醒模型围绕本轮问题按需核对源码、避免全仓泛扫与触发全量构建/测试、对无法静态确认的结论注明验证缺口（原 prompt 前缀字节级不变；若你在 brief 中明确要求全仓审计或运行测试，护栏会自动避让，不机械压制）。
- 若前置探路失败或地图被丢弃且无其他材料，护栏会如实提示材料缺失与泛扫成本风险，绝不谎称已附地图。
- 评审定稿后，再按模块边界拆分为可独立验收的工作卡（`$D work add`）。

## 3. 常规 `build` 承接批量实现，高价写入仅留关键体验卡

- **常规实现走 `build`**：接口对接、数据模型、单元测试、确定性缺陷修补、批量重构与机械样板统一交由默认 `--class build` / `--tier write` 配合 `--map` 与 `--accept` 并行推进。
- **高价写入严控范围**：仅对确实高度依赖视觉审美、复杂交互微调、3D/动效表现或高风险核心状态机的关键卡片，再经配置的角色/类别路由到高价位写入；每张卡仍须具备清晰范围与可验证完成标准。

## 4. 独立冷会话增量复审（`--verify-fixes`），何时回退深审

- 写手按评审意见修复并落地（或留在已完成 worktree）后，用独立冷会话 `--read-only --verify-fixes <prev-review-run>` 做定向增量复审，只把「上轮结论 + 两树增量 diff」交给高价顾问核验逐项是否闭环：
  ```bash
  # 复审当前工作区已合入的修复：
  $D start --read-only --class review --verify-fixes <prev-review-run> \
    "逐项核验上轮阻塞问题是否已闭环，并检查增量是否引入新回归"
  # 或直接复审某个写手 run 的隔离快照：
  $D start --read-only --class review --in <writer-run-id> --verify-fixes <prev-review-run> \
    "核验该写手快照是否完整解决上轮阻塞问题"
  ```
- 若两树无代码变化，`rway` 会在启动模型前零调用短路退出；多轮修复支持 `A -> B -> C` 复审链（自动保留根审查指针）。
- **何时不要继续增量复审、而应重新深审**：
  1. 修复范围发生实质扩张（跨出原评审模块或引入新子系统/新依赖）；
  2. 增量改动导致原结论的证据链断裂（例如整块重写后原行号与假设全部失效）；
  3. 复审中暴露出新的架构级风险或方向分歧。
  遇到以上任一情况，改为先跑一次新的 `--tier scout` 更新地图，再起一轮全新的只读深审。

## 5. 用 `fit stats --by context` 与 `usage --by scout` 量化上下文收益

- `history.jsonl` 自动记录每次实际交付的 `contextSource`、`verifyFixesFrom`、去重后的 `imageCount` 与最终执行模型的 `modelCost`（旧记录缺字段保持 `None`/`unknown`，绝不补成 `0` 或 `"low"`；已清理/归档 run 仍保留归因）。
- 定期用 `$D fit stats --by context --days 30`（或 `--json`）和 `$D usage --since 7d --by scout` 对照只读各来源（`read-only/verify-fixes`、`read-only/reused-map`、`read-only/self-scout`、`read-only/image`、`read-only/in`、`read-only/no-context`）与写入各来源（`reused-map`、`self-scout`、`no-scout`）的输入/缓存读/输出 token、耗时 P50/P90 与已知/未知费用样本数；前置自动探路仅计一次，只读分组独立于写入首过率，便于客观评估地图复用与增量复审的真实省流效果。
