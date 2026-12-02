# baw-rs 架构说明

把 `@binance/agentic-wallet` 的 `baw` CLI（Node 单文件，126 个一次性命令、单会话）重写为 Rust 常驻服务：

| | 原 CLI | baw-rs |
|---|---|---|
| 交互方式 | `baw <cmd> --json`，每条命令起一次进程 | 本地 HTTP JSON 接口 `POST /rpc`（2026-10-26 由 WebSocket 改为 HTTP，状态靠轮询） |
| 会话 | `~/.baw/session.json` 里一个 clientId + sessionId | 任意多个会话，各有独立 clientId / sessionId / 登录状态 |
| 并发 | 无（一次一条命令） | 跨会话完全并行；同会话只读并行、资金类串行 |
| 登录 | 终端里显示二维码，阻塞轮询 | 后台任务轮询后端；二维码和状态写入会话快照，面板 / 客户端轮询 `session.list` |
| sessionId 轮换 | 只有登录完成时写盘，运行中轮换的新 id 会丢（baw-api.md §1.4） | 已登录会话收到新 id 立即写盘 |
| 保活 | 无 | 每 60 秒对已登录会话查一次余额（`mpc-wallet/token/list`）：刷新无操作登出时间，同时让连接池保持热连接（空闲 90 秒才断） |
| 前端 | 无 | 内置 Web 面板 |

协议细节以 `baw-api.md`（逆向文档）为准，本文只讲改造后的结构。

## 1. 整体架构

```
┌──────────────┐   ┌──────────────┐
│  Web 面板     │   │ Agent / 脚本  │   任意 HTTP 客户端
└──────┬───────┘   └──────┬───────┘
       │ POST http://127.0.0.1:8787/rpc（Bearer token + Origin 校验）
┌──────▼───────────────────▼──────────────────────────────┐
│ server.rs   axum：GET / 面板，POST /rpc 一个请求一个方法     │
│             认证、Origin 校验、请求体解析后交给 rpc.rs     │
├─────────────────────────────────────────────────────────┤
│ rpc.rs      方法表 + 分发（session.* 管理 / 会话级业务）   │
├──────────────────────────┬──────────────────────────────┤
│ manager.rs  会话表        │ ops.rs  业务操作（校验→组包）  │
│  创建/删除/恢复/保活/写盘  │ validate.rs  CLI 同款参数规则  │
├──────────────────────────┴──────────────────────────────┤
│ session.rs  单会话：状态机、扫码登录、op_lock、写盘通知     │
├─────────────────────────────────────────────────────────┤
│ transport.rs  共享 HTTP 连接池；请求头 / 响应包装 / 错误码   │
│ store.rs      AES-256-GCM 加密的会话存储 + 访问令牌         │
└──────────────────────────┬──────────────────────────────┘
                           │ HTTPS keep-alive
                    https://www.binance.com/bapi/...
```

## 2. 模块划分

| 模块 | 职责 |
|---|---|
| `transport.rs` | 所有会话共用一个 `reqwest::Client`（连接池，省 TLS 握手）。本身无状态，凭据按请求传入。组装 CLI 同款请求头（`agentClientType: AGENT_CLI`、设备指纹等），解析 `{code, data}`，把 `Set-Cookie: agentSessionId` 交还调用方（业务失败的响应也交还）。 |
| `store.rs` | `~/.baw-rs/sessions.enc`（AES-256-GCM，`master.key` 0600）保存 `[{id, label, clientId, sessionId?, createdAt}]`；原子写。`token` 文件保存本地访问令牌。 |
| `session.rs` | 一个会话一个 `Arc<Session>`：凭据、`State` 状态机、地址缓存、`last_op`、`inflight` 计数、`op_lock`、`exec_slots`、写盘通知通道。负责扫码登录、`login/query` 校验、保活、登出、sessionId 轮换与失效处理。 |
| `manager.rs` | `RwLock<HashMap<id, Arc<Session>>>`；启动时从存储恢复并逐个后台校验；保活循环；写盘任务（合并 50ms 内的写请求）。 |
| `ops.rs` | 会话级业务：钱包查询、DEX 报价/下单、限价单、contract-call、交易状态/历史。每个方法一个参数结构体（`deny_unknown_fields`，拼错的字段直接报错而不是被忽略）。 |
| `validate.rs` | 照搬 CLI 的校验与换算：金额格式、地址、滑点百分数 ÷100、MEV 仅 ETH/BSC/SOL、gasLimit 区间等。 |
| `rpc.rs` | 协议类型、方法表（名字 / 是否资金类 / 是否需登录）、分发。 |
| `server.rs` | axum 路由（`GET /`、`POST /rpc`）、Bearer 认证、Origin 校验、HTTP 状态码（401 / 403 / 400）。 |
| `web/index.html` | 面板，`include_str!` 编进二进制，无外部依赖。 |
| `client/`（crate `baw-client`） | 外部程序用的 Rust HTTP 客户端（reqwest）：Bearer 认证、连接池复用、全部方法的类型化封装、`wait_active` / `wait_confirmed` 轮询辅助。`examples/self_transfer.rs` 基于它。 |

## 3. 会话模型与并发

### 3.1 状态机

```
            session.login                 扫码 + confirm=CONNECTED
SignedOut ───────────────► AwaitingScan ──────────────────────► Connecting
   ▲                            │ 二维码过期 / 用户拒绝               │ login/query: walletCreateStatus=CREATED
   │                            ▼                                    ▼
   │  session.logout          Error ◄──────── 超时 / UNCONNECTED ── Active ◄── 启动恢复 + login/query 成功
   └──────────────────────────────────────────────────────────────── │
                                                     后端 100001005 ▼
                                                                  Expired（清除 sessionId，需重新登录）
```

`State` 序列化为 `{"kind": "active", "sessionExpireTime": ..., "inactiveSignOutTime": ...}` 之类，`awaitingScan` 带 `qrCodeUrl`、`qrSvg`（服务端生成）、`pairingCode`、`expireAt`。

### 3.2 sessionId 生命周期

- 每个会话创建时生成独立 `clientId`（后端按 clientId 区分 agent 实例；clientId 变了旧 sessionId 就作废）。
- 登录中下发的 sessionId 只放内存，`committed = false`，不写盘（对应 CLI 的 `setPendingSessionId` / `commitPendingSession`）。
- 登录完成 `committed = true` 并写盘；此后任何响应里轮换出的新 id 立即触发写盘。
- 已登录会话收到 `100001005` 时先用 `login/query` 复核（并发复核串行化，2 秒内复用"仍有效"结论）：仍有效则重发原请求一次（被拒的请求后端未执行）；确认无效才清 id、状态置 `Expired`、写盘；复核本身网络失败则不判失效、原样返回错误。登录过程中（未 committed）收到 100001005 直接判失效。
- 状态为 `Expired` 后所有请求本地直接返回 `SESSION_EXPIRED`，不再发出不带 sessionId 的请求（含 `wallet.chains`）。

### 3.3 并发规则

- 不同会话：完全并行，共享连接池。
- 同一会话：查询类并行；`swap.execute`、`limit.place`、`limit.cancel`、`contract.execute`、`session.logout` 经 `op_lock`（tokio Mutex）排队。原因：同一钱包的交易由后端统一签名、分配 nonce，并发提交容易撞上 `tx-lock` 或"前面还有待处理交易"（351730/351731）。
- `contract.call` 例外，不经 `op_lock`，默认按调用顺序上链（`ops::ordered_call`）。请求到达时取号，串成一条接力链；preview 各自并行。拿到前一笔的接力（前一笔已被后端接受）后，在前一笔被接受的那次请求发出 200ms 后开始发 execute：每 30ms 发一次，最多 2 个在途，351716 继续重试。一次请求在途超过 200ms 视为已被接受，不再发新的；如果它最后返回 351716，说明判断错了，恢复重试。本笔已被接受、且前一笔已返回时晋升为队首，把接力交给下一笔；本笔失败则把前一笔的接力原样转交。已被接受后其他请求返回的 351806 表示 requestId 已被消耗，结果以被接受的那次为准。整条链跑在独立任务里，调用方断开也会走完并交出接力。依据见 §7 的间隔、被拒延迟和重复 execute 实测。集成测试用真实时序的 mock（锁 260ms、响应 420ms）断言：后发的 preview 先完成时，仍按到达顺序执行；同一时刻最多 1 笔持锁，且前一笔返回前下一笔已被接受。
- 因为不经 `op_lock`，同一会话里 `contract.call` 和 `swap.execute` / `limit.*` / `contract.execute` 同时提交时可能互相撞上 351716。`contract.call` 会重试，另一方会直接失败。
- HTTP 429：transport 读 `Retry-After`（秒，缺省 1 秒），在此之前**全局**暂停所有请求（Binance 按 IP 计数），然后重发被拒请求，最多 3 次；`Retry-After` 超过 30 秒则不重发、直接返回 `SERVICE_UNAVAILABLE`。日志 `http 429, backing off`。
- `inflight` 包含排队中的操作，面板据此显示转圈和数字。调用方中途断开时操作被取消，计数也会减回去。
- 集成测试断言了这两条：同会话并发 3 单，mock 观察到的每个 clientId 最大并发 = 1；跨会话最大并发 ≥ 2。

## 4. 本地 HTTP 接口

> 面向对接方的完整说明（参数规则、返回字段、HTTP 状态码、错误码、并发与限流建议、curl / Node / Python / Rust 示例）见 [HTTP_API.md](HTTP_API.md)。本节只保留架构层面的概要。

### 4.1 认证与安全

- 只监听回环地址（非回环地址直接拒绝启动）。
- 每个请求带 `Authorization: Bearer <token>`，常量时间比较；缺失或错误返回 401。令牌在启动时打印（面板 URL 的 `#token=`，不进服务器日志和 Referer），也在 `~/.baw-rs/token`。
- 带 Origin 头的请求必须同源（`http://127.0.0.1:<port>` / `localhost` / `[::1]`），否则 403；不返回 CORS 头，跨站网页无法带 `Authorization` 调用。不带 Origin 的非浏览器客户端放行。

### 4.2 请求与响应

```jsonc
// POST /rpc 请求体
{"method": "swap.quote", "session": "s_980c21397891",
 "params": {"chainId": "56", "fromToken": "0xeeee…", "toToken": "0x55d3…", "amount": "0.1", "slippage": "1"}}
// 成功（HTTP 200）
{"id": null, "ok": true, "result": {...后端 data 原样...}}
// 业务失败（HTTP 200）
{"id": null, "ok": false, "error": {"code": "SIMULATION_FAILED", "message": "backend 351805: ...", "backendCode": "351805"}}
```

- 请求体不是合法 JSON 返回 400（`INVALID_PARAMS`）；可选 `id` 原样回传。
- 每个 HTTP 请求在 axum 的独立任务里处理，请求之间并发；同会话资金类的排队在服务端完成，请求会挂到轮到为止。
- 没有服务端推送。会话快照里的 `state`（含二维码）、`inflight`、`lastOp` 通过 `session.list` 轮询获取。服务端内部也没有事件总线：会话变化只通过 mpsc 通道通知管理器写盘。

### 4.3 方法

管理类（不需要 `session` 的除外，都要带 `session`）：

| 方法 | params | 说明 |
|---|---|---|
| `system.info` | — | 版本、方法列表、资金类方法列表 |
| `session.list` | — | `SessionInfo[]` |
| `session.create` | `{label?}` | 新建会话（未登录） |
| `session.rename` | `{label}` | |
| `session.remove` | `{logout?: true}` | 默认先向后端登出再删 |
| `session.login` | — | 启动扫码登录，进度轮询 `session.list` |
| `session.cancelLogin` | — | |
| `session.logout` | — | |

会话级（★ = 资金类，同会话串行；除 `wallet.status`、`wallet.chains` 外都要求已登录）：

| 方法 | params | 后端接口 |
|---|---|---|
| `wallet.status` | — | `AW/login/query` |
| `wallet.address` | — | `AW/mpc-wallet/list` |
| `wallet.balance` | `{chainId?}` | `AW/mpc-wallet/token/list` |
| `wallet.settings` | — | `AW/settings/query` + `AW/trading-limit/query`（并发） |
| `wallet.chains` | — | `WD/mgmt/agent/networks/active` |
| `wallet.gasPrice` | `{chainId}` | `AW/blockchain/gasPrice` |
| `wallet.txLock` | `{chainId}` | `AW/order/tx-lock-status` |
| `swap.quote` | `{chainId, fromToken, toToken, amount, slippage?}` | `DEX/quote` |
| `swap.execute` ★ | 同上 + `{mev?, gasLevel?}` | `DEX/place-order` |
| `swap.orders` | `{orderId?}` 或 `{chainId?, statusList?, fromTokenAddress?, toTokenAddress?, startTime?, endTime?, page?, pageSize?}` | `DEX/batch-query-market-orders` |
| `limit.place` ★ | 同 swap + `{side, triggerPrice}` | `DEX/place-limit-order` |
| `limit.list` | `{strategyId?}` 或过滤条件 | `DEX/batch-query-limit-orders` |
| `limit.cancel` ★ | `{strategyId}` | `DEX/cancel-limit-order` |
| `contract.preview` | `{chainId, to?, value?, inputData?, unsignedTx?, gasLimit?, from?}` | `AW/contract-call/preview` |
| `contract.execute` ★ | `{requestId}` | `AW/contract-call/execute` |
| `contract.call` ★ | 同 `contract.preview`，或 `{requestId}` | preview（并行）成功后立即 execute，默认按调用顺序上链（§3.3）；传 `requestId` 时跳过 preview，`preview` 返回 null；返回 `{preview, execute, timing: {previewMs, waitMs, executeMs, executeTries}}`；可选参数 `retry: true`（默认 false）：execute 不排队，同会话最多 3 个 execute 请求同时在途，351716 时等 20ms 复用 requestId 重试直到 preview 过期 |
| `tx.status` | `{txHash, chainId}` | `WD2/agent/tx-status` |
| `tx.history` | `{kind?: pending\|confirmed, size?, nextToken?, chainIds?, startTime?, endTime?}` | `WD2/agent/tx-history-*` |

**两种调用方式**：面板走"`swap.quote` → 确认 → `swap.execute`"、"`contract.preview` → 确认 → `contract.execute`"；外部程序以速度优先，直接调 `swap.execute`（后端本身不要求先报价）和 `contract.call`（一次请求内完成预览 + 执行，不等确认）。模拟失败等错误仍原样返回；后端要求 App 确认（`APP_CONFIRMATION_REQUIRED`）时无法跳过。

**`session: "all"`**：会话级方法和 `session.login` / `session.cancelLogin` / `session.logout` 可把 `session` 填 `"all"`，对当时全部会话并发执行（资金类仍各自走本会话的 op_lock），返回 `[{session, ok, result?, error?}]`，外层 `ok` 恒为 true，单个会话失败（如未登录返回 `NOT_LOGGED_IN`）不影响其他会话。`session.rename` / `session.remove` 不支持，返回 `INVALID_PARAMS`。

参数约定：`chainId` 接受数字或字符串；金额是人类可读字符串；`slippage` 传 `auto` 或百分数（`"1"` 表示 1%，服务端换算成后端要的 `"0.01"`）；`contract.preview` 不传 `from` 时用该会话在该链上的地址。

### 4.4 错误码

`error.code` 是稳定名字，`backendCode` 是后端原始 code；contract preview 被后端拒绝时另带 `request`（发给后端的完整 preview 请求体，`Error::WithRequest`）：

| code | 含义 |
|---|---|
| `INVALID_PARAMS` / `UNKNOWN_METHOD` / `SESSION_NOT_FOUND` | 请求本身有误 |
| `NOT_LOGGED_IN` / `SESSION_EXPIRED` | 会话不可用 |
| `LOGIN_FAILED` | 二维码过期、App 中拒绝、等待超时 |
| `APP_CONFIRMATION_REQUIRED` | 000014 / 000015 |
| `SIMULATION_FAILED` / `PREVIEW_EXPIRED` / `DEV_MODE_RISK_BLOCKED` | 351805 / 351806 / 351803 |
| `SPEEDUP_CANCEL_FAILED` | 351727–351733 |
| `SERVICE_ERROR` | 其他后端 code（包括下单接口 `data.code` 的业务失败） |
| `UNAUTHORIZED` / `REQUEST_TIMEOUT` / `SERVICE_UNAVAILABLE` / `NETWORK_ERROR` | HTTP 层 |

## 5. 前端面板

`GET /` 返回单页（原生 JS，无 CDN）。

- 左栏：会话列表，显示名称、状态徽章、BSC 地址、进行中操作数、最近一次操作和耗时；顶部统计会话数 / 已登录数 / 执行中数。选中（或悬停）的列表项展开会话操作：扫码登录 / 取消登录 / 刷新 / 退出 / 重命名 / 删除。
- 右栏：选中会话的状态头（状态、到期时间、钱包地址，EVM 各链地址相同合并为一行，可复制；扫码时显示二维码和配对码），以及标签页：
  - 资产：打开即自动加载（兑换成功后自动标记为需刷新）；
    - 汇总：总资产估值、24h 变化（由各代币 24h 涨跌幅反推）、持有数 / 总数；按链分布条，点击可筛选；
    - 列表：代币图标（`bin.bnbstatic.com` + 接口返回的相对路径，加载失败显示首字母）、风险 / 已下架标记；
    - 数字：极小价格用 `0.0₅3274` 写法；
    - 筛选排序：搜索（名称 / 合约地址）、链筛选、按价值 / 余额 / 价格 / 24h / 名称排序；
    - 隐藏规则：可隐藏零余额、小于 $1、高风险代币，默认隐藏零余额和高风险（真实账户 67 个代币里大多是零余额观察币和空投垃圾币），筛选偏好存浏览器 localStorage；
    - 行操作：复制合约地址、"兑换"一键跳到兑换页并预填链和 fromToken；
    - 窄屏隐藏价格和 24h 列；
  - 兑换：先报价 → 确认框（数量、预计到手、手续费、Gas）→ 执行；
    - 快捷选择：卖出 / 买入代币下方列出该链常用代币（原生币和主流稳定币，见 `COMMON_TOKENS`）和该链持仓（按价值排序，排除高风险）；输入框下方显示识别出的代币和余额；可交换方向；换链时卖出代币重置为原生币；
    - 数量：25% / 50% / 75% / 全部，按代币精度做十进制字符串运算，不经过浮点；
    - 一键卖出：数量填满余额，未选买入代币时卖成该链默认稳定币（卖的就是该稳定币时改为原生币），然后报价，仍需在确认框点"确认执行"；卖原生币会额外提示 Gas；资产列表每行也有"卖出"按钮，直接走同一流程；
  - 限价单：下单 / 查询 / 撤销（都有确认）；
  - 转账：原生币（`to` = 收款地址，`value` = 数量）和 ERC-20（`transfer(address,uint256)`）都走 `contract.preview` → 确认 → `contract.execute`，不用 `AW/transfer`（它要求收款地址已在 App 地址簿）。只支持 EVM 链；改动表单会撤掉已有的预览，避免确认的内容和表单不一致；
  - 合约调用：预览（模拟）→ 确认框列出资产变化、风险提示数、是否需 App 确认 → 执行；
    - 快捷函数（`QUICK_FNS`）：授权代币 `approve(spender, amount)`、撤销授权 `approve(spender, 0)`。在浏览器里拼 ERC-20 calldata，填入下方表单，再走同样的预览 / 确认流程。代币可从该链常用稳定币和持仓中快速选择；spender 可从 `SPENDERS` 中选（BSC：PancakeSwap V2 Router、OpenFour 内盘）。数量留空表示无限额度（2²⁵⁶−1）；精度优先用持仓里的 decimals，非持仓代币需要手填。数量换算用十进制字符串，不经浮点；
  - 订单 / 交易：交易状态、市价单、在途和历史交易；
  - 日志：轮询到的 `lastOp` 变化记录（打开面板以来）。
- 通过 `fetch` 调用 `POST /rpc`；轮询 `session.list`：等待扫码 / 有操作在途时 700ms，空闲 3s，每次操作后 150ms 内补一次；快照不变时不重绘（避免点击时 DOM 被替换）；请求失败显示"连接失败，重试中…"并每 2 秒重试；401 回到 token 输入页；正在输入时只刷新状态头，不覆盖表单。

## 6. 运行

```bash
cargo run --release                         # 连真实后端，打印面板地址
cargo run --example mock_binance            # 模拟后端 127.0.0.1:18080
cargo run -- --base-url http://127.0.0.1:18080 --data-dir /tmp/baw-demo
cargo test                                  # 单测 + 端到端测试
```

参数：`--bind`（默认 127.0.0.1:8787）、`--base-url`、`--data-dir`（默认 `~/.baw-rs`）、`--poll-ms`（2000）、`--login-timeout-secs`（300）、`--keepalive-secs`（60）。

## 7. 未实现 / 已知限制

- 首期只覆盖第 4.3 节的方法。RWA/Ondo 换算、转账 / 加速 / 取消、sign-message、x402、approvals、预测市场、DeFi、custom-signal、tracker / leaderboard、Binance 推送流（§16）都还没有接；按 `ops.rs` 的模式加一个参数结构体 + 一行方法表即可。
- 不读取原 CLI 的 `~/.baw/session.json`，需要在面板里重新扫码。
- 设备指纹（MAC、hostname 等）所有会话相同，与原 CLI 在同一台机器上的行为一致；后端是否限制同一设备的会话数未验证。
- 端到端测试跑的是 mock 后端。真实后端已联调过只读路径（2026-10-25，见下），资金类方法（swap.execute / limit.* / contract.execute）尚未在真实后端执行过。

### 真实后端联调记录（2026-10-25，只读）

- 扫码登录成功；登录完成 1 秒内写盘；重启服务后不扫码直接恢复为 active。
- 全部成功：`wallet.status`（126ms）、`wallet.address`（7 条链：CT_501/1/137/42161/4663/56/8453）、`wallet.balance`（66 个代币）、`wallet.settings`、`wallet.chains`、`wallet.gasPrice`、`wallet.txLock`（UNLOCKED）、`swap.quote`（0.001 BNB → USDT，613ms）、`swap.orders`、`tx.history`。
- 与逆向文档不同或文档未记载的响应细节：
  - `swap.quote` 传 `slippage: "auto"` 时，响应里的 `slippage` 是数字（如 `0.005`）；另有 `evmTransaction`、`quoteMode`、`gasAccount` 等字段；`gasDetails` 含 `gasLimit`、`mevEnable`。
  - `wallet.gasPrice` 结构为 `{ baseFeePerGas, low, medium, high }`，每档含 `gasPrice / maxFeePerGas / maxPriorityFeePerGas / tipAmount / waitTimeEstimate`。
  - `login/query` 刚登录时 `sessionExpireTime` 与 `inactiveSignOutTime` 相同（均为 now + 48h）。
  - **内盘专属代币不能走 DEX 卖出。** KAIROS / 777 是通过 contract-call 在内盘合约 `0xebe7b6C1…e27f3`（EIP-1967 代理，实现 `0x02d714cb…7f26`）买入的专属代币。DEX 路由能报价，但 `swap.execute` 一律返回 `000007 The transaction could not be built`（共 11 次，→ USDT / → BNB、小写 / 校验和地址都一样）。改用内盘 `sell` 卖出：先 approve，`sell` 预览在未授权时返回 `351805 … spending limit is either not approved or expired`。2026-10-25 21:55 用面板的"内盘卖出"完成 777 授权 + 卖出，收到约 0.00087 BNB（预览估算 0.00086）。面板的"内盘卖出"已于 2026-10-26 按需求移除，改为后续在 Agent 交易台中按代币类型自动选路由。
  - `swap.quote` 另返回 `gasAccount`（由哪个代币付 Gas），确认框会显示。

### 资金类首次真实执行（2026-10-26，用户手动运行）

- `examples/self_transfer.rs`：同一会话并发 3 笔 0 BNB 自转账（`contract.call`，`to` = 自己，`value` 0，`inputData` `0x`）。3 笔全部 BROADCASTED，`tx.status` 均为 confirmed，结束后 `txLock` 为 UNLOCKED。
- 经 op_lock 排队依次执行，每笔（preview + execute）约 1.3 秒；没有出现 351730 / 351731 或 tx-lock 错误。
- 后端接受 0 值自转账。
- 对照（临时关闭同会话串行，测试用开关已删除）：同样 3 笔同时提交，1 笔成功（confirmed），2 笔返回 `351716 A transaction to the same address on this network is already in progress`，约 1 秒内失败，未上链。结论：后端不替同一钱包排队，op_lock 是必要的。注意报错措辞是"to the same address"，发往不同地址的并发交易是否同样被拒尚未验证。
- 无延迟重试（关闭串行 + 收到 351716 立即重发整个 contract.call）：3 笔全部 confirmed，分别第 1 / 2 / 3 次成功，总耗时 3.5 秒（串行 4.2 秒）；链上确认间隔约 0.9 / 1.35 秒。每次被拒的尝试约 1.1 秒（含 preview），被拒的请求不上链。提速有限，且请求量随并发笔数平方增长。
- preview 并行 + execute 串行（当前 `contract.call` 实现）：3 笔全部 confirmed，均第 1 次成功，总耗时 2.65 秒（整体串行 4.2 秒，快约 37%）；完成时间 1.20 / 1.89 / 2.65 秒，链上确认间隔 0.45 / 0.9 秒。后端允许同一钱包并发 preview；排队期间 preview 未过期。
- USDT `approve(PancakeRouter, 0)`（后端识别为 Revoke，无风险、无需 App 确认）并发 3 笔 `contract.call`：全部 confirmed，总耗时 2.49 秒。分段：preview 529–537ms（3 笔并行）、execute 612–712ms（串行），等锁 0 / 609 / 1317ms。总耗时 ≈ 1 次 preview + N 次 execute。
- 网络基线：已登录 POST（`wallet.txLock`）往返约 280ms，公开 GET（`wallet.chains`）约 160ms。即 preview 中约 250ms、execute 中约 350ms 是后端处理，其余为网络往返。
- 6 笔 USDT approve 对比（2026-10-26）：
  - 串行 execute：6/6 confirmed，总耗时 6.3 秒（其中一笔 execute 偶发 2.7 秒，后面全部被拖住；正常约 4.4 秒）。
  - `retry: true`（execute 并发，351716 复用 requestId 立即重试）：6/6 confirmed，总耗时 2.98 秒，execute 尝试共 25 次（1/2/3/5/6/8），无限流。被 351716 拒绝后 requestId 仍有效。完成间隔约 0.42 秒，低于单次 execute 的 0.65 秒：重试请求已在路上，前一笔一结束下一笔就被接受。
- 限流测试 10 笔（`retry: true`）：10/10 confirmed，总耗时 4.39 秒，execute 共 70 次（约 15.9 次/秒），无限流。完成间隔稳定在约 0.44 秒、链上确认间隔 0.45 秒：后端对单钱包的提交吞吐约 2.2 笔/秒，笔数增加只增加重试次数，不再缩短间隔。
- 限流测试 20 笔：20/20 confirmed，总耗时 7.71 秒，execute 共 246 次（约 31.9 次/秒），无限流；平均间隔 0.385 秒（约 2.6 笔/秒）。单笔最多重试 26 次（7.3 秒），仍在 preview 有效期内。
- 限流测试 50 笔：开始约 2 秒后会话失效，6 笔 BROADCASTED（会话已失效，链上状态未查），44 笔 `SESSION_EXPIRED`，需重新扫码。服务端在收到第一个 `100001005` 时就清掉 sessionId，其余在途请求随之全部失败；原因未定：后端因请求过密主动踢掉会话，或高并发下 sessionId 轮换与在途请求竞争。已加日志（`sessionId rotated`、`backend 100001005` 带 `stale` / `inflight`）待下次复现定位。
- 限流测试 30 笔（重新扫码后，带诊断日志）：30/30 confirmed，总耗时 10.5 秒，execute 共 513 次（约 49 次/秒），平均间隔 0.35 秒，单笔最多 36 次重试（10 秒）。全程无 `sessionId rotated`（只在登录 confirm 时轮换过一次），无 100001005。说明后端在正常请求中基本不轮换 sessionId，50 笔时的失效更可能是后端因请求过密（约 75 次/秒以上）主动踢掉会话，而非轮换竞争；仍需带日志复现确认。
- 限流测试 40 笔：40/40 confirmed，总耗时 13.2 秒，execute 共 806 次（约 61 次/秒），平均间隔 0.33 秒，单笔最多 47 次重试（12.8 秒），仍在 preview 有效期内。无轮换、无 100001005。会话被踢的阈值在 61～75 次/秒之间（或与 50 笔的瞬时并发数有关），尚未带日志复现。
- 50 笔复现（带日志）：开始约 2 秒后，第一个 `100001005` 来自 `contract-call/execute`，请求携带的正是当前 sessionId（`sent_present=true stale=false`），当时在途 47 个请求，全程无轮换。→ 轮换竞争排除，是后端在高并发下判会话无效。之后 43 个 100001005 都是 `sent_present=false`：服务端清掉 sessionId 后，重试循环仍在发不带 cookie 的请求。会话在后端是否真的已失效无法确认（本地已清 id，无法再验证）。
- 50 笔复测（加入 100001005 复核后）：50/50 confirmed，总耗时 17.1 秒，execute 共 1079 次（约 63 次/秒），平均间隔 0.34 秒，单笔最多 50 次重试（16.4 秒）。期间 9 次 `100001005`，2 次 `login/query` 复核均为"仍有效"，重发后成功，会话全程 active。**结论：高并发下后端会对有效会话误报 100001005，并非真正踢会话；之前两次 50 笔失效是服务端把误报当真清掉了 sessionId。**
- 1000 笔一次性全发（`retry: true`，无并发上限）：165 成功（BROADCASTED，链上状态未逐笔核对），835 失败——718 笔 `100001005`、117 笔 HTTP 429；总耗时 55 秒，吞吐仍约 3 笔/秒。服务端日志：共收到 2798 次 100001005（2661 次 execute、126 次 preview），11 次 `login/query` 复核全部"仍有效"，会话全程 active，事后只读接口正常（未被封）。preview 耗时从 0.5 秒升到 4～12 秒。结论：后端在过载时用 100001005 和 429 作为拒绝信号，会话并未失效；718 笔是复核后重发仍收到 100001005 而放弃，117 笔是 429 未重试。超过单钱包吞吐（约 3 笔/秒）的并发只会放大拒绝，应限制同时在途笔数（脚本 `--concurrency`，建议 ≤ 40）。
- 限流估计（据 30/40/50/1000 笔数据）：①有效吞吐平台约 60 次响应/秒——30 笔 49/s、40 笔 61/s、50 笔 63/s，1000 笔时服务端每秒记录的 100001005 稳定在 50～60 条（加上成功约 3 笔/秒），超过后不是更快而是排队（preview 0.5 秒 → 5～12 秒）并以 100001005 拒绝；②429 只出现在 1000 笔持续过载约 54 秒之后，117 次全部集中在 54.1～55.3 秒，像滑动窗口配额（约 1 分钟内数千次请求）耗尽，具体额度未测出——服务端未记录全部请求数（351716 拒绝、成功请求不打日志）。是按 IP 还是按会话/账号计未知。
- 公开文档对照（2026-10-26 查）：Agentic Wallet 文档（welcome / security-settings / skills reference）只有**每日金额额度**（在 App 设置），没有任何请求频率限制说明。本服务调用的 `www.binance.com/bapi/...` 是网页网关接口，不在公开 API 文档范围内。可参照的是 Binance 公开 API 的通用规则：`/api/*` 每 IP 共享 6000 权重/分钟；`/sapi/*` 每个 IP 限流接口独立 12000/分钟、UID 限流接口 180000/分钟；超限返回 429 并带 `Retry-After`（秒）；收到 429 后不退避继续请求会被自动封 IP（418），时长 2 分钟～3 天、对屡犯者递增（`/sapi/*` 只回 429 不升级 418）。实测"持续过载约 54 秒后集中出现 429"与"按分钟窗口计数"的模式吻合，但 bapi 的具体额度、是否同样升级到 418 未知。
- 50 笔复测（execute 同会话 ≤3 并发 + 351716 重试间隔 20ms + 429 退避）：50/50 confirmed，总耗时 20.9 秒，execute 共 144 次（约 6.9 次/秒，之前无限制时 1079 次 / 63 次/秒），平均间隔 0.42 秒。0 次 429、0 次 100001005、无复核，会话 active。代价：比无限制时（17.1 秒）慢约 20%，请求量降到约 1/7。

### 部署到远程服务器（2026-10-26）

- AWS `aws`（35.73.254.175，Ubuntu 24.04 x86_64，2 核）：到 `www.binance.com` 往返约 40ms（本地约 160～280ms）。
- 在服务器上安装 build-essential + rustup stable，`rsync` 源码到 `~/baw` 后 `cargo build --release`；服务 `nohup ./target/release/baw-rs > ~/baw/baw.log &`，数据目录 `~/.baw-rs`（独立于本地，需在服务器上重新扫码）。
- 服务只监听回环；本地通过 `ssh -N -L 8787:127.0.0.1:8787 aws` 访问面板。本地端口必须同为 8787（面板 Origin 校验要求与服务端口一致）。
- AWS 上 50 笔（release，execute ≤3 并发 + 20ms 重试间隔）：50/50 confirmed，总耗时 17.5 秒（本地同配置 20.9 秒），平均间隔 0.35 秒（≈2.9 笔/秒），execute 共 313 次（≈17.9 次/秒，往返变短所以重试更密），0 次 429 / 100001005。preview 最快 318ms、execute 最快 444ms（本地约 400 / 500ms）：网络往返从 ~280ms 降到 ~40ms 后，剩下的主要是后端处理时间（preview ≈ 280ms、execute ≈ 400ms）。单钱包吞吐仍约 3 笔/秒，是后端上限。
- AWS 两笔 execute 间隔实测（2026-10-29，`examples/exec_gap.rs`，绕过 op_lock 直连后端；0 BNB 自转账，inputData = 序号；gap 0～550ms 每 50ms × 2 轮，共 48 笔请求）：execute A 发出后 **≤ 250ms** 发 B，12/12 被 351716 拒绝；**≥ 300ms** 发 B，12/12 被接受，其中 300 / 350 / 400ms 的 6 次 B 在 A 的响应返回前就被接受了（A 耗时 398～682ms）。边界在 250～300ms，早于 A 返回，也远早于上链。36 笔成功的 nonce（803～838）全部随序号递增，B 被接受时 nonce 总是比 A 大 1；gap 0 时有一轮 B 先到达后端，B 成功、A 被拒。即后端按到达顺序分配 nonce。
- 被拒延迟（同上，gap 100ms × 5 轮）：B 5/5 被 351716 拒绝，从发出到收到拒绝 126～146ms（均 135ms）；上一轮 gap 0 时被拒的 A 为 166ms。成功的 execute 为 414～457ms。5 笔 A 的 nonce 841～845 递增。
- 同一 requestId 重复 execute（`exec_gap --dup`，6 轮）：第一次发出后隔 0 / 30 / 100 / 300ms 再发同一 requestId → 351716；隔 350 / 400ms（第一次尚未返回）→ 351806；第一次返回后重放 → 351806。每轮链上 nonce 只 +1（846 → 852），**不会执行两次**。requestId 在第一次返回前（300～350ms 之间）就已被消耗，此后的 351806 表示"已被执行"，不是 preview 真的过期了。
- 顺序执行流水线上线后实测（2026-10-29，AWS，经服务 `contract.call` 默认模式，0 BNB 自转账，inputData = 序号，10 笔每 5ms 发一笔）：
  - 第 1 轮（Python 每笔开一个线程发请求）：10/10 BROADCASTED，但链上顺序是 65、66、67、70、68、69、74、71、72、73。这个顺序和各笔的 `waitMs` 先后（也就是接力链的顺序）完全一致，说明服务端按取号顺序执行了。乱序出在请求到达服务端的先后：线程调度把后发的请求提前了。当时还没有取号日志，无法直接证明。
  - 第 2 轮（先建好 10 个连接，由主线程依次写出请求）：服务端日志 `contract.call queued` 的取号顺序是 75→84，与发送顺序一致；10/10 BROADCASTED，nonce 862～871 随序号严格递增，跨 8 个区块。总耗时 3.67 秒，首笔 746ms；之后每笔完成间隔约 300～370ms（均约 325ms）。每笔 execute 3～6 次（含被拒），没有出现"判为已接受后又被拒"的情况。
- AWS 单笔端到端（5 次，USDT approve，默认模式）：preview 274–403ms（均 311）、execute 416–545ms（均 467）→ 广播完成 724–863ms（均 779）；区块时间戳距开始 985–1262ms（均 1123，即广播后约 0.35 秒进块）；`tx.status` 轮询到 confirmed 1600–2003ms（均 1834，比区块时间晚约 0.7 秒，是后端交易索引的延迟）。

### 404 协议 mint 调研（2026-10-26，只读）

来源：`Notfound-404-office/agent-skills` 的 `404-agent-wallet` 技能（未安装，只读源码）。BSC 部署见其 `config/bsc-mainnet-404.json`。

- Mint 合约 `0x4D606921999525B9C3e8C24D31e8C1DDec1e9724`，函数 `privateMint(bytes proof, TxPublic pub, ExtData ext, uint256[] inners, bytes[] ciphertexts)`，selector `0x95ebc326`（按 `privateMint(bytes,(uint256,uint256[2],uint256[2],uint64,uint32,uint64,uint64),(address,address,address,bytes32,bytes[2]),uint256[],bytes[])` 计算）。条件：`msg.sender` 持有会员 NFT `0x60B9…022F`（SPACE ID Agent ID）、每地址最多 10 次、每笔 1 份、`ext.caller == ext.recipient == mint 合约`、`ext.data == mintData(inners, ciphertexts)`、`pub.publicOut × NATIVE_UNIT == pool.price()`。
- 链上现状：`pool.price() = 0`（免费，与配置 `free: true` 一致），`lot = 1e11` 原始单位（1000 枚 404），`mintGate` 指向该 Mint 合约；本账号 BAW 地址 `0xe7C3…0abF` 持有会员 NFT（balance 1），`mintedBy = 0`。
- 难点：调用数据里的 `proof` / `pub`（root、nullifiers、commitments）/ 密文必须由 404 私密钱包（本地加密种子）配合 Noir + barretenberg 证明器在本地生成（技能里是 `protocol404 prepare mint`），BAW 只负责提交（`contract-call preview/execute`，value 0）。baw-rs 能完成提交这一步，但不能凭空生成证明。
