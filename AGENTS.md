# AGENTS.md

`rway`（前身 `delegate`）是一个独立开源的按结果委派多 Agent 编排器与终端控制面板仓库（根级 Cargo Workspace：`crates/rway` + `crates/rway-tui` + 技能定义 `skill/`）。

## 维护原则

1. **单一职责与向后兼容**：保持 `rway` / `rway-tui` 主命名清晰，同时确保既有 `delegate` / `delegate-tui` 软链、`.delegate.json` / `.iteration-speed.json`、`~/.local/state/delegate/` 账本与 `Delegate-Run:` trailer 零断裂兼容。
2. **能力优先**：优先提供可执行能力（Rust 子命令/脚本/钩子）和清晰的触发条件；规则只保留脚本无法保证、需要模型判断的点，并写明原因。
3. **可路由的描述**：`skill/SKILL.md` 的 `description` 写清“做什么”和“什么时候用”，同时包含中文与英文关键词；引用技能内文件使用 `<本技能目录>/...` 或相对链接，不写依赖仓库根目录的路径。
4. **改动验证**：任何代码、结构或脚本变动后，必须运行 `./scripts/verify.sh`（安装本仓库 pre-push hook 后推送会自动跑）；它依次执行 `scripts/check.sh`、`python3 scripts/run-tests.py`、`python3 scripts/eval-novice.py --scripted`、`cargo test --workspace` 与 `cargo clippy --workspace -- -D warnings`（存在本仓 `skill/bin/rway` 时经原生 `rway step` 缓存复用，`ITERATION_SPEED_FORCE=1` 全部重跑；Python 用例自行编译根 workspace，不必先重建 `bin/`）。改动 `rway-tui` 布局或配色时，用 `scripts/tui-screenshot.sh --size 80x24,120x38,160x45 --tab all` 自拍多宽度真图核对。发版用 `scripts/release-binary.sh bump rway <X.Y.Z|patch|minor|major>` 统一分配版本号并落定 `CHANGELOG.md`，再依次 `build`、`verify`、`publish`（主仓 Forgejo，二进制以 GitHub Release 为主源、Forgejo 可选）。
5. **同步更新与版本号延迟分配**：新增或修改能力时同步维护 `evals/rway.md` 触发示例与 `skill/references/`；常规开发与委派阶段不改版本号（不改 `skill/SKILL.md` `metadata.version`、`crates/*/Cargo.toml`、根 `Cargo.lock` 与 `skill/bin.sha256`），只把改动条目追加到 `CHANGELOG.md` 顶部的 `## Unreleased` 段（`- `rway`：...`）；版本号由主控发版时统一分配。
6. **经验沉淀**：能改成行为的经验优先改代码或默认值；需要 Agent 知道的在 `skill/SKILL.md` 写一句规则，长流程放 `skill/references/*.md` 按需读取，实战记录每条不超过 6 行，已由代码解决的压成一行。CHANGELOG 每条一两句，不复述实战记录。
7. **外部工具输出解析测试**：解析外部工具输出的代码，测试必须用录下来的真实输出当样例（放 `tests/fixtures/<工具>-<版本>/`），不许自己编格式。
