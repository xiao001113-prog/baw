//! baw-rs：Binance Agentic Wallet 客户端的 Rust 重写。
//! 原 CLI 的一次性命令 → 常驻本地服务（HTTP API + Web 面板），支持多会话并发。

pub mod error;
pub mod manager;
pub mod ops;
pub mod rpc;
pub mod server;
pub mod session;
pub mod store;
pub mod transport;
pub mod validate;

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use error::{Error, Result};

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub base_url: String,
    pub data_dir: PathBuf,
    /// 扫码登录轮询间隔（原 CLI 为 2s）
    pub poll_interval: Duration,
    pub login_timeout: Duration,
    pub keepalive_interval: Duration,
}

pub struct Running {
    pub addr: SocketAddr,
    pub token: String,
    pub handle: tokio::task::JoinHandle<()>,
}

impl Running {
    pub fn panel_url(&self) -> String {
        format!("http://{}/#token={}", self.addr, self.token)
    }
}

pub async fn start(cfg: Config) -> Result<Running> {
    if !cfg.bind.ip().is_loopback() {
        return Err(Error::InvalidParams("refusing to bind a non-loopback address".into()));
    }
    let store = Arc::new(store::Store::open(&cfg.data_dir)?);
    let token = store.access_token()?;
    let transport = Arc::new(transport::Transport::new(&cfg.base_url, transport::DeviceInfo::detect())?);
    let timing = session::Timing { poll: cfg.poll_interval, login_timeout: cfg.login_timeout };
    let manager = manager::Manager::start(store, transport, timing, cfg.keepalive_interval)?;

    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    let addr = listener.local_addr()?;
    let state = Arc::new(server::AppState { mgr: manager, token: token.clone(), port: addr.port() });
    let app = server::router(state);
    let handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("server stopped: {e}");
        }
    });
    Ok(Running { addr, token, handle })
}
