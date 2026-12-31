# 宿主工具权限

业务 Agent 需要调用特定工具，开发环境的通用权限过宽。采用宿主明确授权的注册表，拦截注册、委派、延迟加载和实际执行。仅在提示词或控制台过滤无法约束调用。代价是新工具在审核并更新清单后才可用。

影响范围和边界见 [模块设计](../design/nova-agent-engine-boundaries.md)。关联 [实施计划](../2026-12-31-host-tool-policy/host-tool-policy-plan-1.md)。无需迁移用户配置。
