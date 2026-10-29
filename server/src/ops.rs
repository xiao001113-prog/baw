//! 会话级业务操作：参数校验 → 组装请求体 → 调后端。接口定义见 baw-api.md §4–§8。

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    error::{Error, Result},
    session::{ExecTicket, Handoff, Session, str_of},
    transport::{AW, DEX, WD, WD2},
    validate::{self as v, de_chain, de_chain_opt},
};

fn parse<T: DeserializeOwned>(p: Value) -> Result<T> {
    let p = if p.is_null() { json!({}) } else { p };
    serde_json::from_value(p).map_err(|e| Error::InvalidParams(e.to_string()))
}

/// DEX 下单等接口外层成功、`data.code != "000000"` 表示业务失败（§1.3）。
fn biz(d: Value, token: &str) -> Result<Value> {
    match d.get("code").and_then(Value::as_str) {
        Some(c) if c != "000000" => {
            let short = if token.len() > 10 { format!("{}…{}", &token[..6], &token[token.len() - 4..]) } else { token.into() };
            Err(Error::Backend {
                code: c.to_string(),
                message: str_of(&d, "message").replace("{{0}}", &short),
            })
        }
        _ => Ok(d),
    }
}

/// 把 Option 字段只在有值时写入请求体。
fn put(m: &mut Map<String, Value>, k: &str, val: Option<impl Into<Value>>) {
    if let Some(x) = val {
        m.insert(k.to_string(), x.into());
    }
}

pub async fn run(s: &Arc<Session>, method: &str, p: Value) -> Result<Value> {
    match method {
        "wallet.status" => s.refresh_status().await,
        "wallet.address" => Ok(serde_json::to_value(s.refresh_addresses().await?).unwrap()),
        "wallet.balance" => balance(s, parse(p)?).await,
        "wallet.settings" => settings(s).await,
        "wallet.chains" => s.get(&format!("{WD}/mgmt/agent/networks/active"), &[]).await,
        "wallet.gasPrice" => {
            let c: ChainOnly = parse(p)?;
            s.post(&format!("{AW}/blockchain/gasPrice"), json!({ "binanceChainId": c.chain_id })).await
        }
        "wallet.txLock" => {
            let c: ChainOnly = parse(p)?;
            s.post(&format!("{AW}/order/tx-lock-status"), json!({ "binanceChainId": c.chain_id })).await
        }
        "swap.quote" => swap_quote(s, parse(p)?).await,
        "swap.execute" => swap_execute(s, parse(p)?).await,
        "swap.orders" => orders(s, "batch-query-market-orders", parse(p)?).await,
        "limit.place" => limit_place(s, parse(p)?).await,
        "limit.list" => orders(s, "batch-query-limit-orders", parse(p)?).await,
        "limit.cancel" => {
            let c: StrategyOnly = parse(p)?;
            s.post(&format!("{DEX}/cancel-limit-order"), json!({ "strategyId": c.strategy_id })).await
        }
        "contract.preview" => contract_preview(s, parse(p)?).await,
        "contract.call" => {
            // retry 不是 preview 的参数，先取出来；带 requestId 时跳过 preview，其余字段只能是 retry
            let mut p = p;
            let retry = p.as_object_mut().and_then(|m| m.remove("retry")).and_then(|v| v.as_bool()).unwrap_or(false);
            let src = if p.get("requestId").is_some() {
                let c: RequestOnly = parse(p)?;
                v::order_id("requestId", &c.request_id)?;
                CallSource::Request(c.request_id)
            } else {
                CallSource::Preview(parse(p)?)
            };
            contract_call(s, src, retry).await
        }
        "contract.execute" => {
            let c: RequestOnly = parse(p)?;
            v::order_id("requestId", &c.request_id)?;
            s.post(&format!("{AW}/contract-call/execute"), json!({ "requestId": c.request_id })).await
        }
        "tx.status" => {
            let c: TxStatus = parse(p)?;
            v::tx_hash(&c.tx_hash)?;
            s.get(
                &format!("{WD2}/agent/tx-status"),
                &[("txHash", c.tx_hash), ("binanceChainId", c.chain_id)],
            )
            .await
        }
        "tx.history" => history(s, parse(p)?).await,
        _ => Err(Error::UnknownMethod(method.to_string())),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChainOnly {
    #[serde(deserialize_with = "de_chain")]
    chain_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StrategyOnly {
    strategy_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RequestOnly {
    request_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TxStatus {
    tx_hash: String,
    #[serde(deserialize_with = "de_chain")]
    chain_id: String,
}

// ---------- 钱包 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Balance {
    #[serde(default, deserialize_with = "de_chain_opt")]
    chain_id: Option<String>,
}

async fn balance(s: &Session, p: Balance) -> Result<Value> {
    let d = s.post(&format!("{AW}/mpc-wallet/token/list"), json!({})).await?;
    let list = d.get("tokenList").and_then(Value::as_array).cloned().unwrap_or_default();
    let list: Vec<Value> = match p.chain_id {
        Some(c) => list.into_iter().filter(|t| str_of(t, "binanceChainId") == c).collect(),
        None => list,
    };
    Ok(json!({ "tokenList": list }))
}

async fn settings(s: &Session) -> Result<Value> {
    let (settings, limit) = (format!("{AW}/settings/query"), format!("{AW}/trading-limit/query"));
    let (a, b) = tokio::join!(s.get(&settings, &[]), s.get(&limit, &[]));
    Ok(json!({ "settings": a?, "tradingLimit": b? }))
}

// ---------- DEX ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Swap {
    #[serde(deserialize_with = "de_chain")]
    chain_id: String,
    from_token: String,
    to_token: String,
    /// fromToken 的人类可读数量
    amount: String,
    #[serde(default)]
    slippage: Option<String>,
    #[serde(default)]
    mev: Option<bool>,
    #[serde(default)]
    gas_level: Option<String>,
}

impl Swap {
    fn check(&self) -> Result<String> {
        v::chain(&self.chain_id)?;
        v::address("fromToken", &self.chain_id, &self.from_token)?;
        v::address("toToken", &self.chain_id, &self.to_token)?;
        if self.from_token.eq_ignore_ascii_case(&self.to_token) {
            return Err(Error::InvalidParams("fromToken and toToken must differ".into()));
        }
        v::amount("amount", &self.amount)?;
        v::slippage(self.slippage.as_deref().unwrap_or("auto"))
    }
}

async fn swap_quote(s: &Session, p: Swap) -> Result<Value> {
    let slippage = p.check()?;
    let d = s
        .post(
            &format!("{DEX}/quote"),
            json!({
                "binanceChainId": p.chain_id, "fromToken": p.from_token, "toToken": p.to_token,
                "amount": p.amount, "slippage": slippage,
            }),
        )
        .await?;
    biz(d, &p.to_token)
}

async fn swap_execute(s: &Session, p: Swap) -> Result<Value> {
    let slippage = p.check()?;
    let mut body = json!({
        "binanceChainId": p.chain_id, "fromToken": p.from_token, "toToken": p.to_token,
        "amount": p.amount, "slippage": slippage, "mev": v::mev(&p.chain_id, p.mev),
    });
    if !v::is_solana(&p.chain_id) || p.gas_level.is_some() {
        body["gasLevel"] = v::gas_level(p.gas_level.as_deref())?.into();
    }
    let d = s.post(&format!("{DEX}/place-order"), body).await?;
    biz(d, &p.to_token)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LimitPlace {
    #[serde(deserialize_with = "de_chain")]
    chain_id: String,
    from_token: String,
    to_token: String,
    amount: String,
    #[serde(default)]
    slippage: Option<String>,
    #[serde(default)]
    mev: Option<bool>,
    #[serde(default)]
    gas_level: Option<String>,
    side: String,
    trigger_price: String,
}

async fn limit_place(s: &Session, p: LimitPlace) -> Result<Value> {
    let side = p.side.to_ascii_uppercase();
    if side != "BUY" && side != "SELL" {
        return Err(Error::InvalidParams("side must be BUY or SELL".into()));
    }
    let w = Swap {
        chain_id: p.chain_id,
        from_token: p.from_token,
        to_token: p.to_token,
        amount: p.amount,
        slippage: p.slippage,
        mev: p.mev,
        gas_level: p.gas_level,
    };
    let slippage = w.check()?;
    let d = s
        .post(
            &format!("{DEX}/place-limit-order"),
            json!({
                "binanceChainId": w.chain_id, "fromToken": w.from_token, "toToken": w.to_token,
                "amount": w.amount, "slippage": slippage, "side": side,
                "triggerPrice": v::trigger_price(&p.trigger_price)?,
                "mev": v::mev(&w.chain_id, w.mev), "gasLevel": v::gas_level(w.gas_level.as_deref())?,
            }),
        )
        .await?;
    biz(d, &w.to_token)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Orders {
    #[serde(default)]
    order_id: Option<String>,
    #[serde(default)]
    strategy_id: Option<u64>,
    #[serde(default, deserialize_with = "de_chain_opt")]
    chain_id: Option<String>,
    #[serde(default)]
    status_list: Option<Vec<String>>,
    #[serde(default)]
    from_token_address: Option<String>,
    #[serde(default)]
    to_token_address: Option<String>,
    #[serde(default)]
    start_time: Option<i64>,
    #[serde(default)]
    end_time: Option<i64>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
}

async fn orders(s: &Session, endpoint: &str, p: Orders) -> Result<Value> {
    let body = if let Some(id) = &p.order_id {
        v::order_id("orderId", id)?;
        json!({ "orderId": id, "page": 1, "pageSize": 1 })
    } else if let Some(id) = p.strategy_id {
        json!({ "strategyId": id, "page": 1, "pageSize": 1 })
    } else {
        let (page, size) = (p.page.unwrap_or(1), p.page_size.unwrap_or(20));
        v::page(page, size)?;
        let mut m = Map::new();
        put(&mut m, "binanceChainId", p.chain_id);
        put(&mut m, "statusList", p.status_list);
        put(&mut m, "fromTokenAddress", p.from_token_address);
        put(&mut m, "toTokenAddress", p.to_token_address);
        put(&mut m, "startTime", p.start_time);
        put(&mut m, "endTime", p.end_time);
        m.insert("page".into(), page.into());
        m.insert("pageSize".into(), size.into());
        m.insert("sort".into(), "DESC".into());
        Value::Object(m)
    };
    s.post(&format!("{DEX}/{endpoint}"), body).await
}

// ---------- contract-call ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContractPreview {
    #[serde(deserialize_with = "de_chain")]
    chain_id: String,
    /// 缺省取本会话在该链上的地址
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    input_data: Option<String>,
    #[serde(default)]
    unsigned_tx: Option<String>,
    #[serde(default)]
    gas_limit: Option<u64>,
}

async fn contract_preview(s: &Session, p: ContractPreview) -> Result<Value> {
    v::chain(&p.chain_id)?;
    let from = match p.from {
        Some(f) => f,
        None => wallet_address(s, &p.chain_id).await?,
    };
    let mut m = Map::new();
    m.insert("binanceChainId".into(), p.chain_id.clone().into());
    if v::is_solana(&p.chain_id) {
        let tx = p.unsigned_tx.ok_or_else(|| Error::InvalidParams("unsignedTx is required on Solana".into()))?;
        m.insert("from".into(), from.into());
        m.insert("unsignedTx".into(), tx.into());
    } else {
        v::address("from", &p.chain_id, &from)?;
        let to = p.to.ok_or_else(|| Error::InvalidParams("to is required on EVM chains".into()))?;
        v::address("to", &p.chain_id, &to)?;
        if let Some(val) = &p.value {
            v::wei(val)?;
        }
        if let Some(d) = &p.input_data {
            v::calldata(d)?;
        }
        if let Some(g) = p.gas_limit {
            v::gas_limit(g)?;
        }
        m.insert("from".into(), from.into());
        m.insert("to".into(), to.into());
        put(&mut m, "value", p.value);
        put(&mut m, "inputData", p.input_data);
        put(&mut m, "gasLimit", p.gas_limit);
    }
    let body = Value::Object(m);
    s.post(&format!("{AW}/contract-call/preview"), body.clone()).await.map_err(|e| match e {
        Error::Backend { .. } => Error::WithRequest(Box::new(e), body),
        e => e,
    })
}

/// contract.call 的交易来源：现场 preview，或调用方传入的 requestId（之前 contract.preview 得到的）。
enum CallSource {
    Preview(ContractPreview),
    Request(String),
}

/// 返回 (preview 结果，传入 requestId 时为 null；requestId)。
async fn prepare(s: &Session, src: CallSource) -> Result<(Value, String)> {
    match src {
        CallSource::Preview(p) => {
            let pv = contract_preview(s, p).await?;
            let id = request_id(&pv)?;
            Ok((pv, id))
        }
        CallSource::Request(id) => Ok((Value::Null, id)),
    }
}

/// 外部程序用：预览成功即执行，中间不停下来等确认。
/// 默认按调用顺序上链（见 `ordered_call`）：preview 并行，execute 按到达顺序接力。
/// `retry: true`（可选，默认 false）：不保证顺序，同会话最多 3 个 execute 请求同时在途；
/// 被后端以 351716 拒绝时等 20ms 后复用同一 requestId 重试。
/// `timing` 给出各阶段毫秒数：preview / 等前一笔 / execute（含重试），以及 execute 尝试次数。
/// 传入 `requestId` 时跳过 preview（`preview` 返回 null），用这个 requestId 走同样的执行流程。
async fn contract_call(s: &Arc<Session>, src: CallSource, retry: bool) -> Result<Value> {
    if !retry {
        let ticket = s.exec_ticket();
        let tag = match &src {
            CallSource::Preview(p) => p.input_data.as_deref().unwrap_or(""),
            CallSource::Request(id) => id,
        };
        tracing::info!(session = %s.id, data = &tag[tag.len().saturating_sub(8)..], "contract.call queued");
        let s = s.clone();
        // 独立任务：调用方断开也会走完并把接力交给下一笔，不会卡住后面的交易
        return tokio::spawn(async move { ordered_call(&s, src, ticket).await })
            .await
            .map_err(|e| Error::Internal(e.to_string()))?;
    }
    let t = Instant::now();
    let (preview, id) = prepare(s, src).await?;
    let preview_ms = t.elapsed().as_millis() as u64;
    let path = format!("{AW}/contract-call/execute");
    let body = json!({ "requestId": id });
    let deadline = preview_deadline(&preview);
    let t = Instant::now();
    let mut tries = 0;
    let execute = loop {
        tries += 1;
        let r = {
            let _slot = s.exec_slots.acquire().await.expect("semaphore never closed");
            s.post(&path, body.clone()).await
        };
        if !is_code(&r, "351716") || crate::session::now_ms() >= deadline {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    Ok(json!({
        "preview": preview, "execute": execute?,
        "timing": { "previewMs": preview_ms, "waitMs": 0, "executeMs": t.elapsed().as_millis() as u64, "executeTries": tries },
    }))
}

/// 前一笔被接受的请求发出后，隔多久开始发下一笔
const ORDER_START_AFTER: Duration = Duration::from_millis(200);
/// 下一笔重试的发送间隔与同时在途上限
const ORDER_RETRY_EVERY: Duration = Duration::from_millis(30);
const ORDER_MAX_INFLIGHT: usize = 2;
/// execute 请求在途超过此时长视为已被后端接受（实测 351716 在 126～166ms 内返回，成功约 400～680ms）
const ORDER_ACCEPTED_AFTER: Duration = Duration::from_millis(200);

fn request_id(preview: &Value) -> Result<String> {
    match str_of(preview, "requestId") {
        "" => Err(Error::Internal("preview returned no requestId".into())),
        id => Ok(id.to_string()),
    }
}

/// preview 过期时刻（无 expiresAt 或传入 requestId 时为 10 秒后）
fn preview_deadline(preview: &Value) -> i64 {
    preview.get("expiresAt").and_then(Value::as_i64).unwrap_or(crate::session::now_ms() + 10_000)
}

fn is_code<T>(r: &Result<T>, code: &str) -> bool {
    matches!(r, Err(e) if e.backend_code() == Some(code))
}

/// 前一笔已完成（发送端被丢弃也算完成）。
fn head_done(head: &Option<Handoff>) -> bool {
    head.as_ref().is_none_or(|h| *h.done.borrow() || h.done.has_changed().is_err())
}

/// 顺序执行：nonce 由后端按 execute 到达顺序分配（ARCHITECTURE.md §7 实测），所以只要后一笔
/// 在前一笔被接受之后才被接受，上链顺序就等于调用顺序。
/// - 取号在 preview 之前，顺序 = 请求到达服务端的顺序；preview 各自并行；
/// - 拿到前一笔的接力（前一笔已被接受）后，在它被接受的请求发出 200ms 后开始发，
///   每 30ms 一次、最多 2 个在途，351716 继续重试；
/// - 某次请求在途超过 200ms 视为已被接受，停止再发；它返回 351716 说明判断错了，恢复重试；
/// - 已被接受且前一笔已返回时晋升，把接力交给下一笔；本笔失败（未被接受）则把前一笔的接力原样转交。
/// - 已被接受后其他请求返回的 351806 表示 requestId 已被消耗，结果以被接受的那次为准。
async fn ordered_call(s: &Session, src: CallSource, (prev, next): ExecTicket) -> Result<Value> {
    let t = Instant::now();
    let prepared = prepare(s, src).await;
    let preview_ms = t.elapsed().as_millis() as u64;
    let queued = Instant::now();
    let mut head = match prev {
        Some(rx) => rx.await.ok().flatten(),
        None => None,
    };
    let (preview, id) = match prepared {
        Ok(x) => x,
        Err(e) => {
            let _ = next.send(head);
            return Err(e);
        }
    };
    if let Some(h) = &head {
        tokio::time::sleep_until((h.accepted_at + ORDER_START_AFTER).into()).await;
    }
    let wait_ms = queued.elapsed().as_millis() as u64;

    let path = format!("{AW}/contract-call/execute");
    let body = json!({ "requestId": id });
    let deadline = preview_deadline(&preview);
    let (done_tx, done_rx) = watch::channel(false);
    let mut next = Some(next);
    let mut inflight = FuturesUnordered::new();
    let mut sent: HashMap<u32, Instant> = HashMap::new();
    let (mut tries, mut accepted_at, mut next_send) = (0u32, None::<Instant>, Instant::now());
    let (mut success, mut hard_err, mut soft_err) = (None, None, None);
    let t = Instant::now();
    loop {
        if accepted_at.is_none() {
            accepted_at = sent.values().copied().filter(|t0| t0.elapsed() >= ORDER_ACCEPTED_AFTER).min();
        }
        if let Some(at) = accepted_at
            && next.is_some()
            && head_done(&head)
        {
            let _ = next.take().unwrap().send(Some(Handoff { accepted_at: at, done: done_rx.clone() }));
        }
        if success.is_some() {
            break;
        }
        // 出错后不再发，但要等在途请求返回：其中可能有已被接受的那次
        let can_send = accepted_at.is_none() && hard_err.is_none() && crate::session::now_ms() < deadline;
        if can_send && sent.len() < ORDER_MAX_INFLIGHT && Instant::now() >= next_send {
            tries += 1;
            let (n, path, body) = (tries, &path, body.clone());
            sent.insert(n, Instant::now());
            inflight.push(async move { (n, s.post(path, body).await) });
            next_send = Instant::now() + ORDER_RETRY_EVERY;
            continue;
        }
        if sent.is_empty() && !can_send {
            break;
        }
        // 下一个定时点：可以再发 / 最早在途请求满 200ms
        let mut wake = None::<Instant>;
        if can_send && sent.len() < ORDER_MAX_INFLIGHT {
            wake = Some(next_send);
        }
        if accepted_at.is_none()
            && let Some(t0) = sent.values().min()
        {
            let w = *t0 + ORDER_ACCEPTED_AFTER;
            wake = Some(wake.map_or(w, |x| x.min(w)));
        }
        let waiting_head = accepted_at.is_some() && next.is_some() && !head_done(&head);
        tokio::select! {
            Some((n, r)) = inflight.next() => {
                let at = sent.remove(&n);
                match r {
                    Ok(v) => {
                        accepted_at = accepted_at.or(at);
                        success = Some(v);
                    }
                    Err(e) if e.backend_code() == Some("351716") => {
                        if accepted_at.is_some() && accepted_at == at {
                            tracing::warn!(session = %s.id, "execute held >200ms then rejected with 351716; resuming retries");
                            accepted_at = None;
                        }
                        soft_err = Some(e);
                    }
                    // 已被接受时：requestId 已被另一次请求消耗；否则是 preview 真的过期了
                    Err(e) if e.backend_code() == Some("351806") && (accepted_at.is_some() || !sent.is_empty()) => {}
                    Err(e) => hard_err = Some(e),
                }
            }
            _ = async { tokio::time::sleep_until(wake.unwrap().into()).await }, if wake.is_some() => {}
            _ = async { let _ = head.as_mut().unwrap().done.changed().await; }, if waiting_head => {}
        }
    }
    let _ = done_tx.send(true);
    if let Some(n) = next.take() {
        // 本笔没被接受：前一笔仍是在途的队首
        let _ = n.send(match accepted_at {
            Some(at) => Some(Handoff { accepted_at: at, done: done_rx }),
            None => head,
        });
    }
    let execute = match (success, hard_err, soft_err) {
        (Some(v), ..) => Ok(v),
        (None, Some(e), _) | (None, None, Some(e)) => Err(e),
        (None, None, None) => Err(Error::Internal("execute was never sent".into())),
    };
    Ok(json!({
        "preview": preview, "execute": execute?,
        "timing": { "previewMs": preview_ms, "waitMs": wait_ms, "executeMs": t.elapsed().as_millis() as u64, "executeTries": tries },
    }))
}

async fn wallet_address(s: &Session, chain: &str) -> Result<String> {
    if let Some(a) = s.address_for(chain) {
        return Ok(a);
    }
    s.refresh_addresses().await?;
    s.address_for(chain).ok_or_else(|| Error::InvalidParams(format!("no wallet address on chain {chain}")))
}

// ---------- 交易历史 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct History {
    /// pending | confirmed（默认 confirmed）
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    size: Option<u32>,
    #[serde(default)]
    next_token: Option<String>,
    #[serde(default)]
    chain_ids: Option<Vec<String>>,
    #[serde(default)]
    start_time: Option<i64>,
    #[serde(default)]
    end_time: Option<i64>,
}

async fn history(s: &Session, p: History) -> Result<Value> {
    let path = match p.kind.as_deref().unwrap_or("confirmed") {
        "pending" => "tx-history-pending",
        "confirmed" => "tx-history-confirm",
        k => return Err(Error::InvalidParams(format!("invalid kind: {k}"))),
    };
    let size = p.size.unwrap_or(20);
    v::page(1, size)?;
    let start = p.start_time.unwrap_or_else(|| crate::session::now_ms() - 90 * 86_400_000);
    let q = [
        ("hideRisk", "true".to_string()),
        ("hideLowValue", "true".to_string()),
        ("size", size.to_string()),
        ("startTime", start.to_string()),
        ("endTime", p.end_time.map(|t| t.to_string()).unwrap_or_default()),
        ("binanceChainIds", p.chain_ids.map(|c| c.join(",")).unwrap_or_default()),
        ("nextToken", p.next_token.unwrap_or_default()),
    ];
    s.get(&format!("{WD2}/agent/{path}"), &q).await
}
