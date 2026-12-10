use agora_core::error::{LauncherError, LauncherResult};
pub use agora_game_api::HostClientCategory as ClientCategory;
use agora_game_api::{GameHttp, HostRequestPolicy};

pub async fn checked_get_json<T: serde::de::DeserializeOwned>(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
) -> LauncherResult<T> {
    let bytes = checked_get_bytes(http, category, url).await?;
    serde_json::from_slice(&bytes).map_err(|error| LauncherError::Generic {
        code: "ERR_JSON_DECODE".into(),
        message: format!("Failed to decode response JSON: {error}"),
    })
}

pub async fn checked_get_bytes(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
) -> LauncherResult<Vec<u8>> {
    Ok(http
        .get_bytes(category, url, HostRequestPolicy::Allowlist)
        .await?)
}

pub async fn checked_get_bytes_with_policy(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
    policy: HostRequestPolicy<'_>,
) -> LauncherResult<Vec<u8>> {
    Ok(http.get_bytes(category, url, policy).await?)
}

pub fn blocking_checked_get_bytes(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
) -> LauncherResult<Vec<u8>> {
    Ok(http.get_bytes_blocking(category, url, HostRequestPolicy::Allowlist)?)
}

pub fn blocking_checked_get_bytes_with_policy(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
    policy: HostRequestPolicy<'_>,
) -> LauncherResult<Vec<u8>> {
    Ok(http.get_bytes_blocking(category, url, policy)?)
}

pub fn blocking_checked_post_json(
    http: &dyn GameHttp,
    category: ClientCategory,
    url: &str,
    body: &serde_json::Value,
) -> LauncherResult<Vec<u8>> {
    Ok(http.post_json_blocking(category, url, body)?)
}

pub fn status(code: u16) -> reqwest::StatusCode {
    reqwest::StatusCode::from_u16(code).expect("host HTTP status comes from a response")
}
