//! 发请求前的参数校验与换算，规则照搬原 CLI（baw-api.md §2）。

use serde::{Deserialize, Deserializer};

use crate::error::{Error, Result};

pub const NATIVE_TOKEN: &str = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn bad(msg: impl Into<String>) -> Error {
    Error::InvalidParams(msg.into())
}

/// binanceChainId 统一为字符串，接受 JSON 数字或字符串。
pub fn de_chain<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        S(String),
        N(u64),
    }
    Ok(match V::deserialize(d)? {
        V::S(s) => s,
        V::N(n) => n.to_string(),
    })
}

pub fn de_chain_opt<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    struct W(#[serde(deserialize_with = "de_chain")] String);
    Ok(Option::<W>::deserialize(d)?.map(|w| w.0))
}

pub fn chain(c: &str) -> Result<()> {
    let ok = !c.is_empty() && c.len() <= 16 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok { Ok(()) } else { Err(bad(format!("invalid chainId: {c}"))) }
}

pub fn is_solana(chain: &str) -> bool {
    chain == "CT_501"
}

/// 人类可读金额：`^\d+(\.\d+)?$`，0 < x ≤ 1e18。
pub fn amount(field: &str, s: &str) -> Result<()> {
    let (int, frac) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let shape = digits(int) && frac.is_none_or(digits);
    let v: f64 = s.parse().unwrap_or(0.0);
    if shape && v > 0.0 && v <= 1e18 { Ok(()) } else { Err(bad(format!("invalid {field}: {s}"))) }
}

pub fn evm_address(s: &str) -> bool {
    s.len() == 42 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn solana_address(s: &str) -> bool {
    (32..=44).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() && !matches!(b, b'0' | b'O' | b'I' | b'l'))
}

pub fn address(field: &str, chain: &str, s: &str) -> Result<()> {
    let ok = if is_solana(chain) { solana_address(s) || evm_address(s) } else { evm_address(s) };
    if ok { Ok(()) } else { Err(bad(format!("invalid {field}: {s}"))) }
}

/// CLI 输入 `auto` 或百分数 0–100；发给后端时数字除以 100（`1` → `"0.01"`）。
pub fn slippage(s: &str) -> Result<String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok("auto".into());
    }
    match s.trim_end_matches('%').parse::<f64>() {
        Ok(v) if (0.0..=100.0).contains(&v) => Ok((v / 100.0).to_string()),
        _ => Err(bad(format!("invalid slippage: {s} (use auto or 0-100)"))),
    }
}

pub fn gas_level(s: Option<&str>) -> Result<String> {
    match s.map(str::to_ascii_uppercase).as_deref() {
        None => Ok("MEDIUM".into()),
        Some(l @ ("LOW" | "MEDIUM" | "HIGH")) => Ok(l.into()),
        Some(l) => Err(bad(format!("invalid gasLevel: {l}"))),
    }
}

/// 仅 ETH / BSC / Solana 支持 MEV 保护，默认开；其他链强制关。
pub fn mev(chain: &str, requested: Option<bool>) -> bool {
    matches!(chain, "1" | "56" | "CT_501") && requested.unwrap_or(true)
}

pub fn wei(s: &str) -> Result<()> {
    let ok = match s.strip_prefix("0x") {
        Some(h) => !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
    };
    if ok { Ok(()) } else { Err(bad(format!("invalid value (wei): {s}"))) }
}

pub fn calldata(s: &str) -> Result<()> {
    let ok = s.strip_prefix("0x").is_some_and(|h| h.len() % 2 == 0 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    if ok { Ok(()) } else { Err(bad("invalid inputData: must be 0x-prefixed hex")) }
}

pub fn gas_limit(v: u64) -> Result<()> {
    if (21_000..=15_000_000).contains(&v) { Ok(()) } else { Err(bad("gasLimit must be 21000-15000000")) }
}

pub fn tx_hash(s: &str) -> Result<()> {
    let ok = s.len() == 66 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit());
    // Solana 签名是 base58
    if ok || solana_like_sig(s) { Ok(()) } else { Err(bad(format!("invalid txHash: {s}"))) }
}

fn solana_like_sig(s: &str) -> bool {
    (64..=90).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn order_id(field: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok { Ok(()) } else { Err(bad(format!("invalid {field}: {s}"))) }
}

pub fn page(page: u32, size: u32) -> Result<()> {
    if (1..=10_000).contains(&page) && (1..=100).contains(&size) {
        Ok(())
    } else {
        Err(bad("page must be 1-10000, pageSize 1-100"))
    }
}

/// 限价单 triggerPrice：USD 字符串，去掉 `$`，0 < x ≤ 1e15。
pub fn trigger_price(s: &str) -> Result<String> {
    let t = s.trim_start_matches('$');
    match t.parse::<f64>() {
        Ok(v) if v > 0.0 && v <= 1e15 => Ok(t.to_string()),
        _ => Err(bad(format!("invalid triggerPrice: {s}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        assert_eq!(slippage("1").unwrap(), "0.01");
        assert_eq!(slippage("0.5").unwrap(), "0.005");
        assert_eq!(slippage("auto").unwrap(), "auto");
        assert!(slippage("101").is_err());
        assert!(amount("amount", "0.1").is_ok());
        assert!(amount("amount", "0").is_err());
        assert!(amount("amount", "1e5").is_err());
        assert!(amount("amount", ".5").is_err());
        assert!(mev("56", None));
        assert!(!mev("8453", Some(true)));
        assert!(evm_address(NATIVE_TOKEN));
        assert!(wei("0x1f").is_ok() && wei("100").is_ok() && wei("-1").is_err());
        assert!(calldata("0x70a08231").is_ok() && calldata("0x123").is_err());
        assert_eq!(trigger_price("$1.5").unwrap(), "1.5");
    }
}
