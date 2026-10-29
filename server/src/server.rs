//! axum 服务：`GET /` 操作面板，`POST /rpc` JSON 接口（一个请求对应一个方法调用）。
//!
//! 安全：只监听回环地址；带 Origin 头的请求必须同源（防跨站调用）；
//! 每个请求必须带 `Authorization: Bearer <token>`。

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response as HttpResponse},
    routing::{get, post},
};
use serde_json::Value;

use crate::{
    error::Error,
    manager::Manager,
    rpc::{self, Request, Response},
};

const PANEL: &str = include_str!("../web/index.html");

pub struct AppState {
    pub mgr: Arc<Manager>,
    pub token: String,
    pub port: u16,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/", get(index)).route("/rpc", post(rpc_call)).with_state(state)
}

async fn index() -> impl IntoResponse {
    (
        [
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(PANEL),
    )
}

fn origin_ok(h: &HeaderMap, port: u16) -> bool {
    match h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true, // 非浏览器客户端（agent / 脚本）
        Some(o) => ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| o == format!("http://{host}:{port}")),
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn reject(status: StatusCode, e: Error) -> HttpResponse {
    (status, Json(Response::from(Value::Null, Err(e)))).into_response()
}

/// 请求体 `{"method", "session"?, "params"?, "id"?}`，响应体 `{"id", "ok", "result" | "error"}`。
/// 业务错误也返回 200（错误在 `error` 里）；认证失败 401、跨站 403、请求体不是合法 JSON 400。
async fn rpc_call(State(st): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> HttpResponse {
    if !origin_ok(&headers, st.port) {
        return reject(StatusCode::FORBIDDEN, Error::Unauthorized("origin not allowed".into()));
    }
    let authed = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| ct_eq(t.trim(), &st.token));
    if !authed {
        return reject(StatusCode::UNAUTHORIZED, Error::Unauthorized("missing or invalid access token".into()));
    }
    let req = match serde_json::from_slice::<Request>(&body) {
        Ok(r) => r,
        Err(e) => return reject(StatusCode::BAD_REQUEST, Error::InvalidParams(format!("bad request: {e}"))),
    };
    let id = req.id.clone();
    Json(Response::from(id, rpc::dispatch(&st.mgr, req).await)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_rules() {
        let mut h = HeaderMap::new();
        assert!(origin_ok(&h, 8787));
        h.insert(header::ORIGIN, "http://127.0.0.1:8787".parse().unwrap());
        assert!(origin_ok(&h, 8787));
        h.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!origin_ok(&h, 8787));
        h.insert(header::ORIGIN, "http://localhost:9999".parse().unwrap());
        assert!(!origin_ok(&h, 8787));
    }
}
