//! End-to-end tests for Grok Responses endpoint failover against local mock
//! HTTP servers. Uses std::net so no extra dev dependency is needed.

use grok_search_rs::config::{Config, GrokFallback, MAX_GROK_ENDPOINTS};
use grok_search_rs::model::search::{ContentBlock, SearchMessage, SearchRequest, SearchTool};
use grok_search_rs::providers::grok::GrokResponsesProvider;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn spawn_mock_server(responses: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let base = format!("http://{}", listener.local_addr().expect("local addr"));
    let seen_auth = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&seen_auth);

    std::thread::spawn(move || {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");

            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            let header_end = loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 {
                    break raw.len();
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_length {
                let n = stream.read(&mut buf).expect("read body");
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }

            let auth = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                })
                .unwrap_or_default();
            seen.lock().expect("auth log lock").push(auth);

            let reason = match status {
                200 => "OK",
                403 => "Forbidden",
                500 => "Internal Server Error",
                _ => "Mock",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        }
    });

    (base, seen_auth)
}

fn sample_request() -> SearchRequest {
    SearchRequest {
        model: "grok-4.20-multi-agent-xhigh".to_string(),
        system: None,
        messages: vec![SearchMessage {
            role: "user".to_string(),
            content: vec![ContentBlock::text("ping")],
        }],
        tools: vec![SearchTool::web_search()],
    }
}

const OK_BODY: &str = r#"{"output_text":"backup ok","citations":["https://example.com/source"]}"#;

#[tokio::test]
async fn grok_http_failure_retries_next_endpoint_and_succeeds() {
    let (primary, primary_auth) =
        spawn_mock_server(vec![(403, r#"{"error":{"message":"quota exhausted"}}"#)]);
    let (backup, backup_auth) = spawn_mock_server(vec![(200, OK_BODY)]);
    let provider =
        GrokResponsesProvider::new(&primary, "primary-key", true, false, Duration::from_secs(5))
            .with_fallbacks(vec![GrokFallback::new(&backup, "backup-key")]);

    let response = provider
        .search(&sample_request())
        .await
        .expect("backup endpoint should succeed");

    assert_eq!(response.content, "backup ok");
    assert_eq!(
        *primary_auth.lock().expect("auth log lock"),
        vec!["Bearer primary-key".to_string()]
    );
    assert_eq!(
        *backup_auth.lock().expect("auth log lock"),
        vec!["Bearer backup-key".to_string()]
    );
}

#[tokio::test]
async fn grok_parse_failure_retries_next_endpoint_and_succeeds() {
    let (primary, _) = spawn_mock_server(vec![(200, r#"{"output_text":""}"#)]);
    let (backup, backup_auth) = spawn_mock_server(vec![(200, OK_BODY)]);
    let provider =
        GrokResponsesProvider::new(&primary, "primary-key", true, false, Duration::from_secs(5))
            .with_fallbacks(vec![GrokFallback::new(&backup, "backup-key")]);

    let response = provider
        .search(&sample_request())
        .await
        .expect("backup endpoint should succeed after parse failure");

    assert_eq!(response.content, "backup ok");
    assert_eq!(
        *backup_auth.lock().expect("auth log lock"),
        vec!["Bearer backup-key".to_string()]
    );
}

#[tokio::test]
async fn config_reads_and_caps_grok_fallbacks() {
    let raw = (0..8)
        .map(|index| format!("https://fallback-{index}.example|sk-{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let cfg = Config::from_env_map([
        ("GROK_SEARCH_API_KEY", "primary-key"),
        ("GROK_SEARCH_FALLBACKS", raw.as_str()),
    ]);

    assert_eq!(cfg.grok_fallbacks.len(), MAX_GROK_ENDPOINTS - 1);
    assert_eq!(
        cfg.grok_fallbacks[0].api_url,
        "https://fallback-0.example/v1"
    );
    assert_eq!(cfg.grok_fallbacks[0].api_key, "sk-0");
}

#[tokio::test]
async fn config_file_reads_grok_fallback_list() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
grok_api_key = "primary-key"
grok_fallbacks = [
  "https://fallback-a.example|sk-a",
  "https://fallback-b.example/v1|sk-b"
]
"#,
    )
    .unwrap();

    let cfg = Config::load_from([("GROK_SEARCH_CONFIG", path.to_string_lossy().to_string())]);

    assert_eq!(cfg.grok_fallbacks.len(), 2);
    assert_eq!(
        cfg.grok_fallbacks[0].api_url,
        "https://fallback-a.example/v1"
    );
    assert_eq!(
        cfg.grok_fallbacks[1].api_url,
        "https://fallback-b.example/v1"
    );
}
