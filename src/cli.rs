use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;

use crate::state::Config;

#[derive(Parser, Debug, Clone)]
#[command(name = "fantastic", author, version, about = "Apple Music FairPlay HLS decryption in the browser")]
pub struct Cli {
    /// Listen address (e.g. 0.0.0.0:8888 or 127.0.0.1:8888)
    #[arg(short, long, default_value = "0.0.0.0:8888")]
    pub listen: String,

    /// Optional port override (overrides port in listen address if specified)
    #[arg(short, long)]
    pub port: Option<u16>,

    /// URL of wrapper-lite key server. With --local-wrapper-only, the address
    /// pre-filled in the page instead (users can change it)
    #[arg(short, long, env = "FANTASTIC_WRAPPER_URL", hide_env_values = true, default_value = "http://127.0.0.1:12340")]
    pub wrapper_url: String,

    /// Do not relay wrapper-lite requests: pages only use a wrapper-lite the browser
    /// connects to directly (Settings > wrapper-lite > Local), like a serverless deployment
    /// without FANTASTIC_WRAPPER_URL. --wrapper-url / --wrapper-rate / --wrapper-concurrency
    /// become the page defaults; --wrapper-auth is not used
    #[arg(long)]
    pub local_wrapper_only: bool,

    /// Note shown above the local wrapper-lite settings in the page, e.g. where to get a
    /// token for a public wrapper-lite. URLs in it become links
    #[arg(long, env = "FANTASTIC_WRAPPER_HINT")]
    pub wrapper_hint: Option<String>,

    /// Max requests per second sent to wrapper-lite (any 1-second window); 0 = unlimited
    #[arg(long, default_value_t = 24)]
    pub wrapper_rate: u32,

    /// Max concurrent requests to wrapper-lite; 0 = unlimited
    #[arg(long, default_value_t = 24)]
    pub wrapper_concurrency: usize,

    /// Disable fallback quota checks, persistence and the fallback lyrics send cap
    #[arg(long)]
    pub quota_disable: bool,

    /// Persistent UTC-day fallback wrapper counters; mount outside ephemeral deployment storage
    #[arg(long, default_value = "wrapper-quota.json")]
    pub quota_state_file: std::path::PathBuf,

    /// Fraction of each nominal quota available to the guard (0 < safety <= 1)
    #[arg(long, default_value_t = 0.9)]
    pub quota_safety: f64,

    /// Daily total fallback wrapper request cap; 0 disables it
    #[arg(long, default_value_t = 15000)]
    pub quota_total: u64,

    /// Daily fallback /key request cap; 0 disables this endpoint budget
    #[arg(long, default_value_t = 4500)]
    pub quota_key: u64,

    /// Daily fallback /license request cap; 0 disables this endpoint budget
    #[arg(long, default_value_t = 900)]
    pub quota_license: u64,

    /// Daily fallback /lyrics request cap; 0 disables this endpoint budget
    #[arg(long, default_value_t = 2400)]
    pub quota_lyrics: u64,

    /// Daily fallback /m3u8 request cap; 0 disables this endpoint budget
    #[arg(long, default_value_t = 12000)]
    pub quota_m3u8: u64,

    /// Daily fallback /status request cap; 0 disables this endpoint budget
    #[arg(long, default_value_t = 9000)]
    pub quota_status: u64,

    /// Fallback /lyrics sends per rolling minute across all clients; excess waits up to 2 s, then 429; 0 disables it
    #[arg(long, default_value_t = 10)]
    pub lyrics_rate: u32,

    /// Authorization header for wrapper-lite requests. A bare token is sent as
    /// "Bearer <token>"; a value with a scheme ("Bearer ...", "Basic ...") is sent as is.
    /// Not sent by default
    #[arg(long, env = "FANTASTIC_WRAPPER_AUTH", hide_env_values = true)]
    pub wrapper_auth: Option<String>,

    /// 优先 wrapper 请求失败时使用的兜底地址；不设置则关闭兜底
    #[arg(long, env = "FANTASTIC_WRAPPER_FALLBACK_URL", hide_env_values = true)]
    pub wrapper_fallback_url: Option<String>,

    /// 兜底 wrapper 的 Authorization，规则同 --wrapper-auth；不继承优先服务的凭据
    #[arg(long, env = "FANTASTIC_WRAPPER_FALLBACK_AUTH", hide_env_values = true)]
    pub wrapper_fallback_auth: Option<String>,

    /// 兜底 wrapper 请求专用的出站代理（HTTP 或 SOCKS5），主 wrapper 客户端与其它请求保持直连
    #[arg(long, env = "FANTASTIC_WRAPPER_FALLBACK_PROXY", hide_env_values = true)]
    pub wrapper_fallback_proxy: Option<String>,

    /// 兜底 wrapper 每秒请求上限，0 表示不限
    #[arg(long, default_value_t = 1)]
    pub wrapper_fallback_rate: u32,

    /// 兜底 wrapper 同时请求上限，0 表示不限
    #[arg(long, default_value_t = 1)]
    pub wrapper_fallback_concurrency: usize,

    /// HTTP API address of AMLL TTML DB. The browser connects directly to it to fetch
    /// lyrics when the page lyrics source is set to the AMLL lyrics library
    #[arg(long, env = "FANTASTIC_AMLL_API", default_value = "https://api.amll.dev")]
    pub amll_api: String,

    /// Server-only QQ API base URL (e.g. https://example.invalid/api/web)
    #[arg(long, env = "FANTASTIC_QQ_API", hide_env_values = true)]
    pub qq_api: Option<String>,

    /// Server-only outbound proxy for QQ API and media requests (HTTP or SOCKS5)
    #[arg(long, env = "FANTASTIC_QQ_PROXY", hide_env_values = true)]
    pub qq_proxy: Option<String>,

    /// 服务端 QQ 播放 / 下载的音频 CDN 策略：auto 按 CF-IPCountry 分配，
    /// 空值或 "off" 保留上游域名，其他值固定为目标域名
    #[arg(
        long,
        env = "FANTASTIC_QQ_CDN",
        default_value = "auto"
    )]
    pub qq_cdn: String,

    /// Server-only NCM cookie string or bare MUSIC_U value; empty uses anonymous access
    #[arg(long, env = "FANTASTIC_NCM_COOKIE", hide_env_values = true)]
    pub ncm_cookie: Option<String>,

    /// Max wrapper-lite requests relayed per client IP in any 60 seconds (/status not
    /// counted); further requests get HTTP 429 with Retry-After. 0 = unlimited
    #[arg(long, default_value_t = 0)]
    pub client_rate: u32,

    /// Max wrapper-lite requests relayed at once per client IP (/status not counted);
    /// further requests wait, so one visitor's burst cannot hold every
    /// --wrapper-concurrency permit. 0 = unlimited
    #[arg(long, default_value_t = 0)]
    pub client_concurrency: usize,

    /// Serve only the amp-api proxy (/amp/*, /station/*, /amp/health): no pages, no static
    /// assets, no wrapper-lite relay. For amp proxy cluster nodes behind a reverse proxy that
    /// routes those paths to them; uses less memory (assets are never loaded or compressed)
    #[arg(long)]
    pub amp_only: bool,

    /// Send amp-api / station requests to Apple (and the developer token scrape) through
    /// this proxy: http://, https://, socks5:// or socks5h:// (DNS via the proxy) URL,
    /// optionally with user:pass@. Apple rate-limits by IP, so this moves them to another IP.
    /// Default: direct
    #[arg(long, env = "AM_HOOK_AMP_PROXY", hide_env_values = true)]
    pub amp_proxy: Option<String>,

    /// Max amp-api proxy requests (/amp/*, /station/*; cache hits included) per client IP
    /// in any 60 seconds; further requests get HTTP 429 with Retry-After. Apple rate-limits
    /// this server's IP as a whole, so one visitor's flood would otherwise hit everyone.
    /// 0 = unlimited
    #[arg(long, default_value_t = 0)]
    pub amp_client_rate: u32,

    /// Max amp-api proxy requests handled at once per client IP; further requests wait.
    /// 0 = unlimited
    #[arg(long, default_value_t = 0)]
    pub amp_client_concurrency: usize,

    /// Request header holding the client IP, set by the reverse proxy in front
    /// (e.g. X-Real-IP, CF-Connecting-IP; the first entry of a list is used).
    /// Only set it when every request passes through that proxy, otherwise clients can
    /// spoof it. Default: the TCP peer address
    #[arg(long)]
    pub client_ip_header: Option<String>,

    /// Seconds between keep-alive requests that keep the amp-api (catalog / search)
    /// connection warm while idle; 0 disables them
    #[arg(long, default_value_t = 30)]
    pub amp_keepalive: u64,

    /// amp-api response cache capacity in megabytes; 0 disables caching
    /// (identical concurrent requests are still merged)
    #[arg(long, default_value_t = 32)]
    pub amp_cache_mb: usize,

    /// Check for updates on startup
    #[arg(long)]
    pub check_update: bool,

    /// Automatically download and install updates if available
    #[arg(long)]
    pub auto_update: bool,
}

impl Cli {
    pub fn resolve_listen_addr(&self) -> Result<SocketAddr, String> {
        let mut addr: SocketAddr = self
            .listen
            .parse()
            .map_err(|e| format!("Invalid listen address '{}': {e}", self.listen))?;
        if let Some(port) = self.port {
            addr.set_port(port);
        }
        Ok(addr)
    }

    pub fn config(&self) -> Result<Config, String> {
        if !self.quota_safety.is_finite() || self.quota_safety <= 0.0 || self.quota_safety > 1.0 {
            return Err(
                "Invalid --quota-safety: expected a finite value greater than 0 and at most 1"
                    .into(),
            );
        }
        if self.quota_state_file.as_os_str().is_empty() {
            return Err("Invalid --quota-state-file: path must not be empty".into());
        }
        crate::qq::outbound_proxy(self.qq_proxy.as_deref())?;
        // 兜底代理与 QQ 代理共用同一套解析 / 校验；即便未设置兜底地址也照常校验（与 QQ 代理一致），
        // 非法配置启动即报错退出
        let wrapper_fallback_proxy = crate::qq::parse_outbound_proxy(
            self.wrapper_fallback_proxy.as_deref(),
            "wrapper fallback",
        )?;
        let wrapper_auth = match &self.wrapper_auth {
            Some(raw) => crate::wrapper::normalize_authorization(raw)?,
            None => None,
        };
        let wrapper_fallback = match self.wrapper_fallback_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => Some(crate::state::WrapperFallbackConfig {
                url: url.trim_end_matches('/').to_owned(),
                auth: self.wrapper_fallback_auth.as_deref().map(crate::wrapper::normalize_authorization).transpose()?.flatten(),
                proxy: wrapper_fallback_proxy,
                rate: self.wrapper_fallback_rate,
                concurrency: self.wrapper_fallback_concurrency,
            }),
            None => None,
        };
        Ok(Config {
            wrapper_url: self.wrapper_url.trim_end_matches('/').to_string(),
            amll_api: self.amll_api.trim_end_matches('/').to_string(),
            qq_api: self.qq_api.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|s| s.trim_end_matches('/').to_owned()),
            qq_cdn: crate::qq::CdnMode::from_cli(&self.qq_cdn),
            amp_keepalive: Duration::from_secs(self.amp_keepalive),
            amp_cache_mb: self.amp_cache_mb,
            wrapper_rate: self.wrapper_rate,
            wrapper_concurrency: self.wrapper_concurrency,
            quota: crate::quota::QuotaConfig {
                enabled: !self.quota_disable && !self.local_wrapper_only && !self.amp_only,
                state_file: self.quota_state_file.clone(),
                safety: self.quota_safety,
                total: self.quota_total,
                key: self.quota_key,
                license: self.quota_license,
                lyrics: self.quota_lyrics,
                m3u8: self.quota_m3u8,
                status: self.quota_status,
                lyrics_rate: self.lyrics_rate,
            },
            wrapper_auth,
            wrapper_fallback,
            wrapper_relay: !self.local_wrapper_only && !self.amp_only,
            amp_only: self.amp_only,
            wrapper_hint: self.wrapper_hint.as_deref().map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned),
            client_rate: self.client_rate,
            client_concurrency: self.client_concurrency,
            amp_proxy: match self.amp_proxy.as_deref().map(str::trim) {
                Some(raw) if !raw.is_empty() => Some(crate::amp::parse_proxy(raw)?),
                _ => None,
            },
            amp_client_rate: self.amp_client_rate,
            amp_client_concurrency: self.amp_client_concurrency,
            client_ip_header: match &self.client_ip_header {
                Some(raw) => crate::limit::parse_ip_header(raw)?,
                None => None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn quota_defaults_match_sponsor_limits() {
        let config = Cli::try_parse_from(["fantastic"])
            .unwrap()
            .config()
            .unwrap();
        let quota = config.quota;
        assert!(quota.enabled);
        assert_eq!(
            quota.state_file,
            std::path::PathBuf::from("wrapper-quota.json")
        );
        assert_eq!(quota.safety, 0.9);
        assert_eq!((quota.total, quota.key, quota.license), (15000, 4500, 900));
        assert_eq!(
            (quota.lyrics, quota.m3u8, quota.status, quota.lyrics_rate),
            (2400, 12000, 9000, 10)
        );
    }

    #[test]
    fn quota_flags_support_overrides_and_explicit_disable() {
        let config = Cli::try_parse_from([
            "fantastic",
            "--quota-state-file",
            "state/quota.json",
            "--quota-safety",
            "0.75",
            "--quota-total",
            "1000",
            "--quota-key",
            "300",
            "--quota-license",
            "100",
            "--quota-lyrics",
            "0",
            "--quota-m3u8",
            "800",
            "--quota-status",
            "200",
            "--lyrics-rate",
            "3",
            "--quota-disable",
        ])
        .unwrap()
        .config()
        .unwrap();
        let q = config.quota;
        assert!(!q.enabled);
        assert_eq!(q.state_file, std::path::PathBuf::from("state/quota.json"));
        assert_eq!(q.safety, 0.75);
        assert_eq!((q.total, q.key, q.license), (1000, 300, 100));
        assert_eq!(
            (q.lyrics, q.m3u8, q.status, q.lyrics_rate),
            (0, 800, 200, 3)
        );
        for flag in ["--local-wrapper-only", "--amp-only"] {
            assert!(
                !Cli::try_parse_from(["fantastic", flag])
                    .unwrap()
                    .config()
                    .unwrap()
                    .quota
                    .enabled
            );
        }
    }

    #[test]
    fn quota_safety_rejects_invalid_values() {
        for value in ["0", "-0.1", "1.01", "NaN", "inf"] {
            let cli =
                Cli::try_parse_from(["fantastic", &format!("--quota-safety={value}")]).unwrap();
            assert!(cli.config().err().unwrap().contains("--quota-safety"));
        }
        assert!(Cli::try_parse_from(["fantastic", "--quota-state-file="]).is_err());
        let mut cli = Cli::try_parse_from(["fantastic"]).unwrap();
        cli.quota_state_file = std::path::PathBuf::new();
        assert!(cli.config().err().unwrap().contains("--quota-state-file"));
    }

    #[test]
    fn wrapper_fallback_config_has_independent_auth_and_limits() {
        let matches = Cli::command()
            .mut_arg("wrapper_fallback_auth", |arg| arg.env(None::<&str>))
            .try_get_matches_from([
                "fantastic",
                "--wrapper-url",
                "http://127.0.0.1:12340/",
                "--wrapper-auth",
                "private-token",
                "--wrapper-fallback-url",
                " https://public.test/base/ ",
            ])
            .unwrap();
        let mut cli = Cli::from_arg_matches(&matches).unwrap();
        let config = cli.config().unwrap();
        assert_eq!(config.wrapper_url, "http://127.0.0.1:12340");
        assert_eq!(config.wrapper_auth.as_deref(), Some("Bearer private-token"));
        let fallback = config.wrapper_fallback.unwrap();
        assert_eq!(fallback.url, "https://public.test/base");
        assert!(fallback.auth.is_none());
        assert_eq!((fallback.rate, fallback.concurrency), (1, 1));
        cli.wrapper_fallback_auth = Some("public-token".into());
        assert_eq!(cli.config().unwrap().wrapper_fallback.unwrap().auth.as_deref(), Some("Bearer public-token"));
        cli.wrapper_fallback_auth = Some("bad\nheader".into());
        assert!(cli.config().is_err());
        cli.wrapper_fallback_url = Some(" ".into());
        assert!(cli.config().unwrap().wrapper_fallback.is_none());
    }

    #[test]
    fn wrapper_fallback_proxy_enters_config_and_invalid_values_fail() {
        let matches = Cli::command()
            .mut_arg("wrapper_fallback_proxy", |arg| arg.env(None::<&str>))
            .try_get_matches_from([
                "fantastic",
                "--wrapper-fallback-url",
                "https://public.test/base",
                "--wrapper-fallback-proxy",
                "socks5h://127.0.0.1:1082",
            ])
            .unwrap();
        let mut cli = Cli::from_arg_matches(&matches).unwrap();
        // 配置里存的是规范化后的 URL：非特殊 scheme（socks5h）保持原样，http 补出根路径
        assert_eq!(
            cli.config().unwrap().wrapper_fallback.unwrap().proxy.as_deref(),
            Some("socks5h://127.0.0.1:1082")
        );
        cli.wrapper_fallback_proxy = Some("http://127.0.0.1:1082".into());
        assert_eq!(
            cli.config().unwrap().wrapper_fallback.unwrap().proxy.as_deref(),
            Some("http://127.0.0.1:1082/")
        );
        // 留空视为未设置
        cli.wrapper_fallback_proxy = Some("  ".into());
        assert!(cli.config().unwrap().wrapper_fallback.unwrap().proxy.is_none());
        // 非法 URL 启动即报错：错误信息区分参数来源，且不含代理地址本身
        for invalid in ["http://[", "unsupported://127.0.0.1:1082"] {
            cli.wrapper_fallback_proxy = Some(invalid.into());
            let error = cli.config().err().unwrap();
            assert!(error.contains("wrapper fallback proxy"), "{invalid}: {error}");
            assert!(!error.contains("127.0.0.1"), "{invalid} 的错误信息不应包含代理地址: {error}");
        }
    }

    #[test]
    fn wrapper_fallback_proxy_environment_is_parsed_and_cli_takes_precedence() {
        use clap::Parser;
        const PROXY: &str = "socks5h://127.0.0.1:1082";
        const CHILD: &str = "FANTASTIC_WRAPPER_FALLBACK_PROXY_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let cli = Cli::try_parse_from([
                "fantastic",
                "--wrapper-fallback-url",
                "https://public.test/base",
            ])
            .unwrap();
            assert_eq!(cli.wrapper_fallback_proxy.as_deref(), Some(PROXY));
            assert_eq!(
                cli.config().unwrap().wrapper_fallback.unwrap().proxy.as_deref(),
                Some(PROXY)
            );
            let cli = Cli::try_parse_from([
                "fantastic",
                "--wrapper-fallback-url",
                "https://public.test/base",
                "--wrapper-fallback-proxy",
                "http://127.0.0.1:1083",
            ])
            .unwrap();
            assert_eq!(
                cli.config().unwrap().wrapper_fallback.unwrap().proxy.as_deref(),
                Some("http://127.0.0.1:1083/")
            );
            // hide_env_values：帮助文本只显示变量名，不显示当前值
            let help = Cli::command().render_long_help().to_string();
            assert!(help.contains("FANTASTIC_WRAPPER_FALLBACK_PROXY"));
            assert!(!help.contains(PROXY));
            return;
        }
        // 用子进程改环境，其他测试永远看不到被改过的环境变量
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::wrapper_fallback_proxy_environment_is_parsed_and_cli_takes_precedence",
            ])
            .env(CHILD, "1")
            .env("FANTASTIC_WRAPPER_FALLBACK_PROXY", PROXY)
            .env_remove("FANTASTIC_WRAPPER_URL")
            .env_remove("FANTASTIC_WRAPPER_AUTH")
            .env_remove("FANTASTIC_WRAPPER_FALLBACK_URL")
            .env_remove("FANTASTIC_WRAPPER_FALLBACK_AUTH")
            .env_remove("FANTASTIC_QQ_API")
            .env_remove("FANTASTIC_QQ_PROXY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
