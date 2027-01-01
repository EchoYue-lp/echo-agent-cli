# Echo 文档（中文主源）

**Echo /ˈɛk.oʊ/**，读作 **EK-oh**，两个音节。**听见你的声音，让想法飞跃。**

品牌延续 Echo（回声、共鸣）的初衷，图标与用法见 [品牌说明](../../design/branding/README.md)。

本目录是 Echo 长期文档的中文主维护来源。按教程、操作、参考、架构、项目状态与ADR组织；新增和修改页面不要求创建英语副本。既有英语页只按其明确登记的翻译审阅范围维护，不自动代表中文后继已同步。

所有正式中文页面必须登记在[`doc-parity-manifest.json`](../doc-parity-manifest.json)中。工程计划另行登记，不与正式产品状态页面混用。发布或官网来源检查前，从EKO仓库根执行：

```sh
node scripts/check-docs-parity.mjs
node --test scripts/check-docs-parity.test.mjs
```

框架公共能力请阅读同级 `echo-agent` 仓库的正式文档；跨语言 SDK、协议合同和 Host 适配器请阅读独立的
[echo-agent-sdk](https://github.com/EchoYue-lp/echo-agent-sdk) 仓库。本目录只记录 Echo 应用策略和组合方式。

## 标准 ACP 执行进程

[ACP 操作手册](operations/acp.md)说明如何构建独立进程、限定工作区和连接标准客户端。见 [ADR 0084](adr/0084-acp-stdio-host.md)。

## 当前入口退役同步

独立TUI／REPL／CLI/JSONL产品退出，GUI主入口与IM／cron、GUI内置终端、Agent shell及共享
Task/Subagent／HITL／附件／记忆／恢复继续保留。包名、identifier、数据路径和固定恢复refs不改。
本轮代码与中文文稿由各唯一writer合流；文稿同步不代表删后构建/锁/SDK正式Git/native/发布通过。

## 当前 SQLite 与执行合同

- [薄宿主与执行内核](adr/0083-thin-host-execution-kernel.md)说明当前服务入口、执行收尾、回放与恢复规则。新根使用 [SQLite 格式 12](architecture/sqlite-tables.md)。
- [专项架构治理边界](adr/0082-architecture-boundaries.md)保留格式 11 的历史决定。
- [个人桌面轻量执行与应用备份](adr/0072-personal-desktop-lightweight-execution.md)：当前原 Goal 的执行与恢复边界。
- [主 Agent 与应用 DAG 退役](adr/0071-main-agent-without-app-dag.md)：普通 Todo、子会话与独立 Framework 图能力的边界。
- [移除内置 Web Search](adr/0074-remove-builtin-web-search.md)：已知 URL 抓取、MCP 搜索与 Provider 原生搜索边界。
- [定时任务 Agent 工具与 IM 通知](adr/0075-scheduled-task-agent-and-im-delivery.md)：标准 Cron/时区/工作区归属、稳定任务通知与失败通知边界。
- [当前架构](architecture/overview.md)与 [SQLite 持久化](architecture/persistence.md)。
- [SQLite 表结构与用途](architecture/sqlite-tables.md)。
- [功能总览](features.md)与 [运行历史](guides/task-run-history.md)：实现、当前源码验证与人工资格分列。

历史 ADR 和原失败保留各自切点；新决定取代的保证不再作为当前产品要求，文档登记不代表功能或性能完成。

## 当前新增文档导航

- [原生消息与进度](adr/0057-native-messages-and-progress-policy.md)
- [IM原生输出投影](adr/0058-im-native-output-projection.md)
- [Subagent原生观察](adr/0060-subagent-native-observations.md)
- [工具分类与必需策略](adr/0061-tool-categories-and-required-tools.md)
- [文件存储性能观测](architecture/performance-baseline.md)
- [扩展面板回执归属](guides/extension-panel-scope-settlement.md)
- [HITL回放身份](guides/hitl-replay-identity.md)
- [插件面板回执归属](guides/plugin-panel-scope-settlement.md)
- [有限任务历史](guides/task-run-history.md)
- [定时任务与 Agent 工具](guides/scheduled-agent-tasks.md)
