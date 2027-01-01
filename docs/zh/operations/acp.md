# 通过 ACP 启动 Echo

独立程序 `echo-agent-acp` 通过 stdin 和 stdout 使用标准 ACP v1。可以被 Echo Pilot、编辑器或其他标准客户端启动。双击桌面应用不会自动开放网络服务。

## 构建与检查

在应用仓根目录执行，要求同级 `echo-agent` 包含受管 ACP 会话接口。

```sh
export CARGO_TARGET_DIR="$PWD/target-acp"
export CARGO_BUILD_JOBS=5 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo build --no-default-features --features acp --locked --bin echo-agent-acp
python3 scripts/test-acp-stdio.py "$CARGO_TARGET_DIR/debug/echo-agent-acp"
```

使用 [配置示例](../../../examples/acp/agent.example.json) 的结构。在项目目录之外新建自己的配置文件，填入一个实际存在的工作区和独立的绝对历史目录。正式连接由客户端启动，命令如下。

```sh
"$CARGO_TARGET_DIR/debug/echo-agent-acp" --config /srv/echo/agent.json --check-config
"$CARGO_TARGET_DIR/debug/echo-agent-acp" --config /srv/echo/agent.json
```

第二条命令将等待一行一条的 ACP 消息。客户端先发送 `initialize`，按响应选择认证，然后用 `session/new` 和 `session/prompt` 开始。关闭标准输入会触发当前进程的取消和收尾。用户无需在终端手写消息。

## 配置和风险

- `profile` 为受信来源别名。每个身份设置自己的历史根与配置。应用不会自动导入桌面账号或恢复旧应用库。
- `provider`、`endpoint`、`protocol` 和 `models` 分别决定供应商、地址、请求协议和模型清单。第一个模型为默认值。图片和音频仅在明确配置且模型支持时启用。
- `api_key_env` 只保存环境变量名。需要显式认证时使用 `require_authentication: true` 和方法 `environment`。成功仅证明执行机当前提供了非空凭据，模型方的接受情况要通过真实请求判定。
- 默认只读。启用 `allow_edits` 后可用 `ask` 模式审批写入。启用 `allow_shell` 还须批准修改能力，应在独立受限容器或专用执行账号中运行。Shell 拥有进程的操作系统权限。不要向它暴露密钥所在目录。
- `allow_additional_directories` 默认关闭。启用时，只有 `workspaces` 允许范围内的规范绝对目录才能作为附加根，通过只读 `reference_directory` 工具列目录或读取文件。恢复会话时须重传本次所需列表，省略即不再启用。此约束仅适用于该工具，Shell 和外部 MCP 需要独立的系统权限控制。
- `mcp_allowlist` 默认空，只有整项匹配的可信 MCP 进程或服务声明可用。认证过的客户端不能随意提交自定义进程。每次配置后都要验证实际工具、额度与权限。
- 每条连接最多 16 个活动会话，输入帧上限 8 MiB，单会话历史上限 64 MiB。状态目录含私有模型窗口，不应挂载到 Web 静态目录。未完成的旧写入需要核对，禁止按对话内容自动重跑。
- 在设备中使用 `session/load` 展示公开历史，使用 `session/resume` 继续原语境。删除前先关闭。能力差异由实际协商决定。

见 [ADR 0084](../adr/0084-acp-stdio-host.md)。
