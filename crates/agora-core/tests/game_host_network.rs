use agora_core::connectivity::{self, ConnectivityState};
use agora_core::ctx::CoreContext;
use agora_core::error::LauncherError;
use agora_core::http_client::{self, ClientCategory, HostPolicy, HttpClients};
use agora_core::network_gate::SettingsGate;
use agora_game_api::{
    GameError, GameHost, HostClientCategory, HostDownload, HostHttpMethod, HostHttpRequest,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn assert_same_error(before: LauncherError, after: GameError, code: &str) {
    assert_eq!(before.code(), code);
    assert_eq!(after.code, code);
    assert_eq!(after.message, before.to_string());
    assert_eq!(
        serde_json::to_vec(&LauncherError::from(after)).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
}

fn request(url: &str, cap: Option<u64>) -> HostHttpRequest<'_> {
    HostHttpRequest {
        method: HostHttpMethod::Get,
        url,
        headers: &[],
        body: None,
        content_type: None,
        category: HostClientCategory::ConsentedContent,
        timeout: Some(Duration::from_secs(3)),
        max_response_bytes: cap,
    }
}

#[tokio::test]
async fn game_host_reuses_gate_redirect_limits_and_connectivity() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = CoreContext::for_testing(root.path().to_owned());
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = reqwest::Proxy::all(format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    ctx.http_clients = HttpClients::for_testing(client)
        .with_test_host_policy(HostPolicy::UserConsented)
        .with_test_dns(Arc::new(|url| {
            assert_eq!(url.host_str(), Some("fixture.invalid"));
            // Policy uses this address. The client always connects to the loopback proxy.
            Ok(vec!["93.184.216.34:80".parse().unwrap()])
        }));
    let gate = Arc::new(SettingsGate::for_context(&ctx));
    let ctx = ctx.with_network_gate(gate);
    let host: &dyn GameHost = &ctx;
    let ok_url = "http://fixture.invalid/ok";
    let redirect_url = "http://fixture.invalid/redirect";

    let direct = |url| {
        http_client::checked_send(
            &ctx.http_clients,
            ClientCategory::ConsentedContent,
            reqwest::Method::GET,
            url,
            &[],
            None,
            None,
        )
    };
    host.set_setting("network_lockdown_enabled", &serde_json::json!(true))
        .unwrap();
    assert_same_error(
        direct(ok_url).await.unwrap_err(),
        host.http()
            .http_request(request(ok_url, None))
            .await
            .err()
            .unwrap(),
        "ERR_NETWORK_LOCKDOWN",
    );
    let pinned_url = "https://fixture.invalid/artifact.jar";
    assert_same_error(
        agora_core::download::download_pinned_bytes(
            &ctx.http_clients,
            pinned_url,
            "fixture.invalid",
        )
        .await
        .unwrap_err(),
        host.http()
            .download(HostDownload::Pinned {
                url: pinned_url,
                pinned_host: "fixture.invalid",
            })
            .await
            .unwrap_err(),
        "ERR_NETWORK_LOCKDOWN",
    );
    assert_same_error(
        ctx.network_gate()
            .check(ClientCategory::MojangContent)
            .unwrap_err(),
        host.outbound_gate()
            .authorize_request(HostClientCategory::MojangContent, ok_url)
            .unwrap_err(),
        "ERR_NETWORK_LOCKDOWN",
    );
    host.set_setting("network_lockdown_enabled", &serde_json::json!(false))
        .unwrap();

    let server = tokio::spawn(async move {
        // A denied request must never arrive, including the redirect's IP-literal target.
        for path in ["redirect", "redirect", "ok", "ok", "large", "large"] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                format!("GET http://fixture.invalid/{path} HTTP/1.1\r\n")
            );
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let reply: &[u8] = match path {
                "redirect" => b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/blocked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "ok" => b"HTTP/1.1 200 OK\r\nX-Fixture: shared\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                _ => b"HTTP/1.1 200 OK\r\nContent-Length: 524288001\r\nConnection: close\r\n\r\n",
            };
            stream.get_mut().write_all(reply).await.unwrap();
        }
    });

    assert_same_error(
        direct(redirect_url).await.unwrap_err(),
        host.http()
            .http_request(request(redirect_url, None))
            .await
            .err()
            .unwrap(),
        "ERR_HTTP_IP_LITERAL",
    );
    assert_eq!(connectivity::snapshot().state, ConnectivityState::Reachable);

    connectivity::record_unreachable();
    let reply = host
        .http()
        .http_request(request(ok_url, Some(3)))
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert!(reply
        .headers
        .contains(&("x-fixture".into(), b"shared".to_vec())));
    assert_eq!(reply.body, b"abc");
    assert_eq!(connectivity::snapshot().state, ConnectivityState::Reachable);
    let small_cap = host
        .http()
        .http_request(request(ok_url, Some(2)))
        .await
        .err()
        .unwrap();
    assert_eq!(small_cap.code, "ERR_RESPONSE_TOO_LARGE");
    let large_url = "http://fixture.invalid/large";
    assert_same_error(
        http_client::checked_response_bytes(
            direct(large_url).await.unwrap(),
            ClientCategory::ConsentedContent,
        )
        .await
        .unwrap_err(),
        host.http()
            .http_request(request(large_url, None))
            .await
            .err()
            .unwrap(),
        "ERR_RESPONSE_TOO_LARGE",
    );
    server.await.unwrap();

    let failure = agora_core::game_host::transport_failure();
    assert!(matches!(
        LauncherError::from(failure.clone()),
        LauncherError::NetworkOffline
    ));
    assert_same_error(
        http_client::transport_failure(),
        failure,
        "ERR_NETWORK_OFFLINE",
    );
    assert_eq!(
        connectivity::snapshot().state,
        ConnectivityState::Unreachable
    );
}
