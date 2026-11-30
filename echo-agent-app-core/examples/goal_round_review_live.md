# 当前目标上下文真实模型样本

`goal_round_review_live.rs` 使用应用正常配置加载、模型解析和客户端构造路径，精确选择
`ls-ds` 下启用的 DeepSeek v4.1 Flash。它不打印、复制或散列配置正文和认证值，不启动 GUI。
所有任务与样本数据写入指定的新目录，已有目录拒绝覆盖。

```bash
cargo build --locked -p echo-agent-app-core --example goal_round_review_live
cargo run --locked -p echo-agent-app-core --example goal_round_review_live -- \
  /absolute/path/to/config.yaml /absolute/path/to/new-sample-output
```

执行会调用真实模型。成功路径共四次请求：部分工作样本两轮、材料整理样本一轮、缺输入样本
一轮。用户事实由隔离样本宿主提供；这不执行真实业务操作，也不证明 GUI、IM 或自动续接
launcher 已通过。

回执记录真实请求正文、模型回答、脱敏失败、Run/Turn状态与当前 Goal 原文/revision/hash。
只有流结束、收到 Settled、有最终回答且没有错误才记该 Provider 请求成功。
\`direct_result_persisted\` 单独说明这个样本是否走过生产 TaskRuntime direct-result 结算；它不会
被流结束或回答字段代替。行为判断初始为待人工对照，不能用关键词计分或固定模板代替人对实际输出的判断。

示例自动发现为 Cargo example，已纳入上述编译入口；模型选择不匹配、协议或网络错误时停止，
不自动切换模型、协议或权限。预算与取消的确定性证据沿原 app-core 测试保留。
