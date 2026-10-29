# baw-rs HTTP 接口对接文档

baw-rs 是一个本地常驻服务，通过 HTTP JSON 接口对外提供 Binance Agentic Wallet 的全部操作，支持多会话（多钱包）并发。本文写给外部程序（交易脚本、Agent、自建前端）的对接方。

- 协议版本：baw-rs 0.1.0，后端仿真客户端版本 `agentClientVersion` 1.12.0（`system.info` 可查）
- 只有一个接口：`POST /rpc`，一个请求调用一个方法；请求体、响应体都是 JSON，字段名 camelCase
- 时间戳一律为**毫秒** Unix 时间
- 没有服务端推送：会话状态、登录进度靠轮询 `session.list`

---

## 1. 连接与认证

### 1.1 地址

```
POST http://127.0.0.1:8787/rpc
```

- 服务只监听回环地址（`--bind` 可改端口，拒绝非回环地址）。`GET /` 是内置操作面板。
- 远程服务器上的实例不对外暴露，用 SSH 隧道访问：

  ```bash
  ssh -N -L 8787:127.0.0.1:8787 <host>
  ```

  浏览器面板要求本地端口与服务端口**相同**（见 1.3 Origin 规则）；非浏览器客户端不受此限制。

### 1.2 认证

每个请求都带：

```
Authorization: Bearer <access token>
```

- token 位置：服务端数据目录下的 `token` 文件，默认 `~/.baw-rs/token`（服务启动时也会打印面板地址 `http://127.0.0.1:8787/#token=...`）。
- 缺失或错误：HTTP **401**，响应体 `{"ok": false, "error": {"code": "UNAUTHORIZED", ...}}`。
- token 不要放进 URL 查询参数。

### 1.3 Origin 规则

| 请求 | 规则 |
|---|---|
| 不带 Origin 头（脚本 / Agent / curl） | 放行 |
| Origin 为 `http://127.0.0.1:<port>` / `http://localhost:<port>` / `http://[::1]:<port>` | 放行（面板） |
| 其他 Origin | HTTP **403** |

服务端不返回任何 CORS 头，跨站网页无法携带 `Authorization` 调用本接口。

---

## 2. 请求与响应

### 2.1 请求体

```json
{"method": "swap.quote", "session": "s_2f0af3c90c87", "params": {...}, "id": 7}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `method` | 是 | 方法名，见第 4 节 |
| `session` | 会话级方法必填 | 会话 id（`s_` 开头），或 `"all"`（见 2.4） |
| `params` | 否 | 对象；缺省视为 `{}` |
| `id` | 否 | 任意 JSON 值，原样回传，方便日志关联 |

**参数严格校验**：多余或拼错的字段直接返回 `INVALID_PARAMS`，不会被静默忽略。

### 2.2 响应

```json
{"id": 7, "ok": true,  "result": {...}}
{"id": 7, "ok": false, "error": {"code": "SIMULATION_FAILED", "message": "backend 351805: ...", "backendCode": "351805"}}
```

| HTTP 状态 | 情况 |
|---|---|
| 200 | 请求已处理：成功（`ok: true`）**或业务错误**（`ok: false`，看 `error.code`） |
| 400 | 请求体不是合法 JSON / 缺 `method` 等，`error.code = INVALID_PARAMS` |
| 401 | 缺 / 错 token，`error.code = UNAUTHORIZED` |
| 403 | 跨站 Origin，`error.code = UNAUTHORIZED` |

- `result`：大多数方法是后端 `data` 字段**原样透传**，结构以实际返回为准（第 4 节给出了实测的主要字段）。
- `error.code`：稳定的错误名（第 6 节）；`backendCode`：后端原始 code（仅后端错误时有）。
- `error.request`：`contract.preview` / `contract.call` 的 preview 被后端拒绝（如模拟回滚 351805、风控 351803）时，附带服务端发给后端的完整 preview 请求体（`binanceChainId`、`from`、`to`、`value`、`inputData`、`gasLimit` 等，没传的可选字段不出现）。其他错误没有此字段。
- 没传 `id` 时响应里 `id` 为 `null`。

### 2.3 并发与超时

- 请求之间完全独立，可以并发发送（HTTP keep-alive 连接池即可）。
- 不同会话完全并行；同一会话内：查询类并行，资金类按第 5 节的规则排队或限流——排队发生在服务端，请求会一直挂着直到轮到它。
- 服务端不设请求超时。`contract.call` 的 `retry` 模式最长可持续到 preview 过期（约 300 秒），客户端超时请设得足够长或不设。

### 2.4 `session: "all"`

会话级方法以及 `session.login` / `session.cancelLogin` / `session.logout` 可把 `session` 填 `"all"`，对**当时所有会话并发执行**：

```json
{"method": "wallet.balance", "session": "all", "params": {"chainId": 56}}
→ {"id": null, "ok": true, "result": [
    {"session": "s_aaa", "ok": true,  "result": {"tokenList": [...]}, "error": null},
    {"session": "s_bbb", "ok": false, "result": null, "error": {"code": "NOT_LOGGED_IN", ...}}
  ]}
```

- 外层 `ok` 恒为 `true`；每个会话的成败看数组元素。未登录的会话不跳过，返回 `NOT_LOGGED_IN`。
- `session.rename` / `session.remove` 不支持 `"all"`（返回 `INVALID_PARAMS`）。
- ⚠ 资金类方法用 `"all"` 时**每个会话都会按同一参数真实下单**。

---

## 3. 会话状态（轮询 `session.list`）

没有服务端推送。需要状态时调 `session.list`（不需要 `session`），返回 `SessionInfo[]`。建议：等待扫码 / 有操作在途时每 0.5–1 秒一次，空闲时每几秒一次（内置面板的做法：busy 700ms、空闲 3s）。

### 3.1 SessionInfo

```json
{
  "id": "s_2f0af3c90c87",
  "label": "真实账号联调",
  "state": {"kind": "active", "sessionExpireTime": 1793116800000, "inactiveSignOutTime": 1793116800000},
  "createdAt": 1792900000000,
  "inflight": 0,
  "addresses": [{"binanceChainId": "56", "address": "0xe7C3...0abF"}, {"binanceChainId": "CT_501", "address": "..."}],
  "lastOp": {"method": "wallet.balance", "ok": true, "at": 1792946000000, "elapsedMs": 412}
}
```

- `inflight`：该会话正在执行或排队中的操作数。
- `lastOp`：最近一次会话级操作（方法、成败、完成时间、耗时、错误）。

### 3.2 state.kind

| kind | 附加字段 | 含义 |
|---|---|---|
| `signedOut` | — | 未登录 |
| `awaitingScan` | `qrCodeUrl`、`qrSvg`（服务端生成的 SVG）、`pairingCode`（6 位）、`expireAt` | 等待 Binance App 扫码 |
| `connecting` | — | 已扫码等待确认 / 钱包创建；或启动时正在校验已保存的会话 |
| `active` | `sessionExpireTime`、`inactiveSignOutTime` | 可用 |
| `expired` | — | sessionId 已失效，需重新登录 |
| `error` | `message` | 登录失败（二维码过期、App 拒绝、超时等） |

```
signedOut ──login──▶ awaitingScan ──扫码确认──▶ connecting ──钱包就绪──▶ active
                          │ 过期/拒绝/超时                                  │ 后端确认失效
                          ▼                                                 ▼
                        error                                            expired
```

---

## 4. 方法

### 4.1 管理类

| 方法 | 需要 session | params | result |
|---|---|---|---|
| `system.info` | 否 | — | `{version, agentClientVersion, methods[], mutating[]}` |
| `session.list` | 否 | — | `SessionInfo[]` |
| `session.create` | 否 | `{label?}` | `SessionInfo`（`signedOut`） |
| `session.rename` | 是 | `{label}`（非空） | `SessionInfo` |
| `session.remove` | 是 | `{logout?: bool}`，默认 `true`：先向后端登出再删 | `null` |
| `session.login` | 是 | — | `SessionInfo`；随后轮询 `session.list`，二维码在 `state` 里（`awaitingScan`） |
| `session.cancelLogin` | 是 | — | `SessionInfo` |
| `session.logout` | 是 | — | `SessionInfo` |

### 4.2 钱包查询

除 `wallet.status`、`wallet.chains` 外都要求会话 `active`。

| 方法 | params | result（实测主要字段） |
|---|---|---|
| `wallet.status` | — | `login/query` 原样：`connectionStatus`、`walletCreateStatus`、`sessionExpireTime`、`inactiveSignOutTime` 等 |
| `wallet.address` | — | `[{binanceChainId, address}]`（BSC/ETH/Base/Arbitrum/Polygon 等 EVM 链地址相同，另有 `CT_501` Solana） |
| `wallet.balance` | `{chainId?}` | `{tokenList: [...]}`，传 `chainId` 时只返回该链 |
| `wallet.settings` | — | `{settings, tradingLimit}`（两个接口并发查询后合并） |
| `wallet.chains` | — | 支持的网络列表 |
| `wallet.gasPrice` | `{chainId}` | `{baseFeePerGas, low, medium, high}`，每档含 `gasPrice / maxFeePerGas / maxPriorityFeePerGas / tipAmount / waitTimeEstimate` |
| `wallet.txLock` | `{chainId}` | `{status: "UNLOCKED" \| ...}` |

### 4.3 DEX 兑换 / 限价单

| 方法 | 资金类 | params | 说明 |
|---|---|---|---|
| `swap.quote` | | `{chainId, fromToken, toToken, amount, slippage?}` | 报价；不下单 |
| `swap.execute` | ★ | 同上 + `{mev?, gasLevel?}` | 直接市价下单，**不需要先报价** |
| `swap.orders` | | `{orderId?}` 或 `{chainId?, statusList?, fromTokenAddress?, toTokenAddress?, startTime?, endTime?, page?, pageSize?}` | 市价单查询，按时间倒序 |
| `limit.place` | ★ | 同 `swap.execute` + `{side: "BUY"\|"SELL", triggerPrice}` | 限价单 |
| `limit.list` | | `{strategyId?}` 或同 `swap.orders` 的过滤条件 | |
| `limit.cancel` | ★ | `{strategyId}`（数字） | |

参数规则：

| 参数 | 规则 |
|---|---|
| `chainId` | 数字或字符串均可：`56`（BSC）、`1`、`8453`、`42161`、`137`、`CT_501`（Solana）… |
| `fromToken` / `toToken` | EVM：`0x` + 40 位十六进制；原生币用 `0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee`；Solana 链可用 base58 地址。两者不能相同 |
| `amount` | `fromToken` 的**人类可读**十进制字符串，如 `"0.1"`；> 0 且 ≤ 1e18 |
| `slippage` | `"auto"`（默认）或百分数 `"0"`–`"100"`（可带 `%`）；`"1"` 表示 1%，服务端换算为后端的 `"0.01"` |
| `mev` | 仅链 `1` / `56` / `CT_501` 生效，默认 `true`；其他链强制 `false` |
| `gasLevel` | `LOW` / `MEDIUM` / `HIGH`，默认 `MEDIUM` |
| `triggerPrice` | USD 字符串，可带 `$`，> 0 且 ≤ 1e15 |
| `page` / `pageSize` | 1–10000 / 1–100，默认 1 / 20 |

`swap.quote` 实测返回（BSC）：`toAmount` 等报价字段，另有 `slippage`（传 `auto` 时为数字）、`gasDetails{gasLimit, mevEnable, ...}`、`gasAccount`（由哪个代币付 Gas）、`evmTransaction`、`quoteMode`、`uniQuoteId`、`redeemTax`、`tradeType`。

下单类接口外层成功但 `data.code != "000000"` 视为业务失败，返回 `SERVICE_ERROR` + 对应 `backendCode`。

### 4.4 合约调用

| 方法 | 资金类 | params | 说明 |
|---|---|---|---|
| `contract.preview` | | `{chainId, to?, value?, inputData?, unsignedTx?, gasLimit?, from?}` | 只模拟，返回 `requestId` |
| `contract.execute` | ★ | `{requestId}` | 执行某次 preview；同一 `requestId` 只能执行一次 |
| `contract.call` | ★ | 同 `contract.preview` + `{retry?: bool}`；或 `{requestId, retry?}` | **preview 成功后立即 execute**，中间不等确认；传 `requestId`（之前 `contract.preview` 得到的）时跳过 preview，直接按同样的流程执行 |

参数规则：

| 参数 | 规则 |
|---|---|
| `to` | EVM 链必填，合约或收款地址 |
| `from` | 缺省取该会话在该链上的钱包地址 |
| `value` | 原生币数量，**wei** 单位：十进制或 `0x` 十六进制字符串，如 `"0"` |
| `inputData` | `0x` 开头的 calldata；原生转账用 `"0x"` |
| `gasLimit` | 数字，21000–15000000 |
| `unsignedTx` | Solana 链必填（序列化的未签名交易），此时忽略 `to/value/inputData` |

`contract.preview` 实测返回：`requestId`、`expiresAt`（约 **300 秒**有效）、`parsedTx{transactionType, ...}`（如 `Revoke` / `ContractInteraction`）、`requireConfirmation`、`risks{riskBehaviors, riskDetails, addresses}`、`simulationResult{balanceChanges, allowanceChanges, simulationCode, ...}`、`tokenInfos`。`balanceChanges[].change` 是 wei 单位的 JSON 数字（大数可能是浮点）。

`contract.call` 返回：

```json
{
  "preview": { ...同 contract.preview... },
  "execute": {"orderId": "26102500001993848662", "status": "BROADCASTED", "txHash": "0x...", "message": null},
  "timing":  {"previewMs": 533, "waitMs": 609, "executeMs": 712, "executeTries": 1}
}
```

传 `requestId` 时：
- 不能再带 `chainId` / `to` / `inputData` 等预览参数，否则返回 `INVALID_PARAMS`；
- 返回的 `preview` 为 `null`，`previewMs` 约为 0；
- 顺序按这次 `contract.call` 到达服务端的时刻计算，与当初 preview 的时刻无关；
- 服务端不知道这个 requestId 的过期时间，351716 最多重试 10 秒；requestId 已用过或已过期时返回 `PREVIEW_EXPIRED`。

`timing`：preview 耗时 / 排队等锁耗时 / execute 耗时（含重试）/ execute 尝试次数。两种执行模式见 5.2。

### 4.5 交易查询

| 方法 | params | 说明 |
|---|---|---|
| `tx.status` | `{txHash, chainId}` | 返回 `status`（如 `confirmed`）、`txTime`、`failReason` 等 |
| `tx.history` | `{kind?: "pending"\|"confirmed", size?, nextToken?, chainIds?: string[], startTime?, endTime?}` | 默认 `confirmed`、最近 90 天、`size` 20；分页用返回的 `nextToken` |

---

## 5. 并发、排队与限流

### 5.1 同一会话的资金类操作

后端**不允许同一钱包同时提交多笔交易**：并发提交时只有一笔成功，其余立即返回 `351716`（"A transaction to the same address on this network is already in progress"）。因此服务端对同一会话的资金类提交做了控制：

| 方法 | 同会话行为 |
|---|---|
| `swap.execute`、`limit.place`、`limit.cancel`、`contract.execute`、`session.logout` | 整体排队，一次一笔 |
| `contract.call`（默认） | preview **并行**，execute **按请求到达顺序**上链（流水线，见下） |
| `contract.call` + `retry: true` | 见下 |

`contract.call` 不和上一行的方法共用排队：同一会话里两者同时提交时，`swap.execute` 等可能直接收到 351716。

不同会话之间完全并行，互不影响。

### 5.2 `contract.call` 的两种模式

| | 默认（`retry` 省略或 `false`） | `retry: true` |
|---|---|---|
| 上链顺序 | **= 请求到达服务端的顺序** | 不保证 |
| execute | 前一笔被接受后 200ms 开始发下一笔，每 30ms 一次、最多 2 个在途；前一笔返回后下一笔才成为队首 | 同会话最多 **3** 个 execute 请求同时在途 |
| 遇到 351716 | 自动重试（同一 requestId） | 等 20ms 后用**同一 requestId** 重试（被拒的请求后端未执行，重试安全），直到 preview 过期 |
| 请求量 | 每笔约 2～4 次 execute | 较多（每笔数次，笔数越多越多） |
| 适用 | 要求按顺序上链 | 只要快、不在乎顺序 |

要按顺序，调用方需要**按顺序发出请求**：发出一个再发下一个即可，不用等响应。同时发出的请求，以到达服务端的先后为准。

实测（同一钱包、BSC、USDT approve）：

| 场景 | 结果 |
|---|---|
| 6 笔，默认 vs retry | 6.3 秒 vs 2.98 秒 |
| 50 笔 retry，本地 | 20.9 秒，execute 144 次 |
| 50 笔 retry，AWS 东京（到 Binance 往返 ~40ms） | 17.5 秒，execute 313 次 |

**单个钱包的上链吞吐约 3 笔/秒**，这是后端上限：并发再多也不会更快。需要更高吞吐时用多个会话（多钱包）并行。

### 5.3 后端限流与服务端的保护

| 信号 | 含义 | 服务端处理 |
|---|---|---|
| HTTP 429 | 请求过多 | 读 `Retry-After`（秒，缺省 1 秒），**全局暂停所有请求**（Binance 按 IP 计数）直到期满，然后重发被拒请求，最多 3 次；`Retry-After` > 30 秒不重发，返回 `SERVICE_UNAVAILABLE` |
| `100001005` | 会话无效——但**高并发时后端会对有效会话误报** | 先用 `login/query` 复核：仍有效 → 重发原请求一次；确认无效 → 会话置 `expired`。并发复核合并为一次 |
| 会话已 `expired` | — | 所有请求本地直接返回 `SESSION_EXPIRED`，不再发出 |

Binance 公开 API 的通用规则：收到 429 后继续请求会被自动封 IP（HTTP 418，2 分钟～3 天递增）。服务端已做退避，但**调用方也应控制总量**：

- 同一会话同时在途的 `contract.call` 建议 ≤ 40 笔（实测 40 笔 retry 模式无异常；50 笔无限制时触发过误报 100001005；1000 笔同时发出触发 429，只成功 165 笔）。
- 大批量请自行分批 / 用信号量限制并发（示例脚本的 `--concurrency`）。

---

## 6. 错误码

| `error.code` | 含义 | 建议处理 |
|---|---|---|
| `INVALID_PARAMS` | 参数缺失 / 格式错 / 多余字段 / 首帧认证失败 | 修正请求 |
| `UNKNOWN_METHOD` | 方法不存在 | — |
| `SESSION_NOT_FOUND` | 会话 id 不存在 | — |
| `NOT_LOGGED_IN` | 会话未登录 | `session.login` |
| `SESSION_EXPIRED` | 会话失效（后端 `100001005` 复核确认，或本地已是 `expired`） | 重新 `session.login` 扫码 |
| `LOGIN_FAILED` | 二维码过期、App 中拒绝、等待超时 | 重新登录 |
| `APP_CONFIRMATION_REQUIRED` | 后端 `000014` / `000015`：需在 Binance App 确认 | 提示用户到 App 确认 |
| `AUTH_REJECTED` | 后端 `351701` | — |
| `SIMULATION_FAILED` | 后端 `351805`：模拟失败（含授权不足等） | 看 `message` |
| `PREVIEW_EXPIRED` | 后端 `351806`：requestId 已用过或过期 | 重新 preview |
| `DEV_MODE_RISK_BLOCKED` | 后端 `351803` | — |
| `SPEEDUP_CANCEL_FAILED` | 后端 `351727`–`351733` | — |
| `SERVICE_ERROR` | 其他后端错误（含下单接口 `data.code` 业务失败、`351716` 同地址交易处理中），见 `backendCode` | 视 `backendCode` |
| `UNAUTHORIZED` | HTTP 401 / 403 | — |
| `REQUEST_TIMEOUT` | HTTP 408 / 504 | 可重试 |
| `SERVICE_UNAVAILABLE` | HTTP 429 / 503（服务端已按 `Retry-After` 重试仍失败） | 降低并发后重试 |
| `NETWORK_ERROR` | 其他 HTTP 状态 / 网络错误 | 可重试 |
| `INTERNAL` | 服务端内部错误 | 反馈 |

---

## 7. 典型流程

### 7.1 新会话扫码登录

```
→ {"method":"session.create","params":{"label":"bot-1"}}
← {"ok":true,"result":{"id":"s_f7cced61d3f7","state":{"kind":"signedOut"},...}}
→ {"method":"session.login","session":"s_f7cced61d3f7"}
← {"ok":true,"result":{...}}
→ {"method":"session.list"}            （轮询）
← [... {"id":"s_f7cced61d3f7","state":{"kind":"awaitingScan","qrSvg":"<svg...","pairingCode":"a1b2c3",...}} ...]
   （把 qrSvg 展示给用户，用 Binance App 扫码确认；核对 pairingCode）
→ {"method":"session.list"}            （继续轮询，直到 active）
← [... {"id":"s_f7cced61d3f7","state":{"kind":"active",...},"addresses":[...]} ...]
```

会话保存在服务端加密存储中，服务重启后自动恢复，无需重新扫码。

### 7.2 兑换（外部程序：直接下单）

```json
{"method": "swap.execute", "session": "s_xxx",
 "params": {"chainId": 56, "fromToken": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "toToken": "0x55d398326f99059ff775485246999027b3197955", "amount": "0.01", "slippage": "1"}}
```

需要先看价格时调 `swap.quote`（参数相同）。

### 7.3 合约调用（外部程序：一步完成）

```json
{"method": "contract.call", "session": "s_xxx",
 "params": {"chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955",
            "value": "0", "inputData": "0x095ea7b3...", "retry": true}}
```

需要人工确认时改用 `contract.preview` → 检查 `simulationResult` / `risks` → `contract.execute {requestId}`（300 秒内）。

### 7.4 确认上链

```json
{"method": "tx.status", "session": "s_xxx", "params": {"txHash": "0x...", "chainId": 56}}
```

`BROADCASTED` 只表示已广播；以 `tx.status` 的 `status: "confirmed"` 为准。

---

## 8. 客户端示例

### 8.1 curl

```bash
TOKEN=$(cat ~/.baw-rs/token)
curl -s http://127.0.0.1:8787/rpc -H "Authorization: Bearer $TOKEN" -d '{"method":"session.list"}'
curl -s http://127.0.0.1:8787/rpc -H "Authorization: Bearer $TOKEN" \
  -d '{"method":"wallet.balance","session":"s_xxx","params":{"chainId":56}}'
```

### 8.2 Node.js（≥ 18 内置 fetch）

```js
import fs from "fs";
import os from "os";

const token = fs.readFileSync(`${os.homedir()}/.baw-rs/token`, "utf8").trim();

async function call(method, params = {}, session) {
  const res = await fetch("http://127.0.0.1:8787/rpc", {
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
    body: JSON.stringify({ method, session, params }),
  });
  const r = await res.json();
  if (!r.ok) throw Object.assign(new Error(r.error.message), r.error);
  return r.result;
}

const sessions = await call("session.list");
const s = sessions.find((x) => x.state.kind === "active").id;
const r = await call("contract.call", {
  chainId: 56,
  to: "0x55d398326f99059ff775485246999027b3197955",
  value: "0",
  inputData: "0x095ea7b3" + "10ed43c718714eb63d5aa57b78b54704e256024e".padStart(64, "0") + "0".repeat(64),
  retry: true,
}, s);
console.log(r.execute.txHash, r.timing);
```

### 8.3 Python（`pip install requests`）

```python
import pathlib, requests

TOKEN = (pathlib.Path.home() / ".baw-rs/token").read_text().strip()
http = requests.Session()
http.headers["Authorization"] = f"Bearer {TOKEN}"

def call(method, params=None, session=None):
    r = http.post("http://127.0.0.1:8787/rpc", json={"method": method, "session": session, "params": params or {}}).json()
    if not r["ok"]:
        raise RuntimeError(r["error"])
    return r["result"]

sid = next(s["id"] for s in call("session.list") if s["state"]["kind"] == "active")
print(call("wallet.balance", {"chainId": 56}, sid))
```

### 8.4 Rust：`baw-client` crate

仓库内 [`client/`](../client) 是独立的 Rust 客户端模块（只依赖 reqwest / tokio / serde，不引入服务端依赖）。

```toml
[dependencies]
baw-client = { path = "../baw/client" }   # 或 git 依赖
tokio = { version = "1", features = ["full"] }
```

```rust
use std::time::Duration;
use baw_client::{Client, ContractParams, SwapParams};

#[tokio::main]
async fn main() -> Result<(), baw_client::Error> {
    let token = baw_client::read_token(baw_client::default_token_path().unwrap())?;
    // 校验 token 并返回当前会话快照
    let (client, sessions) = Client::connect("http://127.0.0.1:8787", &token).await?;
    let s = &sessions.iter().find(|s| s.is_active()).unwrap().id;

    // 合约调用：一步完成，结构化返回
    let r = client
        .contract_call(s, &ContractParams::evm("56", "0x55d398326f99059ff775485246999027b3197955", "0", "0x095ea7b3...").retry(true))
        .await?;
    println!("{:?} {:?}", r.execute.tx_hash, r.timing);

    // 等上链
    let st = client.wait_confirmed(s, r.execute.tx_hash.as_deref().unwrap(), "56",
                                   Duration::from_millis(100), Duration::from_secs(60)).await?;
    println!("{}", st["status"]);

    // 兑换：直接下单
    client.swap_execute(s, &SwapParams::new("56", "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                                            "0x55d398326f99059ff775485246999027b3197955", "0.01").slippage("1")).await?;
    Ok(())
}
```

要点：

- `Client` 可 `clone()`，所有克隆共享一个连接池；可在多个任务里并发调用（`tokio::spawn` 多个 `contract_call` 即可）。不设整体超时（`retry` 模式可能持续到 preview 过期）。
- 错误：`Error::Rpc(RpcError { code, message, backend_code })` 为服务端错误（含 401 `UNAUTHORIZED`），`err.code()` 取错误名；`Error::Http` 为连不上 / 传输中断；`Error::Status` 为响应不是约定 JSON；另有 `Decode` / `Io` / `Timeout` / `BadState`。
- 没有推送：等待登录用 `wait_active`（内部轮询 `session.list`），等待上链用 `wait_confirmed`（轮询 `tx.status`）。
- 结构化类型：`SessionInfo` / `State` / `Address` / `LastOp` / `SwapParams` / `ContractParams` / `ContractCallResult` / `ExecuteResult` / `CallTiming` / `PerSession` / `SystemInfo`；后端透传的结果（余额、报价、preview 等）返回 `serde_json::Value`。

| 分类 | 方法 |
|---|---|
| 通用 | `new` · `connect` · `call(method, session, params)` · `call_as::<T>` · `call_all(method, params)` |
| 会话 | `system_info` · `list_sessions` · `create_session` · `rename_session` · `remove_session` · `login` · `cancel_login` · `logout` · `wait_active` |
| 钱包 | `wallet_status` · `wallet_address` · `wallet_balance` · `wallet_settings` · `wallet_chains` · `gas_price` · `tx_lock` |
| DEX | `swap_quote` · `swap_execute` · `swap_orders` · `limit_place` · `limit_list` · `limit_cancel` |
| 合约 | `contract_preview` · `contract_execute` · `contract_call` |
| 交易 | `tx_status` · `tx_history` · `wait_confirmed` |
| 工具 | `default_token_path` · `read_token` |

示例程序：

- `cargo run -p baw-client --example quickstart`：只读，列会话、查余额、显示最近一次操作。
- [`examples/self_transfer.rs`](../examples/self_transfer.rs)：并发提交压测（基于 baw-client）：

  ```bash
  cargo run --example self_transfer -- --session s_xxx --count 10 --concurrency 5 --exec-retry --wait-confirm \
    --to 0x55d398326f99059ff775485246999027b3197955 --data 0x095ea7b3...
  ```

  | 参数 | 说明 |
  |---|---|
  | `--url` | 默认 `http://127.0.0.1:8787` |
  | `--token-file` | 默认 `~/.baw-rs/token` |
  | `--session` | 会话 id |
  | `--count` | 总笔数（默认 6） |
  | `--concurrency` | 同时在途的最多笔数（默认 = count） |
  | `--exec-retry` | 使用 `contract.call` 的 `retry: true` |
  | `--wait-confirm` | 广播后轮询 `tx.status` 到上链，输出端到端耗时 |
  | `--to` / `--data` | 调用目标与 calldata，默认给自己转 0 BNB |
  | `--retries` | 整个 `contract.call` 收到 351716 时的重试次数（默认 0，一般不需要） |

  ⚠ 每笔都是真实链上交易，会消耗 Gas。

---

## 9. 安全须知

- token 等同于钱包操作权限，只在本机 / 受控服务器上保存，不要放进 URL 查询参数或日志。
- 服务只监听回环；远程访问一律走 SSH 隧道，不要改成公网监听或加反向代理对外暴露。
- 资金类方法（尤其 `contract.call`、`session: "all"`）没有人工确认环节；需要人工把关时用 `contract.preview` + `contract.execute` 或 `swap.quote` + `swap.execute`。
- 后端会在 `preview` 中给出 `requireConfirmation` 与 `risks`；外部程序应自行决定遇到风险提示时是否继续。
