<p align="center">
  <img src="docs/assets/hero.webp" alt="rway — 本地优先的多 Agent 工程编排器" width="100%" />
</p>

<p align="center">
  <strong>隔离 Worktree 车道、独立只读审查、后台预合并、迭代加速门禁与零锁 4 标签页 TUI 驾驶舱 —— 静态 Rust 二进制开箱即用（仅支持 Linux）。</strong>
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img alt="Version" src="https://img.shields.io/badge/version-7.0.0-F59E0B?style=flat-square" />
  <img alt="Rust" src="https://img.shields.io/badge/rust-static%20musl-0F172A?style=flat-square&logo=rust" />
  <img alt="Platform" src="https://img.shields.io/badge/linux-x86__64%20%7C%20aarch64-38BDF8?style=flat-square" />
  <img alt="License" src="https://img.shields.io/badge/license-AGPL--3.0--only-34D399?style=flat-square" />
</p>

---

## 为什么需要 `rway`？

单个编程 Agent 很好用，但一旦在真实工程仓里**同时并行 4–8 个 Agent**，立刻会撞上五道墙：

- **主干互踩**：多个 Agent 同改一棵工作树，或争抢 `target/` 与 `node_modules/` 锁。
- **上下文爆炸**：把同事几千行聊天和试错过程塞回主控会话，主控很快失去全局视野。
- **盲目合入**：缺少独立审查、分层验收与风险标红，回归直接冲进主干。
- **重复冷编译与慢门禁**：每次新分支重头编译，没改到的测试步骤反复重跑。
- **代码悄然劣化**：大文件持续膨胀成巨石，长任务卡住或原地打转却没人察觉。

**`rway`**（取自 *run + way / runway / railway*）是一款**本地优先的单二进制 Rust 多 Agent 工程编排器**，服务于 Claude Code、Antigravity（`agy`）、Codex 等主控 Agent 与人类工程师。所有重活都在主干外的复用 Worktree 车道并行完成；主控只看 **L0–L3 渐进式审查卡** 按结果把关；验证通过后一条 `rway land` 快进落盘主干。

<p align="center">
  <img src="docs/assets/rway-lifecycle.svg" alt="rway 单任务跑道生命周期" width="100%" />
</p>

---

## 核心能力一览

| 能力模块 | 解决什么问题 |
| --- | --- |
| **复用 Worktree 隔离池** | 固定槽位保留 `target/` 与 `node_modules/` 构建缓存；支持 `--protect` 路径所有权隔离、`refs/delegate/<run>` 防 `git gc` 误回收，合入后自动异步清理。 |
| **探路 → 写入 → 审查流水线** | 复用只读侦察地图减少重复读盘；按改动路径跑分层 `acceptRules`（快层先过、慢层与独立只读审查员并行）；`REWORK` 结论带精确文件行号自动回流返工。 |
| **后台预合并与一站式 `rway land`** | 交付且审查通过后，后台 `_merge-worker` 离主干完成三方预合并与验收；主控确认后 `rway land` `<2s` 快进写入、带溯源 trailer 提交并完整归档提示词、补丁与日志。 |
| **L0–L3 审查卡与代码健康棘轮** | 从一行状态（L0）→ 一屏审查卡（L1）→ 仅看风险 hunk（L2）→ 完整 diff（L3）。内置零配置跨仓生产巨石/热度榜（`生产行数 × 近期改动频次`）与净生产行数增量棘轮，绝不惩罚写内联单测。 |
| **原生迭代加速（`step` 与 `gate`）** | 原生 Rust 实现跨 worktree 内容哈希步骤缓存（`rway step` / `rway steps`）与门禁预算/CPU 回退检测（`rway gate`，基于 `wait4` user+sys 时间并自动提取最慢测试）。 |
| **全机工作表、DAG 队列与所有者案头** | `work.jsonl` 七态全机工作表与前置依赖；确定性零模型调用 DAG 续派队列（`rway queue`）；工期校准与 `rway work ask`（`Qxx`）只把高杠杆拍板呈上案头。 |
| **多账号额度池与算力路由** | 多账号真实额度均衡选号、主控登录安全预约切换；本机 cgroup 感知 jobserver `lane` 限流；支持 SSH 远端构建机与 Colab GPU 路由。 |
| **零锁 `rway tui` 驾驶舱** | 内置于单一静态 `rway` 二进制（同步提供 `rway-tui` / `delegate-tui` 软链），直接进程内零锁读原子 `state/index.json` 快照并结合 Linux `inotify` 驱动 4 标签页实时看板（`1 总览 / 2 工作 / 3 额度 / 4 事件`），首次无激活号自动定位 `3 额度` 页一键选号，绝不阻塞派发与查询。 |

---

## 架构总览

<p align="center">
  <img src="docs/assets/rway-architecture.svg" alt="rway 架构总览" width="100%" />
</p>

### 设计原则

1. **事实先于判断**：程序能确定的事（diff、风险命中、剥离内联单测、输入哈希、CPU 耗时、文件归属）全部用确定性 Rust 算清，不交给 LLM 猜。
2. **读路径零锁、写路径 `<5ms`**：`status`、`work`、`events`、`card`、`rway-tui` 与 Stop Hook 全部零锁读原子快照；状态写入只持一把极短锁，锁内禁止子进程与 Git。
3. **渐进式披露与压缩即索引**：摘要极简呈现，原文位置由宿主确定性写出，随时可回到无损归档核查。
4. **提醒而不静默截断**：卡住或机械重复只向主控发告警，不背着人强杀在途工作。

---

## 快速开始

### 一键安装（仅支持 Linux x86_64 / aarch64）

```bash
curl -fsSL https://raw.githubusercontent.com/zji996/rway/main/scripts/bootstrap.sh | bash
```

或从统一 Cargo workspace 源码编译安装：

```bash
git clone https://github.com/zji996/rway.git
cd rway
cargo build --release --workspace
./scripts/install.sh
```

> **平滑兼容**：安装时自动同时提供 `rway` / `rway-tui` 与兼容软链 `delegate` / `delegate-tui`，并原生兼容已有 `.delegate.json`、`.iteration-speed.json` 及 `~/.local/state/delegate/` 历史账本。

### 4 条命令走完完整闭环

> **首次零配置初始化**：安装脚本末尾会自动执行 `rway init --auto`（导入本机已登录 `agy` 凭据或启用系统钥匙串 `host` 直通模式，并写入推荐策略预设）；尚未登录时只需运行一次 `rway init` 即可 1 步完成登录与激活，也可随时用 `rway agy account use` 选号、`rway tiers --preset agy` 应用推荐路由策略。环境变量优先支持 `RWAY_*`（向后兼容 `DELEGATE_*`）。

```bash
# 1. 在隔离 worktree 后台派发可验收任务（<50ms 返回）
rway start --tier write --name fix-parser \
  --prompt-file .local/briefs/fix-parser.md \
  --accept "cargo test -p my-parser"

# 2. 响应式等待任一交付（在主控 Agent 中后台执行）
rway wait --any

# 3. 看一屏 L1 审查卡（作者摘要、审查结论、风险与体量棘轮）
rway card <run-id>

# 4. 快进复验、提交、归档并自动清理工作树
rway land <run-id>
```

### 日常高频命令

```bash
rway init                        # 一键初始化 agy 账号与推荐路由预设（不覆盖已有配置）
rway tui                         # 打开 4 标签页零锁终端驾驶舱（1 总览 / 2 工作 / 3 额度 / 4 事件）
rway status                      # 跨仓在途任务、待合入与待拍板汇总
rway work                        # 全机工作表与前置依赖链
rway lines --by repo             # 生产代码量、体检线、巨石与改动热点
rway step --name clippy -- cargo clippy -- -D warnings
rway gate --name full --budget 6m -- ./scripts/gate.sh
```

---

## 仓库结构

```text
rway/
├── Cargo.toml                   # 单静态二进制 Cargo workspace（rway 内置 rway tui）
├── crates/
│   └── rway/                    # 核心 CLI、worktree 池、审查卡、step/gate、额度路由与内置 ratatui 4 标签页驾驶舱（src/tui/）
├── skill/                       # Agent 技能包（SKILL.md、hooks、references）
├── scripts/                     # bootstrap、install、release-binary、verify、check
├── tests/                       # 端到端 Python 与 CLI 集成测试集
└── docs/assets/                 # Logo、Hero Banner 与矢量架构图
```

---

## 宿主 Agent 与钩子集成

`rway` 自带精简技能说明（`skill/SKILL.md`）以及面向 **Claude Code**、**Antigravity（`agy`）** 与 **Codex** 的零锁钩子：

```bash
rway install-hooks --host claude   # 安装 Stop 钩子与后台等待保护
rway install-hooks --host agy      # 安装 Antigravity Stop 钩子
```

---

## 开源协议

AGPL-3.0-only（自 v7.1.0 起生效）— 详见 [LICENSE](LICENSE)。商业双许可请联系 AIA Tech Co.。
