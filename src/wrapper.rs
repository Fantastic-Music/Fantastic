//! wrapper-lite 客户端。业务请求经 [`Wrapper::send`] 发出，状态由 [`Wrapper::fetch_status`] 合并主备：
//! 限制并发数与每秒请求数（wrapper-lite 可能有调用频率限制），并附带可选的 `Authorization` 请求头。
//! 排队情况记在 [`QueueStats`] 与 [`QUEUE_WAIT`] 中，由命令行日志输出（见 `log.rs`）。

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderValue, AUTHORIZATION, RETRY_AFTER};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::quota::{QuotaGuard, QuotaRejection};
use crate::state::Config;

const RATE_WINDOW: Duration = Duration::from_secs(1);
/// 排队至少这么久才算被限制（忽略取锁等瞬时等待）
pub const QUEUED_MIN: Duration = Duration::from_millis(10);
/// 已发出但没有正常结束（超时、读响应出错、客户端断开使请求被取消）的请求，wrapper-lite 上可能仍在处理：
/// 并发名额再保留这么久才归还，免得 wrapper-lite 实际的并发超过 `--wrapper-concurrency`
const ABANDONED_HOLD: Duration = Duration::from_secs(30);

tokio::task_local! {
    /// 当前 HTTP 请求累计的 wrapper-lite 排队时间，由请求日志中间件设置并输出
    pub static QUEUE_WAIT: Cell<QueueWait>;
}

/// 一个请求排队等待的时间：等并发名额与等速率配额分开计
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct QueueWait {
    pub concurrency: Duration,
    pub rate: Duration,
}

impl QueueWait {
    pub fn total(&self) -> Duration {
        self.concurrency + self.rate
    }
}

/// 规范化 `Authorization` 取值：空值表示不发送；只有 token 时补上 `Bearer `，已带认证方案（含空白）时原样使用
pub fn normalize_authorization(raw: &str) -> Result<Option<String>, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let value = if value.contains(char::is_whitespace) { value.to_owned() } else { format!("Bearer {value}") };
    HeaderValue::from_str(&value).map_err(|_| "wrapper-lite authorization contains invalid header characters".to_owned())?;
    Ok(Some(value))
}

/// wrapper-lite 的完整响应（响应体读完后才释放并发名额，见 [`Slot`]）
pub struct Reply {
    pub status: StatusCode,
    pub body: Bytes,
    /// 上游的 `Retry-After`（限流时给出），转发给浏览器让它按此退避
    pub retry_after: Option<HeaderValue>,
    /// 兜底 wrapper 本地配额拒绝，本次请求到此结束。
    pub local_quota: bool,
}

impl Reply {
    fn quota_rejected(rejection: QuotaRejection) -> Self {
        let error = FetchError::from(rejection);
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: Bytes::from(serde_json::json!({ "code": 1, "msg": error.message }).to_string()),
            retry_after: error.retry_after,
            local_quota: true,
        }
    }

    pub fn json<'a, T: Deserialize<'a>>(&'a self) -> serde_json::Result<T> {
        serde_json::from_slice(&self.body)
    }

    fn failed(&self) -> bool {
        let code = self
            .json::<serde_json::Value>()
            .ok()
            .and_then(|v| v.get("code")?.as_i64());
        !self.status.is_success() || code != Some(0)
    }
}

/// 保留 HTTP 限流信息，避免获取 JSON 的辅助接口把 429 降为普通网关错误。
#[derive(Clone, Debug)]
pub struct FetchError {
    pub message: String,
    pub retry_after: Option<HeaderValue>,
    pub rate_limited: bool,
    pub local_quota: bool,
}

impl FetchError {
    fn from_reply(reply: &Reply) -> Self {
        let message = if reply.local_quota {
            reply.json::<serde_json::Value>().ok().and_then(|value| {
                value.get("msg").and_then(serde_json::Value::as_str).map(str::to_owned)
            })
        } else {
            None
        }.unwrap_or_else(|| {
            format!("wrapper-lite returned HTTP {}: {}", reply.status, String::from_utf8_lossy(&reply.body))
        });
        Self {
            message,
            retry_after: reply.retry_after.clone(),
            rate_limited: reply.status == StatusCode::TOO_MANY_REQUESTS || reply.local_quota,
            local_quota: reply.local_quota,
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for FetchError {}

impl std::ops::Deref for FetchError {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.message
    }
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self { message, retry_after: None, rate_limited: false, local_quota: false }
    }
}

impl From<&str> for FetchError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl From<QuotaRejection> for FetchError {
    fn from(rejection: QuotaRejection) -> Self {
        Self {
            message: rejection.message,
            retry_after: HeaderValue::from_str(&rejection.retry_after.to_string()).ok(),
            rate_limited: true,
            local_quota: true,
        }
    }
}

pub struct Wrapper {
    pub url: String,
    client: Client,
    authorization: Option<HeaderValue>,
    concurrency: Option<Arc<Semaphore>>,
    rate: Option<RateLimit>,
    quota: Option<QuotaGuard>,
    stats: QueueStats,
    /// 见 [`ABANDONED_HOLD`]；测试中改短
    abandoned_hold: Duration,
    fallback: Option<Arc<Wrapper>>,
    /// 兜底连接池的后台探活；随主实例销毁
    fallback_keepalive: Option<JoinHandle<()>>,
    quota_rollover: Option<JoinHandle<()>>,
}

impl Wrapper {
    /// `config.wrapper_auth` 应已经过 [`normalize_authorization`]
    pub fn new(config: &Config) -> Self {
        Self::new_inner(config, false)
    }

    fn new_inner(config: &Config, fallback_client: bool) -> Self {
        // 兜底客户端的专用代理（--wrapper-fallback-proxy）：经 wrapper_fallback 配置传给内层调用，
        // 只加在兜底 wrapper 的 Client 上；主客户端、QQ 与其它客户端保持直连。
        // 内层调用不再继续兜底（见下方 fallback 分支），故 wrapper_fallback 不会递归展开。
        let fallback_proxy = if fallback_client {
            config.wrapper_fallback.as_ref().and_then(|fallback| fallback.proxy.clone())
        } else {
            None
        };
        let fallback = if fallback_client {
            None
        } else {
            config.wrapper_fallback.as_ref().map(|fallback| {
                let mut next = config.clone();
                next.wrapper_url = fallback.url.clone();
                next.wrapper_auth = fallback.auth.clone();
                next.wrapper_rate = fallback.rate;
                next.wrapper_concurrency = fallback.concurrency;
                // 保留 wrapper_fallback（含专用代理）供内层读取；内层 fallback_client 分支不再兜底
                Arc::new(Self::new_inner(&next, true))
            })
        };
        let quota = &config.quota;
        let quota = (fallback_client
            && quota.enabled
            && (quota.total > 0 || quota.key > 0 || quota.license > 0 || quota.lyrics > 0
                || quota.m3u8 > 0 || quota.status > 0 || quota.lyrics_rate > 0))
            .then(|| QuotaGuard::new(quota));
        // 主客户端每个请求使用新连接、不保留空闲连接：wrapper-lite 常经 QEMU 用户态网络转发端口，
        // 空闲的转发连接可能被静默丢弃，复用时请求会一直挂到超时；本机建立连接的开销可以忽略。
        // 兜底是公网正常服务器，使用单独的小型连接池并由后台探活保持连接。
        let mut client_builder = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .tcp_nodelay(true);
        client_builder = if fallback_client {
            client_builder
                .pool_max_idle_per_host(4)
                .pool_idle_timeout(Duration::from_secs(90))
                .tcp_keepalive(Duration::from_secs(30))
        } else {
            client_builder.pool_max_idle_per_host(0)
        };
        if quota.is_some() {
            // 兜底 wrapper 每次实际 HTTP 尝试都必须单独计费。
            client_builder = client_builder.redirect(reqwest::redirect::Policy::none());
        }
        if let Some(proxy) = fallback_proxy.as_deref() {
            // 代理 URL 在启动时已经过校验（Cli::config -> qq::parse_outbound_proxy），这里不会失败
            client_builder = client_builder.proxy(
                reqwest::Proxy::all(proxy).expect("wrapper fallback proxy is validated at startup"),
            );
        }
        let client = client_builder
            .http1_only()
            .no_gzip()
            .no_brotli()
            .build()
            .expect("Failed to build wrapper-lite HTTP client");
        let authorization = config.wrapper_auth.as_deref().and_then(|value| {
            let mut value = HeaderValue::from_str(value).ok()?;
            value.set_sensitive(true);
            Some(value)
        });
        let mut wrapper = Self {
            url: config.wrapper_url.clone(),
            client,
            authorization,
            concurrency: (config.wrapper_concurrency > 0).then(|| Arc::new(Semaphore::new(config.wrapper_concurrency))),
            rate: (config.wrapper_rate > 0).then(|| RateLimit::new(config.wrapper_rate as usize)),
            quota,
            stats: QueueStats::default(),
            abandoned_hold: ABANDONED_HOLD,
            fallback,
            fallback_keepalive: None,
            quota_rollover: None,
        };
        if config.wrapper_relay {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                if let Some(quota) = wrapper.quota.clone() {
                    wrapper.quota_rollover = Some(runtime.spawn(async move {
                        loop {
                            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                            tokio::time::sleep(Duration::from_secs(86_400 - now.as_secs() % 86_400)).await;
                            quota.refresh_day();
                        }
                    }));
                }
                if let Some(fallback) = wrapper.fallback.as_ref().cloned() {
                    wrapper.fallback_keepalive = Some(runtime.spawn(async move {
                        let mut interval = tokio::time::interval(Duration::from_secs(45));
                        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        // interval 的第一次 tick 立即返回；探活从 45 秒后开始。
                        interval.tick().await;
                        loop {
                            interval.tick().await;
                            if let Err(error) = fallback.status_probe().await {
                                tracing::debug!(error = %error, "wrapper fallback keepalive probe failed");
                            }
                        }
                    }));
                }
            }
        }
        wrapper
    }

    pub fn quota_snapshot(&self) -> Option<serde_json::Value> {
        self.fallback.as_ref()?.quota.as_ref().map(QuotaGuard::snapshot)
    }

    /// 当前排队情况；`delayed` 与 `longest_wait` 只统计上次调用以来的请求
    pub fn queue_snapshot(&self) -> QueueSnapshot {
        let stats = &self.stats;
        let now = Instant::now();
        let mut recent = stats.recent.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
            recent.pop_front();
        }
        QueueSnapshot {
            waiting_concurrency: stats.waiting_concurrency.load(Ordering::Relaxed),
            waiting_rate: stats.waiting_rate.load(Ordering::Relaxed),
            in_flight: stats.in_flight.load(Ordering::Relaxed),
            held: stats.held.load(Ordering::Relaxed),
            sent_last_second: recent.iter().filter(|t| now.duration_since(**t) < RATE_WINDOW).count(),
            delayed: stats.delayed.swap(0, Ordering::Relaxed),
            longest_wait: Duration::from_micros(stats.longest_wait_us.swap(0, Ordering::Relaxed)),
        }
    }

    /// `path` 以 `/` 开头，如 `/key`
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self.client.request(method, format!("{}{path}", self.url));
        match &self.authorization {
            Some(value) => request.header(AUTHORIZATION, value.clone()),
            None => request,
        }
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.request(Method::GET, path)
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.request(Method::POST, path)
    }

    /// 主备各查一次状态并合并地区，保持主服在前；单边不可用时仍返回另一边的地区
    pub async fn fetch_status(&self, timeout: Duration) -> Result<serde_json::Value, FetchError> {
        let (primary, fallback) = tokio::join!(self.status_once(timeout, true), async {
            match &self.fallback {
                Some(fallback) => Some(fallback.status_once(timeout, true).await),
                None => None,
            }
        });
        let mut payload = match primary.as_ref().ok()
            .or_else(|| fallback.as_ref().and_then(|reply| reply.as_ref().ok()))
            .cloned()
        {
            Some(payload) => payload,
            None => {
                let mut errors = primary.err().into_iter()
                    .chain(fallback.into_iter().filter_map(Result::err));
                let first = errors.next().unwrap_or_else(|| "wrapper-lite unavailable".into());
                return Err(errors.fold(first, |current, error| {
                    if error.local_quota || (!current.local_quota && error.rate_limited && !current.rate_limited) {
                        error
                    } else {
                        current
                    }
                }));
            }
        };
        let mut regions = Vec::new();
        for value in primary.into_iter().chain(fallback.into_iter().flatten()) {
            if let Some(list) = value.pointer("/data/regions").and_then(serde_json::Value::as_array) {
                for region in list.iter().filter_map(serde_json::Value::as_str) {
                    let region = region.to_ascii_lowercase();
                    if region.len() == 2 && region.bytes().all(|ch| ch.is_ascii_lowercase()) && !regions.contains(&region) {
                        regions.push(region);
                    }
                }
            }
        }
        payload["data"] = serde_json::json!({ "regions": regions });
        Ok(payload)
    }

    /// `use_limits` 为 false 时供后台探活使用，不占业务请求的全局限流或并发名额，但仍检查并计入赞助额度。
    async fn status_once(&self, timeout: Duration, use_limits: bool) -> Result<serde_json::Value, FetchError> {
        let request = self.get("/status").timeout(timeout);
        let reply = if use_limits {
            self.send_once(request).await
        } else if let Some(quota) = &self.quota {
            self.send_guarded(quota, request, false).await
        } else {
            read_reply(request).await
        }
        .map_err(|e| e.to_string())?;
        if reply.failed() {
            return Err(if reply.status == StatusCode::TOO_MANY_REQUESTS || reply.local_quota {
                FetchError::from_reply(&reply)
            } else {
                "wrapper-lite unavailable".into()
            });
        }
        reply.json().map_err(|e| FetchError::from(e.to_string()))
    }

    /// 后台探活复用 `status_once` 的 `/status` 与实例鉴权路径。
    async fn status_probe(&self) -> Result<serde_json::Value, FetchError> {
        self.status_once(Duration::from_secs(10), false).await
    }

    /// 在并发与速率限制内发送请求并读完响应体。先取并发名额再占速率配额，
    /// 使速率按实际发出时间计算（排队等待并发名额的请求不会在名额释放后集中发出）。
    /// 发出后没有正常结束的请求，并发名额按 [`ABANDONED_HOLD`] 延后归还（见 [`Slot`]）。
    pub async fn send(&self, request: RequestBuilder) -> Result<Reply, reqwest::Error> {
        // 从逻辑路径重建兜底请求，保留查询、正文和超时，不把优先服务的鉴权复制过去
        let backup = self.fallback.as_ref().and_then(|fallback| {
            let mut original = request.try_clone()?.build().ok()?;
            let base = reqwest::Url::parse(&self.url).ok()?;
            let path = original.url().path().strip_prefix(base.path().trim_end_matches('/'))?;
            let mut target = fallback.request(original.method().clone(), path).build().ok()?;
            target.url_mut().set_query(original.url().query());
            target.headers_mut().extend(original.headers().iter()
                .filter(|(name, _)| *name != AUTHORIZATION)
                .map(|(name, value)| (name.clone(), value.clone())));
            *target.body_mut() = original.body_mut().take();
            *target.timeout_mut() = original.timeout().copied();
            Some((fallback, RequestBuilder::from_parts(fallback.client.clone(), target)))
        });
        let result = self.send_once(request).await;
        if result.as_ref().map_or(true, |reply| !reply.local_quota && reply.failed()) {
            if let Some((fallback, request)) = backup {
                return fallback.send_once(request).await;
            }
        }
        result
    }

    async fn send_once(&self, request: RequestBuilder) -> Result<Reply, reqwest::Error> {
        if let Some(quota) = &self.quota {
            return self.send_guarded(quota, request, true).await;
        }
        let queued = Instant::now();
        let waiting = Gauge::enter(&self.stats.waiting_concurrency);
        let permit = match &self.concurrency {
            Some(semaphore) => Some(semaphore.clone().acquire_owned().await.expect("wrapper semaphore is never closed")),
            None => None,
        };
        drop(waiting);
        let acquired = Instant::now();
        let sent_at = match &self.rate {
            Some(rate) => {
                let _waiting = Gauge::enter(&self.stats.waiting_rate);
                rate.acquire().await
            }
            None => Instant::now(),
        };
        self.stats.record(sent_at, QueueWait { concurrency: acquired - queued, rate: sent_at.saturating_duration_since(acquired) });
        // 被取消时 slot 随 future 一起丢弃，按未正常结束处理
        let slot = Slot { permit, held: self.stats.held.clone(), hold: self.abandoned_hold };
        let _in_flight = Gauge::enter(&self.stats.in_flight);
        let result = read_reply(request).await;
        // 连接没建立时 wrapper-lite 没收到请求，名额可以马上归还
        if result.as_ref().map_or_else(reqwest::Error::is_connect, |_| true) {
            slot.release();
        }
        result
    }

    /// 只有真正获准发送时才占用全局速率窗口；配额等待不占全局速率锁或并发名额。
    async fn send_guarded(&self, quota: &QuotaGuard, request: RequestBuilder, use_limits: bool) -> Result<Reply, reqwest::Error> {
        // 先构建：无效 URL、请求头或正文构建错误不能消耗额度。
        let request = request.build()?;
        let path = request.url().path();
        let base = reqwest::Url::parse(&self.url).ok();
        let path = match base.as_ref().and_then(|base| path.strip_prefix(base.path().trim_end_matches('/'))) {
            Some("") => "/".to_owned(),
            Some(relative) if relative.starts_with('/') => relative.to_owned(),
            _ => path.to_owned(),
        };
        let base_rate = self.rate.as_ref().map_or(0, |rate| rate.per_second as u32);
        let queued = Instant::now();
        let mut wait = QueueWait::default();
        loop {
            if let Some(rejection) = quota.rejection(&path) {
                if use_limits {
                    self.stats.record_wait(wait);
                }
                return Ok(Reply::quota_rejected(rejection));
            }
            let attempt = Instant::now();
            let waiting = use_limits.then(|| Gauge::enter(&self.stats.waiting_concurrency));
            let permit = if use_limits {
                match &self.concurrency {
                    Some(semaphore) => Some(semaphore.clone().acquire_owned().await.expect("wrapper semaphore is never closed")),
                    None => None,
                }
            } else {
                None
            };
            drop(waiting);
            let acquired = Instant::now();
            wait.concurrency += acquired.saturating_duration_since(attempt);
            let waiting = use_limits.then(|| Gauge::enter(&self.stats.waiting_rate));
            let mut sent = if use_limits {
                match &self.rate {
                    Some(rate) => Some(rate.ready().await),
                    None => None,
                }
            } else {
                None
            };
            match quota.try_acquire(&path, base_rate, queued).await {
                Ok(None) => {
                    let sent_at = Instant::now();
                    if let Some(window) = sent.as_mut() {
                        window.push_back(sent_at);
                    }
                    drop(sent);
                    drop(waiting);
                    wait.rate += sent_at.saturating_duration_since(acquired);
                    if use_limits {
                        self.stats.record(sent_at, wait);
                    }
                    // 从持久化准入到开始 HTTP 请求之间没有异步等待。
                    let slot = Slot { permit, held: self.stats.held.clone(), hold: self.abandoned_hold };
                    let _in_flight = use_limits.then(|| Gauge::enter(&self.stats.in_flight));
                    let result = read_built_reply(&self.client, request).await;
                    if result.as_ref().map_or_else(reqwest::Error::is_connect, |_| true) {
                        slot.release();
                    }
                    return result;
                }
                Ok(Some(delay)) => {
                    drop(sent);
                    drop(permit);
                    tokio::time::sleep(delay).await;
                    wait.rate += acquired.elapsed();
                    drop(waiting);
                }
                Err(rejection) => {
                    drop(sent);
                    drop(permit);
                    drop(waiting);
                    wait.rate += acquired.elapsed();
                    if use_limits {
                        self.stats.record_wait(wait);
                    }
                    return Ok(Reply::quota_rejected(rejection));
                }
            }
        }
    }

    /// 从 `/key` 接口获取原始模板 JSON（响应中的 `data` 字段），供浏览器端解密使用
    pub async fn fetch_key_json(&self, adam_id: &str, uri: &str) -> Result<String, FetchError> {
        let request = self.get("/key").query(&[("adamId", adam_id), ("uri", uri)]).timeout(Duration::from_secs(15));
        let reply = self.send(request).await.map_err(|e| format!("Request to wrapper-lite failed: {e}"))?;
        if !reply.status.is_success() {
            return Err(FetchError::from_reply(&reply));
        }

        let v: KeyResponse = reply.json().map_err(|e| format!("Failed to parse wrapper-lite JSON: {e}"))?;
        if v.code != 0 {
            return Err(format!("wrapper-lite returned error code {}: {}", v.code, v.msg.as_deref().unwrap_or("unknown error")).into());
        }
        let data = v.data.ok_or("wrapper-lite response missing 'data' field")?;
        Ok(data.get().to_string())
    }

    /// 从 `/lyrics` 接口获取歌曲的 TTML 歌词（响应中的 `data.lyrics`）。
    /// `language` 为歌曲所在地区的默认语言（如 `zh-Hans-CN`），`script` 为发音用的文字（如 `ko-Hang`，
    /// wrapper-lite 默认 `en-Latn`），有值时原样转发
    pub async fn fetch_lyrics(&self, adam_id: &str, language: Option<&str>, script: Option<&str>) -> Result<Lyrics, FetchError> {
        let mut request = self.get("/lyrics").query(&[("adamId", adam_id)]);
        if let Some(language) = language {
            request = request.query(&[("language", language)]);
        }
        if let Some(script) = script {
            request = request.query(&[("script", script)]);
        }
        let reply = self
            .send(request.timeout(Duration::from_secs(15)))
            .await
            .map_err(|e| format!("Request to wrapper-lite failed: {e}"))?;

        if reply.status == StatusCode::NOT_FOUND {
            return Ok(Lyrics::NotFound);
        }
        if !reply.status.is_success() {
            return Err(FetchError::from_reply(&reply));
        }

        let v: LyricsResponse = reply.json().map_err(|e| format!("Failed to parse wrapper-lite JSON: {e}"))?;
        // wrapper-lite 以 HTTP 200 + code 404 表示该歌曲没有歌词
        if v.code == 404 {
            return Ok(Lyrics::NotFound);
        }
        if v.code != 0 {
            return Err(format!("wrapper-lite returned error code {}: {}", v.code, v.msg.as_deref().unwrap_or("unknown error")).into());
        }
        match v.data.and_then(|data| data.lyrics).filter(|ttml| !ttml.trim().is_empty()) {
            Some(ttml) => Ok(Lyrics::Found(ttml)),
            None => Ok(Lyrics::NotFound),
        }
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        if let Some(task) = self.quota_rollover.take() {
            task.abort();
        }
        if let Some(task) = self.fallback_keepalive.take() {
            task.abort();
        }
    }
}

async fn read_reply(request: RequestBuilder) -> Result<Reply, reqwest::Error> {
    reply_from_response(request.send().await?).await
}

async fn read_built_reply(client: &Client, request: reqwest::Request) -> Result<Reply, reqwest::Error> {
    reply_from_response(client.execute(request).await?).await
}

async fn reply_from_response(response: reqwest::Response) -> Result<Reply, reqwest::Error> {
    let status = response.status();
    let retry_after = response.headers().get(RETRY_AFTER).cloned();
    let body = response.bytes().await?;
    Ok(Reply { status, body, retry_after, local_quota: false })
}

/// 已发出请求占用的并发名额：[`Slot::release`] 立即归还；未调用就被丢弃（请求出错或被取消）时
/// 由后台任务再保留 `hold` 后归还，期间计入 [`QueueStats::held`]
struct Slot {
    permit: Option<OwnedSemaphorePermit>,
    held: Arc<AtomicUsize>,
    hold: Duration,
}

impl Slot {
    fn release(mut self) {
        self.permit = None;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(permit) = self.permit.take() else { return };
        // 运行时已关闭时没有后续请求，直接归还
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (held, hold) = (self.held.clone(), self.hold);
        held.fetch_add(1, Ordering::Relaxed);
        runtime.spawn(async move {
            tokio::time::sleep(hold).await;
            held.fetch_sub(1, Ordering::Relaxed);
            drop(permit);
        });
    }
}

/// 排队计数。等待中的请求被取消时由 [`Gauge`] 归还计数
#[derive(Default)]
struct QueueStats {
    waiting_concurrency: AtomicUsize,
    waiting_rate: AtomicUsize,
    in_flight: AtomicUsize,
    /// 没有正常结束、并发名额仍被保留的请求数（见 [`Slot`]）
    held: Arc<AtomicUsize>,
    /// 排队超过 [`QUEUED_MIN`] 的请求数
    delayed: AtomicU64,
    longest_wait_us: AtomicU64,
    /// 最近 1 秒内发出请求的时间
    recent: std::sync::Mutex<VecDeque<Instant>>,
}

impl QueueStats {
    fn record(&self, sent_at: Instant, wait: QueueWait) {
        {
            let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
            while recent.front().is_some_and(|t| sent_at.saturating_duration_since(*t) >= RATE_WINDOW) {
                recent.pop_front();
            }
            recent.push_back(sent_at);
        }
        self.record_wait(wait);
    }

    fn record_wait(&self, wait: QueueWait) {
        if wait.total() >= QUEUED_MIN {
            self.delayed.fetch_add(1, Ordering::Relaxed);
            self.longest_wait_us.fetch_max(wait.total().as_micros() as u64, Ordering::Relaxed);
        }
        // 不在请求日志中间件内（如启动检查）时没有设置
        let _ = QUEUE_WAIT.try_with(|cell| {
            let mut total = cell.get();
            total.concurrency += wait.concurrency;
            total.rate += wait.rate;
            cell.set(total);
        });
    }
}

/// 进入时加一、离开（含被取消）时减一
struct Gauge<'a>(&'a AtomicUsize);

impl<'a> Gauge<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// [`Wrapper::queue_snapshot`] 的结果
#[derive(Debug, PartialEq)]
pub struct QueueSnapshot {
    /// 等待并发名额的请求数
    pub waiting_concurrency: usize,
    /// 等待全局或配额速率限制的请求数（配额等待不占并发名额）
    pub waiting_rate: usize,
    /// 已发出、尚未读完响应的请求数
    pub in_flight: usize,
    /// 没有正常结束、并发名额仍被保留的请求数
    pub held: usize,
    /// 最近 1 秒内发出的请求数
    pub sent_last_second: usize,
    /// 上次快照以来排队超过 [`QUEUED_MIN`] 的请求数
    pub delayed: u64,
    pub longest_wait: Duration,
}

impl QueueSnapshot {
    pub fn queued(&self) -> usize {
        self.waiting_concurrency + self.waiting_rate
    }
}

/// 滑动窗口限速：任意 1 秒内最多发出 `per_second` 个请求（不像令牌桶那样允许窗口边界处翻倍突发）。
/// 等待者按到达顺序排队。
pub(crate) struct RateLimit {
    per_second: usize,
    sent: Mutex<VecDeque<Instant>>,
}

impl RateLimit {
    pub(crate) fn new(per_second: usize) -> Self {
        Self { per_second, sent: Mutex::new(VecDeque::with_capacity(per_second)) }
    }

    /// 等到窗口有空位并保留锁；调用者获准发送后才记录时间。
    pub(crate) async fn ready(&self) -> MutexGuard<'_, VecDeque<Instant>> {
        let mut sent = self.sent.lock().await;
        loop {
            let now = Instant::now();
            while sent.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
                sent.pop_front();
            }
            if sent.len() < self.per_second {
                return sent;
            }
            let oldest = *sent.front().expect("window is full");
            tokio::time::sleep_until(oldest + RATE_WINDOW).await;
        }
    }

    /// 返回占用配额的时间（即请求发出的时间）
    pub(crate) async fn acquire(&self) -> Instant {
        let mut sent = self.sent.lock().await;
        let now = Instant::now();
        while sent.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
            sent.pop_front();
        }
        if sent.len() >= self.per_second {
            // 等到之后才移出：等待中被取消（future 被丢弃）时窗口保持不变，不会多放行一个请求
            let oldest = *sent.front().expect("window is full");
            tokio::time::sleep_until(oldest + RATE_WINDOW).await;
            sent.pop_front();
        }
        let now = Instant::now();
        sent.push_back(now);
        now
    }
}

#[derive(Deserialize)]
struct KeyResponse<'a> {
    code: i64,
    #[serde(default)]
    msg: Option<String>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

/// wrapper-lite `/lyrics` 的结果：找到时为 TTML 原文
pub enum Lyrics {
    Found(String),
    NotFound,
}

#[derive(Deserialize)]
struct LyricsResponse {
    code: i64,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    data: Option<LyricsData>,
}

#[derive(Deserialize)]
struct LyricsData {
    #[serde(default)]
    lyrics: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    #[test]
    fn test_normalize_authorization() {
        assert_eq!(normalize_authorization("").unwrap(), None);
        assert_eq!(normalize_authorization("  ").unwrap(), None);
        assert_eq!(normalize_authorization("abc.123").unwrap().as_deref(), Some("Bearer abc.123"));
        assert_eq!(normalize_authorization(" Bearer abc ").unwrap().as_deref(), Some("Bearer abc"));
        assert_eq!(normalize_authorization("Basic dXNlcjpwYXNz").unwrap().as_deref(), Some("Basic dXNlcjpwYXNz"));
        assert!(normalize_authorization("bad\ntoken x").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_sliding_window() {
        let limit = RateLimit::new(3);
        let start = Instant::now();
        let mut at = Vec::new();
        for _ in 0..7 {
            limit.acquire().await;
            at.push((Instant::now() - start).as_millis());
        }
        assert_eq!(at, [0, 0, 0, 1000, 1000, 1000, 2000]);

        // 窗口过去后不再等待
        tokio::time::advance(Duration::from_secs(5)).await;
        let before = Instant::now();
        limit.acquire().await;
        assert_eq!(Instant::now(), before);
    }

    /// 等待中被取消（客户端断开、浏览器中止请求）不应让出窗口里的配额
    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_cancelled_waiter() {
        let limit = RateLimit::new(2);
        let start = Instant::now();
        limit.acquire().await;
        limit.acquire().await;
        // 第三个请求排队等到 1000ms，在 500ms 时被取消
        assert!(tokio::time::timeout(Duration::from_millis(500), limit.acquire()).await.is_err());
        limit.acquire().await;
        assert_eq!((Instant::now() - start).as_millis(), 1000, "window still holds 2 requests sent at 0ms");
    }

    fn config(url: String, rate: u32, concurrency: usize, auth: Option<&str>) -> Config {
        Config {
            wrapper_url: url,
            amll_api: "https://api.amll.dev".into(),
        qq_api: None,
        qq_cdn: crate::qq::CdnMode::Off,
            amp_keepalive: Duration::ZERO,
            amp_cache_mb: 0,
            wrapper_rate: rate,
            wrapper_concurrency: concurrency,
            wrapper_auth: auth.map(str::to_owned),
            wrapper_fallback: None,
            wrapper_relay: true,
            wrapper_hint: None,
            quota: crate::quota::QuotaConfig::disabled(),
            client_rate: 0,
            client_concurrency: 0,
            amp_only: false,
            amp_proxy: None,
            amp_client_rate: 0,
            amp_client_concurrency: 0,
            client_ip_header: None,
        }
    }

    #[tokio::test]
    async fn test_fallback_preserves_request_and_isolates_credentials() {
        use axum::{body::Body, http::Request, response::{IntoResponse, Response}};
        use crate::state::WrapperFallbackConfig;

        let mode = Arc::new(AtomicUsize::new(0));
        let primary_mode = mode.clone();
        let primary = axum::Router::new().fallback(move |request: Request<Body>| {
            let mode = primary_mode.load(Ordering::SeqCst);
            async move {
                assert_eq!(request.headers()[AUTHORIZATION], "Bearer private-token");
                assert!(request.uri().path().starts_with("/primary/"));
                let (status, body) = match mode {
                    0 => (StatusCode::OK, r#"{"code":0,"data":{"from":"primary"}}"#),
                    1 => (StatusCode::BAD_GATEWAY, "gateway down"),
                    2 => (StatusCode::TOO_MANY_REQUESTS, r#"{"code":1,"msg":"rate limited"}"#),
                    3 => (StatusCode::OK, r#"{"code":-1,"msg":"upstream failed"}"#),
                    4 => (StatusCode::OK, "not JSON"),
                    5 => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        (StatusCode::OK, r#"{"code":0}"#)
                    }
                    6 => (StatusCode::OK, r#"{"code":404,"msg":"no lyrics"}"#),
                    _ => (StatusCode::NOT_FOUND, "no lyrics"),
                };
                (status, body).into_response()
            }
        });
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = calls.clone();
        let backup = axum::Router::new().fallback(move |request: Request<Body>| {
            let received = received.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, 4096).await.unwrap();
                received.lock().unwrap().push((parts.method, parts.uri.to_string(), parts.headers, body));
                Response::new(Body::from(r#"{"code":0,"data":{"from":"fallback"}}"#))
            }
        });
        async fn serve(app: axum::Router) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
        let mut config = config(format!("{}/primary", serve(primary).await), 0, 0, Some("Bearer private-token"));
        config.wrapper_fallback = Some(WrapperFallbackConfig {
            url: format!("{}/backup", serve(backup).await), auth: None, proxy: None, rate: 0, concurrency: 1,
        });
        let wrapper = Wrapper::new(&config);
        let read = |reply: Reply| reply.json::<serde_json::Value>().unwrap()["data"]["from"].as_str().unwrap().to_owned();
        assert_eq!(read(wrapper.send(wrapper.get("/status")).await.unwrap()), "primary");
        assert!(calls.lock().unwrap().is_empty());
        for failure in 1..=5 {
            mode.store(failure, Ordering::SeqCst);
            let reply = wrapper.send(wrapper.get("/key").query(&[("uri", "skd://a/b?c=1&d=2")]).timeout(Duration::from_millis(200))).await.unwrap();
            assert_eq!(read(reply), "fallback", "failure mode {failure}");
        }
        for missing in [6, 7] {
            mode.store(missing, Ordering::SeqCst);
            let reply = wrapper.send(wrapper.get("/lyrics")).await.unwrap();
            assert_eq!(read(reply), "fallback", "missing lyrics mode {missing}");
        }
        assert_eq!(calls.lock().unwrap().len(), 7, "both lyric 404 forms trigger fallback");
        mode.store(1, Ordering::SeqCst);
        let license = serde_json::json!({ "challenge": "AAAA", "uri": "data:;base64,AA==" });
        wrapper.send(wrapper.post("/license").json(&license)).await.unwrap();
        {
            let calls = calls.lock().unwrap();
            assert!(calls.iter().all(|(_, _, headers, _)| !headers.contains_key(AUTHORIZATION)), "primary credentials must not reach fallback");
            let first = &calls[0];
            assert_eq!(first.0, Method::GET);
            assert_eq!(first.1, "/backup/key?uri=skd%3A%2F%2Fa%2Fb%3Fc%3D1%26d%3D2");
            let last = calls.last().unwrap();
            assert_eq!(last.0, Method::POST);
            assert_eq!(last.1, "/backup/license");
            assert_eq!(last.2["content-type"], "application/json");
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&last.3).unwrap(), license);
        }
        // 新请求仍然先试优先服务
        mode.store(0, Ordering::SeqCst);
        assert_eq!(read(wrapper.send(wrapper.get("/status")).await.unwrap()), "primary");
        assert_eq!(calls.lock().unwrap().len(), 8);

        // 优先服务连不上时也能兜底，且只发送备用服务自己的凭据
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.wrapper_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        config.wrapper_fallback.as_mut().unwrap().auth = Some("Bearer public-token".into());
        let wrapper = Wrapper::new(&config);
        assert_eq!(read(wrapper.send(wrapper.get("/status")).await.unwrap()), "fallback");
        assert_eq!(calls.lock().unwrap().last().unwrap().2[AUTHORIZATION], "Bearer public-token");

        let fallback = config.wrapper_fallback.as_mut().unwrap();
        fallback.url = fallback.url.replacen("http://", "http://user:p%40ss@", 1);
        fallback.auth = None;
        let wrapper = Wrapper::new(&config);
        assert_eq!(read(wrapper.send(wrapper.get("/status")).await.unwrap()), "fallback");
        assert_eq!(calls.lock().unwrap().last().unwrap().2[AUTHORIZATION], "Basic dXNlcjpwQHNz");

        // 两边均连接失败时结束请求，不会来回重试
        config.wrapper_fallback.as_mut().unwrap().url = config.wrapper_url.clone();
        let wrapper = Wrapper::new(&config);
        assert!(wrapper.send(wrapper.get("/status")).await.is_err());
    }

    #[tokio::test]
    async fn test_fetch_lyrics_falls_back_on_not_found() {
        use crate::state::WrapperFallbackConfig;
        use axum::{body::Body, http::Request, response::IntoResponse};

        let primary_mode = Arc::new(AtomicUsize::new(0));
        let primary_response = primary_mode.clone();
        let primary = axum::Router::new().fallback(move |_request: Request<Body>| {
            let mode = primary_response.load(Ordering::SeqCst);
            async move {
                let (status, body) = match mode {
                    0 => (StatusCode::NOT_FOUND, "no lyrics"),
                    1 => (StatusCode::OK, r#"{"code":404,"msg":"no lyrics"}"#),
                    _ => (
                        StatusCode::OK,
                        r#"{"code":0,"data":{"lyrics":"<tt>primary lyrics</tt>"}}"#,
                    ),
                };
                (status, body).into_response()
            }
        });

        let fallback_mode = Arc::new(AtomicUsize::new(0));
        let fallback_response = fallback_mode.clone();
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let received = fallback_calls.clone();
        let fallback = axum::Router::new().fallback(move |_request: Request<Body>| {
            let mode = fallback_response.load(Ordering::SeqCst);
            let received = received.clone();
            async move {
                received.fetch_add(1, Ordering::SeqCst);
                let (status, body) = match mode {
                    0 => (
                        StatusCode::OK,
                        r#"{"code":0,"data":{"lyrics":"<tt>fallback lyrics</tt>"}}"#,
                    ),
                    1 => (StatusCode::NOT_FOUND, "no lyrics"),
                    _ => (StatusCode::OK, r#"{"code":404,"msg":"no lyrics"}"#),
                };
                (status, body).into_response()
            }
        });

        async fn serve(app: axum::Router) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }

        let mut config = config(format!("{}/primary", serve(primary).await), 0, 0, None);
        config.wrapper_fallback = Some(WrapperFallbackConfig {
            url: format!("{}/backup", serve(fallback).await),
            auth: None,
            proxy: None,
            rate: 0,
            concurrency: 1,
        });
        let wrapper = Wrapper::new(&config);

        // 主服两种 404 都应请求兜底；兜底有词时返回原文，两边均未命中时返回无歌词
        let mut expected_calls = 0;
        for missing in 0..=1 {
            primary_mode.store(missing, Ordering::SeqCst);
            for response in 0..=2 {
                fallback_mode.store(response, Ordering::SeqCst);
                let lyrics = wrapper.fetch_lyrics("6829122414", None, None).await.unwrap();
                if response == 0 {
                    assert!(matches!(
                        lyrics,
                        Lyrics::Found(ttml) if ttml == "<tt>fallback lyrics</tt>"
                    ));
                } else {
                    assert!(matches!(lyrics, Lyrics::NotFound));
                }
                expected_calls += 1;
                assert_eq!(fallback_calls.load(Ordering::SeqCst), expected_calls);
            }
        }

        // 主服命中歌词时不请求兜底
        primary_mode.store(2, Ordering::SeqCst);
        assert!(matches!(
            wrapper.fetch_lyrics("6829122414", None, None).await.unwrap(),
            Lyrics::Found(ttml) if ttml == "<tt>primary lyrics</tt>"
        ));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), expected_calls);
    }

    #[tokio::test]
    async fn test_primary_and_fallback_connection_pool_behavior() {
        use axum::extract::ConnectInfo;
        use axum::routing::get;
        use crate::state::WrapperFallbackConfig;

        async fn serve_counter(connections: Arc<std::sync::Mutex<HashSet<SocketAddr>>>) -> String {
            let app = axum::Router::new().route("/status", get(move |ConnectInfo(address): ConnectInfo<SocketAddr>| {
                let connections = connections.clone();
                async move {
                    connections.lock().unwrap().insert(address);
                    axum::Json(serde_json::json!({ "code": 0 }))
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
            });
            url
        }

        let primary_connections = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let primary_url = serve_counter(primary_connections.clone()).await;
        let primary = Wrapper::new(&config(primary_url, 0, 0, None));
        for _ in 0..2 {
            primary.send(primary.get("/status")).await.unwrap();
        }
        assert_eq!(primary_connections.lock().unwrap().len(), 2, "主客户端必须继续为每个请求建立新连接");

        let fallback_connections = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let fallback_url = serve_counter(fallback_connections.clone()).await;
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let mut fallback_config = config(primary_url, 0, 0, None);
        fallback_config.wrapper_fallback = Some(WrapperFallbackConfig {
            url: fallback_url,
            auth: None,
            proxy: None,
            rate: 0,
            concurrency: 1,
        });
        let fallback_wrapper = Wrapper::new(&fallback_config);
        for _ in 0..2 {
            fallback_wrapper.send(fallback_wrapper.get("/status")).await.unwrap();
        }
        assert_eq!(fallback_connections.lock().unwrap().len(), 1, "兜底客户端应复用同一条连接");
    }

    /// `--wrapper-fallback-proxy` 只作用于兜底客户端：兜底 Client 带代理，主客户端保持直连；
    /// 未设置代理时主客户端与现在（不设置）逐字节一致。与 tests/qq_adapter 相同，
    /// reqwest 0.12 的 Debug 输出是这里唯一稳定的代理接线观察点，不连真实代理。
    #[test]
    fn test_fallback_proxy_wires_only_the_fallback_client() {
        use crate::state::WrapperFallbackConfig;
        const PRIMARY: &str = "http://127.0.0.1:12340";
        const FALLBACK_URL: &str = "http://127.0.0.1:12399";
        let build = |proxy: Option<&str>| {
            let mut config = config(PRIMARY.into(), 0, 0, None);
            config.wrapper_fallback = Some(WrapperFallbackConfig {
                url: FALLBACK_URL.into(),
                auth: None,
                proxy: proxy.map(str::to_owned),
                rate: 1,
                concurrency: 1,
            });
            Wrapper::new(&config)
        };
        let plain = build(None);
        let plain_primary = format!("{:?}", plain.client);
        let plain_fallback = format!("{:?}", plain.fallback.as_ref().unwrap().client);
        // 未设置代理：兜底客户端不带本参数的代理地址（reqwest 默认还会按环境变量接系统
        // 代理，与 QQ 客户端一致，所以只断言专用代理地址不出现，而不是 proxies 字段）
        assert!(!plain_fallback.contains("127.0.0.1:1082"), "未设置代理时兜底客户端不应带代理");
        for proxy in ["socks5h://127.0.0.1:1082", "http://127.0.0.1:1082"] {
            let wrapper = build(Some(proxy));
            let fallback = wrapper.fallback.as_ref().unwrap();
            // 兜底客户端带代理
            assert!(format!("{:?}", fallback.client).contains("127.0.0.1:1082"), "{proxy} 应出现在兜底客户端");
            // 主客户端不带代理，且与未设置代理时逐字节一致（保持直连不变）
            let primary = format!("{:?}", wrapper.client);
            assert!(!primary.contains("127.0.0.1:1082"), "{proxy} 不得影响主客户端");
            assert_eq!(primary, plain_primary, "主客户端必须保持直连不变");
        }
    }

    #[tokio::test]
    async fn test_concurrency_limit_and_authorization() {
        use axum::http::HeaderMap;
        use axum::routing::get;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (a, p) = (active.clone(), peak.clone());
        let app = axum::Router::new().route(
            "/status",
            get(move |headers: HeaderMap| {
                let (active, peak) = (a.clone(), p.clone());
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    headers.get("authorization").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let wrapper = Wrapper::new(&config(url.clone(), 0, 2, Some("Bearer secret")));
        let replies = futures::future::join_all((0..6).map(|_| wrapper.send(wrapper.get("/status")))).await;
        for reply in replies {
            assert_eq!(reply.unwrap().body, "Bearer secret");
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2, "at most 2 requests in flight");

        let anonymous = Wrapper::new(&config(url, 0, 0, None));
        assert_eq!(anonymous.send(anonymous.get("/status")).await.unwrap().body, "", "no Authorization by default");
    }

    #[tokio::test]
    async fn test_queue_stats_and_wait() {
        let app = axum::Router::new().route("/status", axum::routing::get(|| async { "ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let wrapper = Arc::new(Wrapper::new(&config(url, 2, 0, None)));
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let wrapper = wrapper.clone();
                tokio::spawn(QUEUE_WAIT.scope(Cell::new(QueueWait::default()), async move {
                    wrapper.send(wrapper.get("/status")).await.unwrap();
                    QUEUE_WAIT.with(Cell::get)
                }))
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = wrapper.queue_snapshot();
        assert_eq!((s.sent_last_second, s.waiting_rate, s.queued()), (2, 2, 2));

        let mut waits: Vec<_> = futures::future::join_all(tasks).await.into_iter().map(|w| w.unwrap()).collect();
        waits.sort_by_key(QueueWait::total);
        assert!(waits[1].total() < QUEUED_MIN && waits[2].rate >= Duration::from_millis(900), "{waits:?}");
        let s = wrapper.queue_snapshot();
        assert_eq!((s.delayed, s.queued(), s.in_flight), (2, 0, 0));
        assert!(s.longest_wait >= Duration::from_millis(900));
    }

    /// 超时或被取消的请求在 wrapper-lite 上可能仍在处理：名额保留到 abandoned_hold 之后；
    /// 正常结束与连接失败（wrapper-lite 没收到请求）立即归还
    #[tokio::test]
    async fn test_abandoned_request_holds_permit() {
        let app = axum::Router::new()
            .route("/status", axum::routing::get(|| async { "ok" }))
            .route("/slow", axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut wrapper = Wrapper::new(&config(url, 0, 1, None));
        wrapper.abandoned_hold = Duration::from_millis(400);
        let hold = wrapper.abandoned_hold;

        // 正常结束：下一个请求不用等
        wrapper.send(wrapper.get("/status")).await.unwrap();
        let start = Instant::now();
        wrapper.send(wrapper.get("/status")).await.unwrap();
        assert!(start.elapsed() < hold / 2, "released right after a complete reply");
        assert_eq!(wrapper.queue_snapshot().held, 0);

        // 超时
        let start = Instant::now();
        let error = wrapper.send(wrapper.get("/slow").timeout(Duration::from_millis(50))).await.err().unwrap();
        assert!(error.is_timeout());
        assert_eq!(wrapper.queue_snapshot().held, 1);
        wrapper.send(wrapper.get("/status")).await.unwrap();
        assert!(start.elapsed() >= hold, "timed-out request kept the only permit for {hold:?}");
        assert_eq!(wrapper.queue_snapshot().held, 0);

        // 被取消（客户端断开时 handler 的 future 被丢弃）
        let start = Instant::now();
        assert!(tokio::time::timeout(Duration::from_millis(50), wrapper.send(wrapper.get("/slow"))).await.is_err());
        assert_eq!(wrapper.queue_snapshot().held, 1);
        wrapper.send(wrapper.get("/status")).await.unwrap();
        assert!(start.elapsed() >= hold, "cancelled request kept the only permit for {hold:?}");

        // 连接失败
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}/status", closed.local_addr().unwrap());
        drop(closed);
        let error = wrapper.send(wrapper.client.get(closed_url)).await.err().unwrap();
        assert!(error.is_connect());
        let start = Instant::now();
        wrapper.send(wrapper.get("/status")).await.unwrap();
        assert!(start.elapsed() < hold / 2, "connect failure released the permit at once");
        assert_eq!(wrapper.queue_snapshot().held, 0);
    }
}
