use crate::{GameFuture, GameResult};
use serde_json::Value;
use std::{io::Read, sync::Arc, time::Duration};

/// Remove credentials, query parameters, and fragments before logging a URL.
pub fn sanitized_url_for_log(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "<invalid-url>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostClientCategory {
    MojangMetadata,
    MojangContent,
    Loader,
    Modrinth,
    Modpack,
    GitHub,
    Microsoft,
    JavaRuntime,
    ConsentedContent,
    CommunityImage,
    LogUpload,
    GameServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkCategory {
    MicrosoftAuthentication = 0,
    MojangMetadata = 1,
    MojangContent = 2,
    LoaderMetadataAndContent = 3,
    JavaRuntime = 4,
}

impl From<NetworkCategory> for HostClientCategory {
    fn from(category: NetworkCategory) -> Self {
        match category {
            NetworkCategory::MicrosoftAuthentication => Self::Microsoft,
            NetworkCategory::MojangMetadata => Self::MojangMetadata,
            NetworkCategory::MojangContent => Self::MojangContent,
            NetworkCategory::LoaderMetadataAndContent => Self::Loader,
            NetworkCategory::JavaRuntime => Self::JavaRuntime,
        }
    }
}

/// The five launch preferences captured at the start of an operation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct LaunchNetworkPolicy(u8);

impl LaunchNetworkPolicy {
    pub const fn all_enabled() -> Self {
        Self(0b1_1111)
    }

    pub const fn all_disabled() -> Self {
        Self(0)
    }

    pub fn set_category(&mut self, category: NetworkCategory, enabled: bool) {
        let bit = 1 << category as u8;
        if enabled {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    pub fn with_category(mut self, category: NetworkCategory, enabled: bool) -> Self {
        self.set_category(category, enabled);
        self
    }

    pub fn is_enabled(&self, category: NetworkCategory) -> bool {
        self.0 & (1 << category as u8) != 0
    }
}

/// The launch snapshot and the live request gate have distinct lifetimes.
pub trait HostNetworkGate: Send + Sync {
    fn authorize_request(&self, category: HostClientCategory, url: &str) -> GameResult<()>;
    fn authorize_launch_request(
        &self,
        policy: &LaunchNetworkPolicy,
        category: NetworkCategory,
        url: &str,
    ) -> GameResult<()>;
}

#[derive(Clone, Copy)]
pub enum HostRequestPolicy<'a> {
    Allowlist,
    SignedManifest(&'a str),
    AnyPublicHost,
    UserConsented,
    ProviderDeclared(&'a [String]),
}

#[derive(Clone, Copy)]
pub enum HostHttpMethod {
    Get,
    Post,
    Put,
    Delete,
}

pub struct HostHttpRequest<'a> {
    pub method: HostHttpMethod,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub body: Option<Vec<u8>>,
    pub content_type: Option<&'a str>,
    pub category: HostClientCategory,
    pub timeout: Option<Duration>,
    /// A caller may tighten the host category's cap.
    pub max_response_bytes: Option<u64>,
}

/// Deliberately has no `Debug` implementation. Responses can include credentials.
pub struct HostHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

/// An already-authorized HTTP response for callers that inspect status or the final URL
/// before deciding how to read the body.
pub trait HostHttpReply: Send {
    fn status(&self) -> u16;
    fn url(&self) -> &str;
    fn headers(&self) -> Vec<(String, Vec<u8>)>;
    fn checked_bytes(self: Box<Self>, cap: Option<u64>) -> GameFuture<'static, Vec<u8>>;
    fn checked_text(self: Box<Self>) -> GameFuture<'static, String>;
    fn text(self: Box<Self>) -> GameFuture<'static, String>;
    fn json(self: Box<Self>) -> GameFuture<'static, Value>;
}

pub struct HostBlockingReply {
    pub status: u16,
    pub url: String,
    pub content_length: Option<u64>,
    pub body: Box<dyn Read>,
}

pub enum HostDownload<'a> {
    Mod(&'a str),
    Pinned { url: &'a str, pinned_host: &'a str },
}

pub type DownloadProgress<'a> = dyn FnMut(u64, Option<u64>) + Send + 'a;

pub trait GameHttp: Send + Sync {
    /// An owned handle to the same clients and gate for an independently spawned request.
    fn shared(&self) -> Arc<dyn GameHttp>;
    fn authorize_request(&self, category: HostClientCategory, url: &str) -> GameResult<()>;

    fn http_request<'a>(
        &'a self,
        request: HostHttpRequest<'a>,
    ) -> GameFuture<'a, HostHttpResponse> {
        Box::pin(async move {
            let cap = request.max_response_bytes;
            let reply = self.open_http(request).await?;
            Ok(HostHttpResponse {
                status: reply.status(),
                headers: reply.headers(),
                body: reply.checked_bytes(cap).await?,
            })
        })
    }

    fn open_http<'a>(
        &'a self,
        request: HostHttpRequest<'a>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>>;
    fn open_get<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        policy: HostRequestPolicy<'a>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>>;
    fn open_form<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        fields: &'a [(&'a str, &'a str)],
        headers: &'a [(String, String)],
    ) -> GameFuture<'a, Box<dyn HostHttpReply>>;
    fn open_json<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        body: &'a Value,
        headers: &'a [(String, String)],
    ) -> GameFuture<'a, Box<dyn HostHttpReply>>;
    fn open_get_with_headers<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        headers: Vec<(String, String)>,
    ) -> GameFuture<'a, Box<dyn HostHttpReply>>;
    fn get_bytes<'a>(
        &'a self,
        category: HostClientCategory,
        url: &'a str,
        policy: HostRequestPolicy<'a>,
    ) -> GameFuture<'a, Vec<u8>>;
    fn open_get_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
    ) -> GameResult<HostBlockingReply>;
    fn get_bytes_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
        policy: HostRequestPolicy<'_>,
    ) -> GameResult<Vec<u8>>;
    fn post_json_blocking(
        &self,
        category: HostClientCategory,
        url: &str,
        body: &Value,
    ) -> GameResult<Vec<u8>>;
    fn download<'a>(&'a self, request: HostDownload<'a>) -> GameFuture<'a, Vec<u8>>;
    fn download_modpack<'a>(
        &'a self,
        url: &'a str,
        progress: &'a mut DownloadProgress<'a>,
    ) -> GameFuture<'a, Vec<u8>>;
}

/// Produce a stable serialization of a JSON value for hashing.
///
/// Sorts object keys recursively, drops `time` and `releaseTime` fields (which
/// Mojang changes when re-releasing the same version), and uses a deterministic
/// serializer with no extra whitespace. This is the same algorithm the compiler
/// generator uses when computing `version_json_sha256`.
pub fn stable_version_json(value: &serde_json::Value) -> String {
    fn strip_and_sort(val: &serde_json::Value) -> serde_json::Value {
        match val {
            serde_json::Value::Object(map) => {
                let mut entries: Vec<_> = map
                    .iter()
                    .filter(|(key, _)| key.as_str() != "time" && key.as_str() != "releaseTime")
                    .map(|(key, value)| (key.clone(), strip_and_sort(value)))
                    .collect();
                entries.sort_by(|(a, _), (b, _)| a.cmp(b));
                serde_json::Value::Object(entries.into_iter().collect())
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(strip_and_sort).collect())
            }
            other => other.clone(),
        }
    }
    let cleaned = strip_and_sort(value);
    serde_json::to_string(&cleaned).expect("stable_version_json serialization must not fail")
}
