//! 协议数据类型：会话快照、方法参数与结构化返回。字段含义见 docs/HTTP_API.md。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 服务端返回的错误（响应里的 `error`）。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RpcError {
    /// 稳定错误名，如 `SESSION_EXPIRED`、`SIMULATION_FAILED`
    pub code: String,
    pub message: String,
    /// 后端原始 code（仅后端错误时有）
    #[serde(default)]
    pub backend_code: Option<String>,
    /// 发给后端的完整 preview 请求体（仅 preview 被后端拒绝时有）
    #[serde(default)]
    pub request: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum State {
    SignedOut,
    AwaitingScan { qr_code_url: String, qr_svg: String, pairing_code: String, expire_at: i64 },
    Connecting,
    Active { session_expire_time: Option<i64>, inactive_sign_out_time: Option<i64> },
    Expired,
    Error { message: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub binance_chain_id: String,
    pub address: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastOp {
    pub method: String,
    pub ok: bool,
    pub at: i64,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub label: String,
    pub state: State,
    pub created_at: i64,
    pub inflight: u32,
    pub addresses: Vec<Address>,
    pub last_op: Option<LastOp>,
}

impl SessionInfo {
    pub fn is_active(&self) -> bool {
        matches!(self.state, State::Active { .. })
    }

    /// 该会话在某条链上的钱包地址。
    pub fn address(&self, chain_id: &str) -> Option<&str> {
        self.addresses.iter().find(|a| a.binance_chain_id == chain_id).map(|a| a.address.as_str())
    }
}

/// `swap.quote` / `swap.execute` / `limit.place` 的参数。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapParams {
    pub chain_id: String,
    pub from_token: String,
    pub to_token: String,
    /// fromToken 的人类可读数量，如 "0.1"
    pub amount: String,
    /// "auto" 或百分数（"1" = 1%）；None 为 auto
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slippage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mev: Option<bool>,
    /// LOW / MEDIUM / HIGH
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_level: Option<String>,
}

impl SwapParams {
    pub fn new(chain_id: impl Into<String>, from_token: impl Into<String>, to_token: impl Into<String>, amount: impl Into<String>) -> Self {
        SwapParams {
            chain_id: chain_id.into(),
            from_token: from_token.into(),
            to_token: to_token.into(),
            amount: amount.into(),
            slippage: None,
            mev: None,
            gas_level: None,
        }
    }

    pub fn slippage(mut self, s: impl Into<String>) -> Self {
        self.slippage = Some(s.into());
        self
    }
}

/// `contract.preview` / `contract.call` 的参数。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractParams {
    pub chain_id: String,
    /// EVM 必填
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// wei，十进制或 0x 十六进制
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// 0x calldata；原生转账用 "0x"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_data: Option<String>,
    /// Solana 必填
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsigned_tx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_limit: Option<u64>,
    /// 缺省取会话在该链上的地址
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// 仅 contract.call：execute 不排队、351716 时复用 requestId 重试
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
}

impl ContractParams {
    /// EVM 调用：`value` 为 wei，`input_data` 为 calldata。
    pub fn evm(chain_id: impl Into<String>, to: impl Into<String>, value: impl Into<String>, input_data: impl Into<String>) -> Self {
        ContractParams {
            chain_id: chain_id.into(),
            to: Some(to.into()),
            value: Some(value.into()),
            input_data: Some(input_data.into()),
            ..Default::default()
        }
    }

    pub fn retry(mut self, on: bool) -> Self {
        self.retry = Some(on);
        self
    }
}

/// `contract.execute` 的返回（`contract.call` 的 `execute` 部分）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    #[serde(default)]
    pub order_id: Option<String>,
    /// 如 BROADCASTED；上链请以 tx.status 为准
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub tx_hash: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTiming {
    pub preview_ms: u64,
    pub wait_ms: u64,
    pub execute_ms: u64,
    pub execute_tries: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContractCallResult {
    /// contract.preview 的完整返回
    pub preview: Value,
    pub execute: ExecuteResult,
    pub timing: CallTiming,
}

/// `session: "all"` 时每个会话的结果。
#[derive(Debug, Clone, Deserialize)]
pub struct PerSession {
    pub session: String,
    pub ok: bool,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    pub version: String,
    pub agent_client_version: String,
    pub methods: Vec<String>,
    pub mutating: Vec<String>,
}
