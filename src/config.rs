use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;

#[derive(Deserialize, Debug)]
pub struct Config {
    pub server: ServerConfig,
    /// 上游 DNS 列表，按配置顺序作为优先级，依次尝试
    pub upstreams: Vec<UpstreamConfig>,
    /// 可选：域名分流规则，按顺序匹配，首条命中的规则生效
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
}

#[derive(Deserialize, Debug)]
pub struct RuleConfig {
    /// 域名后缀列表："tp-link.com" 与 "*.tp-link.com" 等价，
    /// 匹配该域名本身及其任意层级子域名
    pub domains: Vec<String>,
    /// 命中后仅使用这些上游解析（引用上游的 name 字段，按书写顺序作为优先级）
    pub upstreams: Vec<String>,
}

#[derive(Deserialize, Debug)]
pub struct ServerConfig {
    /// 本服务监听地址，如 "0.0.0.0:53"
    pub listen: String,
    /// 上游返回 NOERROR 但应答记录数为 0 时，是否继续尝试下一个上游。
    /// 默认 true（视为“无结果”）
    #[serde(default = "default_true")]
    pub retry_on_empty_answer: bool,
    /// 上游返回 NXDOMAIN 时，是否继续尝试下一个上游。默认 false
    #[serde(default)]
    pub retry_on_nxdomain: bool,
    /// 可选：DoH（RFC 8484）服务端。不配置则不启动
    #[serde(default)]
    pub doh: Option<DohConfig>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct DohConfig {
    /// DoH HTTP(S) 监听地址，如 "0.0.0.0:5380"
    pub listen: String,
    /// DoH 请求路径，默认 "/dns-query"（须以 / 开头）
    #[serde(default = "default_doh_path")]
    pub path: String,
    /// 可选：TLS 证书文件（PEM 格式，如 server.crt）。与 key 同时配置后启用 HTTPS
    #[serde(default)]
    pub cert: Option<String>,
    /// 可选：TLS 私钥文件（PEM 格式，如 server.key）。与 cert 同时配置后启用 HTTPS
    #[serde(default)]
    pub key: Option<String>,
}

fn default_doh_path() -> String {
    "/dns-query".to_string()
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum UpstreamConfig {
    Udp {
        addr: String,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
        /// 可选：上游名称，供分流规则引用；未配置则默认为 "udp:<addr>"
        #[serde(default)]
        name: Option<String>,
    },
    Tcp {
        addr: String,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
        /// 可选：上游名称，供分流规则引用；未配置则默认为 "tcp:<addr>"
        #[serde(default)]
        name: Option<String>,
    },
    DoH {
        url: String,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
        /// 可选：上游名称，供分流规则引用；未配置则默认为 "doh:<url>"
        #[serde(default)]
        name: Option<String>,
    },
}

fn default_true() -> bool {
    true
}

fn default_timeout() -> u64 {
    2000
}

pub fn load(path: &str) -> Result<Config> {
    let raw = fs::read_to_string(path).with_context(|| format!("读取配置文件 {path} 失败"))?;
    let cfg: Config = toml::from_str(&raw).context("解析配置文件失败")?;
    if cfg.upstreams.is_empty() {
        anyhow::bail!("配置文件中至少需要一个上游 DNS 服务器");
    }
    if let Some(doh) = &cfg.server.doh {
        if !doh.path.starts_with('/') {
            anyhow::bail!("server.doh.path 必须以 / 开头，当前为 \"{}\"", doh.path);
        }
        if doh.cert.is_some() != doh.key.is_some() {
            anyhow::bail!("server.doh.cert 与 server.doh.key 必须同时配置才能启用 HTTPS");
        }
    }
    // 上游名称唯一性校验（供分流规则引用）
    let mut seen = std::collections::HashSet::new();
    for u in &cfg.upstreams {
        if !seen.insert(u.ref_name()) {
            anyhow::bail!("上游名称 \"{}\" 重复，分流规则引用要求名称唯一", u.ref_name());
        }
    }
    // 分流规则引用的上游名称必须存在
    for (i, r) in cfg.rules.iter().enumerate() {
        if r.domains.is_empty() || r.upstreams.is_empty() {
            anyhow::bail!("分流规则 #{} 的 domains 与 upstreams 均不能为空", i + 1);
        }
        for n in &r.upstreams {
            if !seen.contains(n) {
                anyhow::bail!(
                    "分流规则 #{} 引用了不存在的上游名称 \"{}\"（可用名称：{:?}）",
                    i + 1,
                    n,
                    seen
                );
            }
        }
    }
    Ok(cfg)
}

impl UpstreamConfig {
    /// 该上游的引用名称：显式配置的 name，否则按类型与地址生成
    pub fn ref_name(&self) -> String {
        match self {
            Self::Udp { addr, name, .. } => name.clone().unwrap_or_else(|| format!("udp:{addr}")),
            Self::Tcp { addr, name, .. } => name.clone().unwrap_or_else(|| format!("tcp:{addr}")),
            Self::DoH { url, name, .. } => name.clone().unwrap_or_else(|| format!("doh:{url}")),
        }
    }
}
