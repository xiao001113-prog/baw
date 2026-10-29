use serde::Serialize;
use serde_json::Value;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    InvalidParams(String),
    #[error("unknown method: {0}")]
    UnknownMethod(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    /// 本地访问令牌缺失 / 错误，或跨站请求
    #[error("{0}")]
    Unauthorized(String),
    #[error("session is not logged in")]
    NotLoggedIn,
    #[error("session expired, please sign in again")]
    SessionExpired,
    #[error("{0}")]
    Login(String),
    /// 后端 `code != "000000"`，或业务层 `data.code != "000000"`。
    #[error("backend {code}: {message}")]
    Backend { code: String, message: String },
    #[error("http status {0}")]
    Http(u16),
    #[error("network: {0}")]
    Network(String),
    #[error("internal: {0}")]
    Internal(String),
    /// 附带发给后端的请求体（contract preview 被后端拒绝时，便于排查模拟回滚）；其余同内层错误。
    #[error("{0}")]
    WithRequest(Box<Error>, Value),
}

impl Error {
    /// 对外稳定的错误名（WS 响应里的 `error.code`）。后端 code 映射见 baw-api.md §17.1。
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidParams(_) => "INVALID_PARAMS",
            Error::UnknownMethod(_) => "UNKNOWN_METHOD",
            Error::SessionNotFound(_) => "SESSION_NOT_FOUND",
            Error::Unauthorized(_) => "UNAUTHORIZED",
            Error::NotLoggedIn => "NOT_LOGGED_IN",
            Error::SessionExpired => "SESSION_EXPIRED",
            Error::Login(_) => "LOGIN_FAILED",
            Error::Backend { code, .. } => match code.as_str() {
                "000014" | "000015" => "APP_CONFIRMATION_REQUIRED",
                "100001005" => "SESSION_EXPIRED",
                "351701" => "AUTH_REJECTED",
                "351727" | "351728" | "351729" | "351730" | "351731" | "351732" | "351733" => {
                    "SPEEDUP_CANCEL_FAILED"
                }
                "351803" => "DEV_MODE_RISK_BLOCKED",
                "351805" => "SIMULATION_FAILED",
                "351806" => "PREVIEW_EXPIRED",
                _ => "SERVICE_ERROR",
            },
            Error::Http(401 | 403) => "UNAUTHORIZED",
            Error::Http(408 | 504) => "REQUEST_TIMEOUT",
            Error::Http(429 | 503) => "SERVICE_UNAVAILABLE",
            Error::Http(_) | Error::Network(_) => "NETWORK_ERROR",
            Error::Internal(_) => "INTERNAL",
            Error::WithRequest(e, _) => e.code(),
        }
    }

    pub fn backend_code(&self) -> Option<&str> {
        match self {
            Error::Backend { code, .. } => Some(code),
            Error::WithRequest(e, _) => e.backend_code(),
            _ => None,
        }
    }

    pub fn to_wire(&self) -> WireError {
        WireError {
            code: self.code(),
            message: self.to_string(),
            backend_code: self.backend_code().map(str::to_owned),
            request: match self {
                Error::WithRequest(_, r) => Some(r.clone()),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_code: Option<String>,
    /// 发给后端的请求体（目前只有 contract preview 被后端拒绝时有）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Value>,
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Network(e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Internal(e.to_string())
    }
}
