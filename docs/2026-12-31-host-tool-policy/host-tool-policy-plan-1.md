# Plan 1 宿主工具授权

前置依赖为现有 Nova 版本。目标是在Nova 注册表和子 Agent 运行时固定工具边界。范围限于 crates/nova-agent-config/src、crates/nova-agent/src/tool、crates/nova-agent-loader/src/bootstrap.rs 和对应文档。禁止改变网关协议、用户配置、端口、SSH 或引入新依赖。

1. 添加 host_policy 回归测试并观察失败。
2. 在 ToolConfig 加入只由宿主设置的 host_policy。为 ToolRegistry 实现带策略的构造器、统一注册与执行检查。为文件工具添加限定目录检查。修改 bootstrap 两个入口及子 Agent 运行时。
3. 核实 HostToolPolicy 的允许名称、外部工具和 Markdown 目录。只有宿主代码可以授权。按下表验收。

| 输入 | 结果 |
|---|---|
| Zero 主会话、普通 Agent 和委派任务 | 只允许清单中的业务能力，禁用终端、任意文件写入、项目切换和通用 URL 抓取 |
| 知识库 Markdown | 普通会话可读，专用整理任务可读写 |
| 非授权工具、外部工具冒名、越界路径和链接 | 注册或执行前拒绝 |
| 宿主没有配置策略 | 沿用原行为 |

测试文件在 crates/nova-agent-config/src。host_policy 测试验证上表及别名。执行 cargo clippy --workspace -- -D warnings、cargo fmt --check --all、cargo test --workspace。全部通过且同步设计文档及变更记录后完成。
