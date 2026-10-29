//! 模拟 Binance Agentic Wallet 后端，供集成测试和本地演示使用。
//! 行为按 baw-api.md：Set-Cookie 下发 / 轮换 sessionId，扫码在第 2 次 confirm 时通过，
//! 未登录或会话失效返回 100001005。

#![allow(dead_code, clippy::result_large_err)]

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

const AW: &str = "/bapi/defi/v1/public/wallet-direct/agent-wallet";
const DEX: &str = "/bapi/defi/v1/public/wallet-direct/web-dex/agent";
const WD: &str = "/bapi/defi/v1/public/wallet-direct";
const WD2: &str = "/bapi/defi/v2/public/wallet-direct";

#[derive(Default)]
pub struct MockState {
    next: u64,
    confirms: HashMap<String, u32>,
    /// 有效 sessionId → clientId
    pub sessions: HashMap<String, String>,
    /// 未消耗的 preview：requestId → inputData
    previews: HashMap<String, String>,
    /// 设置后 execute 按真实后端时序：(地址锁持有 ms, 响应总耗时 ms)；锁开始时即消耗 requestId
    pub exec_timing: Option<(u64, u64)>,
    /// 按 inputData 指定 preview 耗时（默认 100ms）
    pub preview_ms: HashMap<String, u64>,
    /// 被执行的交易的 inputData，按接受顺序
    pub executed: Vec<String>,
    /// 每个 clientId 当前并发下单数 / 历史最大值
    inflight: HashMap<String, u32>,
    pub max_inflight: HashMap<String, u32>,
    pub global_inflight: u32,
    pub global_max_inflight: u32,
    /// (clientId, 接口) 当前并发 / 历史最大并发（contract-call）
    ep_inflight: HashMap<(String, &'static str), u32>,
    pub ep_max: HashMap<(String, &'static str), u32>,
    /// 接下来 N 次 execute 对有效会话也返回 100001005（模拟后端高并发下的误判）
    pub flaky_execute: u32,
    /// 接下来 N 个请求返回 HTTP 429（Retry-After: 1）
    pub throttle: u32,
    /// (path, sessionId) 访问记录
    pub seen: Vec<(String, Option<String>)>,
}

pub type Shared = Arc<Mutex<MockState>>;

pub struct Mock {
    pub addr: SocketAddr,
    pub state: Shared,
}

pub async fn start(bind: &str) -> Mock {
    let state: Shared = Arc::default();
    let app = Router::new()
        .route(&format!("{AW}/login"), post(login))
        .route(&format!("{AW}/login/confirm"), post(confirm))
        .route(&format!("{AW}/login/query"), get(query))
        .route(&format!("{AW}/login/logout"), post(logout))
        .route(&format!("{AW}/mpc-wallet/list"), post(wallet_list))
        .route(&format!("{AW}/mpc-wallet/token/list"), post(token_list))
        .route(&format!("{AW}/settings/query"), get(settings))
        .route(&format!("{AW}/trading-limit/query"), get(trading_limit))
        .route(&format!("{AW}/contract-call/preview"), post(cc_preview))
        .route(&format!("{AW}/contract-call/execute"), post(cc_execute))
        .route(&format!("{DEX}/quote"), post(quote))
        .route(&format!("{DEX}/place-order"), post(place_order))
        .route(&format!("{DEX}/batch-query-market-orders"), post(orders))
        .route(&format!("{WD}/mgmt/agent/networks/active"), get(networks))
        .route(&format!("{WD2}/agent/tx-status"), get(tx_status))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mock { addr, state }
}

fn ok(data: Value) -> Response {
    Json(json!({ "code": "000000", "message": null, "data": data })).into_response()
}

fn fail(code: &str, msg: &str) -> Response {
    Json(json!({ "code": code, "message": msg, "data": null })).into_response()
}

fn with_cookie(mut r: Response, sid: &str) -> Response {
    r.headers_mut().append(
        header::SET_COOKIE,
        format!("agentSessionId={sid}; Path=/; HttpOnly").parse().unwrap(),
    );
    r
}

fn sid_of(h: &HeaderMap) -> Option<String> {
    let c = h.get(header::COOKIE)?.to_str().ok()?;
    c.split(';').find_map(|p| p.trim().strip_prefix("agentSessionId=").map(str::to_string))
}

fn client_of(h: &HeaderMap) -> String {
    h.get("agentClientId").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// 校验原 CLI 请求头，并返回已登录会话的 clientId。
fn guard(st: &Shared, h: &HeaderMap, path: &str, need_auth: bool) -> Result<String, Response> {
    if h.get("agentClientType").and_then(|v| v.to_str().ok()) != Some("AGENT_CLI") || client_of(h).is_empty() {
        return Err((StatusCode::BAD_REQUEST, "missing agent headers").into_response());
    }
    let sid = sid_of(h);
    let mut s = st.lock().unwrap();
    s.seen.push((path.to_string(), sid.clone()));
    if s.throttle > 0 {
        s.throttle -= 1;
        return Err((StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")], "too many requests").into_response());
    }
    if !need_auth {
        return Ok(client_of(h));
    }
    match sid.and_then(|x| s.sessions.get(&x).cloned()) {
        Some(c) if c == client_of(h) => Ok(c),
        _ => Err(fail("100001005", "session invalid")),
    }
}

async fn login(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Err(r) = guard(&st, &h, "login", false) {
        return r;
    }
    if b["publicKeyHex"].as_str().map(str::len) != Some(64) || b["isFirstLogin"] != json!(true) {
        return fail("1001002", "bad login body");
    }
    let mut s = st.lock().unwrap();
    s.next += 1;
    let n = s.next;
    let sid = format!("sid-{n}");
    s.sessions.insert(sid.clone(), client_of(&h));
    let expire = super_now() + 60_000;
    with_cookie(
        ok(json!({ "connectionStatus": "UNCONNECTED",
            "qrInfo": { "qrCodeUrl": format!("https://mock.binance/qr/{n}"), "qrCodeId": format!("qr-{n}"), "expireAt": expire } })),
        &sid,
    )
}

async fn confirm(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Err(r) = guard(&st, &h, "confirm", true) {
        return r;
    }
    let id = b["qrCodeId"].as_str().unwrap_or("").to_string();
    let mut s = st.lock().unwrap();
    let c = s.confirms.entry(id).or_default();
    *c += 1;
    ok(json!({ "connectionStatus": if *c >= 2 { "CONNECTED" } else { "CONNECTING" } }))
}

async fn query(State(st): State<Shared>, h: HeaderMap) -> Response {
    let client = match guard(&st, &h, "query", true) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let sid = sid_of(&h).unwrap();
    let r = ok(json!({ "connectionStatus": "CONNECTED", "walletCreateStatus": "CREATED",
        "sessionExpireTime": super_now() + 365 * 86_400_000_i64, "inactiveSignOutTime": super_now() + 48 * 3_600_000_i64 }));
    // 首次 query 时轮换 sessionId（旧 id 失效）
    if !sid.ends_with("-r") {
        let new = format!("{sid}-r");
        let mut s = st.lock().unwrap();
        s.sessions.remove(&sid);
        s.sessions.insert(new.clone(), client);
        return with_cookie(r, &new);
    }
    r
}

async fn logout(State(st): State<Shared>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&st, &h, "logout", true) {
        return r;
    }
    st.lock().unwrap().sessions.remove(&sid_of(&h).unwrap());
    ok(Value::Null)
}

fn addr_for(client: &str) -> String {
    let hex: String = client.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    format!("0x{:0>40}", &hex[..hex.len().min(40)])
}

async fn wallet_list(State(st): State<Shared>, h: HeaderMap) -> Response {
    match guard(&st, &h, "wallet_list", true) {
        Ok(c) => ok(json!([{ "subWalletList": [{ "curve": "secp256k1", "addresses": [
            { "binanceChainId": "56", "address": addr_for(&c) },
            { "binanceChainId": "1", "address": addr_for(&c) } ] }] }])),
        Err(r) => r,
    }
}

async fn token_list(State(st): State<Shared>, h: HeaderMap) -> Response {
    match guard(&st, &h, "token_list", true) {
        Ok(_) => ok(json!({ "tokenList": [
            { "binanceChainId": "56", "contractAddress": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "symbol": "BNB", "balance": "1.25", "price": "600", "decimals": 18 },
            { "binanceChainId": "56", "contractAddress": "0x55d398326f99059ff775485246999027b3197955", "symbol": "USDT", "balance": "320.5", "price": "1", "decimals": 18 },
            { "binanceChainId": "1", "contractAddress": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "symbol": "ETH", "balance": "0.04", "price": "3000", "decimals": 18 } ] })),
        Err(r) => r,
    }
}

async fn settings(State(st): State<Shared>, h: HeaderMap) -> Response {
    match guard(&st, &h, "settings", true) {
        Ok(_) => ok(json!({ "dailyLimit": 50000, "inactiveSignoutDuration": "48h", "devMode": { "enabled": true } })),
        Err(r) => r,
    }
}

async fn trading_limit(State(st): State<Shared>, h: HeaderMap) -> Response {
    match guard(&st, &h, "trading_limit", true) {
        Ok(_) => ok(json!({ "quotaUsed": 12.5, "developerModeQuotaUsed": 0 })),
        Err(r) => r,
    }
}

async fn quote(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Err(r) = guard(&st, &h, "quote", true) {
        return r;
    }
    let amt: f64 = b["amount"].as_str().unwrap_or("0").parse().unwrap_or(0.0);
    ok(json!({ "quoteId": "q-1", "fromCoinSymbol": "BNB", "fromCoinAmount": b["amount"], "toCoinSymbol": "USDT",
        "toCoinAmount": format!("{:.2}", amt * 600.0), "slippage": b["slippage"],
        "feeDetail": { "ratePercent": "0.1", "rateFiatValue": "0.06" }, "gasDetails": { "gasFeeInUsd": "0.03", "gasMode": "MEDIUM" } }))
}

async fn place_order(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    let client = match guard(&st, &h, "place_order", true) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if b["amount"] == "999" {
        return ok(json!({ "code": "351999", "message": "token {{0}} not supported" }));
    }
    {
        let mut s = st.lock().unwrap();
        let n = { let e = s.inflight.entry(client.clone()).or_default(); *e += 1; *e };
        let m = s.max_inflight.entry(client.clone()).or_default();
        *m = (*m).max(n);
        s.global_inflight += 1;
        s.global_max_inflight = s.global_max_inflight.max(s.global_inflight);
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut s = st.lock().unwrap();
    *s.inflight.get_mut(&client).unwrap() -= 1;
    s.global_inflight -= 1;
    s.next += 1;
    ok(json!({ "orderId": format!("ord-{}", s.next), "clientOrderId": "c", "echo": b }))
}

async fn orders(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    match guard(&st, &h, "orders", true) {
        Ok(_) => ok(json!({ "total": 0, "rows": [], "echo": b })),
        Err(r) => r,
    }
}

/// 记录 (clientId, 接口) 并发，并模拟 100ms 处理时间。
fn enter(st: &Shared, client: &str, ep: &'static str) {
    enter_locked(&mut st.lock().unwrap(), client, ep);
}

fn enter_locked(s: &mut MockState, client: &str, ep: &'static str) {
    let n = { let e = s.ep_inflight.entry((client.to_string(), ep)).or_default(); *e += 1; *e };
    let m = s.ep_max.entry((client.to_string(), ep)).or_default();
    *m = (*m).max(n);
}

fn leave(st: &Shared, client: &str, ep: &'static str) {
    *st.lock().unwrap().ep_inflight.get_mut(&(client.to_string(), ep)).unwrap() -= 1;
}

async fn busy(st: &Shared, client: String, ep: &'static str) {
    enter(st, &client, ep);
    tokio::time::sleep(Duration::from_millis(100)).await;
    leave(st, &client, ep);
}

async fn cc_preview(State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    let client = match guard(&st, &h, "cc_preview", true) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if b["inputData"] == "0xdeadbeef" {
        return fail("351805", "Transaction simulation failed: execution reverted");
    }
    let input = b["inputData"].as_str().unwrap_or("").to_string();
    let ms = st.lock().unwrap().preview_ms.get(&input).copied().unwrap_or(100);
    enter(&st, &client, "cc_preview");
    tokio::time::sleep(Duration::from_millis(ms)).await;
    leave(&st, &client, "cc_preview");
    let mut s = st.lock().unwrap();
    // 与真实后端一致：change 为 wei 单位的 JSON 数字
    let change = json!(-10000000000000000_i64);
    s.next += 1;
    let id = format!("req{}", s.next);
    s.previews.insert(id.clone(), input);
    ok(json!({ "requestId": id, "echo": b,
        "parsedTx": { "transactionType": "ContractInteraction" },
        "simulationResult": { "balanceChanges": [ { "contractAddress": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "change": change, "owner": b["from"].as_str().unwrap_or("").to_lowercase(), "tokenType": "Native" } ], "simulationCode": "000000000" },
        "risks": { "addresses": {}, "riskDetails": [], "riskBehaviors": [] },
        "requireConfirmation": false, "expiresAt": super_now() + 300_000 }))
}

/// 记录同一 client 同时在途的 execute 请求数（含被拒的），被拒请求也模拟 10ms 往返。
async fn cc_execute(State(st): State<Shared>, h: HeaderMap, body: Bytes) -> Response {
    let client = match guard(&st, &h, "cc_execute", true) {
        Ok(c) => c,
        Err(r) => return r,
    };
    enter(&st, &client, "cc_exec_req");
    let r = cc_execute_inner(&st, client.clone(), body).await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    leave(&st, &client, "cc_exec_req");
    r
}

async fn cc_execute_inner(st: &Shared, client: String, body: Bytes) -> Response {
    {
        let mut s = st.lock().unwrap();
        if s.flaky_execute > 0 {
            s.flaky_execute -= 1;
            return fail("100001005", "session invalid");
        }
    }
    let b: Value = serde_json::from_slice(&body).unwrap_or_default();
    let id = b["requestId"].as_str().unwrap_or("").to_string();
    let broadcasted = || ok(json!({ "orderId": "cc-1", "status": "BROADCASTED", "txHash": format!("0x{}", "ab".repeat(32)) }));
    let busy_err = || fail("351716", "A transaction to the same address on this network is already in progress.");
    let expired = || fail("351806", "Preview has expired. Please run preview again.");
    let timing = st.lock().unwrap().exec_timing;
    if let Some((lock_ms, total_ms)) = timing {
        // 真实后端时序（实测）：地址锁在响应前释放，requestId 在持锁时即被消耗
        {
            let mut s = st.lock().unwrap();
            if s.ep_inflight.get(&(client.clone(), "cc_execute")).is_some_and(|&n| n > 0) {
                return busy_err();
            }
            let Some(input) = s.previews.remove(&id) else { return expired() };
            s.executed.push(input);
            enter_locked(&mut s, &client, "cc_execute");
            enter_locked(&mut s, &client, "cc_exec_open");
        }
        tokio::time::sleep(Duration::from_millis(lock_ms)).await;
        leave(st, &client, "cc_execute");
        tokio::time::sleep(Duration::from_millis(total_ms - lock_ms)).await;
        leave(st, &client, "cc_exec_open");
        return broadcasted();
    }
    // 与真实后端一致：同一钱包已有 execute 在处理时拒绝（351716），不消耗 preview
    if st.lock().unwrap().ep_inflight.get(&(client.clone(), "cc_execute")).is_some_and(|&n| n > 0) {
        return busy_err();
    }
    busy(st, client, "cc_execute").await;
    let Some(input) = st.lock().unwrap().previews.remove(&id) else { return expired() };
    st.lock().unwrap().executed.push(input);
    broadcasted()
}

async fn networks(State(st): State<Shared>, h: HeaderMap) -> Response {
    match guard(&st, &h, "networks", false) {
        Ok(_) => ok(json!([{ "binanceChainId": "56", "name": "BNB Smart Chain", "simpleName": "BSC", "nativeToken": "BNB" }])),
        Err(r) => r,
    }
}

async fn tx_status(State(st): State<Shared>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    match guard(&st, &h, "tx_status", true) {
        Ok(_) => ok(json!({ "binanceChainId": q.get("binanceChainId"), "txHash": q.get("txHash"), "status": "confirmed", "txTime": super_now() })),
        Err(r) => r,
    }
}

fn super_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}
