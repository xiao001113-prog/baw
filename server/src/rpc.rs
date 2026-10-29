//! 本地 HTTP JSON 接口（`POST /rpc`）：
//!
//! 请求  `{"method": "swap.quote", "session": "s_xxx", "params": {...}, "id"?: 1}`
//! 响应  `{"id": 1, "ok": true, "result": ...}` / `{"id": 1, "ok": false, "error": {"code", "message", "backendCode"?}}`

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    error::{Error, Result, WireError},
    manager::Manager,
    ops,
};

#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct Response {
    pub id: Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
}

impl Response {
    pub fn from(id: Value, r: Result<Value>) -> Self {
        match r {
            Ok(v) => Response { id, ok: true, result: Some(v), error: None },
            Err(e) => Response { id, ok: false, result: None, error: Some(e.to_wire()) },
        }
    }
}

/// 方法表：名字、是否资金类（同会话串行）、是否需要已登录。
pub struct MethodSpec {
    pub name: &'static str,
    pub mutating: bool,
    pub auth: bool,
}

const fn m(name: &'static str, mutating: bool, auth: bool) -> MethodSpec {
    MethodSpec { name, mutating, auth }
}

/// 需要 `session` 字段的会话级方法（session.* 管理方法单独处理）。
pub const SESSION_METHODS: &[MethodSpec] = &[
    m("wallet.status", false, false),
    m("wallet.address", false, true),
    m("wallet.balance", false, true),
    m("wallet.settings", false, true),
    m("wallet.chains", false, false),
    m("wallet.gasPrice", false, true),
    m("wallet.txLock", false, true),
    m("swap.quote", false, true),
    m("swap.execute", true, true),
    m("swap.orders", false, true),
    m("limit.place", true, true),
    m("limit.list", false, true),
    m("limit.cancel", true, true),
    m("contract.preview", false, true),
    m("contract.execute", true, true),
    // 资金类，但只在内部把 execute 串行，见 ops::contract_call
    m("contract.call", false, true),
    m("tx.status", false, true),
    m("tx.history", false, true),
];

const MANAGEMENT_METHODS: &[&str] = &[
    "system.info",
    "session.list",
    "session.create",
    "session.remove",
    "session.rename",
    "session.login",
    "session.cancelLogin",
    "session.logout",
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateParams {
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoveParams {
    /// 删除前是否先向后端登出（默认 true）
    #[serde(default)]
    logout: Option<bool>,
}

fn params<T: serde::de::DeserializeOwned>(p: &Value) -> Result<T> {
    let p = if p.is_null() { json!({}) } else { p.clone() };
    serde_json::from_value(p).map_err(|e| Error::InvalidParams(e.to_string()))
}

/// `session` 填这个值时，操作对当前全部会话并发执行。
pub const ALL_SESSIONS: &str = "all";

/// 可用 `session: "all"` 的管理方法（rename 无意义、remove 风险太大，不支持）。
const ALL_MANAGEMENT: &[&str] = &["session.login", "session.cancelLogin", "session.logout"];

pub async fn dispatch(mgr: &Manager, req: Request) -> Result<Value> {
    if req.session.as_deref() == Some(ALL_SESSIONS) {
        return dispatch_all(mgr, req).await;
    }
    dispatch_one(mgr, req).await
}

/// 对每个会话各跑一次，返回 `[{session, ok, result | error}]`；单个会话失败不影响其他会话。
async fn dispatch_all(mgr: &Manager, req: Request) -> Result<Value> {
    let name = req.method.as_str();
    if !ALL_MANAGEMENT.contains(&name) && !SESSION_METHODS.iter().any(|m| m.name == name) {
        return Err(Error::InvalidParams(format!("{name} does not support session \"all\"")));
    }
    let runs = mgr.all().into_iter().map(|s| {
        let one = Request {
            id: Value::Null,
            method: req.method.clone(),
            session: Some(s.id.clone()),
            params: req.params.clone(),
        };
        async move {
            let r = Response::from(Value::Null, dispatch_one(mgr, one).await);
            json!({ "session": s.id, "ok": r.ok, "result": r.result, "error": r.error })
        }
    });
    Ok(Value::Array(futures_util::future::join_all(runs).await))
}

async fn dispatch_one(mgr: &Manager, req: Request) -> Result<Value> {
    let sid =|| req.session.as_deref().ok_or_else(|| Error::InvalidParams("missing session".into()));
    match req.method.as_str() {
        "system.info" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "agentClientVersion": crate::transport::AGENT_CLIENT_VERSION,
            "methods": MANAGEMENT_METHODS.iter().copied()
                .chain(SESSION_METHODS.iter().map(|m| m.name)).collect::<Vec<_>>(),
            "mutating": SESSION_METHODS.iter().filter(|m| m.mutating).map(|m| m.name).collect::<Vec<_>>(),
        })),
        "session.list" => Ok(serde_json::to_value(mgr.list()).unwrap()),
        "session.create" => {
            let p: CreateParams = params(&req.params)?;
            Ok(serde_json::to_value(mgr.create(p.label)).unwrap())
        }
        "session.remove" => {
            let p: RemoveParams = params(&req.params)?;
            mgr.remove(sid()?, p.logout.unwrap_or(true)).await?;
            Ok(Value::Null)
        }
        "session.rename" => {
            let p: CreateParams = params(&req.params)?;
            let label = p.label.filter(|l| !l.trim().is_empty()).ok_or_else(|| Error::InvalidParams("label required".into()))?;
            let s = mgr.get(sid()?)?;
            s.rename(label);
            Ok(serde_json::to_value(s.info()).unwrap())
        }
        "session.login" => {
            let s = mgr.get(sid()?)?;
            s.start_login()?;
            Ok(serde_json::to_value(s.info()).unwrap())
        }
        "session.cancelLogin" => {
            let s = mgr.get(sid()?)?;
            s.cancel_login();
            Ok(serde_json::to_value(s.info()).unwrap())
        }
        "session.logout" => {
            let s = mgr.get(sid()?)?;
            s.track("session.logout", true, s.logout()).await?;
            Ok(serde_json::to_value(s.info()).unwrap())
        }
        name => {
            let spec = SESSION_METHODS
                .iter()
                .find(|m| m.name == name)
                .ok_or_else(|| Error::UnknownMethod(name.to_string()))?;
            let s = mgr.get(sid()?)?;
            if spec.auth {
                s.require_active()?;
            }
            s.track(spec.name, spec.mutating, ops::run(&s, spec.name, req.params)).await
        }
    }
}
