use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::Parser;

#[derive(Parser)]
#[command(version, about = "Binance Agentic Wallet local server (HTTP API + web panel)")]
struct Args {
    /// 监听地址（仅允许回环地址）
    #[arg(long, env = "BAW_BIND", default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    #[arg(long, env = "BAW_BASE_URL", default_value = "https://www.binance.com")]
    base_url: String,
    /// 数据目录，默认 ~/.baw-rs
    #[arg(long, env = "BAW_RS_DIR")]
    data_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 2000)]
    poll_ms: u64,
    #[arg(long, default_value_t = 300)]
    login_timeout_secs: u64,
    /// 保活间隔（查余额）；小于 90 秒时连接池不会因空闲断开
    #[arg(long, default_value_t = 60)]
    keepalive_secs: u64,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let a = Args::parse();
    let data_dir = a.data_dir.unwrap_or_else(|| {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_default();
        PathBuf::from(home).join(".baw-rs")
    });
    let cfg = baw_rs::Config {
        bind: a.bind,
        base_url: a.base_url,
        data_dir,
        poll_interval: Duration::from_millis(a.poll_ms),
        login_timeout: Duration::from_secs(a.login_timeout_secs),
        keepalive_interval: Duration::from_secs(a.keepalive_secs),
    };
    let running = match baw_rs::start(cfg).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to start: {e}");
            std::process::exit(1);
        }
    };
    println!("baw-rs listening on http://{}/rpc", running.addr);
    println!("panel: {}", running.panel_url());
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = running.handle => {}
    }
}
