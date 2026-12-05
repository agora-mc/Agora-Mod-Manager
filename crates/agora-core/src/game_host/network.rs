use super::host_error;
use crate::ctx::CoreContext;
use crate::error::LauncherResult;
use crate::http_client::{self, ClientCategory, HostPolicy, HttpClients};
use crate::network::{self, NetworkPolicy};
use crate::{connectivity, download, network_gate};
use agora_game_api::{
    DownloadProgress, GameError, GameFuture, GameHttp, GameResult, HostBlockingReply,
    HostClientCategory, HostDownload, HostHttpMethod, HostHttpReply, HostHttpRequest,
    HostNetworkGate, HostRequestPolicy, LaunchNetworkPolicy, NetworkCategory,
};
use serde_json::Value;
use std::error::Error;

impl From<HostClientCategory> for ClientCategory {
    fn from(category: HostClientCategory) -> Self {
        match category {
            HostClientCategory::MojangMetadata => Self::MojangMetadata,
            HostClientCategory::MojangContent => Self::MojangContent,
            HostClientCategory::Loader => Self::Loader,
            HostClientCategory::Modrinth => Self::Modrinth,
            HostClientCategory::Modpack => Self::Modpack,
            HostClientCategory::GitHub => Self::GitHub,
            HostClientCategory::Microsoft => Self::Microsoft,
            HostClientCategory::JavaRuntime => Self::JavaRuntime,
            HostClientCategory::ConsentedContent => Self::ConsentedContent,
            HostClientCategory::CommunityImage => Self::CommunityImage,
            HostClientCategory::LogUpload => Self::LogUpload,
            HostClientCategory::GameServer => Self::GameServer,
        }
    }
}

impl<'a> From<HostRequestPolicy<'a>> for HostPolicy<'a> {
    fn from(policy: HostRequestPolicy<'a>) -> Self {
        match policy {
            HostRequestPolicy::Allowlist => Self::Allowlist,
            HostRequestPolicy::SignedManifest(host) => Self::SignedManifest(host),
            HostRequestPolicy::AnyPublicHost => Self::AnyPublicHost,
            HostRequestPolicy::UserConsented => Self::UserConsented,
            HostRequestPolicy::ProviderDeclared(hosts) => Self::ProviderDeclared(hosts),
        }
    }
}

fn http_method(method: HostHttpMethod) -> reqwest::Method {
    match method {
        HostHttpMethod::Get => reqwest::Method::GET,
        HostHttpMethod::Post => reqwest::Method::POST,
        HostHttpMethod::Put => reqwest::Method::PUT,
        HostHttpMethod::Delete => reqwest::Method::DELETE,
    }
}

struct Gate(network_gate::SharedGate);

impl HostNetworkGate for Gate {
    fn authorize_request(&self, category: HostClientCategory, _url: &str) -> GameResult<()> {
        // The existing gate decides by category. URL policy belongs to each transport.
        self.0.check(category.into()).map_err(host_error)
    }

    fn authorize_launch_request(
        &self,
        policy: &LaunchNetworkPolicy,
        category: NetworkCategory,
        _url: &str,
    ) -> GameResult<()> {
        network::check_launch_request_with(&*self.0, &NetworkPolicy(policy.clone()), category)
            .map_err(host_error)
    }
}

impl HostNetworkGate for CoreContext {
    fn authorize_request(&self, category: HostClientCategory, url: &str) -> GameResult<()> {
        Gate(self.network_gate()).authorize_request(category, url)
    }

    fn authorize_launch_request(
        &self,
        policy: &LaunchNetworkPolicy,
        category: NetworkCategory,
        url: &str,
    ) -> GameResult<()> {
        Gate(self.network_gate()).authorize_launch_request(policy, category, url)
    }
}

/// For requests that historically use the process gate instead of a context's gate.
pub fn process_network_gate() -> impl HostNetworkGate {
    Gate(network_gate::current())
}

/// Preserve the connection already held by a caller reading a launch snapshot.
pub fn launch_network_policy_from_db(conn: &rusqlite::Connection) -> LaunchNetworkPolicy {
    NetworkPolicy::from_db(conn).0
}

pub fn check_launch_policy(
    policy: &LaunchNetworkPolicy,
    category: NetworkCategory,
) -> GameResult<()> {
    NetworkPolicy(policy.clone())
        .check(category)
        .map_err(host_error)
}

/// For checked requests whose callers have no shared context.
pub fn standalone_http() -> GameResult<impl GameHttp> {
    HttpClients::new().map_err(host_error)
}

pub fn record_reachable() {
    connectivity::record_reachable();
}

pub fn record_unreachable() {
    connectivity::record_unreachable();
}

pub fn redirect_refusal(error: &(dyn Error + 'static)) -> Option<GameError> {
    error
        .downcast_ref::<reqwest::Error>()
        .and_then(http_client::denial_from_request_error)
        .map(host_error)
}

pub fn request_error(error: impl Error + 'static) -> GameError {
    let error: Box<dyn Error> = Box::new(error);
    let launcher_error = match error.downcast::<reqwest::Error>() {
        Ok(error) => http_client::request_error(*error),
        Err(_) => http_client::transport_failure(),
    };
    host_error(launcher_error)
}

pub fn transport_failure() -> GameError {
    host_error(http_client::transport_failure())
}

pub async fn download_standalone(request: HostDownload<'_>) -> GameResult<Vec<u8>> {
    match request {
        HostDownload::Mod(url) => download::download_mod_bytes_standalone(url).await,
        HostDownload::Pinned { url, pinned_host } => {
            download::download_pinned_bytes_standalone(url, pinned_host).await
        }
    }
    .map_err(host_error)
}

pub fn download_consented_blocking(url: &str) -> GameResult<Vec<u8>> {
    download::download_consented_bytes_blocking(url).map_err(host_error)
}

#[cfg(feature = "test-support")]
pub fn checked_reply_for_test(
    response: reqwest::Response,
    category: HostClientCategory,
) -> GameResult<Box<dyn HostHttpReply>> {
    reply(Ok(response), category)
}

struct CheckedReply {
    response: reqwest::Response,
    category: ClientCategory,
}

fn reply(
    response: LauncherResult<reqwest::Response>,
    category: HostClientCategory,
) -> GameResult<Box<dyn HostHttpReply>> {
    Ok(Box::new(CheckedReply {
        response: response.map_err(host_error)?,
        category: category.into(),
    }))
}

impl HostHttpReply for CheckedReply {
    fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    fn url(&self) -> &str {
        self.response.url().as_str()
    }

    fn headers(&self) -> Vec<(String, Vec<u8>)> {
        self.response
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
            .collect()
    }

    fn checked_bytes(self: Box<Self>, cap: Option<u64>) -> GameFuture<'static, Vec<u8>> {
        Box::pin(async move {
            http_client::checked_response_bytes_with_cap(self.response, self.category, cap)
                .await
                .map_err(host_error)
        })
    }

    fn checked_text(self: Box<Self>) -> GameFuture<'static, String> {
        Box::pin(async move {
            http_client::checked_response_text(self.response, self.category)
                .await
                .map_err(host_error)
        })
    }

    fn text(self: Box<Self>) -> GameFuture<'static, String> {
        Box::pin(async move {
            self.response.text().await.map_err(|error| GameError {
                code: "ERR_RESPONSE_ENCODING".into(),
                message: error.to_string(),
            })
        })
    }

    fn json(self: Box<Self>) -> GameFuture<'static, Value> {
        Box::pin(async move {
            self.response.json().await.map_err(|error| GameError {
                code: "ERR_JSON_DECODE".into(),
                message: error.to_string(),
            })
        })
    }
}

impl GameHttp for HttpClients {
    fn shared(&self) -> std::sync::Arc<dyn GameHttp> {
        std::sync::Arc::new(self.clone())
    }

    fn authorize_request(&self, category: HostClientCategory, _url: &str) -> GameResult<()> {
        self.authorize(category.into()).map_err(host_error)
    }

    fn open_http<'a>(
        &'a self,
        request: HostHttpRequest<'a>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>> {
        Box::pin(async move {
            reply(
                http_client::checked_send_with_timeout(
                    self,
                    request.category.into(),
                    http_method(request.method),
                    request.url,
                    request.headers,
                    request.body,
                    (request.content_type, request.timeout),
                )
                .await,
                request.category,
            )
        })
    }

    fn open_get<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        policy: HostRequestPolicy<'a>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>> {
        Box::pin(async move {
            reply(
                http_client::checked_request_with_policy(self, category.into(), url, policy.into())
                    .await,
                category,
            )
        })
    }

    fn open_form<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        fields: &'a [(&'a str, &'a str)],
        headers: &'a [(String, String)],
    ) -> GameFuture<'a, Box<dyn HostHttpReply>> {
        Box::pin(async move {
            reply(
                http_client::checked_post_form(self, category.into(), url, fields, headers).await,
                category,
            )
        })
    }

    fn open_json<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        body: &'a Value,
        headers: &'a [(String, String)],
    ) -> GameFuture<'a, Box<dyn HostHttpReply>> {
        Box::pin(async move {
            reply(
                http_client::checked_post_json(self, category.into(), url, body, headers).await,
                category,
            )
        })
    }

    fn open_get_with_headers<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        headers: Vec<(String, String)>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>> {
        Box::pin(async move {
            reply(
                http_client::checked_request_with_headers(self, category.into(), url, headers)
                    .await,
                category,
            )
        })
    }

    fn get_bytes<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        policy: HostRequestPolicy<'a>,
    ) -> GameFuture<'a, Vec<u8>> {
        Box::pin(async move {
            match policy {
                HostRequestPolicy::Allowlist => {
                    http_client::checked_get_bytes(self, category.into(), url).await
                }
                other => {
                    http_client::checked_get_bytes_with_policy(
                        self,
                        category.into(),
                        url,
                        other.into(),
                    )
                    .await
                }
            }
            .map_err(host_error)
        })
    }

    fn open_get_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
    ) -> GameResult<HostBlockingReply> {
        let response = http_client::blocking_checked_request(self, category.into(), url)
            .map_err(host_error)?;
        Ok(HostBlockingReply {
            status: response.status().as_u16(),
            url: response.url().to_string(),
            content_length: response.content_length(),
            body: Box::new(response),
        })
    }

    fn get_bytes_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
        policy: HostRequestPolicy<'_>,
    ) -> GameResult<Vec<u8>> {
        match policy {
            HostRequestPolicy::Allowlist => {
                http_client::blocking_checked_get_bytes(self, category.into(), url)
            }
            other => http_client::blocking_checked_get_bytes_with_policy(
                self,
                category.into(),
                url,
                other.into(),
            ),
        }
        .map_err(host_error)
    }

    fn post_json_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
        body: &Value,
    ) -> GameResult<Vec<u8>> {
        http_client::blocking_checked_post_json(self, category.into(), url, body)
            .map_err(host_error)
    }

    fn download<'a>(&'a self, request: HostDownload<'a>) -> GameFuture<'a, Vec<u8>> {
        Box::pin(async move {
            match request {
                HostDownload::Mod(url) => download::download_mod_bytes(self, url).await,
                HostDownload::Pinned { url, pinned_host } => {
                    download::download_pinned_bytes(self, url, pinned_host).await
                }
            }
            .map_err(host_error)
        })
    }

    fn download_modpack<'a>(
        &'a self,
        url: &'a str,
        progress: &'a mut DownloadProgress<'a>,
    ) -> GameFuture<'a, Vec<u8>> {
        Box::pin(async move {
            download::download_modpack_bytes_with_progress(self, url, progress)
                .await
                .map_err(host_error)
        })
    }
}
