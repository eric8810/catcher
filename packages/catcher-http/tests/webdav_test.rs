//! issue #41 验收测试：WebDAV 方法（PROPFIND / REPORT）、显式跳转控制、
//! 不自动重放（no_auto_replay）、流式响应字节预算（max_response_bytes）。
//!
//! 全部用本地 HTTP fixture（wiremock / 原始 TCP）验证，不依赖外网。

use catcher_core::types::resilience::{BackoffKind, RetryConfig};
use catcher_core::CatcherError;
use catcher_http::types::http::{
    HttpClientConfig, HttpMethod, HttpRequest, RedirectConfig, StreamEvent,
};
use catcher_http::HttpTransport;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 207 Multi-Status 的 DAV XML 响应体（断言原样到达、原样返回）
const DAV_XML: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/dav/coll/</d:href><d:status>HTTP/1.1 200 OK</d:status></d:response></d:multistatus>";

/// CalDAV 增量同步 REPORT 请求体
const SYNC_REPORT: &[u8] = b"<?xml version=\"1.0\"?><C:sync-collection xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><C:sync-token>409</C:sync-token></C:sync-collection>";

/// 快速固定退避的重试配置 — 让「会被重试」的对照测试快速完成
fn fast_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 3,
        backoff: BackoffKind::Fixed,
        min_backoff_ms: 10,
        max_backoff_ms: 20,
        jitter: false,
    }
}

/// 执行流式请求并收集全部事件
async fn stream_events(
    transport: &HttpTransport,
    request: HttpRequest,
) -> (Vec<StreamEvent>, Result<(), CatcherError>) {
    let events = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
    let ec = events.clone();
    let result = transport
        .execute_stream(request, CancellationToken::new(), move |e| {
            ec.lock().unwrap().push(e);
        })
        .await;
    let events = std::mem::take(&mut *events.lock().unwrap());
    (events, result)
}

/// 提取事件流中的 chunk 字节
fn chunk_bytes(events: &[StreamEvent]) -> Vec<u8> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk(d) => Some(d.as_ref()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect()
}

/// 原始 TCP fixture：接受连接、读取请求后直接关闭，不返回任何响应。
/// 用于构造「发送后连接断开」场景（issue #41 验收 3）。
/// 返回 (base_url, 连接计数器) — 计数器在 fixture 每接受一个连接时加 1。
async fn spawn_drop_after_request_fixture() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();

    tokio::spawn(async move {
        // 循环接受连接直到测试运行时销毁 — 需要几次连接由测试决定
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            // 读到请求头结束（\r\n\r\n）、连接关闭或超时为止
            loop {
                match tokio::time::timeout(Duration::from_millis(500), socket.read(&mut buf)).await
                {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => {
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            // 不回任何响应直接关闭 — 客户端看到 incomplete message
            let _ = socket.shutdown().await;
        }
    });

    (format!("http://127.0.0.1:{port}"), connections)
}

// ── 验收 1：PROPFIND / REPORT 方法、Depth、XML 原样到达；207 头与原始 XML 返回 ──

#[tokio::test]
async fn propfind_depth_and_xml_arrive_verbatim_with_raw_207() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/dav/coll"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Dav", "1, 2")
                .insert_header("ETag", "W/\"etag-1\"")
                .set_body_raw(DAV_XML, "application/xml; charset=utf-8"),
        )
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap();

    let mut headers: HashMap<String, String> = HashMap::new();
    headers.insert("Depth".into(), "1".into());
    let resp = transport
        .execute(HttpRequest {
            method: HttpMethod::PROPFIND,
            url: "/dav/coll".into(),
            headers,
            body: Some(DAV_XML.to_vec()),
            content_type: Some("application/xml".into()),
            ..Default::default()
        })
        .await
        .expect("207 Multi-Status 应作为普通响应返回");

    assert_eq!(resp.status, 207);
    assert_eq!(resp.headers.get("dav").map(String::as_str), Some("1, 2"));
    assert_eq!(
        resp.headers.get("etag").map(String::as_str),
        Some("W/\"etag-1\"")
    );
    assert_eq!(resp.body, DAV_XML);

    // 请求侧：方法名、Depth 头、XML body 原样到达
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "PROPFIND");
    assert_eq!(
        requests[0]
            .headers
            .get("depth")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(requests[0].body, DAV_XML);
}

#[tokio::test]
async fn report_method_arrives_verbatim_with_raw_207() {
    let server = MockServer::start().await;
    Mock::given(method("REPORT"))
        .and(path("/dav/collection"))
        .respond_with(ResponseTemplate::new(207).set_body_raw(DAV_XML, "application/xml"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap();

    let resp = transport
        .execute(HttpRequest {
            method: HttpMethod::REPORT,
            url: "/dav/collection".into(),
            body: Some(SYNC_REPORT.to_vec()),
            content_type: Some("application/xml".into()),
            ..Default::default()
        })
        .await
        .expect("207 Multi-Status 应作为普通响应返回");

    assert_eq!(resp.status, 207);
    assert_eq!(resp.body, DAV_XML);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "REPORT");
    assert_eq!(requests[0].body, SYNC_REPORT);
}

#[tokio::test]
async fn propfind_stream_receives_207_headers_and_raw_xml() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/dav/coll"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Dav", "1, 2")
                .set_body_raw(DAV_XML, "application/xml"),
        )
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap();

    let mut headers: HashMap<String, String> = HashMap::new();
    headers.insert("Depth".into(), "1".into());
    let (events, result) = stream_events(
        &transport,
        HttpRequest {
            method: HttpMethod::PROPFIND,
            url: "/dav/coll".into(),
            headers,
            body: Some(DAV_XML.to_vec()),
            content_type: Some("application/xml".into()),
            ..Default::default()
        },
    )
    .await;
    result.unwrap();

    match &events[0] {
        StreamEvent::Headers { status, headers } => {
            assert_eq!(*status, 207);
            assert_eq!(headers.get("dav").map(String::as_str), Some("1, 2"));
        }
        other => panic!("expected Headers event, got {other:?}"),
    }
    assert_eq!(chunk_bytes(&events), DAV_XML);
    assert!(matches!(events.last(), Some(StreamEvent::Done)));
}

// ── 验收 2：关闭跳转后收到原始 307 和 Location，跳转目标未被访问 ──

#[tokio::test]
async fn disabled_redirect_returns_raw_307_without_visiting_target() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/redirect"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", "/dav/target"))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/dav/target"))
        .respond_with(ResponseTemplate::new(207).set_body_string("must-not-reach"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        redirect: Some(RedirectConfig {
            follow: false,
            max_redirects: 5,
        }),
        ..Default::default()
    })
    .unwrap();

    let resp = transport
        .execute(HttpRequest {
            method: HttpMethod::PROPFIND,
            url: "/redirect".into(),
            ..Default::default()
        })
        .await
        .expect("307 应作为普通响应返回");

    assert_eq!(resp.status, 307);
    assert_eq!(
        resp.headers.get("location").map(String::as_str),
        Some("/dav/target")
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "跳转目标不应被访问");
    assert_eq!(requests[0].url.path(), "/redirect");
}

// ── 验收 3：关闭重放后请求只发出一次；412 可由调用方区分 ──

#[tokio::test]
async fn no_auto_replay_sends_once_on_transient_error() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/dav/res"))
        .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        retry: Some(fast_retry()),
        ..Default::default()
    })
    .unwrap();

    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::PUT,
            url: "/dav/res".into(),
            body: Some(b"payload".to_vec()),
            no_auto_replay: true,
            ..Default::default()
        })
        .await
        .expect_err("503 应作为错误返回");

    match &err {
        CatcherError::HttpError { status, .. } => assert_eq!(*status, 503),
        other => panic!("expected HttpError(503), got {other:?}"),
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "no_auto_replay 时暂时性错误不应触发重发"
    );
}

/// 对照：未设置 no_auto_replay 时，5xx 仍按重试配置重发（既有行为不变）
#[tokio::test]
async fn transient_error_is_replayed_without_no_auto_replay() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/dav/res"))
        .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        retry: Some(fast_retry()),
        ..Default::default()
    })
    .unwrap();

    let _ = transport
        .execute(HttpRequest {
            method: HttpMethod::PUT,
            url: "/dav/res".into(),
            body: Some(b"payload".to_vec()),
            ..Default::default()
        })
        .await;

    assert!(
        server.received_requests().await.unwrap().len() >= 2,
        "未设置 no_auto_replay 时应按重试配置重发"
    );
}

#[tokio::test]
async fn conditional_put_412_reaches_caller_verbatim() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/dav/res"))
        .and(header("If-Match", "\"etag-1\""))
        .respond_with(ResponseTemplate::new(412).set_body_string("precondition failed"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        retry: Some(fast_retry()),
        ..Default::default()
    })
    .unwrap();

    let mut headers: HashMap<String, String> = HashMap::new();
    headers.insert("If-Match".into(), "\"etag-1\"".into());
    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::PUT,
            url: "/dav/res".into(),
            headers,
            body: Some(b"payload".to_vec()),
            content_type: Some("application/octet-stream".into()),
            no_auto_replay: true,
            ..Default::default()
        })
        .await
        .expect_err("412 应作为错误返回");

    match &err {
        CatcherError::HttpError { status, body } => {
            assert_eq!(*status, 412, "412 应可由调用方区分");
            assert!(body.contains("precondition failed"));
        }
        other => panic!("expected HttpError(412), got {other:?}"),
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "PUT");
    assert_eq!(
        requests[0]
            .headers
            .get("if-match")
            .and_then(|v| v.to_str().ok()),
        Some("\"etag-1\""),
        "条件写头应原样到达"
    );
    assert_eq!(requests[0].body, b"payload");
}

#[tokio::test]
async fn conditional_delete_412_reaches_caller_verbatim() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/dav/res"))
        .and(header("If-Match", "\"etag-2\""))
        .respond_with(ResponseTemplate::new(412).set_body_string("precondition failed"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        retry: Some(fast_retry()),
        ..Default::default()
    })
    .unwrap();

    let mut headers: HashMap<String, String> = HashMap::new();
    headers.insert("If-Match".into(), "\"etag-2\"".into());
    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::DELETE,
            url: "/dav/res".into(),
            headers,
            no_auto_replay: true,
            ..Default::default()
        })
        .await
        .expect_err("412 应作为错误返回");

    match &err {
        CatcherError::HttpError { status, .. } => assert_eq!(*status, 412),
        other => panic!("expected HttpError(412), got {other:?}"),
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "DELETE");
    assert_eq!(
        requests[0]
            .headers
            .get("if-match")
            .and_then(|v| v.to_str().ok()),
        Some("\"etag-2\"")
    );
}

#[tokio::test]
async fn misdirected_421_reaches_caller_exactly_once() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/dav/res"))
        .respond_with(ResponseTemplate::new(421))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        retry: Some(fast_retry()),
        ..Default::default()
    })
    .unwrap();

    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::PUT,
            url: "/dav/res".into(),
            body: Some(b"payload".to_vec()),
            no_auto_replay: true,
            ..Default::default()
        })
        .await
        .expect_err("421 应作为错误返回");

    match &err {
        CatcherError::HttpError { status, .. } => assert_eq!(*status, 421),
        other => panic!("expected HttpError(421), got {other:?}"),
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "421 不应触发自动恢复重发"
    );
}

#[tokio::test]
async fn no_auto_replay_sends_once_when_connection_drops_after_request() {
    let (base_url, connections) = spawn_drop_after_request_fixture().await;
    let transport = HttpTransport::new(HttpClientConfig {
        base_url,
        retry: Some(fast_retry()),
        connect_timeout_ms: 2_000,
        response_timeout_ms: 2_000,
        ..Default::default()
    })
    .unwrap();

    let mut headers: HashMap<String, String> = HashMap::new();
    headers.insert("If-Match".into(), "\"etag-1\"".into());
    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::DELETE,
            url: "/dav/res".into(),
            headers,
            no_auto_replay: true,
            ..Default::default()
        })
        .await
        .expect_err("连接断开应返回错误");

    assert!(
        !matches!(err, CatcherError::HttpError { .. }),
        "应为连接层错误而非 HTTP 状态错误，got {err:?}"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "no_auto_replay 时 fixture 应只收到一次请求"
    );
}

/// 对照：未设置 no_auto_replay 时，发送后连接断开仍按重试配置重发（既有行为不变）
#[tokio::test]
async fn connection_drop_is_replayed_without_no_auto_replay() {
    let (base_url, connections) = spawn_drop_after_request_fixture().await;
    let transport = HttpTransport::new(HttpClientConfig {
        base_url,
        retry: Some(fast_retry()),
        connect_timeout_ms: 2_000,
        response_timeout_ms: 2_000,
        ..Default::default()
    })
    .unwrap();

    let _ = transport
        .execute(HttpRequest {
            method: HttpMethod::DELETE,
            url: "/dav/res".into(),
            ..Default::default()
        })
        .await;

    assert!(
        connections.load(Ordering::SeqCst) >= 2,
        "未设置 no_auto_replay 时连接断开应被重试重发"
    );
}

// ── 验收 4：流式响应字节预算；默认行为不变 ──

#[tokio::test]
async fn stream_stops_when_byte_budget_exceeded() {
    let server = MockServer::start().await;
    let big = "x".repeat(64 * 1024);
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string(big.clone()))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        response_timeout_ms: 30_000,
        ..Default::default()
    })
    .unwrap();

    let (events, result) = stream_events(
        &transport,
        HttpRequest {
            method: HttpMethod::GET,
            url: "/big".into(),
            max_response_bytes: Some(1_000),
            ..Default::default()
        },
    )
    .await;

    assert!(result.is_err(), "超出预算应返回错误");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error(m) if m.contains("budget"))),
        "回调应收到预算超出的 Error 事件"
    );
    assert!(
        !matches!(events.last(), Some(StreamEvent::Done)),
        "超出预算不应收到 Done"
    );
    let received = chunk_bytes(&events).len();
    assert!(
        received <= 1_000,
        "回调接收的字节不应超过预算，got {received}"
    );
    assert!(
        received < big.len(),
        "不应缓冲并交付整个响应（{}/{}）",
        received,
        big.len()
    );
}

/// 对照：未设置字节预算时流式响应交付完整 body（既有行为不变）
#[tokio::test]
async fn stream_without_budget_receives_full_body() {
    let server = MockServer::start().await;
    let big = "x".repeat(64 * 1024);
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string(big.clone()))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        response_timeout_ms: 30_000,
        ..Default::default()
    })
    .unwrap();

    let (events, result) = stream_events(
        &transport,
        HttpRequest {
            method: HttpMethod::GET,
            url: "/big".into(),
            ..Default::default()
        },
    )
    .await;
    result.unwrap();

    assert_eq!(chunk_bytes(&events).len(), big.len());
    assert!(matches!(events.last(), Some(StreamEvent::Done)));
}

#[tokio::test]
async fn execute_rejects_body_over_byte_budget() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string("y".repeat(10 * 1024)))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap();

    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::GET,
            url: "/big".into(),
            max_response_bytes: Some(100),
            ..Default::default()
        })
        .await
        .expect_err("超出预算应返回错误而非截断 body");

    match err {
        CatcherError::ResponseTooLarge { status, limit, .. } => {
            assert_eq!(status, 200);
            assert_eq!(limit, 100);
        }
        other => panic!("expected ResponseTooLarge, got {other:?}"),
    }
}

/// 错误响应超出预算时状态码仍可区分
#[tokio::test]
async fn execute_keeps_status_when_error_response_exceeds_byte_budget() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(503).set_body_string("y".repeat(10 * 1024)))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap();

    let err = transport
        .execute(HttpRequest {
            method: HttpMethod::GET,
            url: "/big".into(),
            max_response_bytes: Some(100),
            ..Default::default()
        })
        .await
        .expect_err("超出预算应返回错误而非截断 body");

    match err {
        CatcherError::ResponseTooLarge { status, limit, .. } => {
            assert_eq!(status, 503, "错误响应的状态码不应因预算丢失");
            assert_eq!(limit, 100);
        }
        other => panic!("expected ResponseTooLarge(503), got {other:?}"),
    }
}

#[tokio::test]
async fn stream_error_reports_status_when_byte_budget_exceeded() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(503).set_body_string("y".repeat(10 * 1024)))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpClientConfig {
        base_url: server.uri(),
        response_timeout_ms: 30_000,
        ..Default::default()
    })
    .unwrap();

    let (events, result) = stream_events(
        &transport,
        HttpRequest {
            method: HttpMethod::GET,
            url: "/big".into(),
            max_response_bytes: Some(100),
            ..Default::default()
        },
    )
    .await;

    match result.expect_err("超出预算应返回错误") {
        CatcherError::ResponseTooLarge { status, .. } => assert_eq!(status, 503),
        other => panic!("expected ResponseTooLarge(503), got {other:?}"),
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error(m) if m.contains("budget"))),
        "回调应收到预算超出的 Error 事件"
    );
}
