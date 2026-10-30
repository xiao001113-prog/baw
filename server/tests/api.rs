//! 端到端：mock 后端 + baw-rs 服务 + HTTP 客户端（POST /rpc）。

mod common;

use std::{sync::Arc, time::Duration};

use common::mock;
use serde_json::{Value, json};

struct Client {
    http: reqwest::Client,
    url: String,
    token: String,
}

impl Client {
    fn new(addr: std::net::SocketAddr, token: &str) -> Arc<Client> {
        Arc::new(Client { http: reqwest::Client::new(), url: format!("http://{addr}/rpc"), token: token.to_string() })
    }

    /// 返回完整响应体 `{id, ok, result | error}`。
    async fn call(&self, method: &str, session: Option<&str>, params: Value) -> Value {
        let req = json!({ "method": method, "session": session, "params": params });
        let resp = self.http.post(&self.url).bearer_auth(&self.token).json(&req).send();
        let resp = tokio::time::timeout(Duration::from_secs(10), resp).await.expect("rpc timeout").unwrap();
        assert_eq!(resp.status(), 200);
        resp.json().await.unwrap()
    }

    async fn ok(&self, method: &str, session: Option<&str>, params: Value) -> Value {
        let r = self.call(method, session, params).await;
        assert_eq!(r["ok"], true, "{method} failed: {r}");
        r["result"].clone()
    }
}

/// 轮询 session.list 直到会话进入指定状态（不再有服务端推送）。
async fn wait_state(c: &Client, id: &str, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let l = c.ok("session.list", None, json!({})).await;
            if let Some(s) = l.as_array().unwrap().iter().find(|s| s["id"] == id && s["state"]["kind"] == kind) {
                return s.clone();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("session {id} never reached {kind}"))
}

fn cfg(base: &str, dir: &std::path::Path) -> baw_rs::Config {
    baw_rs::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        base_url: base.to_string(),
        data_dir: dir.to_path_buf(),
        poll_interval: Duration::from_millis(30),
        login_timeout: Duration::from_secs(5),
        keepalive_interval: Duration::from_secs(3600),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_session_end_to_end() {
    let m = mock::start("127.0.0.1:0").await;
    let base = format!("http://{}", m.addr);
    let dir = std::env::temp_dir().join(format!("baw-rs-it-{}", uuid::Uuid::new_v4()));
    let srv = baw_rs::start(cfg(&base, &dir)).await.unwrap();

    // ---- 安全：缺 / 错令牌 401；跨站 Origin 403；请求体不是 JSON 400 ----
    let http = reqwest::Client::new();
    let url = format!("http://{}/rpc", srv.addr);
    let list = json!({ "method": "session.list" });
    let r = http.post(&url).json(&list).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "UNAUTHORIZED");
    assert_eq!(http.post(&url).bearer_auth("wrong").json(&list).send().await.unwrap().status(), 401);
    let r = http.post(&url).bearer_auth(&srv.token).header("Origin", "https://evil.example").json(&list).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = http.post(&url).bearer_auth(&srv.token).header("Origin", format!("http://127.0.0.1:{}", srv.addr.port())).json(&list).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = http.post(&url).bearer_auth(&srv.token).body("not json").send().await.unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "INVALID_PARAMS");

    // ---- 建三个会话 ----
    let c = Client::new(srv.addr, &srv.token);
    assert_eq!(c.ok("session.list", None, json!({})).await, json!([]));
    let a = c.ok("session.create", None, json!({ "label": "alice" })).await["id"].as_str().unwrap().to_string();
    let b = c.ok("session.create", None, json!({ "label": "bob" })).await["id"].as_str().unwrap().to_string();
    let idle = c.ok("session.create", None, json!({})).await["id"].as_str().unwrap().to_string();

    // 未登录调用被拦
    let r = c.call("wallet.balance", Some(&idle), json!({})).await;
    assert_eq!(r["error"]["code"], "NOT_LOGGED_IN");

    // ---- 两个会话同时扫码登录 ----
    c.ok("session.login", Some(&a), json!({})).await;
    c.ok("session.login", Some(&b), json!({})).await;
    let scan = wait_state(&c, &a, "awaitingScan").await;
    assert_eq!(scan["state"]["pairingCode"].as_str().unwrap().len(), 6);
    assert!(scan["state"]["qrSvg"].as_str().unwrap().starts_with("<?xml") || scan["state"]["qrSvg"].as_str().unwrap().contains("<svg"));
    let a_info = c.ok("session.list", None, json!({})).await;
    assert_eq!(a_info.as_array().unwrap().len(), 3);
    for id in [&a, &b] {
        loop {
            let s = c.ok("session.list", None, json!({})).await;
            let me = s.as_array().unwrap().iter().find(|x| x["id"] == *id).unwrap().clone();
            if me["state"]["kind"] == "active" && !me["addresses"].as_array().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    // ---- 查询 ----
    let bal = c.ok("wallet.balance", Some(&a), json!({ "chainId": 56 })).await;
    assert_eq!(bal["tokenList"].as_array().unwrap().len(), 2);
    let st = c.ok("wallet.settings", Some(&a), json!({})).await;
    assert_eq!(st["settings"]["dailyLimit"], 50000);

    // ---- session: "all" 对全部会话执行，逐会话返回结果 ----
    let all = c.ok("wallet.balance", Some("all"), json!({ "chainId": 56 })).await;
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 3);
    for r in all {
        if r["session"] == idle {
            assert_eq!(r["error"]["code"], "NOT_LOGGED_IN");
        } else {
            assert_eq!(r["ok"], true);
            assert_eq!(r["result"]["tokenList"].as_array().unwrap().len(), 2);
        }
    }
    let r = c.call("session.remove", Some("all"), json!({})).await;
    assert_eq!(r["error"]["code"], "INVALID_PARAMS");

    // ---- 兑换：报价 + 滑点换算 ----
    let swap = json!({ "chainId": "56", "fromToken": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "toToken": "0x55d398326f99059ff775485246999027b3197955", "amount": "0.1", "slippage": "1" });
    let q = c.ok("swap.quote", Some(&a), swap.clone()).await;
    assert_eq!(q["slippage"], "0.01");
    let r = c.call("swap.quote", Some(&a), json!({ "chainId": "56", "fromToken": "bad", "toToken": "0x55d398326f99059ff775485246999027b3197955", "amount": "1" })).await;
    assert_eq!(r["error"]["code"], "INVALID_PARAMS");

    // ---- 并发下单：同会话串行、跨会话并行 ----
    let mut tasks = vec![];
    for sid in [&a, &a, &a, &b, &b, &b] {
        let (c, sid, p) = (c.clone(), sid.clone(), swap.clone());
        tasks.push(tokio::spawn(async move { c.ok("swap.execute", Some(&sid), p).await }));
    }
    for t in tasks {
        let r = t.await.unwrap();
        assert!(r["orderId"].as_str().unwrap().starts_with("ord-"));
        assert_eq!(r["echo"]["mev"], true);
        assert_eq!(r["echo"]["gasLevel"], "MEDIUM");
    }
    {
        let s = m.state.lock().unwrap();
        assert!(s.max_inflight.values().all(|&n| n == 1), "same-session orders overlapped: {:?}", s.max_inflight);
        assert!(s.global_max_inflight >= 2, "sessions did not run in parallel");
    }

    // 业务层失败（data.code）映射为错误，并替换 {{0}}
    let mut bad = swap.clone();
    bad["amount"] = json!("999");
    let r = c.call("swap.execute", Some(&a), bad).await;
    assert_eq!(r["error"]["backendCode"], "351999");
    assert!(r["error"]["message"].as_str().unwrap().contains("0x55d3…7955"));

    // ---- contract-call：from 缺省取会话地址；preview → execute ----
    let pv = c
        .ok("contract.preview", Some(&b), json!({ "chainId": "56", "to": "0x55d398326f99059ff775485246999027b3197955",
            "inputData": "0x70a08231", "value": "0", "gasLimit": 100000 }))
        .await;
    assert!(pv["echo"]["from"].as_str().unwrap().starts_with("0x"));
    let ex = c.ok("contract.execute", Some(&b), json!({ "requestId": pv["requestId"] })).await;
    assert_eq!(ex["status"], "BROADCASTED");
    let r = c.call("contract.execute", Some(&b), json!({ "requestId": pv["requestId"] })).await;
    assert_eq!(r["error"]["code"], "PREVIEW_EXPIRED");
    let r = c.call("contract.preview", Some(&b), json!({ "chainId": "56", "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0xdeadbeef" })).await;
    assert_eq!(r["error"]["code"], "SIMULATION_FAILED");
    // 模拟回滚时附带发给后端的完整 preview 请求体
    assert_eq!(r["error"]["backendCode"], "351805");
    let req = &r["error"]["request"];
    assert_eq!(req["binanceChainId"], "56");
    assert_eq!(req["to"], "0x55d398326f99059ff775485246999027b3197955");
    assert_eq!(req["inputData"], "0xdeadbeef");
    assert!(req["from"].as_str().unwrap().starts_with("0x"));

    // contract.call 传入已有 requestId：跳过 preview 直接执行（两种模式都支持），用过的 requestId 报过期
    for retry in [false, true] {
        let pv = c.ok("contract.preview", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x" })).await;
        let r = c.ok("contract.call", Some(&b), json!({ "requestId": pv["requestId"], "retry": retry })).await;
        assert_eq!(r["execute"]["status"], "BROADCASTED");
        assert!(r["preview"].is_null());
        let r = c.call("contract.call", Some(&b), json!({ "requestId": pv["requestId"], "retry": retry })).await;
        assert_eq!(r["error"]["code"], "PREVIEW_EXPIRED");
    }
    // requestId 不能和预览参数一起传
    let r = c.call("contract.call", Some(&b), json!({ "requestId": "abc", "chainId": 56 })).await;
    assert_eq!(r["error"]["code"], "INVALID_PARAMS");

    // 外部程序一步版：预览 + 执行
    let call = c
        .ok("contract.call", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955",
            "inputData": "0x70a08231" }))
        .await;
    assert!(call["preview"]["requestId"].is_string());
    assert_eq!(call["execute"]["status"], "BROADCASTED");
    let r = c.call("contract.call", Some(&b), json!({ "chainId": "56", "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0xdeadbeef", "value": "0x0", "gasLimit": 50000 })).await;
    assert_eq!(r["error"]["code"], "SIMULATION_FAILED");
    assert_eq!(r["error"]["request"]["inputData"], "0xdeadbeef");
    assert_eq!(r["error"]["request"]["value"], "0x0");
    assert_eq!(r["error"]["request"]["gasLimit"], 50000);

    // 同会话并发 contract.call：preview 并行，execute 不重叠（mock 默认 execute 100ms 内返回，前一笔返回后下一笔才被接受）
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let (c, b) = (c.clone(), b.clone());
            tokio::spawn(async move {
                c.ok("contract.call", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x" })).await
            })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap()["execute"]["status"], "BROADCASTED");
    }
    {
        let s = m.state.lock().unwrap();
        let max = |ep| s.ep_max.iter().filter(|((_, e), _)| *e == ep).map(|(_, &n)| n).max().unwrap();
        assert!(max("cc_preview") >= 2, "previews did not run in parallel");
        assert_eq!(max("cc_execute"), 1, "executes overlapped");
    }

    // 顺序执行，按真实后端时序（地址锁 260ms 后释放、420ms 返回）：后发的 preview 先完成，
    // 仍按请求到达顺序被接受；前一笔返回前下一笔已被接受（流水线重叠）
    {
        let mut s = m.state.lock().unwrap();
        s.exec_timing = Some((260, 420));
        s.executed.clear();
        for (i, ms) in [300, 250, 200, 150, 100].into_iter().enumerate() {
            s.preview_ms.insert(format!("0x{:02x}", i + 1), ms);
        }
    }
    let mut tasks = vec![];
    for i in 1..=5 {
        let (c, b) = (c.clone(), b.clone());
        let p = json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": format!("0x{i:02x}") });
        tasks.push(tokio::spawn(async move { c.ok("contract.call", Some(&b), p).await }));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for t in tasks {
        assert_eq!(t.await.unwrap()["execute"]["status"], "BROADCASTED");
    }
    {
        let mut s = m.state.lock().unwrap();
        assert_eq!(s.executed, ["0x01", "0x02", "0x03", "0x04", "0x05"], "executed out of arrival order");
        let max = |ep| s.ep_max.iter().filter(|((_, e), _)| *e == ep).map(|(_, &n)| n).max().unwrap();
        assert_eq!(max("cc_execute"), 1, "address lock overlapped");
        assert!(max("cc_exec_open") >= 2, "next tx was not accepted before the previous returned");
        s.exec_timing = None;
    }

    // 调用方中途断开：inflight 计数要减回去，也不能卡住后面的交易
    let p = json!({ "method": "contract.call", "session": b, "params": { "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x" } });
    let r = c.http.post(&c.url).bearer_auth(&c.token).json(&p).timeout(Duration::from_millis(30)).send().await;
    assert!(r.unwrap_err().is_timeout());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let l = c.ok("session.list", None, json!({})).await;
    assert_eq!(l.as_array().unwrap().iter().find(|s| s["id"] == b).unwrap()["inflight"], 0, "inflight leaked after client disconnect");
    let r = c.ok("contract.call", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x" })).await;
    assert_eq!(r["execute"]["status"], "BROADCASTED");

    // retry 模式：execute 不加锁，351716 时复用 requestId 重试，最终全部成功
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let (c, b) = (c.clone(), b.clone());
            tokio::spawn(async move {
                c.ok("contract.call", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x", "retry": true })).await
            })
        })
        .collect();
    let mut retried = 0;
    for t in tasks {
        let r = t.await.unwrap();
        assert_eq!(r["execute"]["status"], "BROADCASTED");
        retried += (r["timing"]["executeTries"].as_u64().unwrap() > 1) as u32;
    }
    assert!(retried >= 1, "no execute was rejected/retried");
    {
        let s = m.state.lock().unwrap();
        let n = s.ep_max.iter().filter(|((_, e), _)| *e == "cc_exec_req").map(|(_, &n)| n).max().unwrap();
        assert!((2..=3).contains(&n), "in-flight execute requests per session = {n}, want ≤ 3");
    }

    // 429：按 Retry-After 退避后自动重发，调用方无感
    m.state.lock().unwrap().throttle = 2;
    let t = std::time::Instant::now();
    c.ok("wallet.balance", Some(&b), json!({})).await;
    assert!(t.elapsed() >= Duration::from_millis(900), "did not back off on 429: {:?}", t.elapsed());

    // 偶发 100001005：login/query 复核会话仍有效 → 重发成功，会话保持 active
    m.state.lock().unwrap().flaky_execute = 1;
    let r = c.ok("contract.call", Some(&b), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x" })).await;
    assert_eq!(r["execute"]["status"], "BROADCASTED");
    let l = c.ok("session.list", None, json!({})).await;
    assert_eq!(l.as_array().unwrap().iter().find(|s| s["id"] == b).unwrap()["state"]["kind"], "active");

    // ---- lastOp：最近一次操作记录在会话快照里 ----
    let sb = l.as_array().unwrap().iter().find(|s| s["id"] == b).unwrap().clone();
    assert_eq!(sb["lastOp"]["method"], "contract.call");
    assert_eq!(sb["lastOp"]["ok"], true);

    // ---- 轮换后的 sessionId 已用于后续请求 ----
    assert!(m.state.lock().unwrap().seen.iter().any(|(p, s)| p == "token_list" && s.as_deref().is_some_and(|s| s.ends_with("-r"))));

    // ---- 重启：从加密存储恢复会话（使用轮换后的 id） ----
    tokio::time::sleep(Duration::from_millis(200)).await;
    srv.handle.abort();
    let srv2 = baw_rs::start(cfg(&base, &dir)).await.unwrap();
    let c2 = Client::new(srv2.addr, &srv2.token);
    let mut restored = false;
    for _ in 0..100 {
        let l = c2.ok("session.list", None, json!({})).await;
        let arr = l.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        if arr.iter().filter(|s| s["state"]["kind"] == "active").count() == 2 {
            restored = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(restored, "sessions not restored after restart");
    c2.ok("wallet.balance", Some(&a), json!({})).await;

    // ---- 后端使会话失效 → SESSION_EXPIRED，状态变 expired ----
    // 并发 retry 进行中失效：复核确认失效后其余请求全部失败
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let (c, a) = (c2.clone(), a.clone());
            tokio::spawn(async move {
                c.call("contract.call", Some(&a), json!({ "chainId": 56, "to": "0x55d398326f99059ff775485246999027b3197955", "inputData": "0x", "retry": true })).await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let mut s = m.state.lock().unwrap();
        s.sessions.clear();
        s.seen.clear();
    }
    let mut expired = 0;
    for t in tasks {
        let r = t.await.unwrap();
        assert!(r["ok"] == true || r["error"]["code"] == "SESSION_EXPIRED", "{r}");
        expired += (r["ok"] == false) as u32;
    }
    assert!(expired >= 1);
    // 失效后本地直接失败，不再发出（不带 sessionId 的）请求
    m.state.lock().unwrap().seen.clear();
    let r = c2.call("wallet.chains", Some(&a), json!({})).await;
    assert_eq!(r["error"]["code"], "SESSION_EXPIRED");
    assert!(m.state.lock().unwrap().seen.is_empty(), "request sent after expiry");
    let r = c2.call("wallet.balance", Some(&a), json!({})).await;
    assert_eq!(r["error"]["code"], "SESSION_EXPIRED");
    let l = c2.ok("session.list", None, json!({})).await;
    let sa = l.as_array().unwrap().iter().find(|s| s["id"] == a).unwrap().clone();
    assert_eq!(sa["state"]["kind"], "expired");

    // ---- 删除会话 ----
    c2.ok("session.remove", Some(&idle), json!({ "logout": false })).await;
    let l = c2.ok("session.list", None, json!({})).await;
    assert_eq!(l.as_array().unwrap().len(), 2);

    std::fs::remove_dir_all(dir).unwrap();
}
