//! baw-client 端到端：mock 后端 + baw-rs 服务 + Rust 客户端模块（HTTP）。

mod common;

use std::time::Duration;

use baw_client::{Client, ContractParams, Error, SwapParams};
use common::mock;
use serde_json::json;

const USDT: &str = "0x55d398326f99059ff775485246999027b3197955";
const BNB: &str = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_module_end_to_end() {
    let m = mock::start("127.0.0.1:0").await;
    let dir = std::env::temp_dir().join(format!("baw-client-it-{}", uuid::Uuid::new_v4()));
    let srv = baw_rs::start(baw_rs::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        base_url: format!("http://{}", m.addr),
        data_dir: dir.clone(),
        poll_interval: Duration::from_millis(30),
        login_timeout: Duration::from_secs(5),
        keepalive_interval: Duration::from_secs(3600),
    })
    .await
    .unwrap();
    let url = format!("http://{}", srv.addr);

    // 错误 token：401 → UNAUTHORIZED
    assert_eq!(Client::connect(&url, "wrong").await.err().unwrap().code(), Some("UNAUTHORIZED"));

    let (c, sessions) = Client::connect(&url, &srv.token).await.unwrap();
    assert!(sessions.is_empty());
    assert_eq!(c.system_info().await.unwrap().agent_client_version, "1.12.0");

    // 建会话 → 扫码登录（mock 第 2 次 confirm 即通过）→ 等 active
    let s = c.create_session(Some("bot")).await.unwrap().id;
    assert_eq!(c.wallet_balance(&s, None).await.unwrap_err().code(), Some("NOT_LOGGED_IN"));
    c.login(&s).await.unwrap();
    let info = c.wait_active(&s, Duration::from_secs(5)).await.unwrap();
    assert!(info.is_active());
    assert!(info.address("56").is_some_and(|a| a.starts_with("0x")));

    // 查询
    let addrs = c.wallet_address(&s).await.unwrap();
    assert!(addrs.iter().any(|a| a.binance_chain_id == "56"));
    assert_eq!(c.wallet_balance(&s, Some("56")).await.unwrap()["tokenList"].as_array().unwrap().len(), 2);

    // 兑换：slippage 百分数换算
    let q = c.swap_quote(&s, &SwapParams::new("56", BNB, USDT, "0.1").slippage("1")).await.unwrap();
    assert_eq!(q["slippage"], "0.01");
    assert_eq!(c.swap_quote(&s, &SwapParams::new("56", "bad", USDT, "1")).await.unwrap_err().code(), Some("INVALID_PARAMS"));

    // 合约调用：一步完成（结构化返回）/ 两步 / 模拟失败
    let r = c.contract_call(&s, &ContractParams::evm("56", USDT, "0", "0x").retry(true)).await.unwrap();
    assert_eq!(r.execute.status.as_deref(), Some("BROADCASTED"));
    assert_eq!(r.timing.execute_tries, 1);
    let pv = c.contract_preview(&s, &ContractParams::evm("56", USDT, "0", "0x").retry(true)).await.unwrap();
    let ex = c.contract_execute(&s, pv["requestId"].as_str().unwrap()).await.unwrap();
    assert!(ex.tx_hash.unwrap().starts_with("0x"));
    let e = c.contract_call(&s, &ContractParams::evm("56", USDT, "0", "0xdeadbeef")).await.unwrap_err();
    assert!(matches!(&e, Error::Rpc(r) if r.code == "SIMULATION_FAILED" && r.backend_code.as_deref() == Some("351805")));

    // 同一连接并发调用
    let tasks: Vec<_> = (0..5)
        .map(|_| {
            let (c, s) = (c.clone(), s.clone());
            tokio::spawn(async move { c.contract_call(&s, &ContractParams::evm("56", USDT, "0", "0x").retry(true)).await })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().execute.status.as_deref(), Some("BROADCASTED"));
    }

    // 上链确认轮询
    let st = c.wait_confirmed(&s, &format!("0x{}", "ab".repeat(32)), "56", Duration::from_millis(50), Duration::from_secs(2)).await.unwrap();
    assert_eq!(st["status"], "confirmed");

    // session: "all"
    let idle = c.create_session(None).await.unwrap().id;
    let all = c.call_all("wallet.balance", json!({ "chainId": 56 })).await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|r| r.session == s && r.ok));
    assert!(all.iter().any(|r| r.session == idle && r.error.as_ref().unwrap().code == "NOT_LOGGED_IN"));

    // lastOp：最近一次操作记录在会话快照里
    c.wallet_settings(&s).await.unwrap();
    let me = c.list_sessions().await.unwrap().into_iter().find(|x| x.id == s).unwrap();
    let op = me.last_op.unwrap();
    assert!(op.ok && op.method == "wallet.settings");

    // 管理
    assert_eq!(c.rename_session(&s, "bot-2").await.unwrap().label, "bot-2");
    c.remove_session(&idle, false).await.unwrap();
    assert_eq!(c.list_sessions().await.unwrap().len(), 1);

    std::fs::remove_dir_all(dir).unwrap();
}

/// 服务不可达：返回传输层错误，不挂起。
#[tokio::test]
async fn client_reports_unreachable_server() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let c = Client::new(&format!("http://{addr}"), "t").unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), c.list_sessions()).await.expect("hangs");
    assert!(matches!(r, Err(Error::Http(_))), "{r:?}");
}
