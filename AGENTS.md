# Echo 桌面应用协作指南

## 工作方式

用户给出最终目标，智能体自行确定方案、步骤和验收场景，完成实现、验证与必要修复。评估类请求先给结论。小问题按项目惯例处理，优先可回退的方案。只有结果存在实质歧义或操作超出已有授权时才询问，说明影响和建议，继续可独立推进的部分。已确认的决定不重复问。

在 Echo 工作区中同时遵循根目录的协作约定。独立检出时在本仓内工作。每个文件同时只由一方写入，保护既有修改、数据和密钥。在途验证仅冻结实际依赖的输入，等命令自然退出再改这些文件。覆盖他人工作、破坏性操作、外部发送、扩大权限或新增风险接受需有相应授权。历史任务的临时分工、授权和限制只适用于原任务。

## 产品边界

- 产品名为 Echo。默认用户数据根为 `~/.echo`，项目状态在 `<root>/.echo`，绝对路径 `EKO_DATA_DIR` 可覆盖用户根。测试使用隔离目录。未经授权不读取、覆盖、迁移或删除历史用户数据，不操作正在运行的应用或真实账号。
- GUI 是产品入口，IM 和定时任务复用同一应用运行时。终端、文件选择器等用户主动操作与智能体自动执行分别处理。保留原有角色、权限、人工审批、会话隔离和取消收尾。保留 GUI 内置终端、Agent shell 和独立 SDK Host，见 [ADR 0050](docs/zh/adr/0050-gui-product-convergence.md)。
- 共享机制复用 `../echo-agent`，产品策略放在本仓。主智能体管理普通 Todo 和独立子会话，不引入应用 DAG 或第二套调度器。由原执行路径保存 Run、模型调用、工具与结果。界面和 Trace 只展示，区分调用结果、任务完成和投递。
- SQLite 使用短事务、必要约束和入口去重。应用格式 12 的产品表使用 `echo_product_` 前缀，执行内核维护 `echo_exec_` 表，共享基础表保留 `echo_agent_` 前缀。保留原数据库、作用域、代际、会话和窗口归属，保证大整数、原始与批准内容、签名和二进制保真。失去执行者的活跃记录标中断，以新 Run 接续，禁止盲重发未知结果的写入。备份覆盖一致快照、托管文件和清单，拒绝损坏的备份，恢复不执行历史操作。
- 新说明使用中文，代码和协议标识沿用项目惯例。统一用 `Subagent`。文本按字符安全截断，二进制和协议限制按字节处理。Rust 用 `Result`、`Option` 和安全算术，避免可能越界的索引、`unwrap`、`expect`、`panic!`、`unreachable!`、`todo!`。保留工具定义 16,000 字节和约 4,000 token 的既有预算。按实际影响同步产品文档、示例和官网。架构决策放在 [ADR](docs/zh/adr)。

## 验证与交付

- 开发时按改动选择定向验证，文档改动核对内容和引用。修复后复跑失败项。合并前在包含最新 `main` 的任务分支完成适用的完整检查。不得降低断言、跳过失败、篡改生成物或调整审计标准来取得通过。
- 使用任务独立的 `CARGO_TARGET_DIR`。同机最多五批定向 Rust 构建，每批最多五个 jobs，关闭 dev/test 调试信息。完整矩阵与性能测量串行。记录磁盘使用，可用空间低于 5 GiB 暂停新构建。批次结束后在 target 外保留日志、真实退出码和必要制品，确认无读取者再用 `cargo clean --target-dir "$CARGO_TARGET_DIR"` 清理本批目录。
- 只提交请求范围内的文件或代码段。在非 `main` 的任务分支上使用 `git -c commit.gpgsign=false commit`。用户只要求提交时留在本地。要求合入 `main` 时，验证通过后推送、开 PR、squash 合并，核对远端提交和对应 CI。发布、部署和绕过保护规则另需授权。
- 如实区分本地验证、真实环境、远端 CI 与发布状态。回报结果、重要取舍和未验证项。

## 合并检查入口

应用通过相对路径依赖框架，CI 跟踪框架 `main`。所需上游接口先合入。按 [Rust CI](.github/workflows/rust-ci.yml) 隔离测试数据、临时目录和 `TS_RS_EXPORT_DIR`。

- Rust 执行格式检查（含 `echo-agent-app-core/src/infra/factory.rs`）、工作区全目标全特性 Clippy（`-D warnings`）、库和二进制全特性严格 Clippy（`-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable`），以及 `cargo test --workspace --all-features --locked` 和 `cargo check -p echo-agent-app-core --no-default-features --locked`。
- 涉及桌面应用时，运行 `cargo check --locked --no-default-features --features gui --bin echo-agent-tauri` 和 `cargo test --locked --no-default-features --features gui`。
- 涉及前端时，按 CI 用 [采集脚本](scripts/capture-current-wire.py) 生成并加载当前 Rust 回放数据，在 `web-frontend` 下运行 `npx prettier --check "src/**/*.{ts,tsx}"`、`npm test` 和 `npm run build`。
- 应用每次合并都要在线核对实际锁和原始来源投影。源码摘要用于追溯。仅源码变化，且核实依赖身份、已批准告警和实际风险暴露均未改变时，自动沿用原授权。依赖版本、来源、校验和或告警变化、风险暴露扩大时重新评估并请用户确认。新增漏洞、撤回版本、扫描失败、结果不完整或无法确认暴露范围时不得放行。保留原始报告，区分扫描器退出码与策略核对结果。
- 使用[风险清单](.cargo/accepted-dependency-risks.json)、[决策记录](docs/supreme/specs/cancellation-observation-consumer/dependency-risk-decision.md)、[检查脚本](scripts/check_cli_dependency_risks.py)及[控制测试](scripts/test_cli_dependency_risks.py)。旧版协作要求和历史授权可用 `git show 2138f1f76415096f0befc73bba5a8c93573c3697:AGENTS.md` 查阅。
