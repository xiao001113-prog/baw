//! 本地演示用的模拟后端：
//!   cargo run --example mock_binance            # 监听 127.0.0.1:18080
//!   cargo run -- --base-url http://127.0.0.1:18080 --data-dir /tmp/baw-demo

#[path = "../tests/common/mock.rs"]
mod mock;

#[tokio::main]
async fn main() {
    let bind = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:18080".into());
    let m = mock::start(&bind).await;
    println!("mock binance backend on http://{}", m.addr);
    tokio::signal::ctrl_c().await.unwrap();
}
