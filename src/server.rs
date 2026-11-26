use crate::config::{Config, RuleConfig};
use crate::dns;
use crate::upstream::Upstream;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

pub struct Ctx {
    upstreams: Vec<Upstream>,
    /// 域名分流规则（已解析为上游索引）：按顺序匹配，首条命中生效
    rules: Vec<(Vec<String>, Vec<usize>)>,
    retry_on_empty_answer: bool,
    retry_on_nxdomain: bool,
}

pub async fn run(cfg: Config) -> Result<()> {
    let mut upstreams = Vec::with_capacity(cfg.upstreams.len());
    for (i, u) in cfg.upstreams.iter().enumerate() {
        let up = Upstream::build(u).context(format!("初始化第 {} 个上游失败", i + 1))?;
        tracing::info!("上游 #{}: {}（超时 {:?}）", i + 1, up.name, up.timeout);
        upstreams.push(up);
    }

    let ctx = Arc::new(Ctx {
        rules: build_rules(&upstreams, &cfg.rules)?,
        upstreams,
        retry_on_empty_answer: cfg.server.retry_on_empty_answer,
        retry_on_nxdomain: cfg.server.retry_on_nxdomain,
    });

    let addr = &cfg.server.listen;
    let udp = Arc::new(UdpSocket::bind(addr).await.context(format!("绑定 UDP {addr} 失败"))?);
    let tcp = TcpListener::bind(addr).await.context(format!("绑定 TCP {addr} 失败"))?;
    tracing::info!("DNS 服务已启动，监听 {addr}（UDP + TCP）");

    // Ctrl+C 优雅退出
    tokio::spawn(async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("收到退出信号");
        std::process::exit(0);
    });

    let udp_ctx = ctx.clone();
    let udp_task = async move {
        let mut buf = vec![0u8; 65535];
        loop {
            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                continue;
            };
            let packet = buf[..n].to_vec();
            let sock = udp.clone();
            let ctx = udp_ctx.clone();
            tokio::spawn(async move {
                if let Some(resp) = handle(&ctx, &packet).await {
                    let _ = sock.send_to(&resp, peer).await;
                }
            });
        }
    };

    let tcp_ctx = ctx.clone();
    let tcp_task = async move {
        loop {
            let Ok((stream, _peer)) = tcp.accept().await else {
                continue;
            };
            let ctx = tcp_ctx.clone();
            tokio::spawn(async move {
                let _ = handle_tcp_conn(ctx, stream).await;
            });
        }
    };

    // 可选的 DoH（RFC 8484）服务端，与 UDP/TCP 共用同一转发核心
    if let Some(doh_cfg) = cfg.server.doh.clone() {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::doh_server::run(ctx, &doh_cfg).await {
                tracing::error!("DoH 服务异常退出：{e:#}");
            }
        });
    }

    tokio::join!(udp_task, tcp_task);
    Ok(())
}

async fn handle_tcp_conn(
    ctx: Arc<Ctx>,
    mut stream: tokio::net::TcpStream,
) -> Result<()> {
    loop {
        // DNS over TCP：2 字节大端长度前缀
        let mut len_buf = [0u8; 2];
        if stream.read_exact(&mut len_buf).await? == 0 {
            break;
        }
        let n = u16::from_be_bytes(len_buf) as usize;
        let mut query = vec![0u8; n];
        stream.read_exact(&mut query).await?;

        if let Some(resp) = handle(&ctx, &query).await {
            stream.write_all(&(resp.len() as u16).to_be_bytes()).await?;
            stream.write_all(&resp).await?;
        }
    }
    Ok(())
}

/// 把配置中的分流规则解析为 (域名后缀列表, 上游索引列表)
fn build_rules(upstreams: &[Upstream], cfg_rules: &[RuleConfig]) -> Result<Vec<(Vec<String>, Vec<usize>)>> {
    let by_name: HashMap<&str, usize> = upstreams
        .iter()
        .enumerate()
        .map(|(i, u)| (u.name.as_str(), i))
        .collect();
    let mut rules = Vec::with_capacity(cfg_rules.len());
    for (ri, r) in cfg_rules.iter().enumerate() {
        let mut idxs = Vec::with_capacity(r.upstreams.len());
        for n in &r.upstreams {
            let i = by_name[n.as_str()]; // load() 已校验存在性
            if !idxs.contains(&i) {
                idxs.push(i);
            }
        }
        let pats = r.domains.iter().map(|d| normalize_pattern(d)).collect();
        tracing::info!(
            "分流规则 #{}：{} → 仅使用 {}",
            ri + 1,
            r.domains.join(", "),
            idxs.iter().map(|&i| upstreams[i].name.as_str()).collect::<Vec<_>>().join(", ")
        );
        rules.push((pats, idxs));
    }
    Ok(rules)
}

/// 归一化域名模式：去 "*." 前缀、去首尾 "."、转小写
fn normalize_pattern(p: &str) -> String {
    let s = p.trim().to_ascii_lowercase();
    let s = s.strip_prefix("*.").unwrap_or(&s);
    s.trim_matches('.').to_string()
}

/// 后缀匹配：域名等于模式本身，或以 ".模式" 结尾（任意层级子域名）
fn domain_matches(domain: &str, pattern: &str) -> bool {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    d == pattern || d.ends_with(&format!(".{pattern}"))
}

/// 核心逻辑：按优先级依次尝试上游，成功即返回；
/// 失败（网络错误/超时）或按配置判定为“无结果”时尝试下一个。
/// 全部失败则回 SERVFAIL。
/// UDP/TCP 监听与 DoH 服务端（`crate::doh_server`）共用此入口。
pub(crate) async fn handle(ctx: &Ctx, query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 || dns::is_response(query) {
        return None; // 非法报文或应答报文，直接忽略
    }
    let id = dns::header_id(query);
    let qtype = dns::question_type(query)
        .map(dns::qtype_name)
        .unwrap_or_else(|| "?".into());
    let name = dns::question_name(query);
    let label = format!("{name}/{qtype}");

    // 记录"合法的空应答"（NODATA）。当所有上游都没给出有效答案、
    // 但至少有上游返回了这种否定应答时，应把它返回给客户端而不是 SERVFAIL
    let mut nodata: Option<Vec<u8>> = None;

    // 域名分流：首条命中规则仅使用其指定上游（按规则内顺序），否则使用全部上游
    let hit_rule = ctx
        .rules
        .iter()
        .find(|(pats, _)| pats.iter().any(|p| domain_matches(&name, p)));
    let candidates: Vec<usize> = match hit_rule {
        Some((_, idxs)) => {
            tracing::debug!("[{label}] 命中域名分流规则，仅尝试 {} 个指定上游", idxs.len());
            idxs.clone()
        }
        None => (0..ctx.upstreams.len()).collect(),
    };

    for &i in &candidates {
        let up = &ctx.upstreams[i];
        match up.query(query, id).await {
            Ok(resp) => {
                let rcode = dns::rcode(&resp);
                let ancount = dns::answer_count(&resp);

                let retry = match rcode {
                    dns::RCODE_FORMERR
                    | dns::RCODE_SERVFAIL
                    | dns::RCODE_NOTIMP
                    | dns::RCODE_REFUSED => true,
                    dns::RCODE_NXDOMAIN => ctx.retry_on_nxdomain,
                    0 => {
                        if ancount == 0 {
                            // NOERROR + 无记录是合法的否定应答，留作兜底
                            nodata.get_or_insert_with(|| resp.clone());
                            ctx.retry_on_empty_answer
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if retry {
                    tracing::warn!(
                        "[{label}] 上游 {} 返回不可用结果（rcode={rcode}, ancount={ancount}），尝试下一个上游",
                        up.name
                    );
                    continue;
                }
                tracing::info!("[{label}] 由 {} 解析成功（{} 字节）", up.name, resp.len());
                return Some(resp);
            }
            Err(e) => {
                tracing::warn!("[{label}] 上游 {} 失败：{e}", up.name);
            }
        }
    }

    if let Some(resp) = nodata {
        tracing::info!("[{label}] 所有上游均为空应答（NODATA），返回该否定应答（{} 字节）", resp.len());
        return Some(resp);
    }

    tracing::error!("[{label}] 所有上游均失败，返回 SERVFAIL");
    dns::servfail_response(query)
}
