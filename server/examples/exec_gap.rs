//! 实测同一钱包两笔 contract-call execute 的最小安全间隔：
//! 每轮先并发 preview A、B（给自己转 0 BNB，inputData = 序号），发出 execute A 后隔 gap 毫秒发 execute B（只发一次），
//! 记录 B 是否被 351716 拒绝；最后用 BSC 公共 RPC 查每笔的 nonce，核对上链顺序与序号是否一致。
//!
//! 绕过 baw-rs 服务的 op_lock，直接用服务数据目录里的会话凭据请求后端（只读存储，不写盘）。
//! 需在服务所在机器上运行、会话已登录：
//!   cargo run --release --example exec_gap -- --session s_xxx [--gaps 0,50,...] [--reps 2]
//! 每笔都是真实链上交易，会消耗少量 Gas。

use std::{path::PathBuf, time::Instant};

use baw_rs::{
    error::Error,
    store::Store,
    transport::{AW, Creds, DeviceInfo, Transport},
};
use clap::Parser;
use serde_json::{Value, json};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    session: String,
    /// 默认 ~/.baw-rs
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// 逗号分隔的间隔（毫秒），默认 0～600 每 50
    #[arg(long, value_delimiter = ',', default_value = "0,50,100,150,200,250,300,350,400,450,500,550,600")]
    gaps: Vec<u64>,
    /// 每个间隔重复轮数
    #[arg(long, default_value_t = 2)]
    reps: u32,
    /// 两轮之间的等待，让上一轮的交易上链
    #[arg(long, default_value_t = 2500)]
    pause_ms: u64,
    /// 首个序号
    #[arg(long, default_value_t = 1)]
    seq_start: u64,
    #[arg(long, default_value = "https://bsc-dataseed.bnbchain.org")]
    rpc: String,
    /// 改测同一 requestId 重复 execute：每个 gap 一轮，先发一次、隔 gap 再发同一 requestId，
    /// 第一次返回后再重放一次；用链上 nonce 增量判断实际执行了几笔
    #[arg(long)]
    dup: bool,
}

async fn nonce(rpc: &str, addr: &str) -> u64 {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_getTransactionCount", "params": [addr, "latest"] });
    let v: Value = reqwest::Client::new().post(rpc).json(&body).send().await.unwrap().json().await.unwrap();
    u64::from_str_radix(v["result"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

async fn dup_test(ctx: &Ctx, a: &Args) {
    let mut seq = a.seq_start;
    for &gap in &a.gaps {
        let before = nonce(&a.rpc, &ctx.me).await;
        let Ok(id) = ctx.preview(seq).await else {
            println!("preview 失败，跳过");
            continue;
        };
        let t0 = Instant::now();
        let first = ctx.execute(&id, t0);
        let second = async {
            tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
            ctx.execute(&id, t0).await
        };
        let ((s1, d1, r1), (s2, d2, r2)) = tokio::join!(first, second);
        let (s3, d3, r3) = ctx.execute(&id, t0).await;
        println!("#{seq} gap {gap}ms");
        println!("  第1次 {s1:>4}→{d1:>4}ms  {}", brief(&r1));
        println!("  第2次 {s2:>4}→{d2:>4}ms  {}  {}", brief(&r2), r2.as_ref().err().map(|e| e.to_string()).unwrap_or_default());
        println!("  重放  {s3:>4}→{d3:>4}ms  {}  {}", brief(&r3), r3.as_ref().err().map(|e| e.to_string()).unwrap_or_default());
        tokio::time::sleep(std::time::Duration::from_millis(a.pause_ms + 3000)).await;
        let after = nonce(&a.rpc, &ctx.me).await;
        println!("  链上 nonce {before} → {after}：实际执行 {} 笔", after - before);
        seq += 1;
    }
}

struct Ctx {
    t: Transport,
    client_id: String,
    session_id: String,
    me: String,
}

impl Ctx {
    async fn post(&self, path: &str, body: Value) -> Result<Value, Error> {
        let creds = Creds { client_id: &self.client_id, session_id: Some(&self.session_id) };
        let r = self.t.post(&format!("{AW}/{path}"), body, &creds).await;
        if let Some(new) = r.rotated_session_id.filter(|n| *n != self.session_id) {
            // 服务端存的仍是旧 id，继续会让两边不一致
            panic!("sessionId rotated to {new}; stop and let baw-rs refresh the session");
        }
        r.result
    }

    async fn preview(&self, seq: u64) -> Result<String, Error> {
        let body = json!({ "binanceChainId": "56", "from": self.me, "to": self.me, "value": "0", "inputData": format!("0x{seq:064x}") });
        let v = self.post("contract-call/preview", body).await?;
        Ok(v["requestId"].as_str().unwrap_or_default().to_string())
    }

    /// 返回 (发出时刻距 t0, 返回时刻距 t0, 结果)
    async fn execute(&self, id: &str, t0: Instant) -> (u128, u128, Result<Value, Error>) {
        let sent = t0.elapsed().as_millis();
        let r = self.post("contract-call/execute", json!({ "requestId": id })).await;
        (sent, t0.elapsed().as_millis(), r)
    }
}

fn brief(r: &Result<Value, Error>) -> String {
    match r {
        Ok(v) => format!("{} {}", v["status"].as_str().unwrap_or("?"), v["txHash"].as_str().unwrap_or("")),
        Err(e) => match e.backend_code() {
            Some(c) => format!("ERR {c}"),
            None => format!("ERR {e}"),
        },
    }
}

#[tokio::main]
async fn main() {
    let a = Args::parse();
    let dir = a.data_dir.clone().unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".baw-rs"));
    let stored = Store::open(&dir).expect("open store").load().expect("load sessions");
    let s = stored.into_iter().find(|s| s.id == a.session).expect("no such session");
    let t = Transport::new("https://www.binance.com", DeviceInfo::detect()).expect("transport");
    let mut ctx = Ctx { t, client_id: s.client_id, session_id: s.session_id.expect("session not logged in"), me: String::new() };
    let wallets = ctx.post("mpc-wallet/list", json!({})).await.expect("mpc-wallet/list");
    ctx.me = wallets
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|w| w["subWalletList"].as_array().into_iter().flatten())
        .flat_map(|sw| sw["addresses"].as_array().into_iter().flatten())
        .find(|x| x["binanceChainId"] == "56")
        .and_then(|x| x["address"].as_str())
        .expect("no BSC address")
        .to_string();
    if a.dup {
        println!("钱包 {}  同 requestId 重复 execute，间隔 {:?} ms", ctx.me, a.gaps);
        return dup_test(&ctx, &a).await;
    }
    println!("钱包 {}  间隔 {:?} ms × {} 轮", ctx.me, a.gaps, a.reps);
    println!("轮  gap   A发→A回      B发→B回");

    let mut seq = a.seq_start;
    let mut sent_txs = vec![]; // (seq, txHash)
    let mut rows = vec![]; // (gap, A 回包耗时, B 发出时 A 是否已返回, B 是否被拒)
    for &gap in &a.gaps {
        for rep in 0..a.reps {
            let (sa, sb) = (seq, seq + 1);
            seq += 2;
            let (pa, pb) = tokio::join!(ctx.preview(sa), ctx.preview(sb));
            let (Ok(ia), Ok(ib)) = (pa, pb) else {
                println!("preview 失败，跳过");
                continue;
            };
            let t0 = Instant::now();
            let fa = ctx.execute(&ia, t0);
            let fb = async {
                tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
                ctx.execute(&ib, t0).await
            };
            let ((a_sent, a_done, ra), (b_sent, b_done, rb)) = tokio::join!(fa, fb);
            println!(
                "{rep:>2} {gap:>4}  {a_sent:>3}→{a_done:>4}ms  {b_sent:>4}→{b_done:>4}ms（B 耗时 {}ms）  A#{sa} {} | B#{sb} {}",
                b_done - b_sent,
                brief(&ra),
                brief(&rb)
            );
            for (sq, r) in [(sa, &ra), (sb, &rb)] {
                if let Some(h) = r.as_ref().ok().and_then(|v| v["txHash"].as_str()) {
                    sent_txs.push((sq, h.to_string()));
                }
            }
            let rejected = matches!(&rb, Err(e) if e.backend_code() == Some("351716"));
            rows.push((gap, a_done - a_sent, b_sent >= a_done, rejected));
            tokio::time::sleep(std::time::Duration::from_millis(a.pause_ms)).await;
        }
    }

    println!("\n== 汇总（按 gap）");
    for &gap in &a.gaps {
        let r: Vec<_> = rows.iter().filter(|x| x.0 == gap).collect();
        let rej = r.iter().filter(|x| x.3).count();
        let after = r.iter().filter(|x| x.2).count();
        let a_ms: Vec<_> = r.iter().map(|x| x.1).collect();
        println!("gap {gap:>4}ms：B 被拒 {rej}/{}；B 发出时 A 已返回 {after}/{}；A execute 耗时 {a_ms:?}", r.len(), r.len());
    }

    // 链上核对：nonce 顺序应与序号顺序一致
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let http = reqwest::Client::new();
    let mut chain = vec![];
    for (sq, h) in &sent_txs {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_getTransactionByHash", "params": [h] });
        let v: Value = match http.post(&a.rpc).json(&body).send().await {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => Value::Null,
        };
        let tx = &v["result"];
        let nonce = tx["nonce"].as_str().and_then(|n| u64::from_str_radix(n.trim_start_matches("0x"), 16).ok());
        let input_seq = tx["input"].as_str().and_then(|i| u64::from_str_radix(i.trim_start_matches("0x"), 16).ok());
        let block = tx["blockNumber"].as_str().and_then(|n| u64::from_str_radix(n.trim_start_matches("0x"), 16).ok());
        chain.push((*sq, nonce, input_seq, block, h.clone()));
    }
    println!("\n== 链上（序号 / nonce / input 解出的序号 / 区块）");
    let mut ok = true;
    for w in chain.windows(2) {
        if let (Some(n0), Some(n1)) = (w[0].1, w[1].1) {
            ok &= n1 > n0;
        }
    }
    for (sq, n, i, b, h) in &chain {
        println!("#{sq:<4} nonce {n:?}  input {i:?}  block {b:?}  {h}");
    }
    println!("nonce 随序号递增：{}", if ok { "是" } else { "否（见上表）" });
}
