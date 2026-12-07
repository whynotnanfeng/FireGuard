//! HTTP 传输层：remote 与 sidecar 共用，只负责发请求与错误归类。
//!
//! 出域校验、重试、熔断、限流与审计在 [`crate::remote`] 内统一处理，
//! 传输层不感知业务策略，也不把完整 URL 或响应体写进错误信息。

use std::time::Duration;

use fg_contracts::ports::model_backend::BackendError;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, Response, Url};

/// 传输失败统一归类：超时与其它传输错误分开，便于调用方决定是否重试。
pub(crate) fn map_transport_error(err: reqwest::Error) -> BackendError {
    if err.is_timeout() {
        BackendError::Timeout
    } else {
        BackendError::Transport("HTTP 传输失败".to_string())
    }
}

pub(crate) struct HttpTransport {
    client: Client,
    timeout: Duration,
    auth_token: Option<String>,
}

impl HttpTransport {
    pub(crate) fn new(timeout: Duration, auth_token: Option<String>) -> Self {
        Self {
            client: Client::new(),
            timeout,
            auth_token,
        }
    }

    fn request(&self, method: reqwest::Method, url: Url) -> reqwest::RequestBuilder {
        let builder = self.client.request(method, url).timeout(self.timeout);
        match &self.auth_token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    pub(crate) async fn post_json(
        &self,
        url: Url,
        body: Vec<u8>,
        mask_inputs: bool,
    ) -> Result<Response, BackendError> {
        let mut builder = self
            .request(reqwest::Method::POST, url)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if mask_inputs {
            builder = builder.header("x-fg-mask-inputs", "1");
        }
        builder.send().await.map_err(map_transport_error)
    }

    pub(crate) async fn get(&self, url: Url) -> Result<Response, BackendError> {
        self.request(reqwest::Method::GET, url)
            .send()
            .await
            .map_err(map_transport_error)
    }
}
