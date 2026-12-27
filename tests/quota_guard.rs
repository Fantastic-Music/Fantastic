//! Offline integration checks for fallback wrapper quotas and HTTP propagation.
use axum::{extract::OriginalUri, http::StatusCode, Json, Router};
use fantastic::{
    quota::QuotaConfig,
    state::{AppState, Config, WrapperFallbackConfig},
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU16, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::task::JoinHandle;

static NEXT_STATE: AtomicUsize = AtomicUsize::new(0);

struct StateFile {
    directory: PathBuf,
}

impl StateFile {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "fantastic-quota-integration-{}-{}",
            std::process::id(),
            NEXT_STATE.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir(&directory).unwrap();
        Self { directory }
    }

    fn path(&self) -> PathBuf {
        self.directory.join("quota.json")
    }
}

impl Drop for StateFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct MockWrapper {
    url: String,
    paths: Arc<Mutex<Vec<String>>>,
    status: Arc<AtomicU16>,
    task: JoinHandle<()>,
}

impl MockWrapper {
    async fn start(status: StatusCode) -> Self {
        Self::with_region(status, "us").await
    }

    async fn with_region(status: StatusCode, region: &'static str) -> Self {
        let paths = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(AtomicU16::new(status.as_u16()));
        let received = paths.clone();
        let response_status = status.clone();
        let app = Router::new().fallback(move |OriginalUri(uri): OriginalUri| {
            let received = received.clone();
            let status = StatusCode::from_u16(response_status.load(Ordering::SeqCst)).unwrap();
            async move {
                received.lock().unwrap().push(uri.path().to_owned());
                let payload = if status.is_success() {
                    json!({
                        "code": 0,
                        "msg": "SUCCESS",
                        "regions": [region],
                        "data": {
                            "regions": [region],
                            "m3u8": "https://unreachable.invalid/master.m3u8",
                            "license": "bA==",
                            "key": "00000000000000000000000000000000",
                            "lyrics": "[00:00.00]offline fixture"
                        }
                    })
                } else {
                    json!({"code": status.as_u16(), "msg": "mock wrapper failure"})
                };
                (status, [("retry-after", "17")], Json(payload))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url,
            paths,
            status,
            task,
        }
    }

    fn set_status(&self, status: StatusCode) {
        self.status.store(status.as_u16(), Ordering::SeqCst);
    }

    fn calls(&self) -> usize {
        self.paths.lock().unwrap().len()
    }

    fn calls_to(&self, path: &str) -> usize {
        self.paths
            .lock()
            .unwrap()
            .iter()
            .filter(|received| received.as_str() == path)
            .count()
    }
}

impl Drop for MockWrapper {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct TestApp {
    url: String,
    task: JoinHandle<()>,
}

impl TestApp {
    async fn start(state: Arc<AppState>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app =
            fantastic::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, task }
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn config(wrapper: &MockWrapper, state_file: &StateFile) -> Config {
    let mut config = AppState::new(wrapper.url.clone()).config;
    config.wrapper_rate = 0;
    config.wrapper_concurrency = 0;
    config.amp_keepalive = Duration::ZERO;
    config.amp_cache_mb = 0;
    config.amll_api = wrapper.url.clone();
    config.quota = QuotaConfig {
        enabled: true,
        state_file: state_file.path(),
        safety: 1.0,
        total: 1_000_000,
        key: 0,
        license: 0,
        lyrics: 0,
        m3u8: 0,
        status: 0,
        lyrics_rate: 0,
    };
    config
}

fn fallback(wrapper: &MockWrapper) -> WrapperFallbackConfig {
    WrapperFallbackConfig {
        url: wrapper.url.clone(),
        auth: None,
        proxy: None,
        rate: 0,
        concurrency: 0,
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn total_used(state: &AppState) -> u64 {
    state.wrapper.quota_snapshot().unwrap()["total"]["used"]
        .as_u64()
        .unwrap()
}

async fn assert_limited(response: reqwest::Response) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = response
        .headers()
        .get("retry-after")
        .expect("quota rejection must tell clients when to retry")
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(retry_after > 0);
}

async fn relay_request(client: &reqwest::Client, app: &TestApp, route: &str) -> reqwest::Response {
    let url = format!("{}{route}", app.url);
    let request = match route {
        "/key" => client
            .get(url)
            .query(&[("adamId", "1569279827"), ("uri", "skd://fixture/key")]),
        "/mv/license" => client.post(url).json(&json!({
            "adamId": "1569279827",
            "challenge": "Yw==",
            "uri": "data:;base64,Yg=="
        })),
        _ => client.get(url),
    };
    request.send().await.unwrap()
}

async fn expire_status_cache() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
}

const RELAY_ROUTES: [&str; 5] = [
    "/key",
    "/lyrics/1569279827",
    "/parse/song/1569279827",
    "/mv/webplayback/1794822079",
    "/mv/license",
];

#[tokio::test]
async fn every_fallback_endpoint_counts_with_a_wrapper_url_prefix() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.wrapper_url = format!("{}/primary", primary.url);
    settings.wrapper_fallback = Some(WrapperFallbackConfig {
        url: format!("{}/base/path", secondary.url),
        ..fallback(&secondary)
    });
    let state = AppState::with_config(settings);

    for (index, path) in [
        "/key",
        "/license",
        "/lyrics",
        "/m3u8",
        "/webplayback",
        "/status",
    ]
    .into_iter()
    .enumerate()
    {
        let response = state
            .wrapper
            .send(
                state
                    .wrapper
                    .get(&format!("{path}?adamId=1&fixture={index}")),
            )
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK, "{path}");
        assert_eq!(primary.calls_to(&format!("/primary{path}")), 1);
        assert_eq!(secondary.calls_to(&format!("/base/path{path}")), 1);
        assert_eq!(total_used(&state), index as u64 + 1, "{path}");
        let snapshot = state.wrapper.quota_snapshot().unwrap();
        assert_eq!(snapshot["endpoints"][&path[1..]]["used"], 1, "{path}");
    }
}

#[tokio::test]
async fn endpoint_caps_reject_before_another_fallback_send() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    for endpoint in ["key", "license", "lyrics", "m3u8", "status"] {
        let state_file = StateFile::new();
        let mut settings = config(&primary, &state_file);
        settings.wrapper_fallback = Some(fallback(&secondary));
        match endpoint {
            "key" => settings.quota.key = 1,
            "license" => settings.quota.license = 1,
            "lyrics" => settings.quota.lyrics = 1,
            "m3u8" => settings.quota.m3u8 = 1,
            "status" => settings.quota.status = 1,
            _ => unreachable!(),
        }
        let state = AppState::with_config(settings);
        let path = format!("/{endpoint}?adamId=1");
        let response = state.wrapper.send(state.wrapper.get(&path)).await.unwrap();
        assert_eq!(response.status, StatusCode::OK, "{endpoint}");
        let response = state.wrapper.send(state.wrapper.get(&path)).await.unwrap();
        assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(response.local_quota);
        assert_eq!(primary.calls_to(&format!("/{endpoint}")), 2, "{endpoint}");
        assert_eq!(secondary.calls_to(&format!("/{endpoint}")), 1, "{endpoint}");
        assert_eq!(total_used(&state), 1, "rejections do not count: {endpoint}");
    }
}

#[tokio::test]
async fn local_fallback_rejections_reach_every_relay_without_retrying_primary() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    state
        .wrapper
        .send(state.wrapper.get("/status"))
        .await
        .unwrap();
    let app = TestApp::start(state.clone()).await;
    let client = client();

    for route in RELAY_ROUTES {
        assert_limited(relay_request(&client, &app, route).await).await;
    }
    assert_eq!(primary.calls(), 1 + RELAY_ROUTES.len());
    assert_eq!(secondary.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn fallback_429_and_retry_after_reach_every_relay() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::TOO_MANY_REQUESTS).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;
    let client = client();

    for (index, route) in RELAY_ROUTES.into_iter().enumerate() {
        let response = relay_request(&client, &app, route).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{route}");
        assert_eq!(response.headers()["retry-after"], "17", "{route}");
        assert_eq!(primary.calls(), index + 1, "{route}");
        assert_eq!(secondary.calls(), index + 1, "{route}");
        assert_eq!(total_used(&state), index as u64 + 1, "{route}");
    }
}

#[tokio::test]
async fn fallback_daily_ladder_paces_playback_then_pauses_background_and_playback() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 10;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;
    let client = client();

    let playback = "/parse/song/1569279827";
    let stages = [
        "normal",
        "normal",
        "normal",
        "normal",
        "normal",
        "half",
        "half",
        "quarter",
        "restricted",
        "stopped",
    ];
    let mut previous = tokio::time::Instant::now();
    for (index, stage) in stages.into_iter().enumerate() {
        let started = tokio::time::Instant::now();
        assert_eq!(
            relay_request(&client, &app, playback).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            state.wrapper.quota_snapshot().unwrap()["total"]["stage"],
            stage
        );
        match index {
            6 | 7 => assert!(previous.elapsed() >= Duration::from_secs_f64(2.0 / 24.0)),
            8 | 9 => assert!(previous.elapsed() >= Duration::from_secs_f64(4.0 / 24.0)),
            _ => {}
        }
        previous = started;
        if stage == "restricted" {
            assert_limited(relay_request(&client, &app, "/lyrics/1569279827").await).await;
            assert_limited(relay_request(&client, &app, "/status").await).await;
            assert_eq!(secondary.calls(), 9);
            assert_eq!(total_used(&state), 9);
        }
    }

    assert_limited(relay_request(&client, &app, playback).await).await;
    assert_eq!(primary.calls_to("/m3u8"), 11);
    assert_eq!(secondary.calls_to("/m3u8"), 10);
    assert_eq!(total_used(&state), 10);
}

#[tokio::test]
async fn primary_relays_succeed_at_the_fallback_daily_stop() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let reply = state
        .wrapper
        .send(state.wrapper.get("/lyrics"))
        .await
        .unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(total_used(&state), 1);

    primary.set_status(StatusCode::OK);
    let app = TestApp::start(state.clone()).await;
    let client = client();
    for route in RELAY_ROUTES.into_iter().chain(["/status"]) {
        assert_eq!(
            relay_request(&client, &app, route).await.status(),
            StatusCode::OK,
            "{route}"
        );
    }
    assert_eq!(primary.calls(), 2 + RELAY_ROUTES.len());
    assert_eq!(secondary.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn consumed_fallback_budget_survives_app_state_reconstruction() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    {
        let state = AppState::with_config(settings.clone());
        let response = state
            .wrapper
            .send(state.wrapper.get("/m3u8?adamId=1"))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(total_used(&state), 1);
    }

    let state = Arc::new(AppState::with_config(settings));
    assert_eq!(total_used(&state), 1);
    let app = TestApp::start(state.clone()).await;
    assert_limited(relay_request(&client(), &app, "/parse/song/2").await).await;
    assert_eq!(primary.calls(), 2);
    assert_eq!(secondary.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn status_cache_hits_skip_sends_and_a_fresh_primary_refresh_survives_fallback_exhaustion() {
    let primary = MockWrapper::start(StatusCode::OK).await;
    let secondary = MockWrapper::with_region(StatusCode::OK, "gb").await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;
    let client = client();

    for _ in 0..3 {
        let response = client
            .get(format!("{}/status", app.url))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["regions"], json!(["us", "gb"]));
        assert_eq!(body["quota"]["scope"], "fallback");
        assert_eq!(body["quota"]["total"]["used"], 1);
    }
    assert_eq!(primary.calls_to("/status"), 1);
    assert_eq!(secondary.calls_to("/status"), 1);
    assert_eq!(total_used(&state), 1);

    expire_status_cache().await;
    let response = client
        .get(format!("{}/status", app.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["regions"], json!(["us"]));
    assert_eq!(primary.calls_to("/status"), 2);
    assert_eq!(secondary.calls_to("/status"), 1);
    assert_eq!(total_used(&state), 1);

    primary.set_status(StatusCode::BAD_GATEWAY);
    expire_status_cache().await;
    let response = relay_request(&client, &app, "/status").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["regions"], json!(["us"]));
    assert_eq!(primary.calls_to("/status"), 3);
    assert_eq!(secondary.calls_to("/status"), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn no_fallback_leaves_daily_quota_and_lyrics_burst_inert() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.total = 1;
    settings.quota.status = 1;
    settings.quota.lyrics = 1;
    settings.quota.lyrics_rate = 1;
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;
    let client = client();
    for _ in 0..3 {
        let response = relay_request(&client, &app, "/lyrics/1569279827").await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = relay_request(&client, &app, "/status").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .json::<Value>()
        .await
        .unwrap()
        .get("quota")
        .is_none());
    assert_eq!(wrapper.calls(), 4);
    assert!(state.wrapper.quota_snapshot().is_none());
    assert!(!state_file.path().exists());
}

#[tokio::test]
async fn zero_daily_caps_and_zero_lyrics_rate_allow_repeated_physical_sends() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 0;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = AppState::with_config(settings);
    for _ in 0..8 {
        let response = state
            .wrapper
            .send(state.wrapper.get("/lyrics?adamId=1"))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
    }
    assert_eq!(secondary.calls_to("/lyrics"), 8);
    assert!(state.wrapper.quota_snapshot().is_none());
    assert!(!state_file.path().exists());
}

#[tokio::test]
async fn disabled_quota_ignores_configured_daily_caps() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.enabled = false;
    settings.quota.total = 1;
    settings.quota.key = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = AppState::with_config(settings);
    for _ in 0..3 {
        let response = state
            .wrapper
            .send(state.wrapper.get("/key?adamId=1"))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
    }
    assert_eq!(secondary.calls_to("/key"), 3);
    assert!(state.wrapper.quota_snapshot().is_none());
    assert!(!state_file.path().exists());
}

#[tokio::test]
async fn lyrics_burst_caps_only_fallback_and_leaves_playback_slots_available() {
    let primary = MockWrapper::start(StatusCode::OK).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 0;
    settings.quota.lyrics_rate = 1;
    settings.wrapper_fallback = Some(WrapperFallbackConfig {
        concurrency: 1,
        ..fallback(&secondary)
    });
    let state = Arc::new(AppState::with_config(settings));
    for _ in 0..3 {
        let reply = state
            .wrapper
            .send(state.wrapper.get("/lyrics"))
            .await
            .unwrap();
        assert_eq!(reply.status, StatusCode::OK);
    }
    assert_eq!(total_used(&state), 0);
    assert_eq!(
        state.wrapper.quota_snapshot().unwrap()["lyrics_in_window"],
        0
    );

    primary.set_status(StatusCode::BAD_GATEWAY);
    let reply = state
        .wrapper
        .send(state.wrapper.get("/lyrics"))
        .await
        .unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        state.wrapper.quota_snapshot().unwrap()["lyrics_in_window"],
        1
    );
    let mut waiters = Vec::new();
    for _ in 0..8 {
        let state = state.clone();
        waiters.push(tokio::spawn(async move {
            state
                .wrapper
                .send(state.wrapper.get("/lyrics"))
                .await
                .unwrap()
        }));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    let playback = tokio::time::timeout(
        Duration::from_millis(500),
        state.wrapper.send(state.wrapper.get("/key")),
    )
    .await
    .expect("quota sleepers must not hold the playback semaphore")
    .unwrap();
    assert_eq!(playback.status, StatusCode::OK);
    for waiter in waiters {
        let reply = waiter.await.unwrap();
        assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(reply.local_quota);
        let retry_after = reply
            .retry_after
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((1..=60).contains(&retry_after));
    }
    primary.set_status(StatusCode::OK);
    for _ in 0..3 {
        let reply = state
            .wrapper
            .send(state.wrapper.get("/lyrics"))
            .await
            .unwrap();
        assert_eq!(reply.status, StatusCode::OK);
    }
    assert_eq!(primary.calls_to("/lyrics"), 15);
    assert_eq!(secondary.calls_to("/lyrics"), 1);
    assert_eq!(secondary.calls_to("/key"), 1);
    assert_eq!(total_used(&state), 2);
}

#[tokio::test]
async fn concurrent_admissions_cannot_overshoot_the_daily_stop() {
    let primary = MockWrapper::start(StatusCode::BAD_GATEWAY).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let results = futures::future::join_all((0..50).map(|_| async {
        state
            .wrapper
            .send(state.wrapper.get("/m3u8"))
            .await
            .unwrap()
            .status
    }))
    .await;
    assert_eq!(
        results
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|status| **status == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        49
    );
    assert_eq!(primary.calls(), 50);
    assert_eq!(secondary.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn persistence_failure_blocks_only_fallback_dispatch() {
    let primary = MockWrapper::start(StatusCode::OK).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.state_file = state_file.directory.clone();
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = AppState::with_config(settings);
    let response = state.wrapper.send(state.wrapper.get("/key")).await.unwrap();
    assert_eq!(response.status, StatusCode::OK);

    primary.set_status(StatusCode::BAD_GATEWAY);
    let response = state.wrapper.send(state.wrapper.get("/key")).await.unwrap();
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(response.local_quota);
    assert!(response.retry_after.is_some());
    assert_eq!(primary.calls(), 2);
    assert_eq!(secondary.calls(), 0);
    assert_eq!(total_used(&state), 0);
}

#[tokio::test]
async fn invalid_request_builders_do_not_consume_budget() {
    let primary = MockWrapper::start(StatusCode::OK).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = AppState::with_config(settings);
    let request = state
        .wrapper
        .get("/key")
        .header("x-invalid", format!("line{}break", char::from(10)));
    assert!(state.wrapper.send(request).await.is_err());
    assert_eq!(primary.calls(), 0);
    assert_eq!(secondary.calls(), 0);
    assert_eq!(total_used(&state), 0);
}
