//! baw-rs HTTP 客户端（`POST /rpc`）。
//!
//! `Client` 可克隆、内部复用连接池，可在多个任务里并发调用。
//!
//! ```no_run
//! # async fn demo() -> Result<(), baw_client::Error> {
//! use baw_client::{Client, ContractParams};
//! let token = baw_client::read_token(baw_client::default_token_path().unwrap())?;
//! let (client, sessions) = Client::connect("http://127.0.0.1:8787", &token).await?;
//! let s = &sessions.iter().find(|s| s.is_active()).unwrap().id;
//! let r = client
//!     .contract_call(s, &ContractParams::evm("56", "0x55d398326f99059ff775485246999027b3197955", "0", "0x").retry(true))
//!     .await?;
//! println!("{:?} {:?}", r.execute.tx_hash, r.timing);
//! # Ok(()) }
//! ```

mod types;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub use types::*;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 连不上服务、请求被中断等传输层错误
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    /// 响应不是约定的 JSON（如反向代理返回的错误页）
    #[error("unexpected http status {0}")]
    Status(u16),
    /// 服务端返回的错误（含 401 UNAUTHORIZED / 403 跨站 / 400 请求体错误）
    #[error("{0}")]
    Rpc(RpcError),
    #[error("decode: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("timed out")]
    Timeout,
    #[error("session {0} ended in state {1:?}")]
    BadState(String, State),
}

impl Error {
    /// 服务端错误名（`SESSION_EXPIRED` 等），非服务端错误为 None。
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Rpc(e) => Some(&e.code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// 可廉价克隆，所有克隆共享一个连接池。
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    auth: String,
}

/// 默认 token 位置 `~/.baw-rs/token`。
pub fn default_token_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".baw-rs/token"))
}

pub fn read_token(path: impl AsRef<Path>) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(path)?.trim().to_string())
}

#[derive(serde::Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<RpcError>,
}

impl Client {
    /// `base_url` 如 `http://127.0.0.1:8787`。不发请求；不设整体超时（`contract.call` 的 retry 模式可能持续到 preview 过期）。
    pub fn new(base_url: &str, token: &str) -> Result<Client> {
        Ok(Client {
            http: reqwest::Client::builder().build()?,
            url: format!("{}/rpc", base_url.trim_end_matches('/')),
            auth: format!("Bearer {token}"),
        })
    }

    /// 创建客户端并用 `session.list` 校验 token，返回当前全部会话快照。
    pub async fn connect(base_url: &str, token: &str) -> Result<(Client, Vec<SessionInfo>)> {
        let client = Client::new(base_url, token)?;
        let sessions = client.list_sessions().await?;
        Ok((client, sessions))
    }

    /// 通用调用：返回 `result` 原样 JSON。`session` 为会话 id 或 `"all"`。
    pub async fn call(&self, method: &str, session: Option<&str>, params: Value) -> Result<Value> {
        let resp = self
            .http
            .post(&self.url)
            .header(reqwest::header::AUTHORIZATION, &self.auth)
            .json(&json!({ "method": method, "session": session, "params": params }))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let reply: Reply = resp.json().await.map_err(|_| Error::Status(status))?;
        match (reply.ok, reply.error) {
            (true, _) => Ok(reply.result),
            (false, Some(e)) => Err(Error::Rpc(e)),
            (false, None) => Err(Error::Status(status)),
        }
    }

    /// 通用调用并反序列化 `result`。
    pub async fn call_as<T: DeserializeOwned>(&self, method: &str, session: Option<&str>, params: Value) -> Result<T> {
        Ok(serde_json::from_value(self.call(method, session, params).await?)?)
    }

    /// 对全部会话并发执行（`session: "all"`）。
    pub async fn call_all(&self, method: &str, params: Value) -> Result<Vec<PerSession>> {
        self.call_as(method, Some("all"), params).await
    }

    // ---------- 管理 ----------

    pub async fn system_info(&self) -> Result<SystemInfo> {
        self.call_as("system.info", None, json!({})).await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.call_as("session.list", None, json!({})).await
    }

    pub async fn create_session(&self, label: Option<&str>) -> Result<SessionInfo> {
        let params = label.map_or(json!({}), |l| json!({ "label": l }));
        self.call_as("session.create", None, params).await
    }

    pub async fn rename_session(&self, session: &str, label: &str) -> Result<SessionInfo> {
        self.call_as("session.rename", Some(session), json!({ "label": label })).await
    }

    /// `logout = true` 时先向后端登出再删除。
    pub async fn remove_session(&self, session: &str, logout: bool) -> Result<()> {
        self.call("session.remove", Some(session), json!({ "logout": logout })).await.map(|_| ())
    }

    /// 发起扫码登录；随后轮询 `list_sessions`，二维码在 `State::AwaitingScan` 里。
    pub async fn login(&self, session: &str) -> Result<SessionInfo> {
        self.call_as("session.login", Some(session), json!({})).await
    }

    pub async fn cancel_login(&self, session: &str) -> Result<SessionInfo> {
        self.call_as("session.cancelLogin", Some(session), json!({})).await
    }

    pub async fn logout(&self, session: &str) -> Result<SessionInfo> {
        self.call_as("session.logout", Some(session), json!({})).await
    }

    /// 轮询等待会话变为 active（已是 active 时立即返回）；进入 error / expired 或超时则报错。
    pub async fn wait_active(&self, session: &str, timeout: Duration) -> Result<SessionInfo> {
        tokio::time::timeout(timeout, async {
            loop {
                let s = self
                    .list_sessions()
                    .await?
                    .into_iter()
                    .find(|s| s.id == session)
                    .ok_or_else(|| Error::Rpc(RpcError { code: "SESSION_NOT_FOUND".into(), message: session.into(), backend_code: None, request: None }))?;
                match s.state {
                    State::Active { .. } => return Ok(s),
                    State::Error { .. } | State::Expired => return Err(Error::BadState(s.id.clone(), s.state)),
                    _ => tokio::time::sleep(Duration::from_millis(300)).await,
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    // ---------- 钱包 ----------

    pub async fn wallet_status(&self, session: &str) -> Result<Value> {
        self.call("wallet.status", Some(session), json!({})).await
    }

    pub async fn wallet_address(&self, session: &str) -> Result<Vec<Address>> {
        self.call_as("wallet.address", Some(session), json!({})).await
    }

    /// `{tokenList: [...]}`；`chain_id` 为 None 时返回全部链。
    pub async fn wallet_balance(&self, session: &str, chain_id: Option<&str>) -> Result<Value> {
        let params = chain_id.map_or(json!({}), |c| json!({ "chainId": c }));
        self.call("wallet.balance", Some(session), params).await
    }

    pub async fn wallet_settings(&self, session: &str) -> Result<Value> {
        self.call("wallet.settings", Some(session), json!({})).await
    }

    pub async fn wallet_chains(&self, session: &str) -> Result<Value> {
        self.call("wallet.chains", Some(session), json!({})).await
    }

    pub async fn gas_price(&self, session: &str, chain_id: &str) -> Result<Value> {
        self.call("wallet.gasPrice", Some(session), json!({ "chainId": chain_id })).await
    }

    pub async fn tx_lock(&self, session: &str, chain_id: &str) -> Result<Value> {
        self.call("wallet.txLock", Some(session), json!({ "chainId": chain_id })).await
    }

    // ---------- DEX ----------

    pub async fn swap_quote(&self, session: &str, p: &SwapParams) -> Result<Value> {
        self.call("swap.quote", Some(session), serde_json::to_value(p)?).await
    }

    /// 直接市价下单（不需要先报价）。
    pub async fn swap_execute(&self, session: &str, p: &SwapParams) -> Result<Value> {
        self.call("swap.execute", Some(session), serde_json::to_value(p)?).await
    }

    /// `filter` 为 `{orderId}` 或过滤条件对象，见文档 4.3。
    pub async fn swap_orders(&self, session: &str, filter: Value) -> Result<Value> {
        self.call("swap.orders", Some(session), filter).await
    }

    /// `side`：BUY / SELL；`trigger_price`：USD。
    pub async fn limit_place(&self, session: &str, p: &SwapParams, side: &str, trigger_price: &str) -> Result<Value> {
        let mut v = serde_json::to_value(p)?;
        v["side"] = side.into();
        v["triggerPrice"] = trigger_price.into();
        self.call("limit.place", Some(session), v).await
    }

    pub async fn limit_list(&self, session: &str, filter: Value) -> Result<Value> {
        self.call("limit.list", Some(session), filter).await
    }

    pub async fn limit_cancel(&self, session: &str, strategy_id: u64) -> Result<Value> {
        self.call("limit.cancel", Some(session), json!({ "strategyId": strategy_id })).await
    }

    // ---------- 合约调用 ----------

    /// 只模拟；返回含 `requestId`、`expiresAt`、`simulationResult`、`risks` 等。
    pub async fn contract_preview(&self, session: &str, p: &ContractParams) -> Result<Value> {
        let mut v = serde_json::to_value(p)?;
        if let Some(m) = v.as_object_mut() {
            m.remove("retry");
        }
        self.call("contract.preview", Some(session), v).await
    }

    pub async fn contract_execute(&self, session: &str, request_id: &str) -> Result<ExecuteResult> {
        self.call_as("contract.execute", Some(session), json!({ "requestId": request_id })).await
    }

    /// preview 成功后立即 execute，一个请求完成。
    pub async fn contract_call(&self, session: &str, p: &ContractParams) -> Result<ContractCallResult> {
        self.call_as("contract.call", Some(session), serde_json::to_value(p)?).await
    }

    // ---------- 交易 ----------

    pub async fn tx_status(&self, session: &str, tx_hash: &str, chain_id: &str) -> Result<Value> {
        self.call("tx.status", Some(session), json!({ "txHash": tx_hash, "chainId": chain_id })).await
    }

    /// `filter` 见文档 4.5（`kind`、`size`、`nextToken`、`chainIds`、`startTime`、`endTime`）。
    pub async fn tx_history(&self, session: &str, filter: Value) -> Result<Value> {
        self.call("tx.history", Some(session), filter).await
    }

    /// 轮询 `tx.status` 直到 `confirmed` / `failed`，返回最后一次结果。
    pub async fn wait_confirmed(&self, session: &str, tx_hash: &str, chain_id: &str, poll: Duration, timeout: Duration) -> Result<Value> {
        tokio::time::timeout(timeout, async {
            loop {
                let r = self.tx_status(session, tx_hash, chain_id).await?;
                if matches!(r.get("status").and_then(Value::as_str), Some("confirmed" | "failed")) {
                    return Ok(r);
                }
                tokio::time::sleep(poll).await;
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}
