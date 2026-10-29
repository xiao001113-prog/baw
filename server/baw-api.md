# Binance Agentic Wallet 后端接口参数说明

> 来源：`@binance/agentic-wallet@1.12.0`（`baw` CLI，`dist/index.js` 单文件 253 KB，esbuild 压缩）逆向；2026-10-25。
> 方法：按大括号切出全部 API 类（继承基类 `E`）、服务层类、126 个 commander 命令及其 action，逐个对照请求体组装与参数校验。标 **实测** 的条目由本项目实际调用验证，其余为源码静态分析（响应字段只列 CLI 实际读取的字段，不保证完整）。
> 本项目登录、会话存储、contract-call 的实现见 `src/baw/`，早期笔记见 [baw-sdk.md](baw-sdk.md)。

## 目录

1. [通用约定](#1-通用约定)
2. [通用参数类型与校验](#2-通用参数类型与校验)
3. [认证](#3-认证)
4. [钱包与账户](#4-钱包与账户)
5. [转账与在途交易](#5-转账与在途交易)
6. [交易历史（v2）](#6-交易历史v2)
7. [DEX 市价单 / 限价单（web-dex）](#7-dex-市价单--限价单web-dex)
8. [任意合约调用 contract-call](#8-任意合约调用-contract-call)
9. [消息签名 sign-message](#9-消息签名-sign-message)
10. [x402 支付](#10-x402-支付)
11. [授权管理 approvals](#11-授权管理-approvals)
12. [预测市场 prediction](#12-预测市场-prediction)
13. [DeFi](#13-defi)
14. [自定义信号 custom-signal](#14-自定义信号-custom-signal)
15. [钱包追踪 tracker / 排行榜 leaderboard](#15-钱包追踪-tracker--排行榜-leaderboard)
16. [WebSocket 推送](#16-websocket-推送)
17. [错误码](#17-错误码)
18. [CLI 命令 → 接口对照](#18-cli-命令--接口对照)
19. [对本项目的结论](#19-对本项目的结论)

---

## 1. 通用约定

### 1.1 地址与前缀

- Base URL：`https://www.binance.com`（`WALLET_API_URL` 仅影响 WebSocket 域名推导）。
- 下文路径缩写：

| 缩写 | 实际前缀 |
|---|---|
| `AW` | `/bapi/defi/v1/public/wallet-direct/agent-wallet` |
| `WD` | `/bapi/defi/v1/public/wallet-direct` |
| `WD2` | `/bapi/defi/v2/public/wallet-direct` |
| `DEX` | `WD/web-dex/agent` |
| `PRED` | `WD/prediction`（可被环境变量 `PREDICTION_API_PREFIX` 覆盖） |
| `SIG` | `WD/agent/custom-signal` |
| `TRK` | `WD/agent/tracker/wallet`（agent 自有分组） |
| `TRKP` | `WD/tracker/wallet`（公共 SMY / KOL） |

### 1.2 请求头（每个请求都带）

| Header | 值 |
|---|---|
| `Content-Type` | `application/json` |
| `agentClientId` / `bnc-uuid` | 本地随机 UUID（session.json 的 `clientId`，加密存储） |
| `agentClientType` | `AGENT_CLI` |
| `agentClientVersion` / `clientVersion` / `version_code` | CLI 版本去掉 `-` 后缀，如 `1.12.0` |
| `agentClientSystem` | `macOS 25.0.0` / `Windows …` / `Linux …`（`os.platform()` + `os.release()`） |
| `agentClientMac` | 首个非内网 IPv4 网卡 MAC，取不到用 OS 用户名（**不受** `BINANCE_INSTANCE_ID` 影响） |
| `device_name` | `os.hostname()` |
| `system_lang` / `timezone` | `Intl.DateTimeFormat().resolvedOptions()` 的 `locale` / `timeZone` |
| `system_version` | `${os.type()} ${os.platform()} ${os.release()}` |
| `x-trace-id` | 每次请求 16 字节随机 hex |
| `Cookie` | `agentSessionId=<sessionId>`（已登录时） |

`fetch` 使用 `credentials: "include"`。GET 参数用 `buildQueryString`：丢弃 `null` / `undefined` / 空串，`encodeURIComponent` 拼接。

### 1.3 响应包装与错误

- 统一 `{ code, message, data, ... }`，`code === "000000"` 为成功，否则抛错（见 [§17](#17-错误码)）。
- HTTP 非 2xx：401/403 → `UNAUTHORIZED`，408/504 → `REQUEST_TIMEOUT`，429/503 → `SERVICE_UNAVAILABLE`，其余 → `NETWORK_ERROR`。
- `code === "100001005"`：会话失效，CLI 清掉本地 sessionId。
- 部分业务接口（DEX 下单、限价单）外层成功但 `data.code !== "000000"` 表示业务失败，`data.message` 中的 `{{0}}` 会被替换为代币地址缩写。
- CLI 的 `--json` 输出外面再包一层 `{ success: true, data }`，与后端无关。

### 1.4 会话（sessionId）

- 存储：`${BINANCE_BAW_DIR || ~/.baw}/session.json`，字段 `clientId` / `sessionId`，AES-256-GCM；可用 `@github/keytar` 时 sessionId 存系统钥匙串（service `baw`，account `agentSessionId`）。格式详见 [baw-sdk.md](baw-sdk.md)。
- **轮换**：任何响应带 `Set-Cookie: agentSessionId=…` 时，CLI 调 `setPendingSessionId`：只改内存里的 cached id，**只有登录流程最后的 `commitPendingSession()` 才写盘**。也就是说 CLI 自己也不会把运行中轮换出的新 id 写回文件，下一次进程启动用的是旧 id。本项目 `src/baw/client.js` 改为收到即写盘（2026-10-25 曾因旧 id 失效导致服务器会话被清，见 PLAN.md）。
- clientId 丢失或重新生成时，旧 sessionId 一并作废（`init()` 中 `clientIdRegenerated` → `clearSession()`）。

---

## 2. 通用参数类型与校验

CLI 在发请求前做的校验，后端未必一致，但按此传参最安全。

| 类型 | 规则 |
|---|---|
| `binanceChainId` | 字符串。常见 `"1"` ETH、`"56"` BSC、`"8453"` Base、`"CT_501"` Solana、`"4663"` Robinhood、`"5042"` ARC、`"137"` Polygon（仅预测市场）。tracker / leaderboard 的 `chainId` 只接受 `1/56/8453/CT_501/4663`（提示文案含 5042，但集合里没有，CLI 的 bug） |
| 人类可读金额 | `/^\d+(\.\d+)?$/`，`0 < x ≤ 1e18`（`--amount`、`--fromTokenQty` 等） |
| wei 金额 | 非负整数，十进制或 `0x` hex（仅 contract-call `value`） |
| EVM 地址 | ethers `getAddress` 能解析；Solana 地址 `/^[1-9A-HJ-NP-Za-km-z]{32,44}$/` |
| 原生币地址 | DEX / 转账里用 `0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee` |
| txHash | `/^0x[a-fA-F0-9]{64}$/` |
| 时间戳 | 毫秒，`2020-01-01 ≤ t ≤ now + 100 年` |
| 分页 | `page` 1–10000；`size/pageSize` 1–100（默认 20）；预测市场 `offset` 0–100000、`limit` 1–100；`orderId/strategyId` `/^[a-zA-Z0-9-]+$/` ≤64 字符；分页游标 `/^[a-zA-Z0-9+/=_:-]+$/` ≤1024 |
| 通用字符串 | ≤500 字符，不得含控制字符和 ``<>{}|\^`[]`` |
| `slippage`（DEX） | CLI 输入 `auto` 或百分数 0–100；**发给后端时 `auto` 原样，数字除以 100 转字符串**（`1` → `"0.01"`） |
| `slippageBps` | 预测市场 0–10000；DeFi LP `auto` 或 1–4999 |
| `gasLevel` / `feeLevel` | `LOW` / `MEDIUM` / `HIGH`，默认 `MEDIUM` |
| `mev` | 布尔；仅 `binanceChainId ∈ {1, 56, CT_501}` 时默认 `true`，其他链强制 `false` |
| `gasLimit` | 21000–15000000，仅 EVM |
| 预测市场金额 | 人类可读 USDT → 18 位小数整数字符串（`10` → `"10000000000000000000"`），响应同样按 18 位还原 |

**RWA / Ondo 代币**：CLI 启动时拉 RWA 列表（缓存 `~/.baw/rwa-tokens.json` 5 分钟），对这类代币做"份额 ↔ 底层数量"换算（`multiplier`），并在 DEX 请求里额外带 `tokenShare` / `multiplier` / `fromTokenShare` / `fromMultiplier`。普通代币不带这些字段。

---

## 3. 认证

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/login` | `{ isFirstLogin: true, os: "macOS"\|"Windows"\|"Linux"\|…, publicKeyHex }` | `{ connectionStatus, qrInfo: { qrCodeUrl, qrCodeId, expireAt } }`；已登录时 `connectionStatus = "CONNECTED"` |
| POST | `AW/login/confirm` | `{ qrCodeId }` | `{ connectionStatus: "UNCONNECTED" \| "CONNECTING" \| "CONNECTED" }` |
| GET | `AW/login/query` | — | `{ connectionStatus, walletCreateStatus: "CREATED" \| …, sessionExpireTime, signInMaxTime, inactiveSignOutTime }`（ms，**实测**） |
| POST | `AW/login/logout` | — | — |

- `publicKeyHex`：本地临时 secp256k1 压缩公钥去掉首字节，只用于生成配对码（前 3 + 后 3 位 hex），私钥不参与后续请求。
- 流程：login → 打开 `qrCodeUrl` 用 App 扫码 → 每 2 s 轮询 confirm 到 `CONNECTED` → 每 2 s 轮询 query 到 `walletCreateStatus = CREATED` → 写盘。超过 `expireAt` 报 `QR_CODE_EXPIRED`；query 返回 `UNCONNECTED` 报 `SESSION_EXPIRED`；后端 `351701` 为用户拒绝。
- **实测**：`login/query` 不刷新 `inactiveSignOutTime`；`settings/query` 会把它刷新为 now + 48 h（可用于保活）。

---

## 4. 钱包与账户

| 方法 | 路径 | 请求 | 响应 `data`（CLI 读取的字段） |
|---|---|---|---|
| POST | `AW/mpc-wallet/list` | — | `[ { subWalletList: [ { curve: "secp256k1"…, addresses: [ { binanceChainId, address } ] } ] } ]` |
| POST | `AW/mpc-wallet/token/list` | — | `{ tokenList: [ { binanceChainId, contractAddress, symbol, balance, price, decimals } ] }`（balance 为人类可读） |
| GET | `WD/mgmt/agent/networks/active` | — | `[ { binanceChainId, name, simpleName, nativeToken } ]` |
| GET | `WD/buw/wallet/market/token/rwa/stock/scaleui/list` | — | RWA 代币数组，CLI 映射为 `{ chainId, contractAddress, multiplier, kind ("ondo"…), type, symbol, ticker }` |
| GET | `AW/settings/query` | — | 见下 |
| GET | `AW/trading-limit/query` | — | `{ quotaUsed, date, x402QuotaUsed, x402Date, predictionQuotaUsed, predictionDate, defiQuotaUsed, defiDate, developerModeQuotaUsed, developerModeDate }` |
| POST | `AW/order/tx-lock-status` | `{ binanceChainId }` | `{ status: "LOCKED" \| "UNLOCKED" }`（**实测**） |
| POST | `AW/blockchain/gasPrice` | `{ binanceChainId }` | 三档 gas。EVM：`gasPrice` / `maxFeePerGas` / `maxPriorityFeePerGas`（gwei）；Solana：`gasPrice`（CU price，micro-lamports）、`tipAmount`（SOL） |
| POST | `AW/domain/resolve` | `{ name, binanceChainId }` | `{ name, binanceChainId, address, isFallback, addressType }`；支持后缀 `.eth` / `.bnb` / `.ai` |
| GET | `AW/agent-id/claimed` | — | `{ claimed: boolean, agentId }`（如 `gdx.ai`）；提交中的领取视为未领取，可能有缓存延迟 |

`settings/query` 响应（**实测**）：

```json
{
  "autoLogout": "365d", "dailyLimit": 50000, "x402DailyLimit": 20,
  "riskyTxnHandling": "AutoReject", "tradeAllTokens": true,
  "inactiveSignoutDuration": "48h", "predictionDailyLimit": 5000, "predictionEnabled": true,
  "defiDailyLimit": 5000,
  "devMode": { "enabled": true, "expiresAt": 1793509461, "dailyLimit": 50000, "balanceExceeded": false }
}
```

`devMode.expiresAt` 单位为秒，其他时间字段为毫秒。限额单位为 USD。

---

## 5. 转账与在途交易

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/transfer` | `{ binanceChainId, recipientAddress, amount?, tokenAddress?, feeLevel?, isMax? }` | `{ txHash, status }`；`status = "PENDING_CONFIRMATION"` 时 CLI 报 `APP_CONFIRMATION_REQUIRED` |
| POST | `AW/order/cancel` | `{ originalTxHash, binanceChainId? }` | `{ orderId, txHash, status, failReason }`；`status = "SUBMIT_FAIL"` 视为广播失败 |
| POST | `AW/order/speedup` | `{ originalTxHash, binanceChainId?, level: "LOW" (×1.1) \| "HIGH" (×1.25) }` | 同上 |

- `amount` 为人类可读数量；`isMax: true` 时不传 `amount`。`tokenAddress` 用 `0xeeee…eeee` 表示原生币。
- 收款地址必须已在 Binance App 地址簿中，否则转账失败。
- cancel / speedup 的后端错误：`351727` 无可操作的待处理交易、`351728` 已上链、`351729` 档位非法、`351730` 有其他交易在处理、`351731` 前面还有更早的待处理交易、`351732` 已失败或被丢弃、`351733` 链 ID 与原交易不符。

---

## 6. 交易历史（v2）

| 方法 | 路径 | Query 参数 | 响应 `data` |
|---|---|---|---|
| GET | `WD2/agent/tx-history-confirm` | `hideRisk=true&hideLowValue=true&size&startTime&endTime&binanceChainIds&nextToken` | `{ list: [...], nextToken }` |
| GET | `WD2/agent/tx-history-pending` | 同上 | 同上 |
| GET | `WD2/agent/tx-status` | `txHash&binanceChainId` | `{ binanceChainId, txHash, status, txTime }` |

- `hideRisk` / `hideLowValue` 由 CLI 固定为 `true`。`startTime` 默认 now − 90 天；`size` 默认 20，上限 100。
- CLI 的 "all" 模式先查 pending，不足一页再查 confirm；它的游标格式 `__CONFIRMED__:<token>` 是 CLI 自己的约定，后端不认识。
- `list[]` 元素：`txType, txHash, txTime, binanceChainId, status, from, to, failReason, txFee { symbol, amount }, txHashList: [ { binanceChainId, txHash, status, networkFee { binanceChainId, feeTokenAddress, feeTokenSymbol, feeValue (wei), feeTokenDecimals }, instructions { send[], receive[], approve } } ]`。`send` / `receive` 元素为 `{ binanceChainId, amount (最小单位), addressInfo { address }, tokenInfo { binanceChainId, contractAddress, symbol, tokenId, decimals } }`。
- 原始 `status` 归一：`init / processing / submitted` → PENDING；`confirmed / partial_success` → SUCCESS；`submit_fail / expire_fail / dropped / failed / reverted / replaced` → FAILED。

---

## 7. DEX 市价单 / 限价单（web-dex）

只能交易后端支持路由的代币，**不能直接调用 OpenFour 内盘合约**。

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `DEX/quote` | `{ binanceChainId, fromToken, toToken, amount, slippage }`；RWA 卖出另带 `fromTokenShare, fromMultiplier` | `{ quoteId \| uniQuoteId, fromCoinSymbol, fromCoinAmount, toCoinSymbol, toCoinAmount, slippage, feeDetail { ratePercent, rateFiatValue }, gasDetails { gasFeeInUsd, gasMode } }` |
| POST | `DEX/ondo/quote` | `{ binanceChainId, fromToken, toToken, fromAmount, slippage, fromTokenShare, fromMultiplier }` | 同上，另有 `toTokenShare, toMultiplier` |
| POST | `DEX/place-order` | `{ binanceChainId, fromToken, toToken, amount, slippage, mev, gasLevel? }`；RWA 另带 `tokenShare, multiplier` | `{ orderId, clientOrderId }`；业务失败时 `data.code ≠ "000000"`，可能带 `orderId, orderExpireTime` |
| POST | `DEX/ondo/place-order` | `{ binanceChainId, fromToken, toToken, amount, slippage, tokenShare, multiplier }`（无 mev / gas） | 同上 |
| POST | `DEX/place-limit-order` | `{ binanceChainId, fromToken, toToken, amount, slippage, side: "BUY" \| "SELL", triggerPrice, mev, gasLevel }` | `{ strategyId (数字), clientStrategyId }` |
| POST | `DEX/batch-query-market-orders` | `{ orderId, page: 1, pageSize: 1 }`，或 `{ binanceChainId?, statusList?, fromTokenAddress?, toTokenAddress?, startTime?, endTime?, page, pageSize, sort: "DESC" }` | `{ total, rows: [...] }` |
| POST | `DEX/batch-query-limit-orders` | `{ strategyId (int), page: 1, pageSize: 1 }`，或同上过滤条件 | `{ total, rows: [...] }` |
| POST | `DEX/cancel-limit-order` | `{ strategyId (int) }` | — |

- 下单不需要先 quote（CLI 的 swap 直接调 place-order）；`amount` 为 fromToken 的人类可读数量。
- `triggerPrice`：USD 价格字符串，CLI 会去掉 `$` 前缀，要求 `0 < x ≤ 1e15`。
- 状态枚举：市价单 `PENDING / FINISHED / FAILED`；限价单 `PENDING / WORKING / TRIGGERED / FINISHED / FAILED / EXPIRED / CANCELED`。
- `rows[]` 字段：`orderId | id, strategyId, side, walletChainId, fromTokenChainId, toTokenChainId, fromTokenAddress, fromTokenName, fromTokenQty, toTokenAddress, toTokenName, toTokenActualQty, price, status, slippage, orderTxId, bookTime, updatedTime, extend`。`extend` 是 JSON 字符串，其中 `refund: [ { tokenAddress, amount, symbol } ]` 为退款明细。

---

## 8. 任意合约调用 contract-call

前提：App 中开启 Developer Mode（日限额见 `settings.devMode`）。

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/contract-call/preview` | `{ binanceChainId, from, to?, value?, inputData?, unsignedTx?, gasLimit? }` | 见下 |
| POST | `AW/contract-call/execute` | `{ requestId }` | `{ orderId, status: "BROADCASTED" \| "PENDING_CONFIRMATION", txHash, message }` |

参数：

| 字段 | 说明 |
|---|---|
| `from` | 本钱包在该链上的地址，后端校验归属 |
| `to` / `value` / `inputData` | EVM 必填 `to`；`value` 为 wei 字符串（十进制或 hex）；`inputData` 为 `0x` calldata |
| `unsignedTx` | Solana 专用，base64 未签名交易 |
| `gasLimit` | 21000–15000000，**是上限而不是跳过模拟**：后端仍按这个值模拟，并原样上链；不传则由后端估算。只能在 preview 时传，execute 沿用 |

preview 成功响应（**实测**）：

```json
{
  "requestId": "2fb7d3a8e6f44c6db49d73d6b5434e37",
  "parsedTx": { "transactionType": "ContractInteraction", "action": "0x70a08231", "contractAddress": "0x60b9…022f", "contractAddressList": null, "transactionTypeTranslationKey": null },
  "simulationResult": { "gasTokenFromData": 0, "balanceChanges": [ { "contractAddress", "change", "owner", "tokenType": "Erc20", "tokenId" } ], "simulationErrorDetail": null, "simulationCode": "000000000", "preCheckCode": "", "authorityChanges": [], "allowanceChanges": [] },
  "risks": { "addresses": {}, "riskDetails": [], "riskBehaviors": [] },
  "tokenInfos": {}, "requireConfirmation": false, "expiresAt": 1792906905342, "gasLimit": null
}
```

- `balanceChanges[].contractAddress = 0xeeee…eeee` 表示原生币变化。`expiresAt` 约为 5 分钟后（ms）。
- **实测**错误：
  - 模拟回滚 → `351805 Transaction simulation failed: execution reverted`，不返回 revert data；
  - execute 不带 requestId → HTTP 400；
  - 伪造或过期的 requestId → `351806 Preview has expired. Please run preview again.`；
  - preview 里加 `skipSimulation` / `simulate:false` / `skipSimulate` / `skipRiskCheck` / `needSimulation:false` 都会被忽略。
  - 文档记载 `351803 AGENT_DEV_MODE_RISK_BLOCKED`（风控拦截）。
- **实测**耗时（服务器 → Binance）：preview 约 290–590 ms（冷连接多约 300 ms）、execute 约 500 ms。新建 OpenFour 代币后的头几秒，preview 常以约 200 ms 快速失败（351805），几分钟后同一笔可以通过，详见 PLAN.md。

---

## 9. 消息签名 sign-message

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/sign-message/preview` | `{ binanceChainId, message, signType: "EIP712" }` | 含 `requestId`（CLI 输出前删掉 `authorityChanges`） |
| POST | `AW/sign-message/execute` | `{ requestId }` | 含 `orderId` |
| POST | `AW/sign-message/result` | `{ orderId }` | 签名结果 |
| GET | `AW/sign-message/history` | `binanceChainIds&limit (默认 20)&nextToken&startTime&endTime&sortType (DESC / ASC)` | 列表 + `nextToken` |

`message`：对 EIP712，传 `eth_signTypedData_v4` 的 JSON-RPC 包装字符串。只签消息，不能借此发送交易。

---

## 10. x402 支付

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/x402-payment/preview` | `{ paymentRequirements }`：402 响应的 `PAYMENT-REQUIRED` header（base64）或原始 JSON 字符串，后端自动识别 | `{ paymentId, options: [ { index, status: "READY_TO_SIGN" \| "ACTION_REQUIRED" \| "NOT_SIGNABLE", reasons[], assetTransferMethod \| scheme, binanceChainId, amount, tokenAddress, tokenSymbol, amountUsd, payTo, currentBalance, currentBalanceUsd, userWalletAddress, needApproveFirst } ] }` |
| POST | `AW/x402-payment/sign` | `{ paymentId, selectedIndex: number }` | `{ paymentHeaderName, paymentHeaderValue, signatureExpiresAt (秒), approveTxHash?, binanceChainId? }` |

如果返回了 `approveTxHash`，说明后端先发出了 Permit2 approve 交易，需要等它上链后再用 header 重放请求。限额见 `settings.x402DailyLimit`。

---

## 11. 授权管理 approvals

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| GET | `AW/approve-list` | `limit (默认 20)&binanceChainId?&spender?&filterTypes? (high_risk, medium_risk, non_interactive, others)&offset? (游标)` | `{ list: [ { tokenName, tokenSymbol, riskyLevel (0 无 / 1 低 / 2 中 / 3 高), type, spender, spenderName, amount ("unlimited" 或数值), time (秒) } ] }` |
| GET | `AW/approve-detail` | `binanceChainId&address&tokenContract&spender&type` | 详情，含 `permit2ContractAddress` |
| GET | `AW/approve-records` | 同上 + `status=all&limit=20` | `{ list: [...] }` |
| POST | `AW/revoke` | `{ binanceChainId, tokenContract, spender, type, feeLevel: "MEDIUM", permit2ContractAddress? }` | `{ txHash }` |

- `type` 取 `approve` 或 `permit2`；`address` 为本钱包的 EVM 地址（CLI 从 mpc-wallet/list 取）。
- `permit2` 类型撤销前，CLI 先查 detail，再带上 `permit2ContractAddress`。

---

## 12. 预测市场 prediction

链：`56` BSC、`137` Polygon。金额统一为 18 位小数整数字符串（见 §2）。

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `PRED/category/list` | `{}`（无需登录） | `{ categories }` |
| POST | `PRED/agent/market/list` | `{ l1Category?, l2Category?, sortBy?, orderBy?, offset, limit }` | `{ marketTopics, total, hasMore }` |
| POST | `PRED/agent/market/detail` | `{ marketTopicId }` | 市场详情（含 `slippageBps`）；`null` 表示不存在 |
| POST | `PRED/agent/market/search` | `{ query (≤200 字符), topK? (≤50) }` | 市场数组 |
| POST | `PRED/agent/order-book` | `{ marketId, tokenId }` | 盘口 |
| POST | `PRED/agent/order-book/last-trade-price` | `{ marketId }` | `{ marketId, lastTradePrice }` |
| POST | `PRED/agent/trade/get-quote` | `{ binanceChainId, tokenId, side, amountIn, orderType, slippageBps?, feeRateBps?, priceLimit? }` | `{ quoteId, tokenId, side, amountIn, amountOut, averagePrice, lastPrice, priceImpact, feeAmount, minReceive, expireAt, protocol, chainId, orderType, slippageBps, marketTitle, outcomeName }` |
| POST | `PRED/agent/trade/place-order-bundle` | `{ quoteId, orderType (默认 MARKET), slippageBps?, priceLimit?, fundingSource: "MPC" }` | `{ orderId }` |
| POST | `PRED/agent/trade/batch-cancel` | `{ cancelInfoList: [ { orderId } ] }` | `{ canceled: [], failed: [ { orderId, reason } ] }` |
| POST | `PRED/agent/batch-redeem` | `{ tokenIds: [], binanceChainId? }` | `{ batchId, results: [ { requestId, txHash, status, error } ] }` |
| POST | `PRED/agent/order/history` | `{ status?, l1Category?, orderType?, offset, limit }` | `{ orders, total }` |
| POST | `PRED/agent/position/list` | `{ tab?, offset, limit }` | `{ summary { totalValue, positionValue, walletBalance, totalClaimableAmount, todayRealizedPnl, todayRealizedPnlPercent, todayTotalCost }, counts { ongoingCount, endedCount, pendingClaimCount }, positions }` |
| POST | `PRED/agent/position/token` | `{ tokenId }` | `{ position }` |
| POST | `PRED/agent/position/settled-history` | `{ l1Category?, result? (1 赢 / 0 输), offset, limit }` | `{ positions, totalCount }` |
| POST | `PRED/agent/pnl/query` | `{ tokenId?, l1Category?, offset, limit }` | `{ walletAddress, totalRealizedPnl, totalUnrealizedPnl, totalPnl, pnlList [ { marketTopicId, tokenId, currentShares, avgPrice, currentPrice, buyAmtUsd, realizedPnl, unrealizedPnl, totalPnl, isResolved, isWinner } ], totalCount }` |
| POST | `PRED/agent/pnl/portfolio` | `{}` | `{ walletAddress, chainId, activePositionsCount, totalCostBasis, totalCurrentValue, totalRealizedPnl, totalUnrealizedPnl, totalPnl, positions }` |

枚举：

| 字段 | 取值 |
|---|---|
| `side` | `BUY` / `SELL` |
| `orderType` | `MARKET` / `LIMIT`（LIMIT 必须带 `priceLimit`） |
| `sortBy` | `RECOMMENDED` / `VOLUME` / `PARTICIPANTS` / `CREATED_TIME` / `END_DATE` |
| `orderBy` | `ASC` / `DESC`（默认 DESC） |
| `tab` | `ONGOING`（默认）/ `ENDED` / `PENDING_CLAIM` |
| 订单 `status` | `PENDING` / `SUBMITTED` / `FILLED` / `PARTIALLY_FILLED` / `CANCELLED` / `FAILED` / `EXPIRED` |

`tokenId` 为 ERC-1155 outcome token id，`/^[a-zA-Z0-9_-]+$/` 或 `0x` hex，≤200 字符。`marketId` 是子市场 ID，与 `marketTopicId` 不同。没传 `slippageBps` 时，CLI 用 market detail 里的默认值。

---

## 13. DeFi

查询接口前缀 `AW/defi/open`，交易接口前缀 `AW/defi`。交易类接口直接返回 `txHash`（后端代签并广播）。

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `AW/defi/open/protocol/list` | `{ binanceChainId?, investType?, sortField? (tvl / apy), sortDirection? (ASC / DESC), page?, size? (≤200) }` | 协议列表（TVL、APY） |
| POST | `AW/defi/open/protocol/info` | `{ defiProtocolId }`（如 `venus`、`aave-v3`） | 协议详情 |
| POST | `AW/defi/open/investment/list` | `{ investType, defiProtocolId?, contractAddresses? (逗号分隔，≤2 个), binanceChainId?, sortField?, sortDirection?, page?, size? (≤100) }` | 产品列表 |
| POST | `AW/defi/open/investment/info` | `{ investmentId }` | 产品详情 |
| POST | `AW/defi/open/position` | `{ address?, binanceChainId?, defiProtocolId? }` | 持仓 |
| POST | `AW/defi/open/position/refresh` | 同上（跳过缓存，有频率限制） | 持仓 |
| POST | `AW/defi/deposit` | `{ binanceChainId (默认 "56"), investmentId, tokenAddress, amount, gasLevel }` | `{ txHash }` |
| POST | `AW/defi/redeem` | `{ binanceChainId, investmentId, tokenAddress, amount? \| ratio?, gasLevel }`（二选一） | `{ txHash, redeemDelayDays? }` |
| POST | `AW/defi/lp-add` | `{ binanceChainId, investmentId, tokenAddress, amount, nftId?, tickLower?, tickUpper?, priceRange?, slippageBps, gasLevel }` | `{ txHash }` |
| POST | `AW/defi/lp-remove` | `{ binanceChainId, investmentId, nftId, ratio, slippageBps, gasLevel }` | `{ txHash }` |
| POST | `AW/defi/claim` | `{ binanceChainId, claimType, investmentId?, defiProtocolId?, nftId?, redemptionId?, tokenAddress?, gasLevel }` | `{ txHash }` |
| POST | `AW/defi/preview` | `{ action, binanceChainId, gasLevel, …对应 action 的字段 }` | 预览，不广播 |

规则：

- `investType` 取 `Earn` / `Loan` / `LiquidityPool`。
- `ratio` 取值 (0, 1]。
- `lp-add`：有 `nftId` 表示给已有仓位加仓（忽略区间参数）；否则 `priceRange`（0–50，表示 ±%）和 `tickLower + tickUpper`（int24，须对齐 tickSpacing，且 lower < upper）二选一。
- `claimType` 及各自必填字段：`REWARD_PROTOCOL` → `defiProtocolId`；`REWARD_INVESTMENT` → `investmentId`；`LP_FEE` → `investmentId, nftId`；`REDEMPTION` → `investmentId, redemptionId`。
- `preview.action` 取 `deposit` / `redeem` / `lp-add` / `lp-remove` / `claim`。
- 后端错误：`351761` 不可投资、`351762` 产品不存在、`351763` 模拟失败、`351764` 安全风控拦截、`351765` 合规失败、`351766` 余额不足、`351767` 无持仓、`351768` 持仓查询失败、`953818` NFT 无效、`953819` 无流动性。

---

## 14. 自定义信号 custom-signal

`type` / `strategyType` 取 `meme-rush` 或 `fomo-call`（别名 `meme` / `fomo`；`wallet-track` 和 `composite` 已废弃）。`chainId` 为字符串，如 `"56"`。

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `SIG/query` | `{ chainId, pageSize, strategyId?, strategyType? }` | 用户策略信号数组 |
| POST | `WD/custom-signal/meme/query` | `{ chainId, pageSize }` | 官方 meme 信号数组 |
| POST | `WD/buw/wallet/web/signal/smart-money` | `{ chainId, pageSize, page: 1 }` | 聪明钱信号数组 |
| POST | `SIG/config/create` | `{ type, chainId, strategyName (≤20 字符), config }` | `{ jobId, strategyId }` |
| POST | `SIG/strategy/update-single` | `{ chainId, type, jobId, config, strategyName? }` | — |
| POST | `SIG/strategy/update-job-name` | `{ chainId, jobId, jobName }` | — |
| POST | `SIG/backtest/delete-job` | `{ chainId, type, jobIds: [jobId] }` | `{ successJobIds }` |
| POST | `SIG/strategy/follow` | `{ chainId, type, jobId }` | `{ followed }` |
| POST | `SIG/strategy/unfollow` | `{ chainId, type, strategyId }` | — |
| POST | `SIG/strategy/count-signals` | `{ chainId, type, config }` | `{ status: "PENDING" \| "COMPLETED", totalSignalCount }`（CLI 每 2 s 轮询，最多 30 次） |
| POST | `SIG/strategy/list-my-follows` | `{ chainId }` | `[ { strategy_id, strategy_name, strategy_type, job_id, task_id } ]` |
| POST | `SIG/strategy/check-backtest-limit` | `{ chainId, type, config }` | `{ isValid, backtestCount, dailyLimit }` |
| POST | `SIG/credits/info` | `{}` | `{ balance, dailyLimit, totalVolume, isWhiteList }` |
| POST | `WD/custom-signal/strategy/explore` | `{ chainId, backtestDays? }` | `{ taskList }`（官方策略） |
| POST | `SIG/backtest/list-task-stats` | `{ chainId, page, size, backtestDays?, strategyType? }` | `{ taskList [ { strategyId, taskName, strategyType \| type, jobId, taskId, isOwner, followed, copyTradeStatus } ], page, size, total, totalPages }` |
| POST | `SIG/backtest/get-task-vo` | `{ chainId, strategyId, backtestDays? }` | 详情，含 `tokenDetails [ { symbol, tokenName, alertPrice, alertTimestamp, athPrice, athTimestamp, incrPercent } ]` |
| POST | `SIG/backtest/get-task-info` | `{ chainId, type, jobId, taskId }` | `{ isOwner, taskParams { type, config }, hallNameCn, hallNameEn, taskName }` |
| POST | `SIG/backtest/get-task-token-list` | `{ chainId, type, jobId }` | 代币列表 |
| POST | `SIG/backtest/retry-job` | `{ chainId, type, jobIds: [jobId] }` | `{ successJobIds }`（仅 meme-rush） |
| POST | `SIG/schedule/config` | `{ chainId, jobId, scheduleInterval: "4H" \| "6H" \| "12H" \| "24H" \| "OFF" }` | `{ next_run_time }` |
| POST | `SIG/schedule/query` | `{ chainId, jobId }` | `{ schedule_interval, next_run_time }` |
| POST | `TRK/group/list` | `{ chainId, includeAllGroup: true }` | 钱包分组（fomo-call 需要 `config.selectedGroups = { presetGroup: null, customGroupId }`） |

- 信号字段（CLI 读取）：`signalId, ticker, strategyName, strategyType, goldenRate, maxGain, status, signalTriggerTime, smartSignalType, smartMoneyCount, currentPrice`。
- CLI 约束：非 fomo-call 策略创建或更新前，先用 count-signals 估算日均信号数，必须在 1–300 之间；再检查回测日额度。`config` 不能为 `{}`。`config.backtest = { enabled, time_range: "30d" }` 控制是否回测。
- 后端错误：`13323005` 策略不存在、`13323006` 非所有者、`13323010` 日触发上限、`13323011` 回测额度用尽、`13323026` 策略数上限、`13323028` FOMO 服务不可用、`13323031` AI 不可用、`90806112` 策略不存在。

---

## 15. 钱包追踪 tracker / 排行榜 leaderboard

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| GET | `WD/market/leaderboard/query` | `chainId&period (7d / 30d / 90d)&tag (ALL / KOL / MPC)&sortBy&orderBy&pageNo (从 0)&pageSize (≤20)` | `{ data: [ { address, addressLabel, realizedPnl, realizedPnlPercent, winRate, totalVolume, totalTxCnt, totalTradedTokens, tags, genericAddressTagList, dailyPNL [ { realizedPnl } ], tokenDistribution { gt500Cnt, between0And500Cnt, between0AndNegative50Cnt, ltNegative50Cnt } } ] }` |
| POST | `WD/agent/market/alpharadar/query` | `{ chainId, period, tokenAddressList: [], matchTokenCount, pageNo, pageSize }` | `[ { address, addressLabel, realizedPnl, realizedPnlPercent, winRate, marchedTokens [ { tokenSymbol } ] } ]` |
| POST | `WD/agent/market/leaderboard/preset/list` | `{}` | `[ { name, period, PNLMin, PNLMax, winRateMin, winRateMax, … } ]` |
| POST | `WD/agent/market/leaderboard/preset/save` | `{ presetList: [...] }`（整体覆盖） | — |
| POST | `WD/agent/market/alpharadar/config/list` | `{ chainId }` | `[ { name, uuid, matchTokenCount, tokenAddressList } ]` |
| POST | `WD/agent/market/alpharadar/config/save` | `{ chainId, alphaRadarConfigList: [...] }` | — |
| POST | `TRK/token/query` | `{ chainId, groupId?, tokenSize? (默认 70), period, enableFilterRiskTokens }` | `[ { tokenName, ca, price, marketCap, volume, priceChangeRate, tokenRiskLevel, addressList [ { inflow, buyCount, sellCount } ] } ]` |
| POST | `TRKP/token/query` | 同上去掉 `groupId`，加 `tagType` (1 = KOL, 2 = 聪明钱) | 同上 |
| POST | `TRK/address/query` | `{ chainId, groupId?, tradeSideCategory?: [19 \| 11 \| 29 \| 21], minTxValue?, maxTxValue?, enableFilterRiskTokens }` | `[ { tradeSideCategory, address, label \| toAddressLabel, tokenName, ca, txUsdValue, tokenPrice, marketCap, ts (秒), txHash } ]` |
| POST | `TRKP/address/query` | 同上加 `tagType` | 同上 |
| POST | `TRK/address/followings` | `{ chainId }` | `{ "<address>": { label, follow } }` |
| POST | `TRK/group/list` | `{ chainId, includeAllGroup }` | `[ { groupId, groupName, addressCount, displayOrder } ]` |
| POST | `TRK/group/create` | `{ chainId, groupName (≤50 字符) }` | `groupId` |
| POST | `TRK/group/update` | `{ chainId, groupId, groupName }` | — |
| POST | `TRK/group/delete` | `{ chainId, groupId }` | — |
| POST | `TRK/address/search` | `{ chainId, groupId, address?, label? }`（模糊匹配） | `{ total, rows }` |
| POST | `TRK/address/page` | `{ chainId, groupId, page (从 1), pageSize (≤100) }` | `{ total, rows }` |
| POST | `TRK/address/import` | `{ chainId, groupId?, allowOverwrite (默认 true), addressList: [ { address, label? } ] }` | 导入数量 |
| POST | `TRK/address/update` | `{ chainId, address, label? }` | — |
| POST | `TRK/address/label/update` | `{ chainId, address, label? }`（CLI 与上一个并发调用，任一成功即算成功） | — |
| POST | `TRK/address/group/link` | `{ chainId, address, groupId? }` | — |
| POST | `TRK/address/delete` | `{ chainId, groupId, addressList: [address] }` | — |
| POST | `TRK/address/follow` | `{ chainId, address, groupId?, label? }` | — |
| POST | `TRK/address/unfollow` | `{ chainId, address }` | — |

- `period`：token 查询用 `1m / 5m / 1h / 4h / 24h`（默认 24h）；排行榜和 alpharadar 用 `7d / 30d / 90d`（默认 30d）。
- `sortBy`：0 = PnL、20 = 胜率、30 = 成交量、50 = 交易笔数、60 = 活跃度、70 = 收益率、80 = 交易代币数；`orderBy`：0 / 2 降序、1 升序。
- `tradeSideCategory`：19 买入、11 首次买入、29 卖出、21 清仓。
- tracker 的所有响应都是 `{ code, data }` 结构，CLI 直接取 `data`。`analyze` 命令是 CLI 本地实现：并发翻排行榜，在前 N 名里定位目标地址后打分，不对应单独的接口。

---

## 16. WebSocket 推送

1. 需要按地址订阅时，先调用预订阅：

| 方法 | 路径 | 请求 | 响应 `data` |
|---|---|---|---|
| POST | `WD/ws/pre-subscribe` | `{ subscribeList: [ { id, bizKey: "WALLET_TRACKER", subParamList: [ { paramKey: "address" \| "addressList", op: "EQ", val } ] } ] }` | `{ subKeys: { "<id>": "<subKey>" } }` |
| POST | `/bapi/defi/v1/private/wallet-direct/ws/pre-subscribe` | 同上 | 已定义，但 CLI 未使用 |

   `addressList` 的 `val` 是逗号拼接的地址，最多 100 个；超过 100 个时，CLI 改为订阅整条链的流。

2. 连接 `wss://web3-stream.binance.com/w3w/stream`（主机名由 `WALLET_API_URL` 把 `www` 换成 `web3-stream` 得到；qa 环境换成 `nbstream`）。
3. 发送 `{ "method": "SUBSCRIBE", "params": [ ...streams, ...subKeys ], "id": 1 }`；每 30 s 发一次 `{ "method": "PING", "id": n }`；退出时发 `UNSUBSCRIBE`。
4. 推送格式为 `{ stream, data: { chainId, ts, … } }`；带 `result` 和 `id` 的消息是指令回执。
5. 断线后按 5 s 起步、每次翻倍、上限 120 s 的间隔重连。

可订阅的流：

| 流 | 含义 |
|---|---|
| `w3w@signal_smart_money` | 聪明钱事件 |
| `w3w@tracker@address@KOL@<chainId>` | KOL 事件 |
| `w3w@tracker@wallet@<BSC\|ETH\|BASE\|SOL\|ROBINHOOD\|ARC>` | 链级钱包事件 |
| 预订阅得到的 `subKey` | 指定地址或地址列表 |

`--following` 模式需要登录：先调 `TRK/address/followings` 取关注列表，再走地址预订阅。

---

## 17. 错误码

### 17.1 后端 code → CLI 错误

| 后端 `code` | CLI 错误 | 含义 |
|---|---|---|
| `000000` | SUCCESS | 成功 |
| `000014` / `000015` | APP_CONFIRMATION_REQUIRED | 需要在 App 中确认 |
| `100001005` | SESSION_EXPIRED | 会话失效（CLI 会清除本地会话） |
| `351701` | AUTH_REJECTED | 登录被拒绝或二维码过期 |
| `351727`–`351733` | SPEEDUP_CANCEL_* | 加速 / 取消失败，见 §5 |
| `351735` / `351736` / `351737` | DOMAIN_* | 后缀不支持 / 链不兼容 / 未绑定地址 |
| `351869` | AGENT_ID_SERVICE_UNAVAILABLE | Agent ID 服务不可用 |
| `351761`–`351768`、`953818` / `953819` | DeFi 系列 | 见 §13 |
| `13323005`–`13323031`、`90806112` | 信号系列 | 见 §14 |
| `351803` | （无映射） | Developer Mode 风控拦截（来自 baw-sdk.md） |
| `351805` | （无映射） | contract-call 模拟回滚（**实测**） |
| `351806` | （无映射） | preview 已过期或 requestId 无效（**实测**） |

未在映射表中的数字 code 原样作为 "SERVICE_ERROR" 抛出。

### 17.2 CLI 内部错误码（8 位，CLI 输出时左补零）

| 段 | 代表 |
|---|---|
| `1001xxx` | 通用：1001001 未知、1001002 参数非法、1001003 JSON 解析失败 |
| `1000xxxx` | 认证：10001003 二维码过期、10001005 轮询超时、10002004 授权被拒、10003000 未登录、10003001 未授权、10003002 会话过期 |
| `2000xxxx` | 钱包：20001001 钱包不存在、20002002 余额不足、20002003 gas 不足、20003002 地址非法、20003005–20003008 域名 / Agent ID |
| `3000xxxx` | 交易：30001001 金额非法、30001004 需 App 确认、30002001–30002004 报价、30003001–30003006 下单 / 签名 / 广播、30005001 交易不存在、30006002 交易锁定、30007001–30007007 加速 / 取消 |
| `4000xxxx` | 限价单 |
| `5000xxxx` | 网络、文件、内部错误 |
| `6000xxxx` / `6100xxxx` / `7000xxxx` | DeFi / 信号 / tracker |

---

## 18. CLI 命令 → 接口对照

| 命令 | 接口 |
|---|---|
| `auth signin / verify / signout` | login → login/confirm → login/query；logout |
| `wallet status` | login/query |
| `wallet address` | mpc-wallet/list + networks/active |
| `wallet balance` | mpc-wallet/token/list（+ RWA 列表） |
| `wallet send` | transfer |
| `wallet cancel / speed-up <txHash>` | order/cancel、order/speedup |
| `wallet tx-history [--tx]` | tx-history-pending / tx-history-confirm / tx-status |
| `wallet settings` | settings/query + trading-limit/query + login/query |
| `wallet left-quota` | trading-limit/query + settings/query |
| `wallet tx-lock` | order/tx-lock-status |
| `wallet chains` | networks/active |
| `wallet gas-price` | blockchain/gasPrice |
| `wallet resolve-domain` | domain/resolve |
| `wallet agent-id` | agent-id/claimed |
| `market-order quote / swap / list` | DEX quote / place-order / batch-query-market-orders（RWA 走 ondo/*） |
| `limit-order buy / sell / list / cancel` | place-limit-order / batch-query-limit-orders / cancel-limit-order |
| `contract-call preview / execute` | contract-call/preview、execute |
| `sign-message preview / execute / result / history` | sign-message/* |
| `x402-payment preview / sign` | x402-payment/* |
| `approvals list / detail / revoke` | approve-list / approve-detail + approve-records / approve-detail + revoke |
| `prediction market / category / position / order / trade …` | §12 |
| `defi …` | §13 |
| `signal list / strategy … / backtest … / explore / credits / wallet-group` | §14 |
| `tracker token / tx / follow / group … / address … / ws` | §15、§16 |
| `leaderboard query / analyze / alpha-radar / preset / alpha-radar-config` | §15 |
| `skill-check` | 拉取 `raw.githubusercontent.com/binance/binance-skills-hub/…/SKILL.md`，比较版本号 |
| `cli-check` | 纯本地版本比较 |

全局选项只有 `--json`。

---

## 19. 对本项目的结论

- 调用任意合约（OpenFour `buyByBudget`）只能走 `contract-call/preview → execute`。execute 只接受 preview 返回的 requestId，preview 必定会模拟，没有跳过选项（§8 实测）。
- `DEX/place-order` 由后端选路由，不适用于刚创建、还在 OpenFour 内盘的新币；DeFi 和预测市场接口与狙击无关。
- 狙击能控制的只有 calldata、`value` 和 `gasLimit`；gas 价格、nonce、签名、广播都由 Binance 后端负责，也不能预签。
- 会话保活用 `settings/query`；运行中轮换出的 sessionId 要立即写盘（CLI 不会这么做，见 §1.4）。
- 每笔交易最少两次 HTTPS 往返。保持长连接（keep-alive）可以省掉 TLS 握手，本项目 `scripts/watch.js` 已这样做。
