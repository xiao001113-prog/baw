//! 只读示例：列出会话、查第一个已登录会话的 BSC 余额，并显示它最近一次操作。
//!
//!   cargo run -p baw-client --example quickstart -- [http://127.0.0.1:8787]

use baw_client::Client;

#[tokio::main]
async fn main() -> Result<(), baw_client::Error> {
    let url = std::env::args().nth(1).unwrap_or_else(|| "http://127.0.0.1:8787".into());
    let token = baw_client::read_token(baw_client::default_token_path().expect("HOME not set"))?;
    let (client, sessions) = Client::connect(&url, &token).await?;

    for s in &sessions {
        println!("{}  {:<16}  {:?}  BSC={}", s.id, s.label, s.state, s.address("56").unwrap_or("-"));
    }
    let Some(s) = sessions.iter().find(|s| s.is_active()) else {
        println!("没有已登录的会话");
        return Ok(());
    };

    let bal = client.wallet_balance(&s.id, Some("56")).await?;
    for t in bal["tokenList"].as_array().into_iter().flatten().take(10) {
        println!("{:>10}  {}", t["symbol"].as_str().unwrap_or("?"), t["balance"].as_str().unwrap_or("?"));
    }

    let me = client.list_sessions().await?.into_iter().find(|x| x.id == s.id);
    if let Some(op) = me.and_then(|x| x.last_op) {
        println!("lastOp: {} ok={} {}ms", op.method, op.ok, op.elapsed_ms);
    }
    Ok(())
}
