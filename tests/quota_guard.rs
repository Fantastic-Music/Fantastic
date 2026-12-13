//! Offline integration checks for persistent wrapper quotas and HTTP propagation.
use axum::{extract::OriginalUri, http::StatusCode, Json, Router};
use fantastic::{
    quota::QuotaConfig,
    state::{AppState, Config, WrapperFallbackConfig},
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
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
    task: JoinHandle<()>,
}

impl MockWrapper {
    async fn start(status: StatusCode) -> Self {
        let paths = Arc::new(Mutex::new(Vec::new()));
        let received = paths.clone();
        let app = Router::new().fallback(move |OriginalUri(uri): OriginalUri| {
            let received = received.clone();
            async move {
                received.lock().unwrap().push(uri.path().to_owned());
                let payload = if status.is_success() {
                    json!({
                        "code": 0,
                        "msg": "SUCCESS",
                        "regions": ["us"],
                        "data": {
                            "regions": ["us"],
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
        Self { url, paths, task }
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

const RELAY_ROUTES: [&str; 5] = [
    "/key",
    "/lyrics/1569279827",
    "/parse/song/1569279827",
    "/mv/webplayback/1794822079",
    "/mv/license",
];

#[tokio::test]
async fn every_physical_endpoint_counts_with_a_wrapper_url_prefix() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.wrapper_url = format!("{}/base/path", wrapper.url);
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
        assert_eq!(wrapper.calls_to(&format!("/base/path{path}")), 1);
        assert_eq!(total_used(&state), index as u64 + 1, "{path}");
    }
    assert_eq!(wrapper.calls(), 6);
}

#[tokio::test]
async fn endpoint_caps_reject_before_another_physical_send() {
    for endpoint in ["key", "license", "lyrics", "m3u8", "status"] {
        let wrapper = MockWrapper::start(StatusCode::OK).await;
        let state_file = StateFile::new();
        let mut settings = config(&wrapper, &state_file);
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
        assert_eq!(wrapper.calls(), 1, "{endpoint}");
        assert_eq!(total_used(&state), 1, "rejections do not count: {endpoint}");
    }
}

#[tokio::test]
async fn local_rejections_reach_every_relay_without_using_fallback() {
    let primary = MockWrapper::start(StatusCode::OK).await;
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
    assert_eq!(primary.calls(), 1);
    assert_eq!(
        secondary.calls(),
        0,
        "local rejection must not trigger fallback"
    );
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn upstream_429_and_retry_after_reach_every_relay() {
    let wrapper = MockWrapper::start(StatusCode::TOO_MANY_REQUESTS).await;
    let state_file = StateFile::new();
    let state = Arc::new(AppState::with_config(config(&wrapper, &state_file)));
    let app = TestApp::start(state.clone()).await;
    let client = client();

    for (index, route) in RELAY_ROUTES.into_iter().enumerate() {
        let response = relay_request(&client, &app, route).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{route}");
        assert_eq!(response.headers()["retry-after"], "17", "{route}");
        assert_eq!(wrapper.calls(), index + 1, "{route}");
        assert_eq!(total_used(&state), index as u64 + 1, "{route}");
    }
}

#[tokio::test]
async fn failed_primary_and_successful_fallback_share_the_total_budget() {
    let primary = MockWrapper::start(StatusCode::INTERNAL_SERVER_ERROR).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 2;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;
    let client = client();

    let response = relay_request(&client, &app, "/parse/song/1569279827").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(primary.calls_to("/m3u8"), 1);
    assert_eq!(secondary.calls_to("/m3u8"), 1);
    assert_eq!(total_used(&state), 2);

    assert_limited(relay_request(&client, &app, "/parse/song/1569279828").await).await;
    assert_eq!(primary.calls(), 1);
    assert_eq!(secondary.calls(), 1);
    assert_eq!(total_used(&state), 2);
}

#[tokio::test]
async fn exhausting_the_budget_on_a_failed_primary_blocks_the_fallback_send() {
    let primary = MockWrapper::start(StatusCode::INTERNAL_SERVER_ERROR).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    settings.quota.total = 1;
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = Arc::new(AppState::with_config(settings));
    let app = TestApp::start(state.clone()).await;

    assert_limited(relay_request(&client(), &app, "/parse/song/1569279827").await).await;
    assert_eq!(primary.calls(), 1);
    assert_eq!(secondary.calls(), 0);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn consumed_budget_survives_app_state_reconstruction() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.total = 1;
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
    assert_eq!(wrapper.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn status_cache_hits_do_not_consume_quota_and_stale_success_survives_exhaustion() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.status = 1;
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
        assert_eq!(body["regions"], json!(["us"]));
        assert_eq!(body["quota"]["total"]["used"], 1);
    }
    assert_eq!(wrapper.calls_to("/status"), 1);
    assert_eq!(total_used(&state), 1);

    // Real time avoids advancing reqwest's network timeouts while awaiting IO.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let response = client
        .get(format!("{}/status", app.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["regions"], json!(["us"]));
    assert_eq!(wrapper.calls_to("/status"), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn exhausted_status_without_a_cached_success_returns_429() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.status = 1;
    let state = Arc::new(AppState::with_config(settings));
    // A direct send consumes the budget without populating the handler cache.
    state
        .wrapper
        .send(state.wrapper.get("/status"))
        .await
        .unwrap();
    let app = TestApp::start(state.clone()).await;
    let response = client()
        .get(format!("{}/status", app.url))
        .send()
        .await
        .unwrap();
    assert_limited(response).await;
    assert_eq!(wrapper.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn zero_daily_caps_and_zero_lyrics_rate_allow_repeated_physical_sends() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.total = 0;
    let state = AppState::with_config(settings);
    for _ in 0..8 {
        let response = state
            .wrapper
            .send(state.wrapper.get("/lyrics?adamId=1"))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
    }
    assert_eq!(wrapper.calls_to("/lyrics"), 8);
    assert!(state.wrapper.quota_snapshot().is_none());
    assert!(!state_file.path().exists());
}

#[tokio::test]
async fn disabled_quota_ignores_configured_daily_caps() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.enabled = false;
    settings.quota.total = 1;
    settings.quota.key = 1;
    let state = AppState::with_config(settings);
    for _ in 0..3 {
        let response = state
            .wrapper
            .send(state.wrapper.get("/key?adamId=1"))
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
    }
    assert_eq!(wrapper.calls_to("/key"), 3);
    assert!(state.wrapper.quota_snapshot().is_none());
    assert!(!state_file.path().exists());
}

#[tokio::test]
async fn lyrics_waiters_release_playback_concurrency_slots() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.wrapper_concurrency = 1;
    settings.quota.lyrics_rate = 1;
    let state = Arc::new(AppState::with_config(settings));
    state
        .wrapper
        .send(state.wrapper.get("/lyrics"))
        .await
        .unwrap();
    let mut waiters = Vec::new();
    for _ in 0..8 {
        let state = state.clone();
        waiters.push(tokio::spawn(async move {
            state
                .wrapper
                .send(state.wrapper.get("/lyrics"))
                .await
                .unwrap()
                .status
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
        assert_eq!(waiter.await.unwrap(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(wrapper.calls_to("/lyrics"), 1);
    assert_eq!(wrapper.calls_to("/key"), 1);
    assert_eq!(total_used(&state), 2);
    assert_eq!(state.wrapper.queue_snapshot().held, 0);
}

#[tokio::test]
async fn concurrent_admissions_cannot_overshoot_the_daily_stop() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&wrapper, &state_file);
    settings.quota.total = 1;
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
    assert_eq!(wrapper.calls(), 1);
    assert_eq!(total_used(&state), 1);
}

#[tokio::test]
async fn persistence_failure_blocks_dispatch_and_fallback() {
    let primary = MockWrapper::start(StatusCode::OK).await;
    let secondary = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let mut settings = config(&primary, &state_file);
    // A directory cannot be atomically replaced with the JSON state file.
    settings.quota.state_file = state_file.directory.clone();
    settings.wrapper_fallback = Some(fallback(&secondary));
    let state = AppState::with_config(settings);
    let response = state.wrapper.send(state.wrapper.get("/key")).await.unwrap();
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(response.local_quota);
    assert!(response.retry_after.is_some());
    assert_eq!(primary.calls(), 0);
    assert_eq!(secondary.calls(), 0);
}

#[tokio::test]
async fn invalid_request_builders_do_not_consume_budget() {
    let wrapper = MockWrapper::start(StatusCode::OK).await;
    let state_file = StateFile::new();
    let state = AppState::with_config(config(&wrapper, &state_file));
    let request = state
        .wrapper
        .get("/key")
        .header("x-invalid", format!("line{}break", char::from(10)));
    assert!(state.wrapper.send(request).await.is_err());
    assert_eq!(wrapper.calls(), 0);
    assert_eq!(total_used(&state), 0);
}
