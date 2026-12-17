# ADR 0074：移除 Echo 内置 web_search

- 状态：已接受（2026-12-15）。
- 范围：`echo-agent-app-core` 的工具装配、暴露策略与提示词，`web-frontend` 活动展示，以及 Echo 中文文档。

## 背景

Echo 通过框架标准工具包启用了 `web` feature，因此主 Agent、默认与插件 Subagent、共享池
获取的 cron/IM 实例都会注册 `web_fetch`、`web_extract` 与内置 `web_search`。本轮产品决定
不再在 Echo 内提供内置联网搜索，但保留已知 URL 抓取和用户自行配置的 MCP 搜索能力。模型
Provider 自带的原生搜索尚未经过 Provider 能力验证，本阶段不接入。

## 候选方案

1. **仅在首轮可见列表隐藏**：`web_search` 仍会注册并留在工具目录，模型仍可通过 `tool_search`
   发现和调用，不能满足“Echo 没有内置搜索”的目标。
2. **删除框架搜索实现与 API**：会误伤独立 Framework 消费者及其公开能力；MCP 搜索工具也不应
   受到产品层裁剪影响。
3. **在 Echo 所有真实装配路径移除内置名称（采用）**：构建后使用既有 `remove_tool` 精确移除
   框架标准包注册的 `web_search`。MCP 工具以 `mcp__<server>__<tool>` 身份暴露，插件/扩展工具
   使用自身暴露名，精确名称裁剪不会移除它们；框架自身的搜索 API 与实现保持不变。

## 决策

- `infra/factory.rs` 统一提供 `remove_application_retired_tools`，在移除应用内存图默认工具的
  同时移除 `web_search`。主 Agent 与共享池工厂、默认 `writer`/`readonly` Subagent、插件
  Subagent、以及延迟注册 `register_run_tools_on_agent` 路径都调用同一裁剪；cron 与 IM 复用
  共享 AgentPool，因此共享同一装配结果。
- 移除 `tool_exposure.rs` 中 `web_search` 的初始可见分组；`web_fetch` 保留在首轮面与注册表中，
  `web_extract` 继续通过 `tool_search` 按需发现。
- 移除 `tool_control.rs` 中 `web_search` 的产品分类；该名称不再有必需性或分类映射。
  `tool_execution.rs` 不再为字面名 `web_search` 抽取 `query` 参数；`web_fetch` 的 `url` 映射
  保留。
- 移除前端 `activityPresentation.ts` 的“搜索网页”动作映射。MCP 与未知扩展工具继续回退显示
  真实暴露名；`web_fetch` 保持“获取网页”。
- 系统提示增加统一 `Web Access` 能力边界（主 Agent 与 Subagent 共享），并在核心行为合同中
  更新来源核验说明：Echo 没有内置联网搜索，不得虚构搜索结果、来源或页面内容；已知 URL 使用
  `web_fetch`/`web_extract`，搜索仅使用当前实际注册的用户 MCP 搜索工具。没有搜索能力时明确
  说明在线核验不可用。

## 取舍

不保留隐藏的内置搜索入口，因此不配置 MCP 搜索工具时，模型无法主动发现未知 URL；需要由用户
提供 URL 或配置 MCP 搜索。换取的确定性是工具目录、首轮 schema、系统提示和活动展示都不再
宣称 Echo 自带联网搜索，也不依赖第三方搜索服务的默认可用性或凭据。

不实现 Provider 原生搜索。搜索召回、引用格式、计费、工具调用协议与降级行为都需要各
Provider 单独验证，留待后续 Provider 专项设计与验证；本决定不改变框架的搜索实现或 MCP 工具
合同。

## 影响与验收

应用侧改动仅涉及 Echo 工具装配、提示词、工具控制/执行展示与前端活动映射；`echo-agent` 框架
代码与文档不改。验证覆盖真实工厂的主 Agent、默认与插件 Subagent、延迟注册路径，以及
`web_search` 不在注册工具和首轮可见集合、`web_fetch` 保留、提示词无虚构搜索声明；同时运行
相关前端单测与格式检查。本决定不包含真实 MCP 搜索服务器、真实模型 Provider、GUI 或原生打包
验收，这些边界按各自窗口另行取得证据。
