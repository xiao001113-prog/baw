//! 与 Binance 后端的 HTTP 传输层：所有会话共享一个 reqwest::Client（连接池 / keep-alive），
//! 凭据（clientId / sessionId）按请求传入，自身无状态。协议细节见 baw-api.md §1。

use std::time::Duration;

use reqwest::{Method, header::HeaderMap};
use serde_json::Value;

use crate::error::{Error, Result};

/// 原 CLI 版本号，用于 agentClientVersion 等请求头。
pub const AGENT_CLIENT_VERSION: &str = "1.12.0";

pub const AW: &str = "/bapi/defi/v1/public/wallet-direct/agent-wallet";
pub const WD: &str = "/bapi/defi/v1/public/wallet-direct";
pub const WD2: &str = "/bapi/defi/v2/public/wallet-direct";
pub const DEX: &str = "/bapi/defi/v1/public/wallet-direct/web-dex/agent";

/// 设备指纹，进程内计算一次，所有会话共用（与原 CLI 一致：同一台机器上的值相同）。
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    /// login 请求体里的 `os`：macOS / Windows / Linux
    pub os: String,
    pub system: String,
    pub system_version: String,
    pub mac: String,
    pub hostname: String,
    pub lang: String,
    pub timezone: String,
}

impl DeviceInfo {
    pub fn detect() -> Self {
        let (sysname, release, nodename) = uname();
        let os = match std::env::consts::OS {
            "macos" => "macOS",
            "windows" => "Windows",
            "linux" => "Linux",
            other => other,
        }
        .to_string();
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default();
        let mac = mac_address::get_mac_address()
            .ok()
            .flatten()
            .map(|m| m.to_string().to_lowercase())
            .unwrap_or(username);
        let lang = std::env::var("LANG")
            .ok()
            .and_then(|l| l.split('.').next().map(|s| s.replace('_', "-")))
            .filter(|s| !s.is_empty() && s != "C")
            .unwrap_or_else(|| "en-US".into());
        DeviceInfo {
            system: format!("{os} {release}"),
            system_version: format!("{sysname} {platform} {release}"),
            os,
            mac,
            hostname: nodename,
            lang,
            timezone: iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into()),
        }
    }
}

#[cfg(unix)]
fn uname() -> (String, String, String) {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return ("Unknown".into(), String::new(), String::new());
    }
    let s = |f: &[libc::c_char]| unsafe { std::ffi::CStr::from_ptr(f.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    (s(&u.sysname), s(&u.release), s(&u.nodename))
}

#[cfg(not(unix))]
fn uname() -> (String, String, String) {
    (
        "Windows_NT".into(),
        String::new(),
        std::env::var("COMPUTERNAME").unwrap_or_default(),
    )
}

/// 单次请求所需的会话凭据。
pub struct Creds<'a> {
    pub client_id: &'a str,
    pub session_id: Option<&'a str>,
}

pub struct Reply {
    /// 响应 Set-Cookie 中轮换出的新 agentSessionId（业务失败的响应也可能带）。
    pub rotated_session_id: Option<String>,
    pub result: Result<Value>,
}

pub struct Transport {
    http: reqwest::Client,
    base_url: String,
    device: DeviceInfo,
    /// 收到 429 后到此时刻前暂停所有请求（Binance 按 IP 计数，故全局共享）
    backoff_until: std::sync::Mutex<Option<tokio::time::Instant>>,
}

/// 429 时最多重发次数；无 Retry-After 时的默认等待；超过上限的 Retry-After 不再重发、直接返回 429。
const MAX_429_RETRIES: u32 = 3;
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

impl Transport {
    pub fn new(base_url: impl Into<String>, device: DeviceInfo) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Transport {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            device,
            backoff_until: std::sync::Mutex::new(None),
        })
    }

    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }

    pub async fn get(&self, path: &str, query: &[(&str, String)], creds: &Creds<'_>) -> Reply {
        self.request(Method::GET, path, query, None, creds).await
    }

    pub async fn post(&self, path: &str, body: Value, creds: &Creds<'_>) -> Reply {
        self.request(Method::POST, path, &[], Some(body), creds).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
        creds: &Creds<'_>,
    ) -> Reply {
        let mut url = format!("{}{}", self.base_url, path);
        // buildQueryString：丢弃空值后 encodeURIComponent 拼接
        let qs: Vec<String> = query
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs.join("&"));
        }

        let mut attempt = 0;
        loop {
            // 429 退避：等到全局暂停结束（被 429 拒绝的请求后端未处理，重发安全）
            let until = *self.backoff_until.lock().unwrap();
            if let Some(t) = until {
                tokio::time::sleep_until(t).await;
            }
            let mut req = self.http.request(method.clone(), &url).headers(self.headers(creds));
            if let Some(b) = &body {
                req = req.json(b);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => return Reply { rotated_session_id: None, result: Err(e.into()) },
            };
            if resp.status().as_u16() == 429 {
                let wait = retry_after(resp.headers()).unwrap_or(DEFAULT_RETRY_AFTER);
                {
                    let mut b = self.backoff_until.lock().unwrap();
                    let t = tokio::time::Instant::now() + wait.min(MAX_RETRY_AFTER);
                    *b = Some(b.map_or(t, |old| old.max(t)));
                }
                attempt += 1;
                tracing::warn!(path, ?wait, attempt, "http 429, backing off");
                if attempt <= MAX_429_RETRIES && wait <= MAX_RETRY_AFTER {
                    continue;
                }
            }
            let rotated_session_id = session_cookie(resp.headers());
            return Reply { rotated_session_id, result: unwrap_envelope(resp).await };
        }
    }

    fn headers(&self, creds: &Creds<'_>) -> HeaderMap {
        let d = &self.device;
        let mut trace = [0u8; 16];
        let _ = getrandom::fill(&mut trace);
        let pairs: Vec<(&str, String)> = vec![
            ("agentClientId", creds.client_id.to_string()),
            ("bnc-uuid", creds.client_id.to_string()),
            ("agentClientType", "AGENT_CLI".into()),
            ("agentClientVersion", AGENT_CLIENT_VERSION.into()),
            ("clientVersion", AGENT_CLIENT_VERSION.into()),
            ("version_code", AGENT_CLIENT_VERSION.into()),
            ("agentClientSystem", d.system.clone()),
            ("agentClientMac", d.mac.clone()),
            ("device_name", d.hostname.clone()),
            ("system_lang", d.lang.clone()),
            ("timezone", d.timezone.clone()),
            ("system_version", d.system_version.clone()),
            ("x-trace-id", hex::encode(trace)),
        ];
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            if let Ok(v) = v.parse() {
                h.insert(k, v);
            }
        }
        if let Some(sid) = creds.session_id
            && let Ok(v) = format!("agentSessionId={sid}").parse()
        {
            h.insert(reqwest::header::COOKIE, v);
        }
        h
    }
}

async fn unwrap_envelope(resp: reqwest::Response) -> Result<Value> {
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Error::Http(status));
    }
    let env: Value = resp.json().await.map_err(|e| Error::Network(format!("bad json: {e}")))?;
    let code = env.get("code").and_then(Value::as_str).unwrap_or("");
    if code != "000000" {
        return Err(Error::Backend {
            code: code.to_string(),
            message: env.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        });
    }
    Ok(env.get("data").cloned().unwrap_or(Value::Null))
}

/// Retry-After：秒数（可带小数）。HTTP 日期格式不解析，按缺省处理。
fn retry_after(h: &HeaderMap) -> Option<Duration> {
    let s = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(Duration::from_secs_f64)
}

fn session_cookie(h: &HeaderMap) -> Option<String> {
    h.get_all(reqwest::header::SET_COOKIE).iter().find_map(|v| {
        let s = v.to_str().ok()?;
        let first = s.split(';').next()?.trim();
        let val = first.strip_prefix("agentSessionId=")?;
        (!val.is_empty()).then(|| val.to_string())
    })
}

/// 与 JS encodeURIComponent 等价。
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_js() {
        assert_eq!(encode("a b,c/d"), "a%20b%2Cc%2Fd");
        assert_eq!(encode("CT_501"), "CT_501");
    }

    #[test]
    fn parses_session_cookie() {
        let mut h = HeaderMap::new();
        h.append(reqwest::header::SET_COOKIE, "other=1; Path=/".parse().unwrap());
        h.append(reqwest::header::SET_COOKIE, "agentSessionId=abc; Path=/; HttpOnly".parse().unwrap());
        assert_eq!(session_cookie(&h).as_deref(), Some("abc"));
    }
}
