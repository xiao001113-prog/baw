//! 同一会话并发发 N 笔 BSC contract.call，观察并发提交行为和各阶段耗时。
//! 默认是给自己转 0 BNB；用 --to / --data 可改成任意合约调用（如 USDT approve）。
//!
//! 需要先启动 baw-rs 且会话已登录：
//!   cargo run --example self_transfer -- --session s_xxx --count 5 [--to 0x... --data 0x...]
//! 每笔都是真实链上交易，会消耗 Gas。

use std::{path::PathBuf, sync::Arc, time::Instant};

use baw_client::{Client, Error};
use clap::Parser;
use serde_json::{Value, json};

#[derive(Parser)]
struct Args {
    /// baw-rs 服务地址
    #[arg(long, default_value = "http://127.0.0.1:8787")]
    url: String,
    /// 默认读 ~/.baw-rs/token
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long)]
    session: String,
    /// 并发笔数
    #[arg(long, default_value_t = 6)]
    count: usize,
    /// 收到 351716（同地址已有交易在处理）时无延迟重试的最多次数
    #[arg(long, default_value_t = 0)]
    retries: u32,
    /// 调用目标，默认自己的地址
    #[arg(long)]
    to: Option<String>,
    /// calldata，默认 0x（原生转账）
    #[arg(long, default_value = "0x")]
    data: String,
    /// execute 不排队，351716 时复用 preview 结果立即重试（contract.call 的 retry 模式）
    #[arg(long)]
    exec_retry: bool,
    /// 同时在途的最多笔数（默认 = count，即全部同时发出）；每笔拿到名额时才 preview
    #[arg(long)]
    concurrency: Option<usize>,
    /// 广播后每 100ms 轮询 tx.status 直到 confirmed / failed（最多 60 秒），统计到上链的总耗时
    #[arg(long)]
    wait_confirm: bool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

/// 把客户端结果转成 `{ok, result | error}`，便于统一打印和统计。
fn wire(r: Result<Value, Error>) -> Value {
    match r {
        Ok(v) => json!({ "ok": true, "result": v }),
        Err(Error::Rpc(e)) => json!({ "ok": false, "error": { "code": e.code, "message": e.message, "backendCode": e.backend_code } }),
        Err(e) => json!({ "ok": false, "error": { "code": "CLIENT", "message": e.to_string() } }),
    }
}

/// 轮询到终态，返回 (状态, 轮询结束时距 start 的毫秒, tx.status 返回的 txTime)。
async fn wait_confirmed(c: &Client, sid: &str, tx: &str, start: Instant) -> (String, u128, Option<i64>) {
    loop {
        let r = c.tx_status(sid, tx, "56").await.unwrap_or_default();
        let st = r["status"].as_str().unwrap_or("").to_string();
        if st == "confirmed" || st == "failed" || start.elapsed().as_secs() >= 60 {
            return (st, start.elapsed().as_millis(), r["txTime"].as_i64());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::main]
async fn main() {
    let a = Args::parse();
    let token_file = a.token_file.or_else(baw_client::default_token_path).expect("no token file");
    let token = baw_client::read_token(token_file).expect("read token");

    let (c, _) = Client::connect(&a.url, &token).await.expect("connect / auth");
    let addrs = c.wallet_address(&a.session).await.expect("wallet.address");
    let me = addrs.into_iter().find(|x| x.binance_chain_id == "56").expect("no BSC address").address;
    let to = a.to.clone().unwrap_or_else(|| me.clone());
    println!("session {}  BSC {me}  并发 {} 笔  to {to}  data {}", a.session, a.count, a.data);

    let slots = Arc::new(tokio::sync::Semaphore::new(a.concurrency.unwrap_or(a.count).max(1)));
    let t0 = Instant::now();
    let tasks: Vec<_> = (0..a.count)
        .map(|i| {
            let (c, sid, retries, slots, wait) = (c.clone(), a.session.clone(), a.retries, slots.clone(), a.wait_confirm);
            let p = json!({ "chainId": 56, "to": to, "value": "0", "inputData": a.data, "retry": a.exec_retry });
            tokio::spawn(async move {
                let _slot = slots.acquire_owned().await.unwrap();
                let (start, start_wall) = (Instant::now(), now_ms());
                let mut tries = 0;
                let (ms, r) = loop {
                    tries += 1;
                    let r = wire(c.call("contract.call", Some(&sid), p.clone()).await);
                    if r["error"]["backendCode"] != "351716" || tries > retries {
                        break (start.elapsed().as_millis(), r);
                    }
                };
                let confirm = match r["result"]["execute"]["txHash"].as_str() {
                    Some(tx) if wait => Some(wait_confirmed(&c, &sid, tx, start).await),
                    _ => None,
                };
                (i, ms, tries, r, confirm, start_wall)
            })
        })
        .collect();

    let (mut fails, mut exec_tries) = (0, 0);
    let mut errors = std::collections::BTreeMap::<String, u32>::new();
    for t in tasks {
        let (i, ms, tries, r, confirm, start_wall) = t.await.unwrap();
        if r["ok"] == true {
            let (ex, tm) = (&r["result"]["execute"], &r["result"]["timing"]);
            exec_tries += tm["executeTries"].as_u64().unwrap_or(1);
            println!(
                "#{i} ok   {ms:>6}ms  第{tries}次  preview {} / 等锁 {} / execute {}（{} 次）  {} {}",
                tm["previewMs"], tm["waitMs"], tm["executeMs"], tm["executeTries"], ex["status"], ex["txHash"]
            );
            if let Some((st, done_ms, tx_time)) = confirm {
                let block = tx_time.map_or("?".into(), |t| format!("{}ms", t - start_wall));
                println!("     ↳ 上链 {st}：轮询确认于 {done_ms}ms；区块时间距开始 {block}");
            }
        } else {
            fails += 1;
            let e = &r["error"];
            *errors.entry(format!("{} {}", e["code"].as_str().unwrap_or("?"), e["backendCode"].as_str().unwrap_or(""))).or_default() += 1;
            println!("#{i} FAIL {ms:>6}ms  第{tries}次  {}", r["error"]);
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    println!("完成：{} 成功 / {fails} 失败，总耗时 {:.0}ms", a.count - fails, secs * 1000.0);
    println!(
        "成功笔的 execute 请求共 {exec_tries} 次，约 {:.1} 次/秒；成功笔平均间隔 {:.0}ms",
        exec_tries as f64 / secs,
        secs * 1000.0 / (a.count - fails).max(1) as f64
    );
    for (code, n) in &errors {
        println!("失败分布：{code} × {n}");
    }
}
