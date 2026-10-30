//! 单个钱包会话：凭据、状态机、扫码登录、操作串行化。
//!
//! 并发模型：
//! - 不同会话之间完全并行；
//! - 同一会话内只读请求并行，资金类操作（下单 / 执行 / 撤单）经 `op_lock` 串行，
//!   避免同一钱包并发提交交易撞上后端的 tx-lock。

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use k256::{SecretKey, elliptic_curve::sec1::ToEncodedPoint};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    error::{Error, Result, WireError},
    store::{StoredSession, random_bytes},
    transport::{AW, Creds, Reply, Transport},
};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum State {
    SignedOut,
    /// 等待 Binance App 扫码。
    AwaitingScan {
        qr_code_url: String,
        qr_svg: String,
        pairing_code: String,
        expire_at: i64,
    },
    /// 已扫码，等待确认 / 钱包创建；或启动时正在校验已保存的会话。
    Connecting,
    Active {
        session_expire_time: Option<i64>,
        inactive_sign_out_time: Option<i64>,
    },
    Expired,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub binance_chain_id: String,
    pub address: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastOp {
    pub method: String,
    pub ok: bool,
    pub at: i64,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

/// 会话快照（`session.list` 等返回）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub label: String,
    pub state: State,
    pub created_at: i64,
    /// 正在执行 / 排队中的操作数。
    pub inflight: u32,
    pub addresses: Vec<Address>,
    pub last_op: Option<LastOp>,
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll: Duration,
    pub login_timeout: Duration,
}

struct Inner {
    label: String,
    client_id: String,
    session_id: Option<String>,
    /// sessionId 已"提交"（登录完成），此后轮换出的新 id 立即落盘。
    committed: bool,
    state: State,
    created_at: i64,
    addresses: Vec<Address>,
    last_op: Option<LastOp>,
    /// 最近一次 100001005 复核确认有效的时间
    verified_at: Option<Instant>,
}

pub struct Session {
    pub id: String,
    transport: Arc<Transport>,
    /// 通知管理器写盘
    persist_tx: mpsc::UnboundedSender<()>,
    timing: Timing,
    inner: Mutex<Inner>,
    op_lock: tokio::sync::Mutex<()>,
    /// 100001005 复核串行化
    verify_lock: tokio::sync::Mutex<()>,
    /// contract.call retry 模式下同时在途的 execute 请求上限
    pub exec_slots: tokio::sync::Semaphore,
    /// contract.call 顺序执行链的队尾：最后一笔交给下一笔的接力接收端
    exec_tail: Mutex<Option<oneshot::Receiver<Option<Handoff>>>>,
    inflight: AtomicU32,
    login_task: Mutex<Option<JoinHandle<()>>>,
}

/// 顺序执行链中前一笔交给后一笔的接力：前一笔被后端接受的那次 execute 的发出时刻，及其完成信号。
/// 接力内容为 None 表示前面没有在途的交易。
pub struct Handoff {
    pub accepted_at: Instant,
    pub done: watch::Receiver<bool>,
}

/// (前一笔的接力接收端, 交给后一笔的发送端)
pub type ExecTicket = (Option<oneshot::Receiver<Option<Handoff>>>, oneshot::Sender<Option<Handoff>>);

/// 同一会话 retry 模式下最多同时发出的 execute 请求数
pub const EXEC_CONCURRENCY: usize = 3;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Session {
    pub fn new(stored: StoredSession, transport: Arc<Transport>, persist_tx: mpsc::UnboundedSender<()>, timing: Timing) -> Arc<Self> {
        let committed = stored.session_id.is_some();
        Arc::new(Session {
            id: stored.id,
            transport,
            persist_tx,
            timing,
            inner: Mutex::new(Inner {
                label: stored.label,
                client_id: stored.client_id,
                session_id: stored.session_id,
                committed,
                state: if committed { State::Connecting } else { State::SignedOut },
                created_at: stored.created_at,
                addresses: vec![],
                last_op: None,
                verified_at: None,
            }),
            op_lock: tokio::sync::Mutex::new(()),
            verify_lock: tokio::sync::Mutex::new(()),
            exec_slots: tokio::sync::Semaphore::new(EXEC_CONCURRENCY),
            exec_tail: Mutex::new(None),
            inflight: AtomicU32::new(0),
            login_task: Mutex::new(None),
        })
    }

    pub fn info(&self) -> SessionInfo {
        let i = self.inner.lock().unwrap();
        SessionInfo {
            id: self.id.clone(),
            label: i.label.clone(),
            state: i.state.clone(),
            created_at: i.created_at,
            inflight: self.inflight.load(Ordering::Relaxed),
            addresses: i.addresses.clone(),
            last_op: i.last_op.clone(),
        }
    }

    pub fn stored(&self) -> StoredSession {
        let i = self.inner.lock().unwrap();
        StoredSession {
            id: self.id.clone(),
            label: i.label.clone(),
            client_id: i.client_id.clone(),
            session_id: if i.committed { i.session_id.clone() } else { None },
            created_at: i.created_at,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.inner.lock().unwrap().state, State::Active { .. })
    }

    pub fn rename(&self, label: String) {
        self.inner.lock().unwrap().label = label;
        self.persist();
    }

    pub fn address_for(&self, chain_id: &str) -> Option<String> {
        let i = self.inner.lock().unwrap();
        i.addresses.iter().find(|a| a.binance_chain_id == chain_id).map(|a| a.address.clone())
    }

    fn persist(&self) {
        let _ = self.persist_tx.send(());
    }

    fn set_state(&self, state: State) {
        self.inner.lock().unwrap().state = state;
    }

    pub fn require_active(&self) -> Result<()> {
        match self.inner.lock().unwrap().state {
            State::Active { .. } => Ok(()),
            State::Expired => Err(Error::SessionExpired),
            _ => Err(Error::NotLoggedIn),
        }
    }

    // ---------- HTTP ----------

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(path, Some(&body), &[]).await
    }

    pub async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.call(path, None, query).await
    }

    /// 发请求并处理 sessionId 轮换与失效：
    /// - 会话已判失效时本地直接失败，不再发不带 cookie 的请求；
    /// - 已登录会话收到 100001005 时先用 login/query 复核：仍有效则重发一次（被拒的请求后端未执行），
    ///   确认无效才判失效；复核本身出网络错误时不判失效，原样返回错误。
    async fn call(&self, path: &str, body: Option<&Value>, query: &[(&str, String)]) -> Result<Value> {
        let mut verified = false;
        loop {
            let (cid, sid, committed) = {
                let i = self.inner.lock().unwrap();
                if matches!(i.state, State::Expired) {
                    return Err(Error::SessionExpired);
                }
                (i.client_id.clone(), i.session_id.clone(), i.committed)
            };
            let creds = Creds { client_id: &cid, session_id: sid.as_deref() };
            let r = match body {
                Some(b) => self.transport.post(path, b.clone(), &creds).await,
                None => self.transport.get(path, query, &creds).await,
            };
            let result = self.absorb(path, r);
            let Err(e) = &result else { return result };
            if e.backend_code() != Some("100001005") {
                return result;
            }
            let api = path.strip_prefix("/bapi/defi/").unwrap_or(path);
            tracing::warn!(session = %self.id, api, verified, inflight = self.inflight.load(Ordering::Relaxed), "backend 100001005 (session invalid)");
            if !committed {
                self.mark_expired();
                return Err(Error::SessionExpired);
            }
            if verified {
                return result;
            }
            match self.verify_alive(sid.as_deref()).await {
                Some(true) => verified = true,
                Some(false) => return Err(Error::SessionExpired),
                None => return result,
            }
        }
    }

    /// 复核会话是否仍有效：Some(true) 有效、Some(false) 已失效（并标记）、None 无法判断。
    /// 并发的复核串行进行，短时间内复用上一次"有效"的结论，避免几十个请求各自去查。
    async fn verify_alive(&self, sent: Option<&str>) -> Option<bool> {
        let _g = self.verify_lock.lock().await;
        {
            let i = self.inner.lock().unwrap();
            if matches!(i.state, State::Expired) {
                return Some(false);
            }
            if i.session_id.as_deref() != sent || i.verified_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                return Some(true);
            }
        }
        let (cid, sid) = {
            let i = self.inner.lock().unwrap();
            (i.client_id.clone(), i.session_id.clone())
        };
        let path = format!("{AW}/login/query");
        let creds = Creds { client_id: &cid, session_id: sid.as_deref() };
        let r = self.transport.get(&path, &[], &creds).await;
        let alive = match self.absorb(&path, r) {
            Ok(q) => Some(str_of(&q, "connectionStatus") != "UNCONNECTED"),
            Err(e) if e.backend_code() == Some("100001005") => Some(false),
            Err(_) => None,
        };
        tracing::warn!(session = %self.id, ?alive, "verified session after 100001005");
        match alive {
            Some(true) => self.inner.lock().unwrap().verified_at = Some(Instant::now()),
            Some(false) => self.mark_expired(),
            None => {}
        }
        alive
    }

    /// 吸收响应里轮换出的 sessionId。
    fn absorb(&self, path: &str, r: Reply) -> Result<Value> {
        if let Some(new) = r.rotated_session_id {
            let persist = {
                let mut i = self.inner.lock().unwrap();
                let changed = i.session_id.as_deref() != Some(new.as_str());
                if changed {
                    let api = path.strip_prefix("/bapi/defi/").unwrap_or(path);
                    tracing::info!(session = %self.id, api, inflight = self.inflight.load(Ordering::Relaxed), "sessionId rotated");
                }
                i.session_id = Some(new);
                changed && i.committed
            };
            // 原 CLI 只在登录完成时写盘，运行中轮换的新 id 会丢；这里收到即写（baw-api.md §1.4）。
            if persist {
                self.persist();
            }
        }
        r.result
    }

    fn mark_expired(&self) {
        {
            let mut i = self.inner.lock().unwrap();
            i.session_id = None;
            i.committed = false;
            i.state = State::Expired;
        }
        self.persist();
    }

    // ---------- 操作跟踪 ----------

    /// 包装一次对外操作：计入 inflight、资金类操作串行、记录 last_op。
    pub async fn track<T>(&self, method: &str, mutating: bool, fut: impl Future<Output = Result<T>>) -> Result<T> {
        // 调用方断开时这个 future 会被直接丢弃，所以用 Drop 减计数
        struct Inflight<'a>(&'a AtomicU32);
        impl Drop for Inflight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.inflight.fetch_add(1, Ordering::Relaxed);
        let inflight = Inflight(&self.inflight);
        let started = Instant::now();
        let result = if mutating { self.serial(fut).await } else { fut.await };
        drop(inflight);
        let op = LastOp {
            method: method.to_string(),
            ok: result.is_ok(),
            at: now_ms(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: result.as_ref().err().map(Error::to_wire),
        };
        self.inner.lock().unwrap().last_op = Some(op);
        result
    }

    /// contract.call 顺序执行取号：按调用顺序把各笔串成一条接力链。
    pub fn exec_ticket(&self) -> ExecTicket {
        let (tx, rx) = oneshot::channel();
        let prev = self.exec_tail.lock().unwrap().replace(rx);
        (prev, tx)
    }

    /// 同会话资金类提交串行（后端拒绝同钱包并发提交，351716）。
    pub async fn serial<T>(&self, fut: impl Future<Output = T>) -> T {
        let _guard = self.op_lock.lock().await;
        fut.await
    }

    // ---------- 登录 / 状态 ----------

    pub fn start_login(self: &Arc<Self>) -> Result<()> {
        let mut slot = self.login_task.lock().unwrap();
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return Err(Error::InvalidParams("login already in progress".into()));
        }
        let me = self.clone();
        *slot = Some(tokio::spawn(async move {
            if let Err(e) = me.login_flow().await {
                tracing::warn!(session = %me.id, "login failed: {e}");
                {
                    let mut i = me.inner.lock().unwrap();
                    if !i.committed {
                        i.session_id = None;
                    }
                }
                me.set_state(State::Error { message: e.to_string() });
            }
        }));
        Ok(())
    }

    pub fn cancel_login(&self) {
        if let Some(h) = self.login_task.lock().unwrap().take() {
            h.abort();
        }
        let restore = {
            let i = self.inner.lock().unwrap();
            matches!(i.state, State::AwaitingScan { .. } | State::Connecting)
        };
        if restore {
            self.set_state(State::SignedOut);
        }
    }

    /// 扫码登录流程，见 baw-api.md §3。
    async fn login_flow(&self) -> Result<()> {
        self.set_state(State::Connecting);
        let sk = SecretKey::from_slice(&random_bytes::<32>()).map_err(|e| Error::Internal(e.to_string()))?;
        let point = sk.public_key().to_encoded_point(true);
        let pk_hex = hex::encode(&point.as_bytes()[1..]);
        let pairing_code = format!("{}{}", &pk_hex[..3], &pk_hex[pk_hex.len() - 3..]);

        let os = self.transport.device().os.clone();
        let d = self
            .post(&format!("{AW}/login"), json!({ "isFirstLogin": true, "os": os, "publicKeyHex": pk_hex }))
            .await?;

        if str_of(&d, "connectionStatus") != "CONNECTED" {
            let qr = d.get("qrInfo").ok_or_else(|| Error::Login("login response without qrInfo".into()))?;
            let qr_code_url = str_of(qr, "qrCodeUrl").to_string();
            let qr_code_id = str_of(qr, "qrCodeId").to_string();
            let expire_at = qr.get("expireAt").and_then(Value::as_i64).unwrap_or(now_ms() + 120_000);
            self.set_state(State::AwaitingScan {
                qr_svg: qr_svg(&qr_code_url),
                qr_code_url,
                pairing_code,
                expire_at,
            });
            loop {
                tokio::time::sleep(self.timing.poll).await;
                if now_ms() > expire_at {
                    return Err(Error::Login("QR code expired".into()));
                }
                let c = match self.post(&format!("{AW}/login/confirm"), json!({ "qrCodeId": qr_code_id })).await {
                    Err(e) if e.backend_code() == Some("351701") => {
                        return Err(Error::Login("sign-in rejected in Binance App".into()));
                    }
                    r => r?,
                };
                if str_of(&c, "connectionStatus") == "CONNECTED" {
                    break;
                }
            }
            self.set_state(State::Connecting);
        }

        let deadline = Instant::now() + self.timing.login_timeout;
        let q = loop {
            let q = self.get(&format!("{AW}/login/query"), &[]).await?;
            if str_of(&q, "walletCreateStatus") == "CREATED" {
                break q;
            }
            if str_of(&q, "connectionStatus") == "UNCONNECTED" {
                return Err(Error::Login("session expired during sign-in".into()));
            }
            if Instant::now() > deadline {
                return Err(Error::Login("timed out waiting for wallet creation".into()));
            }
            tokio::time::sleep(self.timing.poll).await;
        };

        {
            let mut i = self.inner.lock().unwrap();
            i.committed = true;
            i.state = active_from(&q);
        }
        self.persist();
        let _ = self.refresh_addresses().await;
        Ok(())
    }

    /// 用 login/query 校验会话（启动时、手动刷新）。
    pub async fn refresh_status(&self) -> Result<Value> {
        let has_sid = self.inner.lock().unwrap().session_id.is_some();
        if !has_sid {
            return Err(Error::NotLoggedIn);
        }
        let q = self.get(&format!("{AW}/login/query"), &[]).await?;
        if str_of(&q, "connectionStatus") == "UNCONNECTED" {
            self.mark_expired();
            return Err(Error::SessionExpired);
        }
        let need_addresses = {
            let mut i = self.inner.lock().unwrap();
            i.state = active_from(&q);
            i.addresses.is_empty()
        };
        if need_addresses {
            let _ = self.refresh_addresses().await;
        }
        Ok(q)
    }

    /// 保活：定时查一次余额，既刷新 sessionId 的无操作登出时间，也让共享连接池保持热连接。
    pub async fn keepalive(&self) -> Result<()> {
        self.post(&format!("{AW}/mpc-wallet/token/list"), json!({})).await.map(|_| ())
    }

    pub async fn refresh_addresses(&self) -> Result<Vec<Address>> {
        let d = self.post(&format!("{AW}/mpc-wallet/list"), json!({})).await?;
        let mut out = vec![];
        for w in d.as_array().into_iter().flatten() {
            for sub in w.get("subWalletList").and_then(Value::as_array).into_iter().flatten() {
                for a in sub.get("addresses").and_then(Value::as_array).into_iter().flatten() {
                    out.push(Address {
                        binance_chain_id: str_of(a, "binanceChainId").to_string(),
                        address: str_of(a, "address").to_string(),
                    });
                }
            }
        }
        self.inner.lock().unwrap().addresses = out.clone();
        Ok(out)
    }

    pub async fn logout(&self) -> Result<()> {
        self.cancel_login();
        let had = self.inner.lock().unwrap().session_id.is_some();
        if had {
            // 后端失败也照样清本地，避免卡在半登出状态
            if let Err(e) = self.post(&format!("{AW}/login/logout"), json!({})).await {
                tracing::warn!(session = %self.id, "logout request failed: {e}");
            }
        }
        {
            let mut i = self.inner.lock().unwrap();
            i.session_id = None;
            i.committed = false;
            i.addresses.clear();
            i.state = State::SignedOut;
        }
        self.persist();
        Ok(())
    }
}

fn active_from(q: &Value) -> State {
    State::Active {
        session_expire_time: q.get("sessionExpireTime").and_then(Value::as_i64),
        inactive_sign_out_time: q.get("inactiveSignOutTime").and_then(Value::as_i64),
    }
}

pub fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn qr_svg(data: &str) -> String {
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .quiet_zone(true)
            .build(),
        Err(_) => String::new(),
    }
}
