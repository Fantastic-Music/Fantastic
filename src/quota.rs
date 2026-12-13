//! Persistent UTC-day admission control for wrapper HTTP attempts.
//!
//! Share one guard (or its clones) across the wrapper client. Call `acquire`
//! immediately before every actual HTTP attempt, including retries and fallbacks.
//! Local validation failures and cache hits must not call it. Successful
//! admission persists the charge before returning; cancellation after admission
//! can therefore conservatively consume quota without sending a request.
//!
//! One process owns the state file. Rolling lyrics timestamps are process-local,
//! shared across guard clones, and retained across UTC-day rollover.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const SECONDS_PER_DAY: u64 = 86_400;
const STATE_VERSION: u32 = 1;
const MAX_STATE_BYTES: u64 = 65_536;
const LYRICS_WINDOW: Duration = Duration::from_secs(60);
const MAX_LYRICS_WAIT: Duration = Duration::from_secs(2);
const BANDS: [(f64, u8); 4] = [(0.60, 60), (0.80, 80), (0.90, 90), (0.97, 97)];
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct QuotaConfig {
    pub enabled: bool,
    pub state_file: PathBuf,
    pub safety: f64,
    pub total: u64,
    pub key: u64,
    pub license: u64,
    pub lyrics: u64,
    pub m3u8: u64,
    pub status: u64,
    pub lyrics_rate: u32,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            state_file: PathBuf::from("wrapper-quota.json"),
            safety: 0.9,
            total: 15_000,
            key: 4_500,
            license: 900,
            lyrics: 2_400,
            m3u8: 12_000,
            status: 9_000,
            lyrics_rate: 10,
        }
    }
}

impl QuotaConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// The caller should translate this into HTTP 429 and a Retry-After header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaRejection {
    pub retry_after: u64,
    pub message: String,
}

impl QuotaRejection {
    fn new(retry_after: u64, message: impl Into<String>) -> Self {
        Self {
            retry_after: retry_after.max(1),
            message: message.into(),
        }
    }
}

impl fmt::Display for QuotaRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for QuotaRejection {}

#[derive(Clone)]
pub struct QuotaGuard {
    inner: Arc<Inner>,
}

struct Inner {
    config: QuotaConfig,
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
}

trait Clock: Send + Sync {
    fn unix_seconds(&self) -> u64;
}

struct SystemClock;

impl Clock for SystemClock {
    fn unix_seconds(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

impl QuotaGuard {
    /// Loads synchronously. Disabled guards perform no filesystem operations.
    pub fn new(config: &QuotaConfig) -> Self {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    fn with_clock(config: &QuotaConfig, clock: Arc<dyn Clock>) -> Self {
        let mut config = config.clone();
        if !config.safety.is_finite() || config.safety <= 0.0 || config.safety > 1.0 {
            if config.enabled {
                tracing::warn!(
                    safety = config.safety,
                    "Invalid wrapper quota safety; using 0.9"
                );
            }
            config.safety = 0.9;
        }
        let day = clock.unix_seconds() / SECONDS_PER_DAY;
        let (daily, fatal_error) = if config.enabled {
            load_daily(&config.state_file, day)
        } else {
            (Daily::new(day), None)
        };
        let mut state = State::new(daily, &config, fatal_error);
        if config.enabled && state.rollover(day) {
            if let Err(error) = atomic_save(&config.state_file, &state.daily) {
                tracing::warn!(error = %error, "Cannot persist wrapper quota day rollover");
                state.last_write_error = Some(error.to_string());
            }
        }
        Self {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(state),
                clock,
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.config.enabled
    }

    /// Atomically checks, charges, and persists one actual wrapper attempt.
    ///
    /// Waiting does not reserve daily quota or rolling-window slots. Blocking
    /// filesystem work runs on Tokio's blocking pool. A cancellation token
    /// prevents workers still waiting for the state lock from charging canceled
    /// requests. Once the final persistence operation begins, admission may
    /// complete even if its caller is canceled.
    pub async fn acquire(&self, path: &str, base_rate: u32) -> Result<(), QuotaRejection> {
        if !self.enabled() {
            return Ok(());
        }
        let path = path.to_owned();
        let deadline = Instant::now() + MAX_LYRICS_WAIT;
        let pending = Pending {
            active: Arc::new(AtomicBool::new(true)),
        };
        loop {
            let inner = Arc::clone(&self.inner);
            let worker_path = path.clone();
            let active = Arc::clone(&pending.active);
            let result = tokio::task::spawn_blocking(move || {
                inner.attempt(&worker_path, base_rate, deadline, &active)
            })
            .await;
            match result {
                Ok(Decision::Admitted) => return Ok(()),
                Ok(Decision::Rejected(rejection)) => return Err(rejection),
                Ok(Decision::Wait(until)) => tokio::time::sleep_until(until).await,
                Ok(Decision::Canceled) => {
                    return Err(QuotaRejection::new(
                        1,
                        "Wrapper quota admission was canceled",
                    ));
                }
                Err(error) => {
                    tracing::warn!(error = %error, "Wrapper quota admission worker failed");
                    self.inner.lock().fatal_error = Some(
                        "Quota admission worker failed; recreate the guard before sending".into(),
                    );
                    return Err(QuotaRejection::new(
                        1,
                        "Wrapper quota admission failed; request was not sent",
                    ));
                }
            }
        }
    }

    /// Attempt admission without holding wrapper permits during a quota delay.
    /// Persistence runs on the blocking pool; canceled pending workers do not charge.
    pub(crate) async fn try_acquire(
        &self,
        path: &str,
        base_rate: u32,
        started: Instant,
    ) -> Result<Option<Duration>, QuotaRejection> {
        if !self.enabled() {
            return Ok(None);
        }
        let path = path.to_owned();
        let inner = Arc::clone(&self.inner);
        let pending = Pending {
            active: Arc::new(AtomicBool::new(true)),
        };
        let active = Arc::clone(&pending.active);
        let result = tokio::task::spawn_blocking(move || {
            inner.attempt(&path, base_rate, started + MAX_LYRICS_WAIT, &active)
        })
        .await;
        match result {
            Ok(Decision::Admitted) => Ok(None),
            Ok(Decision::Wait(until)) => Ok(Some(until.saturating_duration_since(Instant::now()))),
            Ok(Decision::Rejected(rejection)) => Err(rejection),
            Ok(Decision::Canceled) => Err(QuotaRejection::new(
                1,
                "Wrapper quota admission was canceled",
            )),
            Err(error) => {
                tracing::warn!(error = %error, "Wrapper quota admission worker failed");
                self.inner.lock().fatal_error =
                    Some("Quota admission worker failed; recreate the guard before sending".into());
                Err(QuotaRejection::new(
                    1,
                    "Wrapper quota admission failed; request was not sent",
                ))
            }
        }
    }

    pub(crate) fn refresh_day(&self) {
        if self.enabled() {
            let mut state = self.inner.lock();
            self.inner.rollover(
                &mut state,
                self.inner.clock.unix_seconds() / SECONDS_PER_DAY,
            );
        }
    }

    /// Checks daily restrictions only, without charging or applying send pacing.
    /// Suitable for deciding whether a status request should use stale cache.
    pub fn rejection(&self, path: &str) -> Option<QuotaRejection> {
        if !self.enabled() {
            return None;
        }
        let mut state = self.inner.lock();
        let wall = self.inner.clock.unix_seconds();
        self.inner.rollover(&mut state, wall / SECONDS_PER_DAY);
        state.daily_rejection(&self.inner.config, Endpoint::from_path(path), wall)
    }

    /// A read-only accounting view. Disabled caps have a null fraction.
    pub fn snapshot(&self) -> Value {
        let mut state = self.inner.lock();
        let wall = self.inner.clock.unix_seconds();
        if self.enabled() {
            self.inner.rollover(&mut state, wall / SECONDS_PER_DAY);
            state.prune_lyrics(Instant::now());
        }
        let config = &self.inner.config;
        let mut endpoints = serde_json::Map::new();
        for endpoint in Endpoint::ALL {
            endpoints.insert(
                endpoint.name().to_owned(),
                counter_snapshot(
                    state.daily.endpoints.get(endpoint),
                    endpoint.cap(config),
                    config.safety,
                ),
            );
        }
        let persistence_error = state
            .fatal_error
            .clone()
            .or_else(|| state.last_write_error.clone());
        json!({
            "enabled": config.enabled,
            "utc_day": state.daily.utc_day,
            "utc_date": state.daily.utc_date.clone(),
            "clock_utc_date": utc_date(wall / SECONDS_PER_DAY),
            "safety": config.safety,
            "total": counter_snapshot(state.daily.total, config.total, config.safety),
            "endpoints": endpoints,
            "lyrics_rate": config.lyrics_rate,
            "lyrics_window_seconds": LYRICS_WINDOW.as_secs(),
            "lyrics_in_window": state.lyrics.len(),
            "persistence_error": persistence_error,
        })
    }
}

struct Pending {
    active: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug)]
enum Decision {
    Admitted,
    Wait(Instant),
    Rejected(QuotaRejection),
    Canceled,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                let mut state = poisoned.into_inner();
                if state.fatal_error.is_none() {
                    tracing::warn!("Wrapper quota state lock was poisoned; failing closed");
                }
                state.fatal_error = Some("Wrapper quota state lock was poisoned".into());
                state
            }
        }
    }

    fn rollover(&self, state: &mut State, day: u64) {
        if state.rollover(day) {
            match atomic_save(&self.config.state_file, &state.daily) {
                Ok(()) => state.last_write_error = None,
                Err(error) => {
                    tracing::warn!(error = %error, "Cannot persist wrapper quota day rollover");
                    state.last_write_error = Some(error.to_string());
                }
            }
        }
    }

    fn attempt(
        &self,
        path: &str,
        base_rate: u32,
        deadline: Instant,
        active: &AtomicBool,
    ) -> Decision {
        let mut state = self.lock();
        if !active.load(Ordering::SeqCst) {
            return Decision::Canceled;
        }
        let wall = self.clock.unix_seconds();
        self.rollover(&mut state, wall / SECONDS_PER_DAY);
        let endpoint = Endpoint::from_path(path);
        if let Some(rejection) = state.daily_rejection(&self.config, endpoint, wall) {
            return Decision::Rejected(rejection);
        }
        if state.fatal_error.is_some() {
            return Decision::Rejected(QuotaRejection::new(
                1,
                "Wrapper quota state is unavailable; request was not sent",
            ));
        }
        let stage = state.effective_stage(&self.config, endpoint);
        match state.rate_check(
            &self.config,
            path,
            base_rate,
            stage,
            Instant::now(),
            deadline,
        ) {
            RateDecision::Ready => {}
            RateDecision::Wait(until) => return Decision::Wait(until),
            RateDecision::Rejected(rejection) => return Decision::Rejected(rejection),
        }
        let mut candidate = state.daily.clone();
        if !candidate.increment(endpoint) {
            return Decision::Rejected(QuotaRejection::new(
                seconds_until_midnight(wall),
                "Wrapper quota counter exhausted; request was not sent",
            ));
        }
        if !active.load(Ordering::SeqCst) {
            return Decision::Canceled;
        }
        // This is the admission boundary. The lock covers both persistence and
        // publication, preventing stale writes and concurrent over-admission.
        if let Err(error) = atomic_save(&self.config.state_file, &candidate) {
            tracing::warn!(
                state_file = %self.config.state_file.display(),
                error = %error,
                "Cannot persist wrapper quota; request was not sent"
            );
            state.last_write_error = Some(error.to_string());
            return Decision::Rejected(QuotaRejection::new(
                1,
                "Cannot persist wrapper quota; request was not sent",
            ));
        }
        state.daily = candidate;
        state.last_write_error = None;
        let admitted_at = Instant::now();
        state
            .last_sent
            .insert(endpoint.pacing_key(path), admitted_at);
        if endpoint == Endpoint::Lyrics && self.config.lyrics_rate > 0 {
            state.lyrics.push_back(admitted_at);
        }
        state.log_crossings(&self.config);
        Decision::Admitted
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endpoint {
    Key,
    License,
    Lyrics,
    M3u8,
    Status,
    Webplayback,
    Unknown,
}

impl Endpoint {
    const ALL: [Self; 7] = [
        Self::Key,
        Self::License,
        Self::Lyrics,
        Self::M3u8,
        Self::Status,
        Self::Webplayback,
        Self::Unknown,
    ];

    fn from_path(path: &str) -> Self {
        // Exact logical paths only: never substring-match a URL or base prefix.
        match path {
            "/key" | "key" => Self::Key,
            "/license" | "license" => Self::License,
            "/lyrics" | "lyrics" => Self::Lyrics,
            "/m3u8" | "m3u8" => Self::M3u8,
            "/status" | "status" => Self::Status,
            "/webplayback" | "webplayback" => Self::Webplayback,
            _ => Self::Unknown,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::License => "license",
            Self::Lyrics => "lyrics",
            Self::M3u8 => "m3u8",
            Self::Status => "status",
            Self::Webplayback => "webplayback",
            Self::Unknown => "unknown",
        }
    }

    fn cap(self, config: &QuotaConfig) -> u64 {
        match self {
            Self::Key => config.key,
            Self::License => config.license,
            Self::Lyrics => config.lyrics,
            Self::M3u8 => config.m3u8,
            Self::Status => config.status,
            Self::Webplayback | Self::Unknown => 0,
        }
    }

    fn background(self) -> bool {
        matches!(self, Self::Lyrics | Self::Status)
    }

    fn pacing_key(self, path: &str) -> String {
        if self == Self::Unknown {
            format!("unknown:{path}")
        } else {
            self.name().to_owned()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct EndpointCounts {
    key: u64,
    license: u64,
    lyrics: u64,
    m3u8: u64,
    status: u64,
    webplayback: u64,
    unknown: u64,
}

impl EndpointCounts {
    fn get(&self, endpoint: Endpoint) -> u64 {
        match endpoint {
            Endpoint::Key => self.key,
            Endpoint::License => self.license,
            Endpoint::Lyrics => self.lyrics,
            Endpoint::M3u8 => self.m3u8,
            Endpoint::Status => self.status,
            Endpoint::Webplayback => self.webplayback,
            Endpoint::Unknown => self.unknown,
        }
    }

    fn get_mut(&mut self, endpoint: Endpoint) -> &mut u64 {
        match endpoint {
            Endpoint::Key => &mut self.key,
            Endpoint::License => &mut self.license,
            Endpoint::Lyrics => &mut self.lyrics,
            Endpoint::M3u8 => &mut self.m3u8,
            Endpoint::Status => &mut self.status,
            Endpoint::Webplayback => &mut self.webplayback,
            Endpoint::Unknown => &mut self.unknown,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Daily {
    version: u32,
    utc_day: u64,
    utc_date: String,
    total: u64,
    endpoints: EndpointCounts,
}

impl Daily {
    fn new(day: u64) -> Self {
        Self {
            version: STATE_VERSION,
            utc_day: day,
            utc_date: utc_date(day),
            total: 0,
            endpoints: EndpointCounts::default(),
        }
    }

    fn increment(&mut self, endpoint: Endpoint) -> bool {
        let Some(total) = self.total.checked_add(1) else {
            return false;
        };
        let Some(count) = self.endpoints.get(endpoint).checked_add(1) else {
            return false;
        };
        self.total = total;
        *self.endpoints.get_mut(endpoint) = count;
        true
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != STATE_VERSION {
            return Err(format!("unsupported quota state version {}", self.version));
        }
        if self.utc_date != utc_date(self.utc_day) {
            return Err("quota state UTC date does not match its epoch day".into());
        }
        let sum = Endpoint::ALL.into_iter().try_fold(0_u64, |sum, endpoint| {
            sum.checked_add(self.endpoints.get(endpoint))
        });
        if sum != Some(self.total) {
            return Err("quota endpoint counts do not sum to total".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Normal,
    Half,
    Quarter,
    Restricted,
    Stopped,
}

impl Stage {
    fn for_counter(used: u64, cap: u64, safety: f64) -> Self {
        match fraction(used, cap, safety) {
            Some(value) if value >= 0.97 => Self::Stopped,
            Some(value) if value >= 0.90 => Self::Restricted,
            Some(value) if value >= 0.80 => Self::Quarter,
            Some(value) if value >= 0.60 => Self::Half,
            _ => Self::Normal,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Half => "half",
            Self::Quarter => "quarter",
            Self::Restricted => "restricted",
            Self::Stopped => "stopped",
        }
    }
}

struct State {
    daily: Daily,
    // total, key, license, lyrics, m3u8, status; one bit per threshold.
    logged: [u8; 6],
    last_sent: BTreeMap<String, Instant>,
    lyrics: VecDeque<Instant>,
    fatal_error: Option<String>,
    last_write_error: Option<String>,
}

#[derive(Debug)]
enum RateDecision {
    Ready,
    Wait(Instant),
    Rejected(QuotaRejection),
}

impl State {
    fn new(daily: Daily, config: &QuotaConfig, fatal_error: Option<String>) -> Self {
        let logged = band_masks(&daily, config);
        Self {
            daily,
            logged,
            last_sent: BTreeMap::new(),
            lyrics: VecDeque::new(),
            fatal_error,
            last_write_error: None,
        }
    }

    fn rollover(&mut self, day: u64) -> bool {
        // Never clear counts on a backwards wall-clock adjustment.
        if day <= self.daily.utc_day {
            return false;
        }
        tracing::info!(
            utc_date = %self.daily.utc_date,
            total = self.daily.total,
            endpoints = ?self.daily.endpoints,
            "Wrapper quota UTC day completed"
        );
        self.daily = Daily::new(day);
        self.logged = [0; 6];
        self.last_sent.clear();
        // The rolling minute window intentionally survives midnight.
        true
    }

    fn effective_stage(&self, config: &QuotaConfig, endpoint: Endpoint) -> Stage {
        Stage::for_counter(self.daily.total, config.total, config.safety).max(Stage::for_counter(
            self.daily.endpoints.get(endpoint),
            endpoint.cap(config),
            config.safety,
        ))
    }

    fn daily_rejection(
        &self,
        config: &QuotaConfig,
        endpoint: Endpoint,
        wall: u64,
    ) -> Option<QuotaRejection> {
        if wall / SECONDS_PER_DAY < self.daily.utc_day {
            return Some(QuotaRejection::new(
                self.daily
                    .utc_day
                    .saturating_mul(SECONDS_PER_DAY)
                    .saturating_sub(wall),
                "UTC clock precedes persisted quota date; requests are paused",
            ));
        }
        match self.effective_stage(config, endpoint) {
            Stage::Stopped => Some(QuotaRejection::new(
                seconds_until_midnight(wall),
                format!(
                    "Wrapper daily quota reached the 97% stop band for {}; retry after UTC midnight",
                    endpoint.name()
                ),
            )),
            Stage::Restricted if endpoint.background() => Some(QuotaRejection::new(
                seconds_until_midnight(wall),
                format!(
                    "Wrapper daily quota reached the 90% pause band for {}; retry after UTC midnight",
                    endpoint.name()
                ),
            )),
            _ => None,
        }
    }

    fn prune_lyrics(&mut self, now: Instant) {
        while self
            .lyrics
            .front()
            .is_some_and(|sent| now.saturating_duration_since(*sent) >= LYRICS_WINDOW)
        {
            self.lyrics.pop_front();
        }
    }

    fn rate_check(
        &mut self,
        config: &QuotaConfig,
        path: &str,
        base_rate: u32,
        stage: Stage,
        now: Instant,
        deadline: Instant,
    ) -> RateDecision {
        let endpoint = Endpoint::from_path(path);
        self.prune_lyrics(now);
        let mut wake = None;
        if endpoint == Endpoint::Lyrics
            && config.lyrics_rate > 0
            && self.lyrics.len() >= config.lyrics_rate as usize
        {
            // A nonzero full window necessarily has a front element.
            if let Some(first) = self.lyrics.front() {
                let slot = *first + LYRICS_WINDOW;
                if now >= deadline {
                    return RateDecision::Rejected(QuotaRejection::new(
                        ceiling_seconds(slot.saturating_duration_since(now)),
                        "Global wrapper lyrics limit reached; retry after the rolling window advances",
                    ));
                }
                wake = Some(slot.min(deadline));
            }
        }
        if let Some(interval) = pacing_interval(base_rate, stage) {
            if let Some(last) = self.last_sent.get(&endpoint.pacing_key(path)) {
                let ready = *last + interval;
                if ready > now {
                    // Recheck when either restriction changes, so endpoint
                    // pacing cannot hide the two-second lyrics deadline.
                    wake = Some(wake.map_or(ready, |current: Instant| current.min(ready)));
                }
            }
        }
        match wake {
            Some(until) => RateDecision::Wait(until),
            None => RateDecision::Ready,
        }
    }

    fn log_crossings(&mut self, config: &QuotaConfig) -> usize {
        let mut emitted = 0;
        for (index, (name, used, cap)) in metrics(&self.daily, config).into_iter().enumerate() {
            let Some(value) = fraction(used, cap, config.safety) else {
                continue;
            };
            for (band_index, (threshold, percent)) in BANDS.iter().enumerate() {
                let bit = 1_u8 << band_index;
                if value >= *threshold && self.logged[index] & bit == 0 {
                    self.logged[index] |= bit;
                    emitted += 1;
                    tracing::info!(
                        utc_date = %self.daily.utc_date,
                        endpoint = name,
                        used = used,
                        cap = cap,
                        effective_cap = cap as f64 * config.safety,
                        band_percent = *percent,
                        "Wrapper quota crossed daily threshold"
                    );
                }
            }
        }
        emitted
    }
}

fn metrics(daily: &Daily, config: &QuotaConfig) -> [(&'static str, u64, u64); 6] {
    [
        ("total", daily.total, config.total),
        ("key", daily.endpoints.key, config.key),
        ("license", daily.endpoints.license, config.license),
        ("lyrics", daily.endpoints.lyrics, config.lyrics),
        ("m3u8", daily.endpoints.m3u8, config.m3u8),
        ("status", daily.endpoints.status, config.status),
    ]
}

fn band_masks(daily: &Daily, config: &QuotaConfig) -> [u8; 6] {
    let mut masks = [0; 6];
    for (index, (_, used, cap)) in metrics(daily, config).into_iter().enumerate() {
        if let Some(value) = fraction(used, cap, config.safety) {
            for (band_index, (threshold, _)) in BANDS.iter().enumerate() {
                if value >= *threshold {
                    masks[index] |= 1_u8 << band_index;
                }
            }
        }
    }
    masks
}

fn fraction(used: u64, cap: u64, safety: f64) -> Option<f64> {
    if cap == 0 {
        None
    } else {
        // Keep the JSON representation finite even for subnormal safety values.
        Some((used as f64 / (cap as f64 * safety)).min(f64::MAX))
    }
}

fn counter_snapshot(used: u64, cap: u64, safety: f64) -> Value {
    json!({
        "used": used,
        "cap": cap,
        "effective_cap": cap as f64 * safety,
        "fraction": fraction(used, cap, safety),
        "stage": Stage::for_counter(used, cap, safety).name(),
    })
}

fn pacing_interval(base_rate: u32, stage: Stage) -> Option<Duration> {
    let multiplier = match stage {
        Stage::Normal | Stage::Stopped => return None,
        Stage::Half => 2.0,
        Stage::Quarter | Stage::Restricted => 4.0,
    };
    let baseline = if base_rate == 0 { 24 } else { base_rate };
    Some(Duration::from_secs_f64(multiplier / f64::from(baseline)).max(Duration::from_nanos(1)))
}

fn seconds_until_midnight(wall: u64) -> u64 {
    SECONDS_PER_DAY - wall % SECONDS_PER_DAY
}

fn ceiling_seconds(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() != 0))
        .max(1)
}

// Gregorian civil date from a nonnegative Unix epoch day. i128 also handles
// malformed-but-representable large day numbers without arithmetic overflow.
fn utc_date(day: u64) -> String {
    let z = i128::from(day) + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let date = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{date:02}")
}

fn load_daily(path: &Path, day: u64) -> (Daily, Option<String>) {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::warn!(
                state_file = %path.display(),
                "Wrapper quota state is missing; starting at zero"
            );
            return (Daily::new(day), None);
        }
        Err(error) => {
            tracing::warn!(
                state_file = %path.display(),
                error = %error,
                "Cannot read wrapper quota state; failing closed"
            );
            return (Daily::new(day), Some(error.to_string()));
        }
    };
    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes) {
        tracing::warn!(
            state_file = %path.display(),
            error = %error,
            "Cannot read wrapper quota state; failing closed"
        );
        return (Daily::new(day), Some(error.to_string()));
    }
    let parsed = if bytes.len() as u64 > MAX_STATE_BYTES {
        Err("quota state exceeds size limit".to_owned())
    } else {
        serde_json::from_slice::<Daily>(&bytes)
            .map_err(|error| error.to_string())
            .and_then(|daily| daily.validate().map(|()| daily))
    };
    match parsed {
        Ok(daily) => (daily, None),
        Err(error) => {
            tracing::warn!(
                state_file = %path.display(),
                error = %error,
                "Wrapper quota state is corrupt; starting at zero"
            );
            (Daily::new(day), None)
        }
    }
}

struct TemporaryFile {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        // Close before removal, including on platforms that restrict removal of
        // open files. After a successful rename this path no longer exists.
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

fn atomic_save(path: &Path, daily: &Daily) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(daily)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(10);
    let filename = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "quota state path has no filename",
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = None;
    for _ in 0..64 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut name = OsString::from(".");
        name.push(filename);
        name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
        let candidate = parent.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temporary = Some(TemporaryFile {
                    path: candidate,
                    file: Some(file),
                });
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let mut temporary = temporary.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot allocate quota tempfile",
        )
    })?;
    {
        let file = temporary
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("quota tempfile is not open"))?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()?;
    }
    drop(temporary.file.take());
    // Rename is the final fallible operation. Never unlink the destination:
    // rejection before a successful rename leaves the previous state intact.
    fs::rename(&temporary.path, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 20_000;

    struct TestClock(AtomicU64);

    impl TestClock {
        fn set(&self, seconds: u64) {
            self.0.store(seconds, Ordering::SeqCst);
        }
    }

    impl Clock for TestClock {
        fn unix_seconds(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wrapper-quota-test-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (TestDirectory, QuotaConfig, Arc<TestClock>) {
        let directory = TestDirectory::new();
        let config = QuotaConfig {
            state_file: directory.0.join("quota.json"),
            safety: 1.0,
            total: 0,
            key: 0,
            license: 0,
            lyrics: 0,
            m3u8: 0,
            status: 0,
            lyrics_rate: 0,
            ..QuotaConfig::default()
        };
        let clock = Arc::new(TestClock(AtomicU64::new(DAY * SECONDS_PER_DAY + 123)));
        (directory, config, clock)
    }

    fn guard(config: &QuotaConfig, clock: &Arc<TestClock>) -> QuotaGuard {
        QuotaGuard::with_clock(config, clock.clone())
    }

    fn seed(guard: &QuotaGuard, endpoint: Endpoint, used: u64, other: u64) {
        let mut state = guard.inner.lock();
        let mut daily = Daily::new(state.daily.utc_day);
        daily.total = used.checked_add(other).unwrap();
        *daily.endpoints.get_mut(endpoint) = used;
        daily.endpoints.unknown += other;
        state.daily = daily;
        state.logged = [0; 6];
    }

    fn waiting(decision: RateDecision) -> Instant {
        match decision {
            RateDecision::Wait(until) => until,
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    #[test]
    fn sponsor_defaults_and_disabled_constructor() {
        let config = QuotaConfig::default();
        assert!(config.enabled);
        assert_eq!(config.state_file, PathBuf::from("wrapper-quota.json"));
        assert_eq!(config.safety, 0.9);
        assert_eq!(config.total, 15_000);
        assert_eq!(config.key, 4_500);
        assert_eq!(config.license, 900);
        assert_eq!(config.lyrics, 2_400);
        assert_eq!(config.m3u8, 12_000);
        assert_eq!(config.status, 9_000);
        assert_eq!(config.lyrics_rate, 10);
        let disabled = QuotaConfig::disabled();
        assert!(!disabled.enabled);
        assert_eq!(disabled.total, config.total);
        assert_eq!(disabled.lyrics_rate, config.lyrics_rate);
    }

    #[test]
    fn classification_is_exact() {
        for (path, expected) in [
            ("/key", Endpoint::Key),
            ("key", Endpoint::Key),
            ("/license", Endpoint::License),
            ("/lyrics", Endpoint::Lyrics),
            ("/m3u8", Endpoint::M3u8),
            ("/status", Endpoint::Status),
            ("/webplayback", Endpoint::Webplayback),
            ("/base/key", Endpoint::Unknown),
            ("/key/", Endpoint::Unknown),
            ("/key/extra", Endpoint::Unknown),
            ("/key?x=1", Endpoint::Unknown),
            ("/keys", Endpoint::Unknown),
            ("/KEY", Endpoint::Unknown),
            ("https://example.test/key", Endpoint::Unknown),
            ("", Endpoint::Unknown),
        ] {
            assert_eq!(Endpoint::from_path(path), expected, "{path}");
        }
    }

    #[test]
    fn all_threshold_boundaries_are_inclusive() {
        for (used, expected) in [
            (0, Stage::Normal),
            (599, Stage::Normal),
            (600, Stage::Half),
            (799, Stage::Half),
            (800, Stage::Quarter),
            (899, Stage::Quarter),
            (900, Stage::Restricted),
            (969, Stage::Restricted),
            (970, Stage::Stopped),
            (1_000, Stage::Stopped),
        ] {
            assert_eq!(Stage::for_counter(used, 1_000, 1.0), expected);
        }
        for (used, expected) in [
            (539, Stage::Normal),
            (540, Stage::Half),
            (719, Stage::Half),
            (720, Stage::Quarter),
            (809, Stage::Quarter),
            (810, Stage::Restricted),
            (872, Stage::Restricted),
            (873, Stage::Stopped),
        ] {
            assert_eq!(Stage::for_counter(used, 1_000, 0.9), expected);
        }
        assert_eq!(Stage::for_counter(u64::MAX, 0, 0.9), Stage::Normal);
        assert_eq!(fraction(123, 0, 0.9), None);
    }

    #[test]
    fn total_precedence_and_background_restrictions() {
        let (_directory, mut config, clock) = setup();
        config.total = 1_000;
        config.key = 10_000;
        let guard = guard(&config, &clock);
        seed(&guard, Endpoint::Key, 900, 0);
        assert!(guard.rejection("/key").is_none());
        assert!(guard.rejection("/license").is_none());
        assert!(guard.rejection("/m3u8").is_none());
        assert!(guard.rejection("/webplayback").is_none());
        assert!(guard.rejection("/anything").is_none());
        assert!(guard.rejection("/lyrics").is_some());
        assert!(guard.rejection("/status").is_some());
        assert_eq!(
            guard
                .inner
                .lock()
                .effective_stage(&config, Endpoint::Webplayback),
            Stage::Restricted
        );
        seed(&guard, Endpoint::Key, 970, 0);
        for path in ["/key", "/lyrics", "/status", "/webplayback", "/anything"] {
            let rejection = guard.rejection(path).unwrap();
            assert_eq!(rejection.retry_after, SECONDS_PER_DAY - 123);
        }
    }

    #[test]
    fn endpoint_limit_does_not_throttle_an_unrelated_endpoint() {
        let (_directory, mut config, clock) = setup();
        config.key = 1_000;
        let guard = guard(&config, &clock);
        seed(&guard, Endpoint::Key, 600, 0);
        let mut state = guard.inner.lock();
        assert_eq!(state.effective_stage(&config, Endpoint::Key), Stage::Half);
        assert_eq!(
            state.effective_stage(&config, Endpoint::License),
            Stage::Normal
        );
        let now = Instant::now();
        state.last_sent.insert("key".into(), now);
        state.last_sent.insert("license".into(), now);
        let key_stage = state.effective_stage(&config, Endpoint::Key);
        let license_stage = state.effective_stage(&config, Endpoint::License);
        assert_eq!(
            waiting(state.rate_check(&config, "/key", 20, key_stage, now, now + MAX_LYRICS_WAIT,)),
            now + Duration::from_millis(100)
        );
        assert!(matches!(
            state.rate_check(
                &config,
                "/license",
                20,
                license_stage,
                now,
                now + MAX_LYRICS_WAIT,
            ),
            RateDecision::Ready
        ));
    }

    #[test]
    fn own_cap_zero_leaves_total_check_enabled_and_all_zero_is_daily_passthrough() {
        let (_directory, mut config, clock) = setup();
        config.total = 100;
        let limited = guard(&config, &clock);
        seed(&limited, Endpoint::Unknown, 97, 0);
        assert!(limited.rejection("/key").is_some());
        config.total = 0;
        let unlimited = guard(&config, &clock);
        seed(&unlimited, Endpoint::Unknown, 1_000_000, 0);
        for path in [
            "/key",
            "/license",
            "/lyrics",
            "/m3u8",
            "/status",
            "/webplayback",
        ] {
            assert!(unlimited.rejection(path).is_none());
        }
        let snapshot = unlimited.snapshot();
        assert!(snapshot["total"]["fraction"].is_null());
        assert!(snapshot["endpoints"]["key"]["fraction"].is_null());
    }

    #[test]
    fn zero_base_rate_assumes_24_only_while_throttled() {
        assert_eq!(pacing_interval(0, Stage::Normal), None);
        assert_eq!(pacing_interval(24, Stage::Normal), None);
        assert_eq!(
            pacing_interval(0, Stage::Half),
            Some(Duration::from_secs_f64(2.0 / 24.0))
        );
        assert_eq!(
            pacing_interval(0, Stage::Quarter),
            Some(Duration::from_secs_f64(4.0 / 24.0))
        );
        assert_eq!(
            pacing_interval(20, Stage::Restricted),
            Some(Duration::from_millis(200))
        );
    }

    #[test]
    fn date_conversion_and_retry_rounding() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(10_957), "2000-01-01");
        assert_eq!(utc_date(19_782), "2024-02-29");
        assert_eq!(utc_date(20_089), "2025-01-01");
        assert_eq!(seconds_until_midnight(0), 86_400);
        assert_eq!(seconds_until_midnight(86_399), 1);
        assert_eq!(seconds_until_midnight(86_400), 86_400);
        assert_eq!(ceiling_seconds(Duration::ZERO), 1);
        assert_eq!(ceiling_seconds(Duration::from_millis(1)), 1);
        assert_eq!(ceiling_seconds(Duration::from_millis(1_001)), 2);
    }

    #[test]
    fn invalid_safety_uses_a_finite_safe_default() {
        let (_directory, mut config, clock) = setup();
        for safety in [f64::NAN, f64::INFINITY, 0.0, -1.0, 1.1] {
            config.safety = safety;
            let guard = guard(&config, &clock);
            assert_eq!(guard.inner.config.safety, 0.9);
            assert_eq!(guard.snapshot()["safety"], json!(0.9));
        }
    }

    #[test]
    fn threshold_jumps_log_each_band_once_and_restore_masks_on_load() {
        let (_directory, mut config, clock) = setup();
        config.total = 1_000;
        config.key = 1_000;
        let first = guard(&config, &clock);
        seed(&first, Endpoint::Key, 980, 0);
        {
            let mut state = first.inner.lock();
            assert_eq!(state.log_crossings(&config), 8);
            assert_eq!(state.log_crossings(&config), 0);
            assert_eq!(state.logged, [15, 15, 0, 0, 0, 0]);
            atomic_save(&config.state_file, &state.daily).unwrap();
        }
        let second = guard(&config, &clock);
        let mut state = second.inner.lock();
        assert_eq!(state.logged, [15, 15, 0, 0, 0, 0]);
        assert_eq!(state.log_crossings(&config), 0);
        assert!(state.rollover(DAY + 1));
        assert_eq!(state.logged, [0; 6]);
        assert!(!state.rollover(DAY + 1));
    }

    #[test]
    fn rolling_window_wait_budget_and_retry_after_are_exact() {
        let (_directory, mut config, _clock) = setup();
        config.lyrics_rate = 1;
        let mut state = State::new(Daily::new(DAY), &config, None);
        let start = Instant::now();
        state.lyrics.push_back(start);
        assert_eq!(
            waiting(state.rate_check(
                &config,
                "/lyrics",
                0,
                Stage::Normal,
                start,
                start + MAX_LYRICS_WAIT,
            )),
            start + MAX_LYRICS_WAIT
        );
        match state.rate_check(
            &config,
            "/lyrics",
            0,
            Stage::Normal,
            start + MAX_LYRICS_WAIT,
            start + MAX_LYRICS_WAIT,
        ) {
            RateDecision::Rejected(rejection) => assert_eq!(rejection.retry_after, 58),
            other => panic!("expected rejection, got {other:?}"),
        }
        assert_eq!(state.lyrics.len(), 1);
        assert_eq!(state.daily.total, 0);
        let near_expiry = start + Duration::from_secs(59);
        assert_eq!(
            waiting(state.rate_check(
                &config,
                "/lyrics",
                0,
                Stage::Normal,
                near_expiry,
                near_expiry + MAX_LYRICS_WAIT,
            )),
            start + LYRICS_WINDOW
        );
        assert!(matches!(
            state.rate_check(
                &config,
                "/lyrics",
                0,
                Stage::Normal,
                start + LYRICS_WINDOW,
                near_expiry + MAX_LYRICS_WAIT,
            ),
            RateDecision::Ready
        ));
        assert!(state.lyrics.is_empty());
    }

    #[test]
    fn endpoint_pacing_cannot_hide_lyrics_wait_deadline() {
        let (_directory, mut config, _clock) = setup();
        config.lyrics_rate = 1;
        let mut state = State::new(Daily::new(DAY), &config, None);
        let now = Instant::now();
        state.lyrics.push_back(now);
        state.last_sent.insert("lyrics".into(), now);
        // Quarter speed with baseline 1 would require four seconds of pacing.
        assert_eq!(
            waiting(state.rate_check(
                &config,
                "/lyrics",
                1,
                Stage::Quarter,
                now,
                now + MAX_LYRICS_WAIT,
            )),
            now + MAX_LYRICS_WAIT
        );
    }

    #[tokio::test]
    async fn successful_admission_is_persisted_before_return_and_reload() {
        let (directory, mut config, clock) = setup();
        config.state_file = directory.0.join("nested/deeper/quota.json");
        let first = guard(&config, &clock);
        assert!(!config.state_file.exists());
        first.acquire("/key", 0).await.unwrap();
        let saved: Daily = serde_json::from_slice(&fs::read(&config.state_file).unwrap()).unwrap();
        saved.validate().unwrap();
        assert_eq!(saved.total, 1);
        assert_eq!(saved.endpoints.key, 1);
        let second = guard(&config, &clock);
        assert_eq!(second.snapshot()["total"]["used"], json!(1));
        assert_eq!(second.snapshot()["endpoints"]["key"]["used"], json!(1));
        let entries = fs::read_dir(config.state_file.parent().unwrap())
            .unwrap()
            .count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn atomic_replace_preserves_valid_json_and_cleans_temporary_files() {
        let (_directory, config, _clock) = setup();
        let mut daily = Daily::new(DAY);
        assert!(daily.increment(Endpoint::Key));
        atomic_save(&config.state_file, &daily).unwrap();
        assert!(daily.increment(Endpoint::License));
        atomic_save(&config.state_file, &daily).unwrap();
        let loaded: Daily = serde_json::from_slice(&fs::read(&config.state_file).unwrap()).unwrap();
        loaded.validate().unwrap();
        assert_eq!(loaded.total, 2);
        assert_eq!(loaded.endpoints.key, 1);
        assert_eq!(loaded.endpoints.license, 1);
        assert_eq!(
            fs::read_dir(config.state_file.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn missing_corrupt_and_inconsistent_state_start_at_zero() {
        let (_directory, config, clock) = setup();
        let missing = guard(&config, &clock);
        assert_eq!(missing.snapshot()["total"]["used"], json!(0));
        assert!(!config.state_file.exists());
        fs::write(&config.state_file, b"{").unwrap();
        let corrupt = guard(&config, &clock);
        assert_eq!(corrupt.snapshot()["total"]["used"], json!(0));
        corrupt.acquire("/lyrics", 0).await.unwrap();
        let repaired = guard(&config, &clock);
        assert_eq!(repaired.snapshot()["total"]["used"], json!(1));
        let mut inconsistent = Daily::new(DAY);
        inconsistent.total = 10;
        atomic_save(&config.state_file, &inconsistent).unwrap();
        let reset = guard(&config, &clock);
        assert_eq!(reset.snapshot()["total"]["used"], json!(0));
    }

    #[tokio::test]
    async fn write_failure_rejects_without_charging_or_consuming_a_lyrics_slot() {
        let (directory, mut config, clock) = setup();
        config.lyrics_rate = 1;
        let parent = directory.0.join("blocked");
        config.state_file = parent.join("quota.json");
        let guard = guard(&config, &clock);
        fs::write(&parent, b"not a directory").unwrap();
        let rejection = guard.acquire("/lyrics", 0).await.unwrap_err();
        assert_eq!(rejection.retry_after, 1);
        assert_eq!(guard.snapshot()["total"]["used"], json!(0));
        assert_eq!(guard.snapshot()["lyrics_in_window"], json!(0));
        assert!(guard.rejection("/lyrics").is_none());
        assert!(guard.inner.lock().last_sent.is_empty());
        fs::remove_file(&parent).unwrap();
        guard.acquire("/lyrics", 0).await.unwrap();
        assert_eq!(guard.snapshot()["total"]["used"], json!(1));
        assert!(guard.snapshot()["persistence_error"].is_null());
    }

    #[tokio::test]
    async fn unreadable_state_fails_closed_instead_of_overwriting_counts() {
        let (directory, mut config, clock) = setup();
        config.state_file = directory.0.clone();
        let guard = guard(&config, &clock);
        assert!(guard.acquire("/key", 0).await.is_err());
        assert_eq!(guard.snapshot()["total"]["used"], json!(0));
        assert!(!guard.snapshot()["persistence_error"].is_null());
        assert!(directory.0.is_dir());
    }

    #[tokio::test]
    async fn daily_rejection_is_read_only_and_does_not_charge() {
        let (_directory, mut config, clock) = setup();
        config.total = 100;
        let guard = guard(&config, &clock);
        seed(&guard, Endpoint::Key, 97, 0);
        for _ in 0..3 {
            assert!(guard.rejection("/status").is_some());
        }
        assert!(guard.acquire("/status", 0).await.is_err());
        assert_eq!(guard.snapshot()["total"]["used"], json!(97));
        assert!(!config.state_file.exists());
    }

    #[tokio::test]
    async fn rollover_clears_daily_counts_but_retains_rolling_lyrics_limit() {
        let (_directory, mut config, clock) = setup();
        config.lyrics_rate = 1;
        let guard = guard(&config, &clock);
        guard.acquire("/lyrics", 0).await.unwrap();
        clock.set((DAY + 1) * SECONDS_PER_DAY);
        let snapshot = guard.snapshot();
        assert_eq!(snapshot["utc_date"], json!(utc_date(DAY + 1)));
        assert_eq!(snapshot["total"]["used"], json!(0));
        assert_eq!(snapshot["lyrics_in_window"], json!(1));
        let mut state = guard.inner.lock();
        let now = Instant::now();
        assert!(matches!(
            state.rate_check(
                &config,
                "/lyrics",
                0,
                Stage::Normal,
                now,
                now + MAX_LYRICS_WAIT,
            ),
            RateDecision::Wait(_)
        ));
        assert!(!state.rollover(DAY + 1));
    }

    #[test]
    fn stale_file_resets_daily_counts_and_future_file_is_not_discarded() {
        let (_directory, config, clock) = setup();
        let mut stale = Daily::new(DAY - 1);
        assert!(stale.increment(Endpoint::Key));
        atomic_save(&config.state_file, &stale).unwrap();
        let current = guard(&config, &clock);
        assert_eq!(current.snapshot()["total"]["used"], json!(0));
        let mut future = Daily::new(DAY + 1);
        assert!(future.increment(Endpoint::Key));
        atomic_save(&config.state_file, &future).unwrap();
        let guarded = guard(&config, &clock);
        assert!(guarded.rejection("/key").is_some());
        assert_eq!(guarded.snapshot()["total"]["used"], json!(1));
        clock.set((DAY + 1) * SECONDS_PER_DAY);
        assert!(guarded.rejection("/key").is_none());
        assert_eq!(guarded.snapshot()["total"]["used"], json!(1));
    }

    #[tokio::test]
    async fn every_retry_and_fallback_admission_is_counted() {
        let (_directory, config, clock) = setup();
        let guard = guard(&config, &clock);
        // The guard charges attempts regardless of the HTTP outcome between
        // these calls. The third call represents a fallback endpoint.
        guard.acquire("/key", 0).await.unwrap();
        guard.acquire("/key", 0).await.unwrap();
        guard.acquire("/webplayback", 0).await.unwrap();
        let snapshot = guard.snapshot();
        assert_eq!(snapshot["total"]["used"], json!(3));
        assert_eq!(snapshot["endpoints"]["key"]["used"], json!(2));
        assert_eq!(snapshot["endpoints"]["webplayback"]["used"], json!(1));
    }

    #[test]
    fn canceled_queued_worker_never_counts() {
        let (_directory, config, clock) = setup();
        let guard = guard(&config, &clock);
        let active = AtomicBool::new(false);
        assert!(matches!(
            guard
                .inner
                .attempt("/lyrics", 0, Instant::now() + MAX_LYRICS_WAIT, &active),
            Decision::Canceled
        ));
        assert_eq!(guard.snapshot()["total"]["used"], json!(0));
        assert!(!config.state_file.exists());
    }

    #[tokio::test]
    async fn canceled_rolling_window_wait_does_not_count() {
        let (_directory, mut config, clock) = setup();
        config.lyrics_rate = 1;
        let guard = guard(&config, &clock);
        guard.acquire("/lyrics", 0).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), guard.acquire("/lyrics", 0),)
                .await
                .is_err()
        );
        assert_eq!(guard.snapshot()["total"]["used"], json!(1));
        assert_eq!(guard.snapshot()["lyrics_in_window"], json!(1));
        let saved: Daily = serde_json::from_slice(&fs::read(&config.state_file).unwrap()).unwrap();
        assert_eq!(saved.total, 1);
    }

    #[tokio::test]
    async fn concurrent_lyrics_waiters_cannot_over_admit() {
        let (_directory, mut config, clock) = setup();
        config.lyrics_rate = 3;
        let guard = guard(&config, &clock);
        let mut handles = Vec::new();
        for _ in 0..12 {
            let clone = guard.clone();
            handles.push(tokio::spawn(
                async move { clone.acquire("/lyrics", 0).await },
            ));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if guard.snapshot()["total"]["used"] == json!(3) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("three rolling-window slots should be admitted");
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
        assert_eq!(guard.snapshot()["total"]["used"], json!(3));
        assert_eq!(guard.snapshot()["lyrics_in_window"], json!(3));
        let saved: Daily = serde_json::from_slice(&fs::read(&config.state_file).unwrap()).unwrap();
        assert_eq!(saved.total, 3);
    }

    #[tokio::test]
    async fn counter_overflow_fails_closed_without_a_write() {
        let (_directory, config, clock) = setup();
        let guard = guard(&config, &clock);
        seed(&guard, Endpoint::Unknown, u64::MAX, 0);
        assert!(guard.acquire("/key", 0).await.is_err());
        assert_eq!(guard.snapshot()["total"]["used"], json!(u64::MAX));
        assert!(!config.state_file.exists());
    }

    #[tokio::test]
    async fn disabled_bypasses_all_checks_and_filesystem_operations() {
        let (directory, mut config, clock) = setup();
        config.enabled = false;
        config.total = 1;
        config.lyrics = 1;
        config.lyrics_rate = 1;
        config.state_file = directory.0.join("absent/nested/quota.json");
        let guard = guard(&config, &clock);
        assert!(!guard.enabled());
        for _ in 0..100 {
            guard.acquire("/lyrics", 1).await.unwrap();
        }
        assert!(guard.rejection("/lyrics").is_none());
        assert_eq!(guard.snapshot()["total"]["used"], json!(0));
        assert!(!directory.0.join("absent").exists());
        // A corrupt existing file must also remain untouched.
        fs::write(directory.0.join("existing.json"), b"untouched").unwrap();
        config.state_file = directory.0.join("existing.json");
        let second = QuotaGuard::new(&config);
        second.acquire("/lyrics", 0).await.unwrap();
        assert_eq!(fs::read(&config.state_file).unwrap(), b"untouched");
    }
}
