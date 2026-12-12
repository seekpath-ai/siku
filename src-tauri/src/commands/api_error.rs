use std::fmt;

use reqwest::StatusCode;
use serde::Serialize;

/// Machine-readable cause of a failed relay/account request. The frontend maps
/// these to friendly, actionable copy; the raw technical text stays in
/// `detail` for the "详情" section only (reqwest errors embed the URL, which
/// must never be the primary message).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorKind {
    Timeout,
    Unreachable,
    Auth,
    Forbidden,
    NotFound,
    RateLimited,
    Server,
    Config,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
            detail: None,
        }
    }

    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = Some(status.as_u16());
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        if !detail.is_empty() {
            self.detail = Some(detail.chars().take(300).collect());
        }
        self
    }

    /// Map a transport failure. A connect/timeout error can mean "no network"
    /// or "server unreachable"; the frontend combines it with the OS network
    /// state to pick the offline wording.
    pub fn from_reqwest(error: &reqwest::Error) -> Self {
        let detail = error.to_string();
        let lower = detail.to_lowercase();
        // Failed certificate verification is a configuration problem, not a
        // transient outage — retrying cannot fix it.
        if lower.contains("certificate") || lower.contains("tls") || lower.contains("ssl") {
            return Self::new(
                ApiErrorKind::Config,
                "无法验证同步服务器的安全证书，请检查服务器地址或证书",
            )
            .with_detail(detail);
        }
        if error.is_timeout() {
            Self::new(ApiErrorKind::Timeout, "连接云端服务超时").with_detail(detail)
        } else if error.is_connect() {
            Self::new(
                ApiErrorKind::Unreachable,
                "无法连接云端服务，请检查网络或服务器地址",
            )
            .with_detail(detail)
        } else if error.is_builder() {
            Self::new(ApiErrorKind::Config, "同步服务器地址无效").with_detail(detail)
        } else {
            Self::new(ApiErrorKind::Unknown, "网络请求失败，请稍后重试").with_detail(detail)
        }
    }

    pub fn from_status(status: StatusCode, body: &str) -> Self {
        let detail: String = body.trim().chars().take(300).collect();
        let error = match status.as_u16() {
            401 => Self::new(ApiErrorKind::Auth, "登录已过期，请重新登录"),
            403 => Self::new(ApiErrorKind::Forbidden, "当前账号没有执行此操作的权限"),
            404 => Self::new(
                ApiErrorKind::NotFound,
                "同步服务接口不存在，请确认服务器地址或服务端版本",
            ),
            429 => Self::new(ApiErrorKind::RateLimited, "云端服务繁忙，请稍后重试"),
            code if (500..=599).contains(&code) => Self::new(
                ApiErrorKind::Server,
                format!("云端服务暂时异常（HTTP {code}）"),
            ),
            code => Self::new(
                ApiErrorKind::Unknown,
                format!("云端服务返回错误（HTTP {code}）"),
            ),
        }
        .with_status(status);
        if detail.is_empty() {
            error
        } else {
            error.with_detail(detail)
        }
    }

    /// Convert an internal string error. Only the auth-expiry / transport
    /// markers are recognized; everything else is an unknown failure.
    pub fn from_message(message: impl Into<String>) -> Self {
        let message = message.into();
        let kind = if message.contains("登录已过期") {
            ApiErrorKind::Auth
        } else if message.contains("超时") {
            ApiErrorKind::Timeout
        } else if message.contains("无法连接") || message.contains("连接中断") {
            ApiErrorKind::Unreachable
        } else {
            ApiErrorKind::Unknown
        };
        Self::new(kind, message)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<String> for ApiError {
    fn from(message: String) -> Self {
        Self::from_message(message)
    }
}

impl From<&str> for ApiError {
    fn from(message: &str) -> Self {
        Self::from_message(message)
    }
}
