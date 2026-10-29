# baw-rs 改造计划

目标：依据 `baw-api.md`（@binance/agentic-wallet 1.12.0 逆向）用 Rust 重写 baw 客户端：
命令行 → 本地 WebSocket（JSON-RPC 风格，2026-10-26 改为 HTTP `POST /rpc`）；单会话 → 多会话并发；新增 Web 操作面板。

## 假设
- "会话" = 一个独立的 Agent Wallet 登录（独立 clientId + sessionId + 扫码登录），可对应不同 Binance 账户。
- 首期覆盖：认证、钱包查询、DEX 兑换（市价/限价）、contract-call、交易状态/历史；RWA/Ondo、预测市场、DeFi、信号、tracker 暂不实现。
- 不兼容读取原 CLI 的 `~/.baw/session.json`，使用自有加密存储 `~/.baw-rs/`。

## 步骤
1. [x] Cargo 工程、配置、错误类型
2. [x] Transport（请求头/包装/错误映射/Set-Cookie 轮换）
3. [x] Session（状态机、扫码登录、保活、操作锁）+ Manager + 加密存储
4. [x] RPC 协议与分发、axum WS 服务（token 认证 + Origin 校验）
5. [x] 前端面板
6. [x] Mock 后端 + 集成测试（多会话并发）
7. [x] 架构说明文档 docs/ARCHITECTURE.md

## 状态（2026-10-26）
移除会话内部事件总线（Event 枚举、broadcast 通道、只为推送存在的 changed() 调用）与未使用的 `Running.manager`；会话只保留 mpsc 写盘通知。
本地接口由 WebSocket 改为 HTTP：`POST /rpc` + Bearer token，去掉 /ws 与推送；面板改 fetch + 轮询；baw-client 改用 reqwest；tests/ws.rs → tests/api.rs；文档 WEBSOCKET_API.md → HTTP_API.md。
新增 workspace 成员 client/（baw-client crate）：Rust WS 客户端模块 + quickstart 示例 + tests/client.rs；self_transfer 改用它。
新增 docs/WEBSOCKET_API.md（独立对接文档），Node / Python 示例已在 mock 上跑通。
429 退避（全局按 Retry-After 暂停后重发，≤3 次）；retry 模式 execute 同会话 ≤3 并发、351716 重试前等 20ms。真实后端 50 笔：50/50，20.9s，execute 144 次（≈6.9/s），无 429 / 100001005。
50 笔 retry 并发时后端返回 100001005（日志确认非轮换竞争）。已修：失效后不再发无 cookie 请求；100001005 先 login/query 复核再判失效。真实后端复测 50 笔：50/50 成功，9 次 100001005 均为误报（复核有效），会话保持 active。1000 笔无上限并发：165 成功，718 × 100001005（过载误报）+ 117 × 429，会话未失效；建议用 --concurrency 限流。
实验：`contract.call` 加 `retry: true`（execute 并发 + 351716 复用 requestId 无延迟重试）；真实后端 6 笔：retry 2.98s vs 串行 6.3s（正常约 4.4s），execute 共 25 次请求、未限流。决定：保持可选，默认仍为串行 execute。
`contract.call` 改为 preview 锁外并行、execute 串行；mock 测试已覆盖，真实后端已验证：3 笔 2.65s（整体串行 4.2s），全部成功。
保活改为每 60 秒查余额（token/list），兼顾 sessionId 保活与连接保温。待真实后端确认 token/list 是否刷新 inactiveSignOutTime。
外部程序快速路径：新增 `contract.call`（预览+执行一步完成）；兑换直接用 `swap.execute`。面板流程不变。
`session: "all"`：会话级方法 + login/cancelLogin/logout 可对全部会话并发执行，逐会话返回结果；rename/remove 不支持。测试已覆盖。
Agent 交易台：用户决定暂不做；已移除内盘卖出和为其预留的 abi.rs / chain.rs。

## 状态（2026-10-25）
全部完成：`cargo test` 通过（5 单测 + 1 端到端），clippy 无警告；面板已用 mock 后端在浏览器中走通 新建 → 扫码登录 → 余额 → 报价 → 兑换。
真实后端只读联调通过（ARCHITECTURE.md §7）。未做：资金类方法真实执行；第 4.3 节以外的 CLI 命令（见 ARCHITECTURE.md §7）。
