//! Server-only QQ adapter. Only public QQ artwork URLs enter DTOs.
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use lru::LruCache;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

type ApiResult<T> = Result<T, QqError>;
pub struct QqError(StatusCode);
impl IntoResponse for QqError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"error": match self.0 {
                StatusCode::BAD_REQUEST => "Invalid QQ request",
                StatusCode::NOT_FOUND => "QQ resource not found",
                _ => "QQ source temporarily unavailable",
            }})),
        )
            .into_response()
    }
}
fn bad() -> QqError {
    QqError(StatusCode::BAD_REQUEST)
}
fn missing() -> QqError {
    QqError(StatusCode::NOT_FOUND)
}
fn unavailable() -> QqError {
    QqError(StatusCode::BAD_GATEWAY)
}
fn network(error: reqwest::Error) -> QqError {
    // reqwest Display otherwise includes the full private API URL.
    tracing::warn!(error = %error.without_url(), "qq network request failed");
    unavailable()
}

/// QQ 上游 API 的限速：任意 1 秒内最多发出的请求数（各用户共用）
const QQ_RATE_PER_SECOND: usize = 10;
/// 网络错误、响应解析失败、429 或 5xx 时的重试次数
const QQ_RETRIES: u32 = 2;
const QQ_RETRY_BASE: Duration = Duration::from_millis(300);

enum RequestError {
    Upstream(StatusCode),
    Network,
    Decode,
}

impl RequestError {
    fn api(self) -> QqError {
        unavailable()
    }
}
pub fn valid_mid(mid: &str) -> bool {
    !mid.is_empty() && mid.len() <= 32 && mid.bytes().all(|b| b.is_ascii_alphanumeric())
}
fn check_mid(mid: &str) -> ApiResult<()> {
    if valid_mid(mid) {
        Ok(())
    } else {
        Err(bad())
    }
}
fn cover_url(album_mid: &str) -> ApiResult<String> {
    check_mid(album_mid)?;
    Ok(format!(
        "https://y.qq.com/music/photo_new/T002R500x500M000{album_mid}_5.jpg"
    ))
}
fn cdn_url(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.ends_with(".qq.com") || h == "qq.com" || h.ends_with(".gtimg.cn")))
    .then_some(url)
}

/// QQ's artist detail endpoint still returns a few gtimg URLs over HTTP. Keep
/// only the same public CDN hosts accepted by `cdn_url`, upgrading those URLs
/// to HTTPS before they enter a DTO.
fn cdn_url_upgrade(raw: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() == "http"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.ends_with(".qq.com") || h == "qq.com" || h.ends_with(".gtimg.cn"))
    {
        url.set_scheme("https").ok()?;
    }
    cdn_url(url.as_str())
}

/// 按请求选择 QQ 音频直链主机：`isure.*` 只对中国大陆出口放行，其他地区默认走全球可用的 `dl.*`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CdnMode {
    Auto,
    Off,
    Fixed(String),
}

impl CdnMode {
    pub fn from_cli(value: &str) -> Self {
        let host = value.trim().to_ascii_lowercase();
        match host.as_str() {
            "auto" => Self::Auto,
            "" | "off" => Self::Off,
            _ => Self::Fixed(host),
        }
    }
}

const QQ_STREAM_SUFFIX: &str = ".stream.qqmusic.qq.com";
pub const QQ_CDN_DEFAULT: &str = "dl.stream.qqmusic.qq.com";

/// Auto 在大陆保留上游直链，在其他地区或国家头不可用时使用全球可用的兜底主机。
fn cdn_target<'a>(mode: &'a CdnMode, country: Option<&str>) -> Option<&'a str> {
    match mode {
        CdnMode::Auto if country.is_some_and(|value| value.trim().eq_ignore_ascii_case("CN")) => {
            None
        }
        CdnMode::Auto => Some(QQ_CDN_DEFAULT),
        CdnMode::Off => None,
        CdnMode::Fixed(host) => Some(host),
    }
}

/// 把 QQ 音频直链换上 `target` 域名，路径与查询（guid/vkey/uin）保持不变；只有
/// `*.stream.qqmusic.qq.com` 会动，封面（`gtimg.cn`）与 MV（`music.tc.qq.com`）原样返回。
fn rewrite_cdn_host(mut url: reqwest::Url, target: &str) -> reqwest::Url {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != target && host.ends_with(QQ_STREAM_SUFFIX) && url.set_host(Some(target)).is_ok() {
        return url;
    }
    url
}

fn artwork_template(raw: Option<&Value>, mid: &str) -> String {
    let direct = raw
        .and_then(Value::as_str)
        .and_then(cdn_url)
        .map(|url| url.to_string())
        .map(|url| {
            static RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"T002(?:R\d+x\d+)?M000").unwrap());
            RE.replace(&url, "T002R{w}x{h}M000").into_owned()
        });
    direct.unwrap_or_else(|| {
        if valid_mid(mid) {
            format!("https://y.gtimg.cn/music/photo_new/T002R{{w}}x{{h}}M000{mid}.jpg")
        } else {
            String::new()
        }
    })
}

fn artwork_template_upgrade(raw: Option<&Value>, mid: &str) -> String {
    let direct = raw
        .and_then(Value::as_str)
        .and_then(cdn_url_upgrade)
        .map(|url| url.to_string())
        .map(|url| {
            static RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"T002(?:R\d+x\d+)?M000").unwrap());
            RE.replace(&url, "T002R{w}x{h}M000").into_owned()
        });
    direct.unwrap_or_else(|| {
        if valid_mid(mid) {
            format!("https://y.gtimg.cn/music/photo_new/T002R{{w}}x{{h}}M000{mid}.jpg")
        } else {
            String::new()
        }
    })
}

/// 解析并校验出站代理 URL（http/https/socks5/socks5h，可带 `user:pass@`），返回可交给
/// `reqwest::Proxy::all` 的地址字符串。`label` 出现在错误信息里（如 "QQ"、"wrapper fallback"），
/// 错误信息不含代理地址本身，避免把代理凭据写进启动错误与日志。
/// 兜底 wrapper 的 `--wrapper-fallback-proxy` 与 QQ 的 `--qq-proxy` 共用这里的解析与校验。
pub(crate) fn parse_outbound_proxy(
    proxy: Option<&str>,
    label: &str,
) -> Result<Option<String>, String> {
    let Some(proxy) = proxy.map(str::trim).filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(proxy).map_err(|e| format!("Invalid {label} proxy: {e}"))?;
    // reqwest accepts unknown schemes here and silently ignores them when routing.
    if !url.has_host()
        || !matches!(
            url.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        )
    {
        return Err(format!("Invalid {label} proxy: unsupported scheme or missing host"));
    }
    reqwest::Proxy::all(url.clone())
        .map_err(|e| format!("Invalid {label} proxy: {}", e.without_url()))?;
    Ok(Some(url.to_string()))
}

pub(crate) fn outbound_proxy(proxy: Option<&str>) -> Result<Option<reqwest::Proxy>, String> {
    Ok(parse_outbound_proxy(proxy, "QQ")?.map(|url| {
        reqwest::Proxy::all(url).expect("outbound proxy is validated by parse_outbound_proxy")
    }))
}

struct Cache<T> {
    entries: Mutex<LruCache<String, (Instant, T)>>,
    ttl: Duration,
}
impl<T: Clone> Cache<T> {
    fn new(size: usize, seconds: u64) -> Self {
        Self {
            entries: Mutex::new(LruCache::new(NonZeroUsize::new(size).unwrap())),
            ttl: Duration::from_secs(seconds),
        }
    }
    fn get(&self, key: &str) -> Option<T> {
        let mut entries = self.entries.lock().unwrap();
        let valid = entries
            .get(key)
            .is_some_and(|(expires, _)| Instant::now() < *expires);
        if valid {
            entries.get(key).map(|(_, value)| value.clone())
        } else {
            entries.pop(key);
            None
        }
    }
    fn put(&self, key: String, value: T) {
        self.put_with_ttl(key, value, self.ttl);
    }
    fn put_with_ttl(&self, key: String, value: T, ttl: Duration) {
        self.entries
            .lock()
            .unwrap()
            .put(key, (Instant::now() + ttl, value));
    }
}
pub struct Qq {
    base: String,
    amll: String,
    /// 音频直链的地域选择策略
    cdn: CdnMode,
    api: reqwest::Client,
    cover: reqwest::Client,
    permits: tokio::sync::Semaphore,
    rate: crate::wrapper::RateLimit,
    probe_permits: tokio::sync::Semaphore,
    searches: Cache<SearchResult>,
    suggestions: Cache<Suggestions>,
    songs: Cache<Song>,
    metas: Cache<SongMeta>,
    infos: Cache<Value>,
    audio: Cache<Audio>,
    audio_failures: Cache<()>,
    lyrics: Cache<Lyrics>,
    lyrics_revalidating: Mutex<HashSet<String>>,
}
impl Qq {
    pub fn new(
        base: &str,
        amll: &str,
        proxy: Option<&str>,
        cdn: CdnMode,
    ) -> Result<Self, String> {
        let proxy = outbound_proxy(proxy)?;
        let mut api = reqwest::Client::builder()
            .http1_only()
            .user_agent("fantastic")
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15));
        // Artwork accepts exactly cover_url's template, including across redirects.
        let mut cover = reqwest::Client::builder()
            .http1_only()
            .user_agent("fantastic")
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy) = proxy {
            api = api.proxy(proxy.clone());
            cover = cover.proxy(proxy);
        }
        Ok(Self {
            base: base.trim_end_matches('/').into(),
            amll: amll.trim_end_matches('/').into(),
            cdn,
            api: api
                .build()
                .map_err(|e| format!("QQ API client: {}", e.without_url()))?,
            cover: cover
                .build()
                .map_err(|e| format!("QQ cover client: {}", e.without_url()))?,
            permits: tokio::sync::Semaphore::new(8),
            rate: crate::wrapper::RateLimit::new(QQ_RATE_PER_SECOND),
            probe_permits: tokio::sync::Semaphore::new(3),
            searches: Cache::new(128, 600),
            suggestions: Cache::new(256, 600),
            songs: Cache::new(4096, 86400),
            metas: Cache::new(4096, 86400),
            infos: Cache::new(4096, 86400),
            audio: Cache::new(4096, 300),
            audio_failures: Cache::new(4096, 120),
            lyrics: Cache::new(1024, 604800),
            lyrics_revalidating: Mutex::new(HashSet::new()),
        })
    }
    async fn request_with_status(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Value, RequestError> {
        let mut attempt = 0;
        loop {
            let result = self.request_once(path, params).await;
            let retryable = match &result {
                Ok(_) => false,
                Err(RequestError::Network | RequestError::Decode) => true,
                Err(RequestError::Upstream(status)) => {
                    *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
                }
            };
            if !retryable || attempt >= QQ_RETRIES {
                return result;
            }
            // 退避时不占并发名额：300ms、600ms
            tokio::time::sleep(QQ_RETRY_BASE * 2u32.pow(attempt)).await;
            attempt += 1;
            tracing::debug!(path, attempt, "retrying qq upstream request");
        }
    }

    /// 一次上游请求：先取并发名额（同时最多 8 个），再按滑动窗口占速率配额（任意 1 秒内最多 QQ_RATE_PER_SECOND 个）
    async fn request_once(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Value, RequestError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| RequestError::Network)?;
        self.rate.acquire().await;
        let response = self
            .api
            .get(format!("{}{path}", self.base))
            .query(params)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(error = %error.without_url(), "qq network request failed");
                RequestError::Network
            })?;
        if !response.status().is_success() {
            let status = response.status();
            tracing::debug!(path, %status, "qq upstream returned non-success status");
            return Err(RequestError::Upstream(status));
        }
        response.json().await.map_err(|error| {
            tracing::debug!(error = %error.without_url(), "qq upstream response decode failed");
            RequestError::Decode
        })
    }

    async fn request(&self, path: &str, params: &[(&str, String)]) -> ApiResult<Value> {
        self.request_with_status(path, params)
            .await
            .map_err(RequestError::api)
    }
    fn song_dto(&self, raw: &Value) -> Option<Song> {
        let id = string(
            raw.get("mid")
                .or_else(|| raw.get("songmid"))
                .or_else(|| raw.get("id"))?,
        );
        if !valid_mid(&id) {
            return None;
        }
        let album = raw
            .get("al")
            .or_else(|| raw.get("album"))
            .unwrap_or(&Value::Null);
        let album_mid = ["mid", "pmid"]
            .iter()
            .filter_map(|k| album.get(k))
            .map(string)
            .find(|s| valid_mid(s))
            .or_else(|| {
                let pic = album.get("picUrl")?.as_str()?;
                cdn_url(pic)?;
                static RE: LazyLock<Regex> = LazyLock::new(|| {
                    Regex::new(r"T002(?:R\d+x\d+)?M000([0-9A-Za-z]{1,32})(?:_\d+)?\.").unwrap()
                });
                RE.captures(pic)
                .map(|c| c[1].to_owned())
            })
            .or_else(|| album.get("id").map(string).filter(|s| valid_mid(s)))
            .unwrap_or_default();
        let cover = if album_mid.is_empty() {
            String::new()
        } else {
            album
                .get("picUrl")
                .and_then(Value::as_str)
                .filter(|url| cdn_url(url).is_some())
                .map(|url| {
                    static RE: LazyLock<Regex> =
                        LazyLock::new(|| Regex::new(r"T002(?:R\d+x\d+)?M000").unwrap());
                    RE.replace(url, "T002R{w}x{h}M000")
                        .into_owned()
                })
                .unwrap_or_else(|| {
                    format!(
                        "https://y.gtimg.cn/music/photo_new/T002R{{w}}x{{h}}M000{album_mid}.jpg"
                    )
                })
        };
        let artists = raw
            .get("ar")
            .or_else(|| raw.get("singer"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|a| {
                        let name = a.get("name").and_then(Value::as_str)?.to_owned();
                        let mid = a
                            .get("mid")
                            .or_else(|| a.get("id"))
                            .map(string)
                            .filter(|mid| valid_mid(mid))
                            .unwrap_or_default();
                        Some(Artist { name, mid })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let duration_ms = raw
            .get("dt")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| raw.get("interval").and_then(Value::as_u64).unwrap_or(0) * 1000);
        let song = Song {
            id: id.clone(),
            name: raw
                .get("name")
                .or_else(|| raw.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            artists,
            album: album
                .get("name")
                .or_else(|| album.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            album_mid: album_mid.clone(),
            duration_ms,
            cover,
            vip: raw.get("fee").and_then(Value::as_u64) == Some(1)
                || raw.pointer("/pay/pay_play").and_then(Value::as_u64) == Some(1),
            ttml: raw.get("ttml").is_some_and(|v| v == 1 || v == true),
            mv: raw
                .get("mv")
                .and_then(|mv| mv.as_str().or_else(|| mv.get("vid").and_then(Value::as_str)))
                .filter(|vid| valid_mid(vid))
                .unwrap_or_default()
                .into(),
        };
        self.songs.put(id, song.clone());
        Some(song)
    }
    async fn song(&self, mid: &str) -> ApiResult<Song> {
        if let Some(song) = self.songs.get(mid) {
            return Ok(song);
        }
        self.info_data(mid).await?;
        self.songs.get(mid).ok_or_else(missing)
    }
    async fn info_data(&self, mid: &str) -> ApiResult<Value> {
        if let Some(data) = self.infos.get(mid) {
            if self.songs.get(mid).is_none() {
                self.song_from_info(mid, &data)?;
            }
            return Ok(data);
        }
        self.fetch_info(mid).await
    }
    async fn fetch_info(&self, mid: &str) -> ApiResult<Value> {
        let data = self
            .request(
                "/extra/music/info",
                &[("platform", "qq".into()), ("mids", mid.into())],
            )
            .await?;
        // Keep only the normalized track_info object and the whitelisted
        // SongMeta fields. The outer response may contain account, server and
        // other upstream fields that no parser needs after the DTO has been built.
        let track = track_info(mid, &data).clone();
        self.song_from_info(mid, &track)?;
        self.metas.put(mid.into(), song_meta(mid, &data));
        self.infos.put(mid.into(), track.clone());
        Ok(track)
    }
    async fn meta(&self, mid: &str) -> ApiResult<SongMeta> {
        if let Some(meta) = self.metas.get(mid) {
            return Ok(meta);
        }
        self.fetch_info(mid).await?;
        self.metas.get(mid).ok_or_else(missing)
    }
    fn song_from_info(&self, mid: &str, data: &Value) -> ApiResult<Song> {
        let song = self.song_dto(track_info(mid, data)).ok_or_else(missing)?;
        if song.id != mid {
            return Err(missing());
        }
        Ok(song)
    }
    async fn audio_url(&self, mid: &str, quality: Quality) -> ApiResult<Audio> {
        let key = quality.cache_key(mid);
        if let Some(audio) = self.audio.get(&key) {
            return Ok(audio);
        }
        let data = self
            .request("/extra/music/url", &url_params(mid, quality))
            .await?;
        let audio = Audio::from_response(&data)?;
        self.audio.put(key, audio.clone());
        Ok(audio)
    }
    async fn probe_audio_url(&self, mid: &str, quality: Quality) -> ApiResult<Audio> {
        let key = quality.cache_key(mid);
        if let Some(audio) = self.audio.get(&key) {
            return Ok(audio);
        }
        if self.audio_failures.get(&key).is_some() {
            return Err(unavailable());
        }
        let _permit = self
            .probe_permits
            .acquire()
            .await
            .map_err(|_| unavailable())?;
        // A concurrent probe may have populated either cache while this call
        // waited for the semaphore.
        if let Some(audio) = self.audio.get(&key) {
            return Ok(audio);
        }
        if self.audio_failures.get(&key).is_some() {
            return Err(unavailable());
        }
        let data = self
            .request_with_status("/extra/music/url", &url_params(mid, quality))
            .await
            .map_err(RequestError::api)?;
        let audio = match Audio::from_response(&data) {
            Ok(audio) if audio.size_bytes.is_some_and(|size| size > 0) => audio,
            Ok(_) | Err(_) => {
                // A successful upstream response with no usable URL/size is a
                // deterministic absence of this tier. Transient request and
                // upstream failures never enter this cache.
                self.audio_failures.put(key, ());
                return Err(unavailable());
            }
        };
        self.audio.put(key, audio.clone());
        Ok(audio)
    }
    async fn qualities(&self, mid: &str, basic: bool) -> ApiResult<Qualities> {
        // One info request supplies all size fields, shared with the song route.
        let data = self.info_data(mid).await?;
        let file = &track_info(mid, &data)["file"];
        let qualities = futures::future::join_all(
            QUALITY_LIST
                .into_iter()
                .filter(|quality| !basic || quality.size_field().is_some())
                .map(|quality| async move {
                    if basic {
                        return QualityRow::from_info(quality, file);
                    }
                    if !quality.needs_probe(file) {
                        // Verified info mappings avoid unnecessary URL requests. Cached
                        // probes still describe the actual payload when it differs.
                        match self.audio.get(&quality.cache_key(mid)) {
                            Some(audio) if audio.size_bytes.is_some() => {
                                QualityRow::from_audio(quality, file, Some(&audio))
                            }
                            _ => QualityRow::from_info(quality, file),
                        }
                    } else {
                        // Unmapped tiers are probed separately, through the same short-lived
                        // (mid, quality) cache used by playback and download.
                        let audio = self.probe_audio_url(mid, quality).await.ok();
                        QualityRow::from_audio(quality, file, audio.as_ref())
                    }
                }),
        )
        .await;
        Ok(Qualities { qualities })
    }
}
fn url_params(mid: &str, quality: Quality) -> [(&'static str, String); 4] {
    [
        ("platform", "qq".into()),
        ("mid", mid.into()),
        ("music_quality", quality.name().into()),
        ("audio_api", "2".into()),
    ]
}
fn info_root<'a>(mid: &str, data: &'a Value) -> &'a Value {
    // Both the normalized search dialect and QQ's native track_info dialect.
    let rows = data
        .as_array()
        .or_else(|| data.get("data").and_then(Value::as_array));
    rows.and_then(|a| a.first())
        .or_else(|| data.as_object().and_then(|map| map.get(mid)))
        .unwrap_or_else(|| data.get("data").unwrap_or(data))
}
fn track_info<'a>(mid: &str, data: &'a Value) -> &'a Value {
    let raw = info_root(mid, data);
    raw.get("track_info").unwrap_or(raw)
}
/// `info.<key>.content[].value` of /extra/music/info (company, genre, ...).
fn info_value(info: &Value, key: &str) -> String {
    info.get(key)
        .and_then(|field| field.get("content"))
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter_map(|item| item.get("value").and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default()
}
fn date_text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|date| !date.is_empty() && !date.starts_with("0000"))
        .unwrap_or_default()
        .into()
}
fn song_meta(mid: &str, data: &Value) -> SongMeta {
    let root = info_root(mid, data);
    let info = root.get("info").unwrap_or(&Value::Null);
    let track = root.get("track_info").unwrap_or(root);
    let mut publish_date = date_text(Some(&Value::String(info_value(info, "pub_time"))));
    if publish_date.is_empty() {
        publish_date = date_text(track.get("time_public").or_else(|| track.pointer("/album/time_public")));
    }
    let track_number = track.get("index_album").and_then(Value::as_u64).unwrap_or(0);
    SongMeta {
        company: info_value(info, "company"),
        genre: info_value(info, "genre"),
        language: info_value(info, "lan"),
        intro: info_value(info, "intro"),
        publish_date,
        track_number,
        disc: if track_number > 0 {
            track.get("index_cd").and_then(Value::as_u64).unwrap_or(0) + 1
        } else {
            0
        },
    }
}
macro_rules! define_qualities {
    ($( $variant:ident => $name:literal ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
        enum Quality {
            $(#[serde(rename = $name)] $variant,)+
        }

        // The supplied 19+ tier table contains twenty distinct, verified API codes.
        const QUALITY_LIST: [Quality; 20] = [$(Quality::$variant),+];

        impl Quality {
            fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

// Keep the API spelling, serde spelling and request spelling in one declaration.
// This preserves the old `rename_all = "UPPERCASE"` JSON exactly.
define_qualities! {
    Mp3128 => "MP3128",
    Aac48 => "AAC48",
    Web => "WEB",
    Aac192 => "AAC192",
    Ogg96 => "OGG96",
    Ogg192 => "OGG192",
    Hq => "HQ",
    Nac => "NAC",
    Sq => "SQ",
    Rs => "RS",
    Qai => "QAI",
    Q360v1 => "Q360V1",
    Q360v2 => "Q360V2",
    Ra360 => "RA360",
    Dts => "DTS",
    Dtsx => "DTSX",
    Da => "DA",
    Daeac3 => "DAEAC3",
    Da448 => "DA448",
    Da1500 => "DA1500",
}
impl Quality {
    fn cache_key(self, mid: &str) -> String {
        format!("{mid}:{}", self.name())
    }
    fn size_field(self) -> Option<&'static str> {
        // Verified against /extra/music/url, not inferred from display names.
        // size_new slot indices and the DTSX field remain deliberately unmapped.
        match self {
            Self::Mp3128 => Some("size_128mp3"),
            Self::Aac48 => Some("size_48aac"),
            Self::Web => Some("size_96aac"),
            Self::Aac192 => Some("size_192aac"),
            Self::Ogg96 => Some("size_96ogg"),
            Self::Ogg192 => Some("size_192ogg"),
            Self::Hq => Some("size_320mp3"),
            Self::Sq => Some("size_flac"),
            Self::Rs => Some("size_hires"),
            Self::Ra360 => Some("size_360ra"),
            Self::Dts => Some("size_dts"),
            Self::Da => Some("size_dolby"),
            _ => None,
        }
    }
    fn info_size(self, file: &Value) -> Option<u64> {
        let value = file.get(self.size_field()?)?;
        if self == Self::Ra360 {
            // The array can describe multiple encodings. Only an unambiguous
            // positive size can identify a row without a separate URL probe.
            let mut sizes = value.as_array()?.iter().filter_map(byte_size);
            let size = sizes.next()?;
            sizes.all(|other| other == size).then_some(size)
        } else {
            byte_size(value)
        }
    }
    fn needs_probe(self, file: &Value) -> bool {
        self.size_field().is_none()
            || (self == Self::Ra360
                && self.info_size(file).is_none()
                && file["size_360ra"]
                    .as_array()
                    .is_some_and(|sizes| sizes.iter().any(|size| byte_size(size).is_some())))
    }
    fn default_codec(self) -> Codec {
        match self {
            Self::Mp3128 | Self::Hq => Codec::Mp3,
            Self::Aac48 | Self::Web | Self::Aac192 => Codec::Aac,
            Self::Ogg96 | Self::Ogg192 => Codec::Ogg,
            Self::Sq | Self::Rs | Self::Qai | Self::Q360v1 | Self::Q360v2 => Codec::Flac,
            Self::Nac => Codec::Nac,
            Self::Dts => Codec::Dts,
            Self::Dtsx => Codec::Dtsx,
            // WET (001ATFiY3pb3y6) stsd verification, 2026-10-31:
            // DA/DA448/DA1500 = ac-4/dac4; DAEAC3 = ec-3/dec3.
            // QQ's fixed Dolby pipelines determine the codec by tier;
            // AC-4 / A-JOC and E-AC-3 JOC both use the WASM JOC pipeline in the frontend.
            Self::Da | Self::Da448 | Self::Da1500 => Codec::Ac4,
            Self::Daeac3 => Codec::Ec3,
            Self::Ra360 => Codec::Unknown,
        }
    }
    fn is_dolby(self) -> bool {
        matches!(self, Self::Da | Self::Daeac3 | Self::Da448 | Self::Da1500)
    }
    fn playback(self, codec: Codec) -> Playback {
        if matches!(self, Self::Nac | Self::Dts | Self::Dtsx | Self::Ra360) {
            Playback::Download
        } else {
            codec.playback()
        }
    }
    fn playback_class(self) -> &'static str {
        match self.playback(self.default_codec()) {
            Playback::Native => "native",
            Playback::Joc => "joc",
            Playback::Download => "download",
        }
    }
    fn format(self) -> &'static str {
        if let Some(field) = self.size_field() {
            if let Some((_, format)) = FILE_FORMATS.iter().find(|(name, _)| *name == field) {
                return format;
            }
        }
        match self {
            Self::Ra360 => "360 Reality Audio",
            Self::Da => "AC-4 Dolby Atmos",
            Self::Da448 => "AC-4 A-JOC 448 kbps",
            Self::Da1500 => "AC-4 A-JOC 1500 kbps",
            _ => self.default_codec().format(),
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QualityCapability {
    quality: Quality,
    default_codec: &'static str,
    content_type: &'static str,
    playback_class: &'static str,
    size_field: Option<&'static str>,
    display_name: &'static str,
}
impl QualityCapability {
    fn from_quality(quality: Quality) -> Self {
        let codec = quality.default_codec();
        Self {
            quality,
            default_codec: codec.name(),
            content_type: codec.content_type(),
            playback_class: quality.playback_class(),
            size_field: quality.size_field(),
            display_name: quality.format(),
        }
    }
}
fn byte_size(value: &Value) -> Option<u64> {
    value.as_u64().filter(|size| *size > 0)
}
// These are file-field semantics, not fixed quality-to-field mappings. The
// positive /url file_size must match before using a field's codec description.
// size_dolby is shared by AC-4 and E-AC-3 and cannot identify a codec.
const FILE_FORMATS: &[(&str, &str)] = &[
    ("size_128mp3", "MP3 128 kbps"),
    ("size_320mp3", "MP3 320 kbps"),
    ("size_192aac", "AAC 192 kbps"),
    ("size_96aac", "AAC 96 kbps"),
    ("size_48aac", "AAC 48 kbps"),
    ("size_24aac", "AAC 24 kbps"),
    ("size_192ogg", "Ogg 192 kbps"),
    ("size_96ogg", "Ogg 96 kbps"),
    ("size_flac", "FLAC"),
    ("size_ape", "APE"),
    ("size_hires", "FLAC Hi-Res"),
    ("size_dts", "DTS"),
];
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Playback {
    Native,
    Joc,
    Download,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Mp3,
    Aac,
    Flac,
    Ogg,
    Opus,
    Wav,
    Ape,
    Ec3,
    Ac3,
    Ac4,
    Dts,
    Dtsx,
    Nac,
    Unknown,
}
impl Codec {
    fn from_name(value: &str) -> Option<Self> {
        Some(match value.to_ascii_lowercase().as_str() {
            "mp3" => Self::Mp3,
            "aac" | "mp4a.40.2" => Self::Aac,
            "flac" => Self::Flac,
            "ogg" | "vorbis" => Self::Ogg,
            "opus" => Self::Opus,
            "wav" | "pcm" => Self::Wav,
            "ape" => Self::Ape,
            "ec-3" | "ec3" | "eac3" | "e-ac-3" | "eac3-joc" | "joc" => Self::Ec3,
            "ac-3" | "ac3" => Self::Ac3,
            "ac-4" | "ac4" => Self::Ac4,
            "dts" | "dtsc" => Self::Dts,
            "dtsx" | "dts:x" | "dtsx.0" => Self::Dtsx,
            "nac" | "aicodec" => Self::Nac,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Aac => "aac",
            Self::Flac => "flac",
            Self::Ogg => "vorbis",
            Self::Opus => "opus",
            Self::Wav => "pcm",
            Self::Ape => "ape",
            Self::Ec3 => "ec-3",
            Self::Ac3 => "ac-3",
            Self::Ac4 => "ac-4",
            Self::Dts => "dts",
            Self::Dtsx => "dtsx",
            Self::Nac => "nac",
            Self::Unknown => "unknown",
        }
    }
    fn format(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Aac => "AAC",
            Self::Flac => "FLAC",
            Self::Ogg => "Ogg",
            Self::Opus => "Opus",
            Self::Wav => "PCM WAV",
            Self::Ape => "APE",
            Self::Ec3 => "E-AC-3 JOC",
            Self::Ac3 => "AC-3",
            Self::Ac4 => "AC-4",
            Self::Dts => "DTS",
            Self::Dtsx => "DTS:X",
            Self::Nac => "AICodec",
            Self::Unknown => "Unknown",
        }
    }
    fn playback(self) -> Playback {
        match self {
            Self::Mp3 | Self::Aac | Self::Flac | Self::Ogg | Self::Opus | Self::Wav => {
                Playback::Native
            }
            Self::Ec3 | Self::Ac4 => Playback::Joc,
            _ => Playback::Download,
        }
    }
    fn content_type(self) -> &'static str {
        extension_info_for_codec(self)
            .map(|info| info.content_type)
            .unwrap_or("application/octet-stream")
    }
}

#[derive(Clone, Copy)]
struct ExtensionInfo {
    extension: &'static str,
    codec: Codec,
    content_type: &'static str,
}
const fn ext(
    extension: &'static str,
    codec: Codec,
    content_type: &'static str,
) -> ExtensionInfo {
    ExtensionInfo {
        extension,
        codec,
        content_type,
    }
}

#[rustfmt::skip]
const EXTENSION_INFO: &[ExtensionInfo] = &[
    ext("mp3", Codec::Mp3, "audio/mpeg"),
    ext("flac", Codec::Flac, "audio/flac"),
    ext("m4a", Codec::Aac, "audio/mp4; codecs=\"mp4a.40.2\""),
    ext("mp4", Codec::Unknown, "application/octet-stream"),
    ext("aac", Codec::Aac, "audio/aac"),
    ext("ogg", Codec::Ogg, "audio/ogg; codecs=\"vorbis\""),
    ext("opus", Codec::Opus, "audio/ogg; codecs=\"opus\""),
    ext("wav", Codec::Wav, "audio/wav"),
    ext("ape", Codec::Ape, "audio/x-ape"),
    ext("eac3", Codec::Ec3, "audio/mp4; codecs=\"ec-3\""),
    ext("ec3", Codec::Ec3, "audio/mp4; codecs=\"ec-3\""),
    ext("joc", Codec::Ec3, "audio/mp4; codecs=\"ec-3\""),
    ext("ac3", Codec::Ac3, "audio/mp4; codecs=\"ac-3\""),
    ext("ac4", Codec::Ac4, "audio/mp4; codecs=\"ac-4\""),
    ext("dts", Codec::Dts, "audio/vnd.dts"),
    ext("dtsx", Codec::Dtsx, "audio/vnd.dts.hd; codecs=\"dtsx\""),
    ext("nac", Codec::Nac, "audio/x-nac"),
];

fn extension_info(extension: &str) -> Option<ExtensionInfo> {
    EXTENSION_INFO
        .iter()
        .copied()
        .find(|info| info.extension == extension)
}

fn extension_info_for_codec(codec: Codec) -> Option<ExtensionInfo> {
    EXTENSION_INFO
        .iter()
        .copied()
        .find(|info| info.codec == codec)
}
#[derive(Clone)]
struct Audio {
    url: reqwest::Url,
    size_bytes: Option<u64>,
    codec_hint: Option<Codec>,
}
impl Audio {
    fn from_response(data: &Value) -> ApiResult<Self> {
        let track = data.pointer("/0/track_info").ok_or_else(unavailable)?;
        Ok(Self {
            url: track["file_url"].as_str().and_then(cdn_url).ok_or_else(unavailable)?,
            size_bytes: byte_size(&track["file_size"]),
            // Only allowlisted codec metadata enters DTOs; never pass upstream text through.
            codec_hint: ["codec", "codecs", "audio_codec"]
                .iter()
                .find_map(|key| track[*key].as_str().and_then(Codec::from_name)),
        })
    }
    fn matched_field(&self, file: &Value) -> Option<(&'static str, &'static str)> {
        let size = self.size_bytes?;
        let mut matching = FILE_FORMATS
            .iter()
            .filter(|(field, _)| byte_size(&file[*field]) == Some(size));
        let &(field, format) = matching.next()?;
        matching.next().is_none().then_some((field, format))
    }
    fn codec(&self, quality: Quality) -> Codec {
        if quality.is_dolby() {
            return quality.default_codec();
        }
        if let Some(codec) = self.codec_hint {
            return codec;
        }
        let extension = url_extension(&self.url);
        extension_info(&extension)
            .map(|info| info.codec)
            .or_else(|| Codec::from_name(&extension))
            .unwrap_or(Codec::Unknown)
    }
    fn content_type(&self, quality: Quality) -> &'static str {
        let codec = self.codec(quality);
        let extension = url_extension(&self.url);
        extension_info(&extension)
            .filter(|info| info.codec == codec)
            .map(|info| info.content_type)
            .unwrap_or_else(|| codec.content_type())
    }
    fn format(&self, quality: Quality, file: &Value) -> &'static str {
        if quality.is_dolby() {
            // A-JOC bitrates are nominal tier labels, not inferred from size.
            return quality.format();
        }
        let codec = self.codec(quality);
        if let Some((field, format)) = self.matched_field(file) {
            // Size equality cannot turn an AC-4/FLAC URL into a different codec.
            let compatible = match codec {
                Codec::Mp3 => field.ends_with("mp3"),
                Codec::Aac => field.ends_with("aac"),
                Codec::Ogg => field.ends_with("ogg"),
                Codec::Flac => matches!(field, "size_flac" | "size_hires"),
                Codec::Ape => field == "size_ape",
                Codec::Dts => field == "size_dts",
                _ => false,
            };
            if compatible {
                return format;
            }
        }
        // size_new has no verified per-slot codec semantics: even when its size
        // matches (NAC/Q360/QAI), describe the actual extension/codec only.
        codec.format()
    }
}
/// Lowercased last path extension; empty when the URL has no path segment.
fn url_extension(url: &reqwest::Url) -> String {
    url.path().rsplit('.').next().unwrap_or("").to_ascii_lowercase()
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QualityRow {
    quality: Quality,
    available: bool,
    size_bytes: Option<u64>,
    format: &'static str,
    playback: Playback,
    codec: &'static str,
    content_type: &'static str,
}
impl QualityRow {
    fn from_size(quality: Quality, size_bytes: Option<u64>, format: &'static str) -> Self {
        let size_bytes = size_bytes.filter(|size| *size > 0);
        let codec = quality.default_codec();
        Self {
            quality,
            available: size_bytes.is_some(),
            size_bytes,
            format,
            playback: quality.playback(codec),
            codec: codec.name(),
            content_type: codec.content_type(),
        }
    }
    fn from_info(quality: Quality, file: &Value) -> Self {
        Self::from_size(quality, quality.info_size(file), quality.format())
    }
    fn from_audio(quality: Quality, file: &Value, audio: Option<&Audio>) -> Self {
        let audio = audio.filter(|audio| audio.size_bytes.is_some());
        let mut row = Self::from_size(
            quality,
            audio.and_then(|a| a.size_bytes),
            audio.map_or(quality.format(), |a| a.format(quality, file)),
        );
        if let Some(audio) = audio {
            let codec = audio.codec(quality);
            row.playback = quality.playback(codec);
            row.codec = codec.name();
            row.content_type = audio.content_type(quality);
        }
        row
    }
}
#[derive(Serialize)]
struct Qualities {
    qualities: Vec<QualityRow>,
}
#[derive(Default, Deserialize)]
struct QualityQuery {
    quality: Option<Quality>,
    basic: Option<u8>,
    probe: Option<u8>,
}
impl QualityQuery {
    fn quality(&self) -> Quality {
        self.quality.unwrap_or(Quality::Hq)
    }
    fn basic(&self) -> bool {
        self.basic == Some(1) || self.probe == Some(0)
    }
}
fn string(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.as_u64().map(|n| n.to_string()).unwrap_or_default())
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Song {
    id: String,
    name: String,
    artists: Vec<Artist>,
    album: String,
    album_mid: String,
    duration_ms: u64,
    cover: String,
    vip: bool,
    ttml: bool,
    mv: String,
}
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct SongMeta {
    company: String,
    genre: String,
    language: String,
    intro: String,
    publish_date: String,
    track_number: u64,
    disc: u64,
}
#[derive(Serialize)]
struct SongInfo {
    #[serde(flatten)]
    song: Song,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<SongMeta>,
}
#[derive(Clone, Serialize)]
struct Artist {
    name: String,
    mid: String,
}
impl From<String> for Artist {
    fn from(name: String) -> Self {
        Self { name, mid: String::new() }
    }
}
impl From<&str> for Artist {
    fn from(name: &str) -> Self {
        Self { name: name.into(), mid: String::new() }
    }
}
#[derive(Clone, Default, Serialize)]
struct SearchResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    songs: Option<Vec<Song>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    albums: Option<Vec<AlbumSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artists: Option<Vec<ArtistSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playlists: Option<Vec<PlaylistSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mvs: Option<Vec<MvSummary>>,
    total: u64,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistSummary {
    mid: String,
    name: String,
    avatar: String,
    album_size: u64,
    mv_size: u64,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistSummary {
    id: String,
    name: String,
    cover: String,
    track_count: u64,
    play_count: u64,
    creator: String,
    description: String,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MvSummary {
    vid: String,
    name: String,
    cover: String,
    duration_ms: u64,
    play_count: u64,
    publish_time: u64,
    artists: Vec<Artist>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MvDetail {
    #[serde(flatten)]
    mv: MvSummary,
    description: String,
    publish_date: String,
}
#[derive(Clone, Serialize)]
struct SuggestSong {
    mid: String,
    name: String,
    artist: String,
}
#[derive(Clone, Serialize)]
struct SuggestAlbum {
    mid: String,
    name: String,
    artist: String,
    cover: String,
}
#[derive(Clone, Serialize)]
struct Suggestions {
    songs: Vec<SuggestSong>,
    artists: Vec<ArtistSummary>,
    albums: Vec<SuggestAlbum>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SongPage {
    songs: Vec<Song>,
    total: u64,
    more: bool,
}
#[derive(Serialize)]
struct AlbumList {
    albums: Vec<AlbumSummary>,
    more: bool,
}
#[derive(Serialize)]
struct MvList {
    mvs: Vec<MvSummary>,
    more: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistInfo {
    id: String,
    name: String,
    cover: String,
    track_count: u64,
    description: String,
    creator: String,
    update_time: u64,
}
#[derive(Serialize)]
struct PlaylistPage {
    playlist: Option<PlaylistInfo>,
    songs: Vec<Song>,
    more: bool,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumPage {
    album: Album,
    songs: Vec<Song>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Album {
    mid: String,
    name: String,
    cover: String,
    publish_time: u64,
    size: u64,
    sub_type: String,
    language: String,
    description: String,
    artists: Vec<Artist>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumSummary {
    mid: String,
    name: String,
    cover: String,
    publish_time: u64,
    size: u64,
    artists: Vec<Artist>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistPage {
    artist: ArtistDetail,
    songs: Vec<Song>,
    total_songs: u64,
    more_songs: bool,
    albums: Vec<AlbumSummary>,
    more_albums: bool,
    mvs: Vec<MvSummary>,
    more_mvs: bool,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistDetail {
    mid: String,
    name: String,
    avatar: String,
    cover: String,
    brief_desc: String,
    description: String,
    trans_names: Vec<String>,
    birthday: u64,
    music_size: u64,
    album_size: u64,
    mv_size: u64,
}
#[derive(Clone, PartialEq, Serialize)]
struct Lyric {
    source: &'static str,
    text: String,
}
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Lyrics {
    candidates: Vec<Lyric>,
    raw_qrc: bool,
    raw_trans: bool,
    raw_roma: bool,
    #[serde(skip_serializing)]
    raw: RawLyrics,
}
#[derive(Clone, Default, PartialEq)]
struct RawLyrics {
    qrc: Option<String>,
    trans: Option<String>,
    roma: Option<String>,
}
#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    limit: Option<usize>,
    offset: Option<usize>,
    #[serde(rename = "type")]
    kind: Option<String>,
}
#[derive(Deserialize)]
pub struct SuggestQuery {
    q: String,
}
#[derive(Default, Deserialize)]
pub struct PageQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}
impl PageQuery {
    fn page(&self, default: usize) -> (usize, usize) {
        (self.limit.unwrap_or(default).clamp(1, 100), self.offset.unwrap_or(0).min(10000))
    }
}
fn adapter(state: &AppState) -> ApiResult<&Qq> {
    state.qq.as_ref().ok_or_else(missing)
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/qq/search", get(search))
        .route("/qq/song/:mid/download", get(download))
        .route("/qq/song/:mid/qualities", get(qualities))
        .route("/qq/cover/:albumMid", get(cover))
        .route("/qq/album/:albumMid", get(album))
        .route("/qq/suggest", get(suggest))
        .route("/qq/artist/:singerMid", get(artist))
        .route("/qq/artist/:singerMid/songs", get(artist_songs))
        .route("/qq/artist/:singerMid/albums", get(artist_albums))
        .route("/qq/artist/:singerMid/mvs", get(artist_mvs))
        .route("/qq/playlist/:id", get(playlist))
        .route("/qq/mv/:vid", get(mv))
        .route("/qq/mv/:vid/play", get(mv_play))
        .route("/qq/song/:mid", get(info))
        .route("/qq/song/:mid/play", get(play))
        .route("/qq/song/:mid/lyrics", get(lyrics))
        .route("/qq/song/:mid/lyrics/raw", get(raw_lyrics))
        .route("/qq/capabilities", get(capabilities))
}

fn upstream_ok(data: &Value) -> bool {
    match data.get("code") {
        None => true,
        Some(code) => code.as_i64() == Some(200) || code.as_str() == Some("200"),
    }
}

fn raw_artist(value: &Value) -> Option<Artist> {
    let name = value.get("name").and_then(Value::as_str)?.to_owned();
    let mid = value
        .get("mid")
        .or_else(|| value.get("id"))
        .map(string)
        .filter(|mid| valid_mid(mid) && mid != "0")
        .unwrap_or_default();
    Some(Artist { name, mid })
}
fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().trim().to_owned()
}
fn count(value: Option<&Value>) -> u64 {
    value.and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(0)
}
fn flag(value: Option<&Value>) -> bool {
    value.is_some_and(|v| v == true || v == 1)
}
/// Public QQ CDN image (HTTP upgraded to HTTPS), unsized.
fn image_url(raw: Option<&Value>) -> String {
    raw.and_then(Value::as_str)
        .and_then(cdn_url_upgrade)
        .map(|url| url.to_string())
        .unwrap_or_default()
}
/// Album / artist photo_new images as a {w}x{h} template; other images unchanged.
fn sized_image(raw: Option<&Value>) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(T00[12])R\d+x\d+M000").unwrap());
    RE.replace(&image_url(raw), "${1}R{w}x{h}M000").into_owned()
}
/// Upstream timestamps arrive as seconds or milliseconds.
fn millis(value: Option<&Value>) -> u64 {
    let n = value.and_then(Value::as_u64).unwrap_or(0);
    if n > 0 && n < 100_000_000_000 { n * 1000 } else { n }
}
/// MV durations arrive as seconds (detail) or milliseconds (lists).
fn duration_ms(value: Option<&Value>) -> u64 {
    let n = value.and_then(Value::as_u64).unwrap_or(0);
    if n > 0 && n < 10_000 { n * 1000 } else { n }
}
fn artists_of(value: &Value) -> Vec<Artist> {
    value
        .get("artists")
        .or_else(|| value.get("ar"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(raw_artist).collect())
        .or_else(|| value.get("artist").and_then(raw_artist).map(|artist| vec![artist]))
        .unwrap_or_default()
}
fn items<T>(value: &Value, key: &str, parse: impl Fn(&Value) -> Option<T>) -> Vec<T> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse).collect())
        .unwrap_or_default()
}
fn item_id(item: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| item.get(*key))
        .map(string)
        .find(|id| valid_mid(id) && id != "0")
}
fn album_summary(item: &Value) -> Option<AlbumSummary> {
    let mid = item_id(item, &["id", "mid"])?;
    Some(AlbumSummary {
        name: text(item.get("name")),
        cover: artwork_template_upgrade(item.get("picUrl").or_else(|| item.get("blurPicUrl")), &mid),
        publish_time: millis(item.get("publishTime")),
        size: count(item.get("size")),
        artists: artists_of(item),
        mid,
    })
}
fn artist_summary(item: &Value) -> Option<ArtistSummary> {
    let mid = item_id(item, &["id", "mid"])?;
    let mut avatar = sized_image(item.get("picUrl").or_else(|| item.get("img1v1Url")));
    if avatar.is_empty() {
        avatar = format!("https://y.gtimg.cn/music/photo_new/T001R{{w}}x{{h}}M000{mid}.jpg");
    }
    Some(ArtistSummary {
        name: text(item.get("name")),
        avatar,
        album_size: count(item.get("albumSize")),
        mv_size: count(item.get("mvSize")),
        mid,
    })
}
fn playlist_summary(item: &Value) -> Option<PlaylistSummary> {
    Some(PlaylistSummary {
        id: item_id(item, &["id"])?,
        name: text(item.get("name")),
        cover: image_url(item.get("coverImgUrl")),
        track_count: count(item.get("trackCount")),
        play_count: count(item.get("playCount")),
        creator: text(item.pointer("/creator/nickname")),
        description: text(item.get("description")),
    })
}
fn mv_summary(item: &Value) -> Option<MvSummary> {
    let vid = item_id(item, &["id", "vid"])?;
    let mut artists = artists_of(item);
    if artists.is_empty() {
        let name = text(item.get("artistName"));
        if !name.is_empty() {
            let mid = item_id(item, &["artistId"]).unwrap_or_default();
            artists.push(Artist { name, mid });
        }
    }
    Some(MvSummary {
        name: text(item.get("name")),
        cover: image_url(item.get("cover")),
        duration_ms: duration_ms(item.get("duration")),
        play_count: count(item.get("playCount")),
        publish_time: millis(item.get("publishTime")),
        artists,
        vid,
    })
}
fn song_page(qq: &Qq, raw: &Value) -> SongPage {
    SongPage {
        songs: items(raw, "songs", |song| qq.song_dto(song)),
        total: count(raw.get("total")),
        more: flag(raw.get("more")),
    }
}
fn album_list(raw: &Value) -> AlbumList {
    AlbumList { albums: items(raw, "hotAlbums", album_summary), more: flag(raw.get("more")) }
}
fn mv_list(raw: &Value) -> MvList {
    MvList { mvs: items(raw, "mvs", mv_summary), more: flag(raw.get("hasMore").or_else(|| raw.get("more"))) }
}
fn checked(result: ApiResult<Value>) -> ApiResult<Value> {
    let raw = result?;
    if upstream_ok(&raw) { Ok(raw) } else { Err(unavailable()) }
}

async fn album(
    State(state): State<Arc<AppState>>,
    Path(album_mid): Path<String>,
) -> ApiResult<Json<AlbumPage>> {
    let qq = adapter(&state)?;
    check_mid(&album_mid)?;
    let raw = qq.request("/album", &[("id", album_mid.clone())]).await?;
    if !upstream_ok(&raw) {
        return Err(unavailable());
    }
    let album_raw = raw.get("album").filter(|value| value.is_object()).ok_or_else(unavailable)?;
    let name = album_raw.get("name").and_then(Value::as_str).ok_or_else(unavailable)?.to_owned();
    let artists = album_raw
        .get("artists")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(raw_artist).collect())
        .unwrap_or_default();
    let songs: Vec<Song> = raw
        .get("songs")
        .and_then(Value::as_array)
        .ok_or_else(unavailable)?
        .iter()
        .filter_map(|song| qq.song_dto(song))
        .collect();
    let album = Album {
        mid: album_raw
            .get("id")
            .or_else(|| album_raw.get("mid"))
            .map(string)
            .filter(|mid| valid_mid(mid))
            .unwrap_or_else(|| album_mid.clone()),
        name,
        cover: artwork_template(album_raw.get("picUrl").or_else(|| album_raw.get("blurPicUrl")), &album_mid),
        publish_time: album_raw.get("publishTime").and_then(Value::as_u64).unwrap_or(0),
        size: album_raw.get("size").and_then(Value::as_u64).unwrap_or(songs.len() as u64),
        sub_type: album_raw.get("subType").and_then(Value::as_str).unwrap_or_default().to_owned(),
        language: text(album_raw.get("type")),
        description: album_raw.get("description").and_then(Value::as_str).unwrap_or_default().to_owned(),
        artists,
    };
    Ok(Json(AlbumPage { album, songs }))
}

async fn artist(
    State(state): State<Arc<AppState>>,
    Path(singer_mid): Path<String>,
) -> ApiResult<Json<ArtistPage>> {
    let qq = adapter(&state)?;
    check_mid(&singer_mid)?;
    let detail_params = [("id", singer_mid.clone())];
    let songs_params = [
        ("id", singer_mid.clone()),
        ("limit", "50".into()),
        ("offset", "0".into()),
    ];
    let albums_params = [("id", singer_mid.clone()), ("limit", "30".into()), ("offset", "0".into())];
    let mvs_params = [("id", singer_mid.clone()), ("limit", "12".into()), ("offset", "0".into())];
    let detail_request = qq.request("/artist/detail", &detail_params);
    let songs_request = qq.request("/artist/songs", &songs_params);
    let albums_request = qq.request("/artist/album", &albums_params);
    let mvs_request = qq.request("/artist/mv", &mvs_params);
    let (detail, songs, albums, mvs) = tokio::join!(detail_request, songs_request, albums_request, mvs_request);

    let detail = detail?;
    if !upstream_ok(&detail) {
        return Err(unavailable());
    }
    let artist_raw = detail
        .get("data")
        .and_then(|data| data.get("artist"))
        .filter(|value| value.is_object())
        .ok_or_else(unavailable)?;
    let artist = ArtistDetail {
        mid: artist_raw
            .get("id")
            .or_else(|| artist_raw.get("mid"))
            .map(string)
            .filter(|mid| valid_mid(mid))
            .unwrap_or_else(|| singer_mid.clone()),
        name: artist_raw.get("name").and_then(Value::as_str).ok_or_else(unavailable)?.to_owned(),
        avatar: artist_raw
            .get("avatar")
            .or_else(|| artist_raw.get("picUrl"))
            .and_then(Value::as_str)
            .and_then(cdn_url_upgrade)
            .map(|url| url.to_string())
            .unwrap_or_default(),
        cover: artist_raw
            .get("cover")
            .or_else(|| artist_raw.get("picUrl"))
            .and_then(Value::as_str)
            .and_then(cdn_url_upgrade)
            .map(|url| url.to_string())
            .unwrap_or_default(),
        brief_desc: artist_raw.get("briefDesc").and_then(Value::as_str).unwrap_or_default().to_owned(),
        description: text(detail.pointer("/data/user/detailDescription")),
        trans_names: artist_raw
            .get("transNames")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default(),
        birthday: count(detail.pointer("/data/user/birthday")),
        music_size: artist_raw.get("musicSize").and_then(Value::as_u64).unwrap_or(0),
        album_size: artist_raw.get("albumSize").and_then(Value::as_u64).unwrap_or(0),
        mv_size: count(artist_raw.get("mvSize")),
    };

    let songs = checked(songs).map(|raw| song_page(qq, &raw)).unwrap_or(SongPage { songs: Vec::new(), total: 0, more: false });
    let albums = checked(albums).map(|raw| album_list(&raw)).unwrap_or(AlbumList { albums: Vec::new(), more: false });
    let mvs = checked(mvs).map(|raw| mv_list(&raw)).unwrap_or(MvList { mvs: Vec::new(), more: false });
    Ok(Json(ArtistPage {
        artist,
        songs: songs.songs,
        total_songs: songs.total,
        more_songs: songs.more,
        albums: albums.albums,
        more_albums: albums.more,
        mvs: mvs.mvs,
        more_mvs: mvs.more,
    }))
}
async fn artist_songs(
    State(state): State<Arc<AppState>>,
    Path(singer_mid): Path<String>,
    Query(page): Query<PageQuery>,
) -> ApiResult<Json<SongPage>> {
    let qq = adapter(&state)?;
    check_mid(&singer_mid)?;
    let (limit, offset) = page.page(50);
    let params = [("id", singer_mid), ("limit", limit.to_string()), ("offset", offset.to_string())];
    let raw = checked(qq.request("/artist/songs", &params).await)?;
    Ok(Json(song_page(qq, &raw)))
}
async fn artist_albums(
    State(state): State<Arc<AppState>>,
    Path(singer_mid): Path<String>,
    Query(page): Query<PageQuery>,
) -> ApiResult<Json<AlbumList>> {
    let qq = adapter(&state)?;
    check_mid(&singer_mid)?;
    let (limit, offset) = page.page(30);
    let params = [("id", singer_mid), ("limit", limit.to_string()), ("offset", offset.to_string())];
    let raw = checked(qq.request("/artist/album", &params).await)?;
    Ok(Json(album_list(&raw)))
}
async fn artist_mvs(
    State(state): State<Arc<AppState>>,
    Path(singer_mid): Path<String>,
    Query(page): Query<PageQuery>,
) -> ApiResult<Json<MvList>> {
    let qq = adapter(&state)?;
    check_mid(&singer_mid)?;
    let (limit, offset) = page.page(12);
    let params = [("id", singer_mid), ("limit", limit.to_string()), ("offset", offset.to_string())];
    let raw = checked(qq.request("/artist/mv", &params).await)?;
    Ok(Json(mv_list(&raw)))
}
async fn playlist(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(page): Query<PageQuery>,
) -> ApiResult<Json<PlaylistPage>> {
    let qq = adapter(&state)?;
    check_mid(&id)?;
    let (limit, offset) = page.page(100);
    let detail_params = [("platform", "qq".to_owned()), ("id", id.clone())];
    let track_params = [
        ("platform", "qq".to_owned()),
        ("id", id),
        ("limit", limit.to_string()),
        ("offset", offset.to_string()),
    ];
    // Some playlists fail /playlist/detail (creator lookup) while their tracks
    // still load, so the header is optional and only fetched with the first page.
    let detail = async {
        if offset == 0 { Some(qq.request("/playlist/detail", &detail_params).await) } else { None }
    };
    let (detail, tracks) = tokio::join!(detail, qq.request("/playlist/track/all", &track_params));
    let tracks = checked(tracks)?;
    let rows = tracks.get("songs").and_then(Value::as_array).map_or(0, Vec::len);
    let songs = items(&tracks, "songs", |song| qq.song_dto(song));
    let playlist = detail
        .and_then(|raw| checked(raw).ok())
        .and_then(|raw| {
            let item = raw.get("playlist")?;
            Some(PlaylistInfo {
                id: item_id(item, &["id"])?,
                name: text(item.get("name")),
                cover: image_url(item.get("coverImgUrl")),
                track_count: count(item.get("trackCount")),
                description: text(item.get("description")),
                creator: text(item.pointer("/creator/nickname")),
                update_time: millis(item.get("updateTime")),
            })
        });
    let more = rows >= limit
        && playlist.as_ref().is_none_or(|p| p.track_count == 0 || ((offset + rows) as u64) < p.track_count);
    Ok(Json(PlaylistPage { playlist, songs, more }))
}
async fn mv(
    State(state): State<Arc<AppState>>,
    Path(vid): Path<String>,
) -> ApiResult<Json<MvDetail>> {
    let qq = adapter(&state)?;
    check_mid(&vid)?;
    let raw = checked(qq.request("/mv/detail", &[("platform", "qq".into()), ("mvid", vid)]).await)?;
    let data = raw.get("data").filter(|data| data.is_object()).ok_or_else(missing)?;
    let mut description = text(data.get("desc"));
    if description.is_empty() {
        description = text(data.get("briefDesc"));
    }
    Ok(Json(MvDetail {
        mv: mv_summary(data).ok_or_else(missing)?,
        description,
        publish_date: date_text(data.get("publishTime")),
    }))
}
async fn mv_play(
    State(state): State<Arc<AppState>>,
    Path(vid): Path<String>,
) -> ApiResult<Response> {
    let qq = adapter(&state)?;
    check_mid(&vid)?;
    let raw = checked(qq.request("/mv/url", &[("platform", "qq".into()), ("id", vid)]).await)?;
    let url = raw
        .pointer("/data/url")
        .and_then(Value::as_str)
        .and_then(cdn_url_upgrade)
        .ok_or_else(missing)?;
    Ok(play_redirect(&url))
}
async fn cover(
    State(state): State<Arc<AppState>>,
    Path(album_mid): Path<String>,
) -> ApiResult<Response> {
    let qq = adapter(&state)?;
    let url = cover_url(&album_mid)?;
    cover_response(qq.cover.get(url).send().await.map_err(network)?)
}
fn cover_response(response: reqwest::Response) -> ApiResult<Response> {
    if response.status() == StatusCode::NOT_FOUND {
        return Err(missing());
    }
    if !response.status().is_success() {
        return Err(unavailable());
    }
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(stream_body(response))
        .unwrap())
}
/// Upstream stream errors carry URLs; strip them before they reach body diagnostics.
fn stream_body(response: reqwest::Response) -> Body {
    use futures::TryStreamExt;
    Body::from_stream(
        response
            .bytes_stream()
            .map_err(|e| std::io::Error::other(e.without_url())),
    )
}
async fn capabilities(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    adapter(&state)?;
    let qualities = QUALITY_LIST
        .into_iter()
        .map(QualityCapability::from_quality)
        .collect::<Vec<_>>();
    Ok(Json(json!({"enabled": true, "qualities": qualities})))
}
async fn search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> ApiResult<Json<SearchResult>> {
    let qq = adapter(&state)?;
    let term = q.q.trim();
    if term.is_empty() || term.len() > 512 {
        return Err(bad());
    }
    let kind = q.kind.as_deref().unwrap_or("song");
    let code = match kind {
        "song" => "1",
        "album" => "10",
        "artist" => "100",
        "playlist" => "1000",
        "mv" => "1004",
        _ => return Err(bad()),
    };
    let limit = q.limit.unwrap_or(30).clamp(1, 100);
    let offset = q.offset.unwrap_or(0).min(10000);
    let key = format!("{kind}:{limit}:{offset}:{term}");
    if let Some(data) = qq.searches.get(&key) {
        return Ok(Json(data));
    }
    let raw = qq
        .request(
            "/cloudsearch",
            &[
                ("platform", "qq".into()),
                ("keywords", term.into()),
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
                ("type", code.into()),
            ],
        )
        .await?;
    let result = raw.get("result").ok_or_else(unavailable)?;
    let mut data = SearchResult::default();
    match kind {
        "song" => {
            data.songs = Some(items(result, "songs", |song| qq.song_dto(song)));
            data.total = count(result.get("songCount"));
        }
        "album" => {
            data.albums = Some(items(result, "albums", album_summary));
            data.total = count(result.get("albumCount"));
        }
        "artist" => {
            data.artists = Some(items(result, "artists", artist_summary));
            data.total = count(result.get("artistCount"));
        }
        "playlist" => {
            data.playlists = Some(items(result, "playlists", playlist_summary));
            data.total = count(result.get("playlistCount"));
        }
        _ => {
            data.mvs = Some(items(result, "mvs", mv_summary));
            data.total = count(result.get("mvCount"));
        }
    }
    qq.searches.put(key, data.clone());
    Ok(Json(data))
}
async fn suggest(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SuggestQuery>,
) -> ApiResult<Json<Suggestions>> {
    let qq = adapter(&state)?;
    let term = q.q.trim();
    if term.is_empty() || term.len() > 512 {
        return Err(bad());
    }
    if let Some(data) = qq.suggestions.get(term) {
        return Ok(Json(data));
    }
    let raw = qq
        .request("/search/suggest", &[("platform", "qq".into()), ("keywords", term.into())])
        .await?;
    let result = raw.get("result").ok_or_else(unavailable)?;
    let data = Suggestions {
        songs: items(result, "songs", |song| {
            let mid = item_id(song, &["mid"])?;
            let mut name = text(song.get("relname"));
            if name.is_empty() {
                name = text(song.get("name"));
            }
            let artist = artists_of(song).into_iter().map(|a| a.name).collect::<Vec<_>>().join(" / ");
            Some(SuggestSong { mid, name, artist })
        }),
        artists: items(result, "artists", artist_summary),
        albums: items(result, "albums", |album| {
            let mid = item_id(album, &["id", "mid"])?;
            Some(SuggestAlbum {
                name: text(album.get("name")),
                artist: text(album.pointer("/artist/name")),
                cover: artwork_template(None, &mid),
                mid,
            })
        }),
    };
    qq.suggestions.put(term.into(), data.clone());
    Ok(Json(data))
}
async fn info(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
) -> ApiResult<Json<SongInfo>> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    let song = qq.song(&mid).await?;
    // Optional extras; a failure keeps the basic song response.
    let meta = qq.meta(&mid).await.ok();
    Ok(Json(SongInfo { song, meta }))
}
async fn qualities(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
    Query(query): Query<QualityQuery>,
) -> ApiResult<Json<Qualities>> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    Ok(Json(qq.qualities(&mid, query.basic()).await?))
}
async fn play(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
    Query(query): Query<QualityQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    // Only this response can expose file_url; JSON DTOs have no audio URL field.
    let audio = qq.audio_url(&mid, query.quality()).await?;
    Ok(audio_redirect(qq, audio.url, &headers))
}
fn audio_redirect(qq: &Qq, mut url: reqwest::Url, headers: &HeaderMap) -> Response {
    let country = headers.get("cf-ipcountry").and_then(|value| value.to_str().ok());
    if let Some(target) = cdn_target(&qq.cdn, country) {
        url = rewrite_cdn_host(url, target);
    }
    play_redirect(&url)
}
fn play_redirect(url: &reqwest::Url) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, url.as_str())
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap()
}
#[derive(Default, Deserialize)]
struct RawLyricsQuery {
    kind: Option<String>,
}
fn raw_lyrics_kind(kind: Option<&str>) -> ApiResult<&'static str> {
    match kind {
        Some("qrc") => Ok("qrc"),
        Some("qrctrans") => Ok("qrctrans"),
        Some("qrcroma") => Ok("qrcroma"),
        _ => Err(bad()),
    }
}
fn safe_basename(song: &Song) -> String {
    let artists = song
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let raw = match (artists.is_empty(), song.name.is_empty()) {
        (false, false) => format!("{artists} - {}", song.name),
        (false, true) => artists,
        (true, false) => song.name.clone(),
        (true, true) => song.id.clone(),
    };
    let base: String = raw
        .chars()
        .filter(|c| !c.is_control() && !"/\\:*?\"<>|".contains(*c))
        .take(160)
        .collect();
    let mut base = base
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_owned();
    if base.is_empty() {
        base = song.id.clone();
    }
    #[rustfmt::skip]
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&base.to_ascii_uppercase().as_str()) {
        base.push('_');
    }
    base
}
fn attachment(base: &str, ext: &str) -> String {
    let name = format!("{base}.{ext}");
    let encoded: String = name.bytes().map(|b| format!("%{b:02X}")).collect();
    format!("attachment; filename=\"download.{ext}\"; filename*=UTF-8''{encoded}")
}
fn lyrics_filename(song: &Song, kind: &str) -> (String, &'static str) {
    let (suffix, extension) = match kind {
        "qrc" => ("", "qrc"),
        "qrctrans" => (".trans", "lrc"),
        "qrcroma" => (".roma", "qrc"),
        _ => unreachable!("validated raw lyric kind"),
    };
    (format!("{}{suffix}", safe_basename(song)), extension)
}
fn lyrics_disposition(song: &Song, kind: &str) -> String {
    let (base, ext) = lyrics_filename(song, kind);
    attachment(&base, ext)
}
async fn download(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
    Query(query): Query<QualityQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    let audio = qq.audio_url(&mid, query.quality()).await?;
    Ok(audio_redirect(qq, audio.url, &headers))
}
fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn clean_text(text: &str) -> String {
    static RE_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s<>"']+"#).unwrap());
    RE_URL.replace_all(text, "")
        .into_owned()
}
fn wrap(body: &str, word: bool) -> String {
    format!("<tt xmlns=\"http://www.w3.org/ns/ttml\" xmlns:ttm=\"http://www.w3.org/ns/ttml#metadata\" xmlns:itunes=\"http://music.apple.com/lyric-ttml-internal\" itunes:timing=\"{}\">{body}</tt>", if word { "Word" } else { "Line" })
}
/// Reject oversized or entity-bearing upstream TTML without changing its contents.
pub(crate) fn ttml_fetchable(text: &str) -> bool {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<!DOCTYPE|<!ENTITY").unwrap());
    text.len() <= 2_000_000 && !UNSAFE.is_match(text)
}
fn field_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    let v = value.get(key)?;
    v.as_str()
        .or_else(|| v.get("lyric").and_then(Value::as_str))
}
struct LyricWord {
    start: u64,
    end: u64,
    text: String,
}
struct LyricLine {
    start: u64,
    end: u64,
    text: String,
    words: Vec<LyricWord>,
    is_bg: bool,
}
fn lrc_lines(text: &str) -> Vec<LyricLine> {
    static STAMP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\d+):(\d+(?:\.\d+)?)\]").unwrap());
    let stamp = &*STAMP;
    static OFFSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[offset:([+-]?\d+)\]").unwrap());
    let offset = OFFSET
        .captures(text)
        .and_then(|c| c[1].parse::<f64>().ok())
        .unwrap_or(0.0);
    let mut lines = Vec::new();
    for line in text.lines() {
        let content = stamp.replace_all(line, "");
        let content = clean_text(content.trim());
        if content.is_empty() || content.starts_with('[') {
            continue;
        }
        for c in stamp.captures_iter(line) {
            let (Ok(minutes), Ok(seconds)) = (c[1].parse::<f64>(), c[2].parse::<f64>()) else {
                continue;
            };
            let start = ((minutes * 60.0 + seconds) * 1000.0 - offset)
                .round()
                .max(0.0) as u64;
            lines.push(LyricLine {
                start,
                end: start.saturating_add(8000),
                text: content.clone(),
                words: Vec::new(),
                is_bg: false,
            });
        }
    }
    lines.sort_by_key(|line| line.start);
    for i in 1..lines.len() {
        lines[i - 1].end = lines[i].start;
    }
    lines
}
fn qrc_content(text: &str) -> String {
    // QQ leaves quotes inside LyricContent unescaped. Only a matching quote
    // followed by optional whitespace and /> ends the value, across newlines.
    // Clipped responses may omit that delimiter; retain their available content.
    static ENVELOPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)\bLyricContent\s*=\s*(?:"(.*?)(?:"\s*/>|$)|'(.*?)(?:'\s*/>|$))"#).unwrap()
    });
    let envelope = &*ENVELOPE;
    let content = envelope.captures(text);
    content
        .as_ref()
        .and_then(|c| c.get(1).or_else(|| c.get(2)))
        .map_or(text, |m| m.as_str())
        .replace("&#10;", "\n")
        .replace("&#13;", "\r")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}
fn qrc_lines(text: &str) -> Vec<LyricLine> {
    // This follows AMLL's parseQrc implementation. QRC word captures are lazy:
    // each match consumes everything since the previous timing tuple, including
    // parentheses, commas, and spaces. That is important for nested translations
    // such as `you((123,4)字(127,4))`.
    let text = qrc_content(text);
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[(\d+),(\d+)\]").unwrap());
    let line = &*LINE;
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(.*?)\((\d+),(\d+)\)").unwrap());
    let word = &*WORD;
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        let line_text = raw_line.trim();
        if line_text.is_empty() {
            continue;
        }
        let Some(line_match) = line.captures(line_text) else {
            continue;
        };
        let (Ok(start), Ok(duration)) =
            (line_match[1].parse::<u64>(), line_match[2].parse::<u64>())
        else {
            continue;
        };
        let line_content = line_text[line_match[0].len()..].trim();
        if line_content.is_empty() {
            continue;
        }
        let mut words = Vec::new();
        for w in word.captures_iter(line_content) {
            let (Ok(begin), Ok(duration)) = (w[2].parse::<u64>(), w[3].parse::<u64>()) else {
                continue;
            };
            words.push(LyricWord {
                start: begin,
                end: begin.saturating_add(duration),
                text: clean_text(&w[1]),
            });
        }

        let is_bg = !words.is_empty()
            && (words[0].text.starts_with('(') || words[0].text.starts_with('（'))
            && (words
                .last()
                .is_some_and(|word| word.text.ends_with(')') || word.text.ends_with('）')));
        if is_bg {
            let first = &mut words[0].text;
            *first = first.strip_prefix(['(', '（']).unwrap_or(first).to_owned();
            let last = &mut words.last_mut().unwrap().text;
            *last = last.strip_suffix([')', '）']).unwrap_or(last).to_owned();
        }

        lines.push(LyricLine {
            start,
            end: start.saturating_add(duration),
            text: words.iter().map(|word| word.text.as_str()).collect(),
            words,
            is_bg,
        });
    }
    // QQ can repeat complete rows in one QRC payload. Compare parsed timing
    // and text so later copies disappear while repeated lyrics at other times
    // and distinct rows at the same time remain available to every consumer.
    let mut seen = HashSet::new();
    lines
        .into_iter()
        .filter(|line| {
            let words = line
                .words
                .iter()
                .map(|word| (word.start, word.end, word.text.clone()))
                .collect::<Vec<_>>();
            seen.insert((line.start, line.text.clone(), words))
        })
        .collect()
}
const AUXILIARY_MAX_DISTANCE: u64 = 1000;
// A skipped auxiliary row costs 700 ms.  This makes every allowed pair at
// most 700 ms preferable to skipping it, while still allowing the DP to skip
// a badly timed row when doing so enables better later matches.
const AUXILIARY_SKIP_PENALTY: u64 = 700;
// A nearby ordinary row owns a competing candidate before a BG row.  This is
// only a BG reservation rule; ordinary rows still accept the full 1000ms DP
// matching limit.
const AUXILIARY_BG_PRIORITY_WINDOW: u64 = 500;

struct AuxiliaryLine {
    start: u64,
    text: String,
}

fn auxiliary_lines(lines: Vec<LyricLine>) -> Vec<AuxiliaryLine> {
    lines
        .into_iter()
        .filter_map(|line| {
            let text = if line.words.is_empty() {
                line.text
            } else {
                line.words.iter().map(|word| word.text.as_str()).collect()
            };
            (!matches!(text.trim(), "" | "//")).then_some(AuxiliaryLine {
                start: line.start,
                text,
            })
        })
        .collect()
}

fn align_auxiliary(lines: &[LyricLine], auxiliary: Vec<LyricLine>) -> Vec<Option<String>> {
    let mut auxiliary = auxiliary_lines(auxiliary);
    if lines.is_empty() || auxiliary.is_empty() {
        return vec![None; lines.len()];
    }
    auxiliary.sort_by_key(|line| line.start);

    // `state` is the number of the last matched main row (zero means that no
    // main row has been matched yet).  Main rows stay in their existing order;
    // only auxiliary rows are sorted by timestamp.  A match can therefore
    // only transition from a state <= the target row, which makes crossings
    // impossible while leaving unmatched main rows free of charge.
    #[derive(Clone, Copy)]
    struct DpValue {
        cost: u64,
        last_distance: u64,
        last_main: usize,
    }
    #[derive(Clone, Copy)]
    struct Parent {
        previous: usize,
        matched: bool,
    }
    #[derive(Clone, Copy)]
    struct Candidate {
        value: DpValue,
        parent: Parent,
        action_distance: Option<u64>,
    }

    const INF: u64 = u64::MAX / 4;
    let main_count = lines.len();
    let no_main = usize::MAX;
    let initial = DpValue {
        cost: 0,
        last_distance: INF,
        last_main: no_main,
    };

    // A path with a lower cost wins. For equal costs, compare the current
    // match's distance and main-row order first; otherwise retain the earlier
    // match already present in the path. This makes equal-cost choices stable.
    let better_value = |left: DpValue, right: DpValue| {
        (left.cost, left.last_distance, left.last_main)
            < (right.cost, right.last_distance, right.last_main)
    };
    let better_candidate = |left: Candidate, right: Candidate| {
        if left.value.cost != right.value.cost {
            return left.value.cost < right.value.cost;
        }
        match (left.action_distance, right.action_distance) {
            (Some(left_distance), Some(right_distance)) => {
                (left_distance, left.value.last_main, left.parent.previous)
                    < (right_distance, right.value.last_main, right.parent.previous)
            }
            (Some(left_distance), None) => {
                (left_distance, left.value.last_main)
                    < (right.value.last_distance, right.value.last_main)
            }
            (None, Some(right_distance)) => {
                (left.value.last_distance, left.value.last_main)
                    <= (right_distance, right.value.last_main)
            }
            (None, None) => better_value(left.value, right.value),
        }
    };

    let distance = |auxiliary_line: &AuxiliaryLine, line: &LyricLine| {
        // A timestamp inside a timed main line belongs to that line even when
        // its line-start anchors differ.  Outside the interval, use the
        // anchor difference required by the DP cost model.
        if auxiliary_line.start >= line.start && auxiliary_line.start <= line.end {
            0
        } else {
            auxiliary_line.start.abs_diff(line.start)
        }
    };

    let unreachable = DpValue {
        cost: INF,
        last_distance: INF,
        last_main: no_main,
    };
    let mut previous = vec![unreachable; main_count + 1];
    previous[0] = initial;
    let mut parents = Vec::with_capacity(auxiliary.len());
    for auxiliary_line in &auxiliary {
        // For a BG target, an available ordinary row gets the translation
        // first.  Once every ordinary row after the current path has been
        // consumed, the BG row can receive its own later auxiliary row.
        let mut ordinary_available = vec![false; main_count + 1];
        for index in (0..main_count).rev() {
            ordinary_available[index] = ordinary_available[index + 1]
                || (!lines[index].is_bg
                    && distance(auxiliary_line, &lines[index])
                        <= AUXILIARY_BG_PRIORITY_WINDOW);
        }

        let mut next = vec![DpValue {
            cost: INF,
            last_distance: INF,
            last_main: no_main,
        }; main_count + 1];
        let mut layer_parents = vec![
            Parent {
                previous: 0,
                matched: false,
            };
            main_count + 1
        ];
        let mut prefix_best = vec![0; main_count];
        let mut best = 0;
        for index in 0..main_count {
            if better_value(previous[index], previous[best]) {
                best = index;
            }
            prefix_best[index] = best;
        }
        let mut bg_prefix_best = vec![None; main_count];
        let mut best_bg = None;
        for index in 0..main_count {
            if !ordinary_available[index]
                && previous[index].cost != INF
                && best_bg.is_none_or(|candidate| {
                    better_value(previous[index], previous[candidate])
                })
            {
                best_bg = Some(index);
            }
            bg_prefix_best[index] = best_bg;
        }

        // Skipping the auxiliary row leaves the last matched main row alone.
        for state in 0..=main_count {
            if previous[state].cost == INF {
                continue;
            }
            let candidate = Candidate {
                value: DpValue {
                    cost: previous[state].cost.saturating_add(AUXILIARY_SKIP_PENALTY),
                    ..previous[state]
                },
                parent: Parent {
                    previous: state,
                    matched: false,
                },
                action_distance: None,
            };
            let current = Candidate {
                value: next[state],
                parent: layer_parents[state],
                action_distance: None,
            };
            if next[state].cost == INF || better_candidate(candidate, current) {
                next[state] = candidate.value;
                layer_parents[state] = candidate.parent;
            }
        }

        // Matching row `index` consumes a prefix state whose last main row is
        // before it. The prefix minimum makes this DP O(auxiliary * main).
        // The hard limit is checked against the row anchors even when an
        // auxiliary stamp falls inside a timed main interval.
        for index in 0..main_count {
            if auxiliary_line.start.abs_diff(lines[index].start) > AUXILIARY_MAX_DISTANCE {
                continue;
            }
            let match_distance = distance(auxiliary_line, &lines[index]);
            let source = if lines[index].is_bg {
                let Some(source) = bg_prefix_best[index] else {
                    continue;
                };
                source
            } else {
                prefix_best[index]
            };
            if previous[source].cost == INF {
                continue;
            }
            let candidate = Candidate {
                value: DpValue {
                    cost: previous[source].cost.saturating_add(match_distance),
                    last_distance: match_distance,
                    last_main: index,
                },
                parent: Parent {
                    previous: source,
                    matched: true,
                },
                action_distance: Some(match_distance),
            };
            let state = index + 1;
            let current = Candidate {
                value: next[state],
                parent: layer_parents[state],
                action_distance: if layer_parents[state].matched {
                    Some(next[state].last_distance)
                } else {
                    None
                },
            };
            if next[state].cost == INF || better_candidate(candidate, current) {
                next[state] = candidate.value;
                layer_parents[state] = candidate.parent;
            }
        }

        previous = next;
        parents.push(layer_parents);
    }

    let mut state = 0;
    for candidate in 1..=main_count {
        if better_value(previous[candidate], previous[state]) {
            state = candidate;
        }
    }
    let mut aligned = vec![None; main_count];
    for (auxiliary_index, layer) in parents.iter().enumerate().rev() {
        let parent = layer[state];
        if parent.matched {
            aligned[state - 1] = Some(auxiliary[auxiliary_index].text.clone());
        }
        state = parent.previous;
    }
    aligned
}

// MeT-Music UI's role vocabulary, copied from met-info-filter-reference.md.
// The source bundle lowercases these dot-separated words before matching.
const INFO_EN: &str = "作词.作曲.说唱作曲.原唱.中文填词.说唱填词.填词.改编词.词曲.作词作曲.填詞.中文填詞.词.曲.原.作詞.詞.总制作人.联合制作人.音乐制作.监制.音乐总监.项目总监.营销推广.编曲.編曲.制作.總製作人.聯合製作人.製作.音樂製作.監製.混音.母带.和声.和音.配唱.人声.录音勤务.录音.声乐指导.配乐.音频编辑.剪辑.音乐编辑.母帶.錄音.剪輯.和聲.器乐团队.戏曲.引用.乐队.吉他.贝斯.鼓.键盘.弦乐.管乐.打击乐.演唱.合唱.貝斯.鍵盤.弦樂.出品.特别鸣谢.歌曲营销.策划.策劃.运营.運營.推广.推廣.项目企划.企划.统筹.总监.總監.版权.版權.发行.商务.营销.宣传.發行.企劃.統籌.OP.SP.Lyrics.Lyricist.Lyrics by.Written by.Words by.Music.Music by.Composer.Composed by.Arranger.Arranged by.Arrangement.Producer.Produced by.Executive Producer.Co-Producer.Mixing.Mixed by.Mixing Engineer.Mastering.Mastered by.Mastering Engineer.Recording.Recorded by.Recording Engineer.Vocal Director.Backing Vocals.Vocal.Vocals.Backing Vocal.Crowd Vocals.Studio.Guitar.Bass.Drums.Keyboard.Piano.Strings.Programming.Publisher.Label.Coordinator";
const INFO_TN: &str = "音频.音頻.总.總.大.联合.聯合.共同.执行.執行.项目.項目.艺术.藝術.音乐.音樂.人声.人聲.弦乐.弦樂.乐队.樂隊.和声.和聲.歌曲.版权.版權.宣传.宣傳";
const INFO_NN: &str = "师.師.工程师.工程師.管理.后期.後期.室.棚.助理.统筹.統籌.处理.處理.录音.錄音.编写.編寫.指导.指導.协力.協力.总监.總監.监制.監製.编辑.編輯.策划.策劃.企划.企劃.人.方";

#[derive(Clone, Copy)]
struct LyricContext<'a> {
    name: &'a str,
    artists: &'a [String],
}

fn starts_with_role(text: &str, pos: usize, word: &str) -> bool {
    text.get(pos..)
        .and_then(|rest| rest.get(..word.len()))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(word))
}

fn match_roles(text: &str, pos: usize, words: &str, out: &mut HashSet<usize>) {
    for word in words.split('.') {
        if starts_with_role(text, pos, word) {
            out.insert(pos + word.len());
        }
    }
}

fn skip_whitespace(text: &str, mut pos: usize) -> usize {
    while let Some(ch) = text.get(pos..).and_then(|rest| rest.chars().next()) {
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

/// Match a complete role label before the first colon. This is deliberately a
/// small parser rather than a prefix list: labels such as "音乐总监:",
/// "制作人/编曲:" and "总监制:" are composed from the three vocabularies.
fn is_role_label(text: &str) -> bool {
    let Some(colon) = text
        .char_indices()
        .find_map(|(pos, ch)| matches!(ch, ':' | '：').then_some(pos))
    else {
        return false;
    };
    let label = text[..colon].trim_end().to_lowercase();
    if label.is_empty() {
        return false;
    }
    let end = label.len();
    let mut segment_starts = HashSet::from([0]);
    let mut after_prefix = HashSet::new();
    let mut role_ends = HashSet::new();
    let mut positions: Vec<usize> = label.char_indices().map(|(pos, _)| pos).collect();
    positions.push(end);

    for pos in positions {
        if role_ends.contains(&pos) {
            if pos == end {
                return true;
            }
            match_roles(&label, pos, INFO_NN, &mut role_ends);
            let mut next = skip_whitespace(&label, pos);
            if let Some(ch) = label.get(next..).and_then(|rest| rest.chars().next()) {
                if matches!(ch, '/' | '／' | '&') {
                    next += ch.len_utf8();
                    next = skip_whitespace(&label, next);
                }
            }
            segment_starts.insert(pos);
            segment_starts.insert(next);
        }
        if segment_starts.contains(&pos) {
            match_roles(&label, pos, INFO_TN, &mut after_prefix);
        }
        if segment_starts.contains(&pos) || after_prefix.contains(&pos) {
            match_roles(&label, pos, INFO_EN, &mut role_ends);
        }
    }
    false
}

fn copyright_info(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"未[经經].*[许許]可.*(?:不得|禁止)").unwrap());
    RE.is_match(text)
}

fn is_prefix_info(text: &str) -> bool {
    let text = text.trim_start();
    ["器乐团队", "说唱作曲", "戏曲", "引用"]
        .iter()
        .any(|prefix| {
            text.strip_prefix(prefix).is_some_and(|rest| {
                rest.trim_start()
                    .chars()
                    .next()
                    .is_some_and(|ch| matches!(ch, ':' | '：'))
            })
        })
}

fn has_artist_header(text: &str, context: Option<LyricContext<'_>>) -> bool {
    let trimmed = text.trim();
    (trimmed.ends_with(':') || trimmed.ends_with('：'))
        && context.is_some_and(|ctx| {
            ctx.artists
                .iter()
                .filter(|artist| !artist.is_empty())
                .any(|artist| text.contains(artist))
        })
}

fn title_header(line: &LyricLine, first_nonempty: bool, context: Option<LyricContext<'_>>) -> bool {
    if !first_nonempty {
        return false;
    }
    let has_context = context.is_some_and(|ctx| {
        (!ctx.name.is_empty() && line.text.contains(ctx.name))
            || ctx
                .artists
                .iter()
                .filter(|artist| !artist.is_empty())
                .any(|artist| line.text.contains(artist))
    });
    (line.text.contains('-') && has_context) || (line.start == 0 && line.text.contains(" - "))
}

fn is_info_line(line: &LyricLine, first_nonempty: bool, context: Option<LyricContext<'_>>) -> bool {
    let text = &line.text;
    let lower = text.to_ascii_lowercase();
    is_role_label(text)
        || copyright_info(text)
        || (text.contains("计划")
            && ["酷狗", "音乐人", "QQ音乐"]
                .iter()
                .any(|term| text.contains(term)))
        || lower.contains("by:")
        || lower.contains("by：")
        || has_artist_header(text, context)
        || is_prefix_info(text)
        || title_header(line, first_nonempty, context)
        || (line.start == 0
            && line.end == 0
            && line.words.iter().all(|word| word.start == word.end))
}

fn pure_music_line(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"纯音乐[，,]?\s*请(您)?欣赏").unwrap());
    RE.is_match(text)
}

fn filter_info_lines(lines: Vec<LyricLine>, context: Option<LyricContext<'_>>) -> Vec<LyricLine> {
    let mut first_seen = false;
    lines
        .into_iter()
        .filter_map(|line| {
            let nonempty = !line.text.trim().is_empty();
            let first = nonempty && !first_seen;
            if nonempty {
                first_seen = true;
            }
            (!is_info_line(&line, first, context)).then_some(line)
        })
        .collect()
}

fn all_pure_music(lines: &[LyricLine]) -> bool {
    !lines.is_empty() && lines.iter().all(|line| pure_music_line(&line.text))
}

fn render_words(line: &LyricLine, out: &mut String) {
    if line.words.is_empty() {
        out.push_str(&xml(&line.text));
    } else {
        for word in &line.words {
            out.push_str(&format!(
                "<span begin=\"{:.3}\" end=\"{:.3}\">{}</span>",
                word.start as f64 / 1000.0,
                word.end as f64 / 1000.0,
                xml(&word.text)
            ));
        }
    }
}

fn render_role(out: &mut String, role: &str, text: Option<&str>) {
    if let Some(text) = text {
        out.push_str(&format!("<span ttm:role=\"{role}\">{}</span>", xml(text)));
    }
}

fn bg_parent(lines: &[LyricLine], bg_index: usize) -> Option<usize> {
    let bg = &lines[bg_index];
    let mut overlap: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        if line.is_bg || index == bg_index || line.start > bg.start || line.end <= bg.start {
            continue;
        }
        // Main lyric intervals normally do not overlap. If they do, the one
        // with the latest begin is the line whose active interval contains the
        // background begin, matching the nearest temporal reading.
        if overlap.is_none_or(|previous| line.start > lines[previous].start) {
            overlap = Some(index);
        }
    }
    if overlap.is_some() {
        return overlap;
    }
    // A background row with no containing interval follows the most recent
    // main row. Rows before the first main lyric stay standalone so content is
    // never discarded.
    lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !line.is_bg && *index != bg_index && line.start <= bg.start)
        .max_by_key(|(_, line)| line.start)
        .map(|(index, _)| index)
}

fn render_lyrics(
    lines: Vec<LyricLine>,
    word: bool,
    translations: Vec<LyricLine>,
    pronunciations: Vec<LyricLine>,
) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut attached_bg = vec![Vec::new(); lines.len()];
    let mut standalone_bg = vec![false; lines.len()];
    for (index, _line) in lines.iter().enumerate().filter(|(_, line)| line.is_bg) {
        if let Some(parent) = bg_parent(&lines, index) {
            attached_bg[parent].push(index);
        } else {
            standalone_bg[index] = true;
        }
    }
    let translations = align_auxiliary(&lines, translations);
    let pronunciations = align_auxiliary(&lines, pronunciations);
    let timing = |line: &LyricLine| {
        format!(
            "begin=\"{:.3}\" end=\"{:.3}\"",
            line.start as f64 / 1000.0,
            line.end as f64 / 1000.0
        )
    };
    let roles = |index: usize, out: &mut String| {
        render_role(out, "x-translation", translations[index].as_deref());
        render_role(out, "x-roman", pronunciations[index].as_deref());
    };
    let mut out = String::from("<body><div>");
    for (index, line) in lines.iter().enumerate() {
        // Attached BG rows render inside their parent; bg_parent never returns a BG row.
        if line.is_bg && !standalone_bg[index] {
            continue;
        }
        out.push_str(&format!("<p {}>", timing(line)));
        render_words(line, &mut out);
        roles(index, &mut out);
        for &bg_index in &attached_bg[index] {
            let bg = &lines[bg_index];
            out.push_str(&format!("<span ttm:role=\"x-bg\" {}>", timing(bg)));
            render_words(bg, &mut out);
            roles(bg_index, &mut out);
            out.push_str("</span>");
        }
        out.push_str("</p>");
    }
    out.push_str("</div></body>");
    Some(wrap(&out, word))
}
fn lrc_ttml_filtered(
    text: &str,
    translation: Option<&str>,
    context: Option<LyricContext<'_>>,
) -> Option<String> {
    let lines = lrc_lines(text);
    if all_pure_music(&lines) {
        return None;
    }
    render_lyrics(
        filter_info_lines(lines, context),
        false,
        translation.map(lrc_lines).unwrap_or_default(),
        Vec::new(),
    )
}
fn qrc_ttml_filtered(
    text: &str,
    translation: Option<&str>,
    pronunciation: Option<&str>,
    context: Option<LyricContext<'_>>,
) -> Option<String> {
    let lines = qrc_lines(text);
    if all_pure_music(&lines) {
        return None;
    }
    render_lyrics(
        filter_info_lines(lines, context),
        true,
        translation.map(lrc_lines).unwrap_or_default(),
        pronunciation.map(qrc_lines).unwrap_or_default(),
    )
}
fn converted_lyrics_with_context(raw: &Value, context: Option<LyricContext<'_>>) -> Vec<Lyric> {
    let raw = raw.get("data").unwrap_or(raw);
    let qrc = field_text(raw, "qrc").and_then(|text| {
        qrc_ttml_filtered(
            text,
            field_text(raw, "qrctrans"),
            field_text(raw, "qrcroma"),
            context,
        )
    });
    let lrc = field_text(raw, "lrc")
        .and_then(|text| lrc_ttml_filtered(text, field_text(raw, "lrctrans"), context));
    [("qrc", qrc), ("lrc", lrc)]
        .into_iter()
        .filter_map(|(source, text)| Some(Lyric { source, text: text? }))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LyricsSourceState {
    Success,
    None,
    Failed,
}
struct LyricsSource<T> {
    state: LyricsSourceState,
    value: Option<T>,
}
impl<T> LyricsSource<T> {
    fn none() -> Self {
        Self {
            state: LyricsSourceState::None,
            value: None,
        }
    }
    fn failed() -> Self {
        Self {
            state: LyricsSourceState::Failed,
            value: None,
        }
    }
    fn found(value: T) -> Self {
        Self {
            state: LyricsSourceState::Success,
            value: Some(value),
        }
    }
}

async fn fetch_amll_lyrics(qq: &Qq, mid: &str) -> LyricsSource<String> {
    let response = match qq
        .api
        .get(format!("{}/v1/lyrics/get", qq.amll))
        .query(&[("qqMusicId", &mid)])
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::debug!(error = %error.without_url(), "qq AMLL lyrics source failed");
            return LyricsSource::failed();
        }
    };
    if response.status() == StatusCode::NOT_FOUND || response.status() == StatusCode::NO_CONTENT {
        return LyricsSource::none();
    }
    if !response.status().is_success() {
        tracing::debug!(status = %response.status(), "qq AMLL lyrics source failed");
        return LyricsSource::failed();
    }
    let raw = match response.json::<Value>().await {
        Ok(raw) => raw,
        Err(error) => {
            tracing::debug!(error = %error, "qq AMLL lyrics response decode failed");
            return LyricsSource::failed();
        }
    };
    raw.pointer("/data/lyrics")
        .and_then(Value::as_str)
        .filter(|text| ttml_fetchable(text))
        .map(str::to_owned)
        .map_or_else(LyricsSource::none, LyricsSource::found)
}

async fn fetch_new_lyrics(qq: &Qq, mid: &str) -> LyricsSource<Value> {
    let raw = match qq
        .request_with_status(
            "/lyric/new",
            &[("platform", "qq".into()), ("id", mid.to_owned())],
        )
        .await
    {
        Ok(raw) => raw,
        Err(RequestError::Upstream(StatusCode::NOT_FOUND)) => {
            return LyricsSource::none();
        }
        Err(_) => {
            tracing::debug!("qq QRC lyrics source failed");
            return LyricsSource::failed();
        }
    };
    let raw = raw.get("data").cloned().unwrap_or(raw);
    let has_lyrics = ["qrc", "qrctrans", "qrcroma", "lrc", "lrctrans"]
        .iter()
        .any(|key| field_text(&raw, key).is_some_and(|text| !text.trim().is_empty()));
    if has_lyrics {
        LyricsSource::found(raw)
    } else {
        LyricsSource::none()
    }
}

pub(crate) const LYRICS_RETRY_TTL: Duration = Duration::from_secs(300);

async fn fetch_lyrics(qq: &Qq, mid: &str) -> ApiResult<(Lyrics, Duration)> {
    // Fetch all upstreams and the cold song context together. The context is only
    // needed to filter QRC/LRC metadata, so a context failure does not fail lyrics.
    let context = async {
        if let Some(song) = qq.songs.get(mid) {
            (Some(song), false)
        } else {
            match qq.song(mid).await {
                Ok(song) => (Some(song), false),
                Err(_) => {
                    tracing::debug!("qq lyrics song context unavailable");
                    (None, true)
                }
            }
        }
    };
    // 只取 AMLL 歌词库与 /lyric/new（QRC、LRC）；上游 /lyric/ttml 不再请求
    let (amll, new, (song, context_failed)) = tokio::join!(
        fetch_amll_lyrics(qq, mid),
        fetch_new_lyrics(qq, mid),
        context,
    );
    let mut candidates: Vec<_> = amll
        .value
        .map(|text| Lyric { source: "amll", text })
        .into_iter()
        .collect();
    let mut raw_lyrics = RawLyrics::default();
    let mut context_failed_with_candidates = false;
    let mut new_state = new.state;
    if let Some(raw) = new.value {
        // Lyrics can be requested before the song details page has populated the
        // song cache. Reuse the normal song/info path on a cold cache so the
        // metadata-aware filters see the same title and artists. A failed info
        // request only drops the context; the lyric candidates remain usable.
        let artist_names = song
            .as_ref()
            .map(|song| song.artists.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>());
        let context = song.as_ref().map(|song| LyricContext {
            name: &song.name,
            artists: artist_names.as_deref().unwrap_or_default(),
        });
        raw_lyrics.qrc = field_text(&raw, "qrc")
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
        raw_lyrics.trans = field_text(&raw, "qrctrans")
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
        raw_lyrics.roma = field_text(&raw, "qrcroma")
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
        let candidate_count = candidates.len();
        candidates.extend(converted_lyrics_with_context(&raw, context));
        context_failed_with_candidates = context_failed && candidates.len() > candidate_count;
        if candidates.len() == candidate_count {
            new_state = LyricsSourceState::None;
        }
    }
    let states = [amll.state, new_state];
    if states
        .iter()
        .all(|state| *state == LyricsSourceState::Failed)
    {
        return Err(unavailable());
    }
    let ttl = if states.contains(&LyricsSourceState::Failed) || context_failed_with_candidates {
        LYRICS_RETRY_TTL
    } else if states.iter().all(|state| *state == LyricsSourceState::None) {
        Duration::from_secs(3600)
    } else {
        Duration::from_secs(604800)
    };
    Ok((
        Lyrics {
            candidates,
            raw_qrc: raw_lyrics.qrc.is_some(),
            raw_trans: raw_lyrics.trans.is_some(),
            raw_roma: raw_lyrics.roma.is_some(),
            raw: raw_lyrics,
        },
        ttl,
    ))
}

struct LyricsRevalidation {
    state: Arc<AppState>,
    mid: String,
}

impl Drop for LyricsRevalidation {
    fn drop(&mut self) {
        if let Some(qq) = self.state.qq.as_ref() {
            qq.lyrics_revalidating.lock().unwrap().remove(&self.mid);
        }
    }
}

fn lyrics_revalidation_update(
    cached: &Lyrics,
    result: ApiResult<(Lyrics, Duration)>,
) -> Option<(Lyrics, Duration)> {
    let (fresh, ttl) = result.ok()?;
    // The retry tier includes partial source and song-context failures.
    // Keep both the cached payload and its expiry unless a clean fetch differs.
    (ttl != LYRICS_RETRY_TTL && fresh != *cached).then_some((fresh, ttl))
}

fn revalidate_lyrics(state: Arc<AppState>, mid: String, cached: Lyrics) {
    let Some(qq) = state.qq.as_ref() else { return; };
    if !qq.lyrics_revalidating.lock().unwrap().insert(mid.clone()) {
        return;
    }
    // Move the guard into the task so cancellation or panic also releases the mid.
    let revalidation = LyricsRevalidation { state, mid };
    tokio::spawn(async move {
        let guard = revalidation;
        let qq = guard.state.qq.as_ref().unwrap();
        let result = fetch_lyrics(qq, &guard.mid).await;
        if let Some((fresh, ttl)) = lyrics_revalidation_update(&cached, result) {
            qq.lyrics.put_with_ttl(guard.mid.clone(), fresh, ttl);
        }
    });
}

async fn lyrics(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
) -> ApiResult<Json<Lyrics>> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    if let Some(data) = qq.lyrics.get(&mid) {
        revalidate_lyrics(state.clone(), mid.clone(), data.clone());
        return Ok(Json(data));
    }
    let (data, ttl) = fetch_lyrics(qq, &mid).await?;
    qq.lyrics.put_with_ttl(mid, data.clone(), ttl);
    Ok(Json(data))
}
async fn raw_lyrics(
    State(state): State<Arc<AppState>>,
    Path(mid): Path<String>,
    Query(query): Query<RawLyricsQuery>,
) -> ApiResult<Response> {
    let qq = adapter(&state)?;
    check_mid(&mid)?;
    let kind = raw_lyrics_kind(query.kind.as_deref())?;
    let data = if let Some(data) = qq.lyrics.get(&mid) {
        revalidate_lyrics(state.clone(), mid.clone(), data.clone());
        data
    } else {
        let (data, ttl) = fetch_lyrics(qq, &mid).await?;
        qq.lyrics.put_with_ttl(mid.clone(), data.clone(), ttl);
        data
    };
    let text = match kind {
        "qrc" => data.raw.qrc,
        "qrctrans" => data.raw.trans,
        "qrcroma" => data.raw.roma,
        _ => unreachable!("validated raw lyric kind"),
    }
    .ok_or_else(missing)?;
    let song = qq.song(&mid).await?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, lyrics_disposition(&song, kind))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(text))
        .unwrap())
}

#[cfg(test)]
#[path = "../tests/qq_adapter/mod.rs"]
mod tests;
