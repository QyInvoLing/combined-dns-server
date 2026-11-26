//! 内置 DoH（RFC 8484）服务端。
//!
//! - GET  `{path}?dns=<base64url 编码的查询报文>`
//! - POST `{path}`，Content-Type: application/dns-message，正文为查询报文
//!
//! 为避免引入重量级 HTTP 框架，这里在 tokio TCP 之上实现了一个仅覆盖
//! DoH 所需场景的最小 HTTP/1.1 解析器（请求行 + 少数头部 + Content-Length 正文），
//! 并支持 keep-alive。
//!
//! 配置了 `cert` + `key` 时直接提供 HTTPS（TLS，rustls/ring）；
//! 未配置则为明文 HTTP，生产环境也可置于 TLS 反向代理之后。

use crate::config::DohConfig;
use crate::server::{handle, Ctx};
use anyhow::{bail, Context as _, Result};
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// 单个 DNS 报文的最大长度（RFC 8484 规定 DNS message 最大 65535 字节）
const MAX_WIRE: usize = 65535;
/// 请求头最大字节数（GET 的 dns 参数会出现在请求行中，需留足余量）
const MAX_HEADER: usize = 128 * 1024;
/// 读取请求的空闲超时
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub async fn run(ctx: Arc<Ctx>, cfg: &DohConfig) -> Result<()> {
    // cert + key 同时配置时启用 TLS
    let tls = match (&cfg.cert, &cfg.key) {
        (Some(cert_path), Some(key_path)) => {
            let acceptor = build_tls_acceptor(cert_path, key_path)?;
            tracing::info!("DoH 服务已启用 HTTPS（证书 {cert_path}）");
            Some(acceptor)
        }
        _ => None,
    };

    let listener = TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("绑定 DoH {} 失败", cfg.listen))?;
    let scheme = if tls.is_some() { "HTTPS" } else { "HTTP" };
    tracing::info!(
        "DoH 服务已启动，监听 {}{}（{scheme}）",
        cfg.listen,
        cfg.path
    );

    let path = cfg.path.clone();
    loop {
        let Ok((stream, _peer)) = listener.accept().await else {
            continue;
        };
        let ctx = ctx.clone();
        let path = path.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            match tls {
                Some(acceptor) => {
                    let Ok(tls_stream) = acceptor.accept(stream).await else {
                        tracing::debug!("TLS 握手失败（客户端中断或证书不被信任）");
                        return;
                    };
                    let _ = handle_conn(ctx, path, tls_stream).await;
                }
                None => {
                    let _ = handle_conn(ctx, path, stream).await;
                }
            }
        });
    }
}

fn build_tls_acceptor(cert_path: &str, key_path: &str) -> Result<TlsAcceptor> {
    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;
    let tls_cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("TLS 证书与私钥不匹配或无效")?;
    Ok(TlsAcceptor::from(Arc::new(tls_cfg)))
}

fn load_certs(path: &str) -> Result<Vec<CertificateDer<'static>>> {
    let f = std::fs::File::open(path).with_context(|| format!("读取证书文件 {path} 失败"))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::BufReader::new(f))
        .collect::<std::result::Result<_, _>>()
        .context(format!("解析证书文件 {path} 失败（需 PEM 格式的 .crt/.pem）"))?;
    if certs.is_empty() {
        bail!("证书文件 {path} 中没有找到任何证书");
    }
    Ok(certs)
}

fn load_key(path: &str) -> Result<PrivateKeyDer<'static>> {
    let f = std::fs::File::open(path).with_context(|| format!("读取私钥文件 {path} 失败"))?;
    rustls_pemfile::private_key(&mut std::io::BufReader::new(f))
        .context(format!("解析私钥文件 {path} 失败（需 PEM 格式的 .key/.pem）"))?
        .ok_or_else(|| anyhow::anyhow!("私钥文件 {path} 中没有找到私钥"))
}

async fn handle_conn<S>(
    ctx: Arc<Ctx>,
    path: String,
    mut stream: S,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let (req, body) = match read_request(&mut stream).await {
            ReadOutcome::Closed => return Ok(()),
            ReadOutcome::Malformed(status) => {
                write_response(&mut stream, status, "text/plain", &[],
                    format!("{status} 错误：请求格式非法\r\n").into_bytes(), false).await?;
                return Ok(());
            }
            ReadOutcome::Request(req, body) => (req, body),
        };

        let (status, content_type, extra_headers, resp_body) =
            process(&ctx, &path, &req, body).await;
        write_response(&mut stream, status, content_type, &extra_headers, resp_body, req.keep_alive)
            .await?;
        if !req.keep_alive {
            return Ok(());
        }
    }
}

struct Request {
    method: String,
    target: String,
    content_length: Option<usize>,
    content_type: String,
    keep_alive: bool,
}

enum ReadOutcome {
    /// 对端在空闲超时前未发送任何字节（正常关闭）
    Closed,
    /// 请求非法（携带建议返回的 HTTP 状态码）
    Malformed(u16),
    Request(Request, Vec<u8>),
}

/// 读取并解析一个 HTTP/1.1 请求（头部 + Content-Length 正文）
async fn read_request<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> ReadOutcome {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let head = match std::str::from_utf8(&buf[..pos]) {
                Ok(h) => h,
                Err(_) => return ReadOutcome::Malformed(400),
            };
            let req = match parse_head(head) {
                Ok(r) => r,
                Err(status) => return ReadOutcome::Malformed(status),
            };
            let need = req.content_length.unwrap_or(0);
            if need > MAX_WIRE {
                return ReadOutcome::Malformed(413);
            }
            let total = pos + 4 + need;
            while buf.len() < total {
                let n = match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp)).await {
                    Ok(Ok(n)) if n > 0 => n,
                    _ => return ReadOutcome::Malformed(400),
                };
                buf.extend_from_slice(&tmp[..n]);
            }
            return ReadOutcome::Request(req, buf[pos + 4..total].to_vec());
        }
        if buf.len() > MAX_HEADER {
            return ReadOutcome::Malformed(413);
        }
        let n = match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => {
                if buf.is_empty() {
                    ReadOutcome::Closed
                } else {
                    ReadOutcome::Malformed(400)
                }
            }
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                continue;
            }
            Ok(Err(_)) => ReadOutcome::Malformed(400),
        };
        return n;
    }
}

/// 解析请求行与少数关心的头部；version 非 HTTP/1.x 返回 400
fn parse_head(head: &str) -> std::result::Result<Request, u16> {
    const BAD: u16 = 400;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(BAD)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(BAD)?.to_string();
    let target = parts.next().ok_or(BAD)?.to_string();
    let version = parts.next().ok_or(BAD)?.to_string();
    if !version.starts_with("HTTP/1.") {
        return Err(BAD);
    }

    let mut content_length = None;
    let mut content_type = String::new();
    let mut connection = String::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                content_length = Some(v.trim().parse().map_err(|_| BAD)?);
            }
            "content-type" => content_type = v.trim().to_ascii_lowercase(),
            "connection" => connection = v.trim().to_ascii_lowercase(),
            _ => {}
        }
    }

    let keep_alive = if version.eq_ignore_ascii_case("HTTP/1.0") {
        connection == "keep-alive"
    } else {
        !connection.contains("close")
    };

    Ok(Request { method, target, content_length, content_type, keep_alive })
}

/// 处理一个已解析的请求，返回 (状态码, Content-Type, 附加头, 响应体)
async fn process(
    ctx: &Ctx,
    path: &str,
    req: &Request,
    body: Vec<u8>,
) -> (u16, &'static str, Vec<&'static str>, Vec<u8>) {
    // 路径匹配（忽略查询串；RFC 8484 建议路径区分大小写）
    let req_path = req.target.split('?').next().unwrap_or("");
    if req_path != path {
        return (404, "text/plain", vec![], "404 not found\r\n".into());
    }

    let wire = match req.method.as_str() {
        "GET" => {
            let query = req.target.split_once('?').map(|(_, q)| q).unwrap_or("");
            let Some(dns_param) = query.split('&').find_map(|kv| kv.strip_prefix("dns=")) else {
                return (400, "text/plain", vec![], "400 missing dns query parameter\r\n".into());
            };
            match decode_dns_param(dns_param) {
                Ok(w) => w,
                Err(_) => {
                    return (400, "text/plain", vec![], "400 invalid dns query parameter\r\n".into())
                }
            }
        }
        "POST" => {
            let ct_ok = req
                .content_type
                .split(';')
                .any(|p| p.trim() == "application/dns-message");
            if !ct_ok {
                return (
                    415,
                    "text/plain",
                    vec![],
                    "415 content-type must be application/dns-message\r\n".into(),
                );
            }
            if body.is_empty() {
                return (400, "text/plain", vec![], "400 empty request body\r\n".into());
            }
            if body.len() > MAX_WIRE {
                return (413, "text/plain", vec![], "413 dns message too large\r\n".into());
            }
            body
        }
        _ => {
            return (
                405,
                "text/plain",
                vec!["Allow: GET, POST"],
                "405 method not allowed\r\n".into(),
            )
        }
    };

    match handle(ctx, &wire).await {
        Some(resp) => (200, "application/dns-message", vec![], resp),
        // 报文不是合法的 DNS 查询（长度不足 / 是应答报文）
        None => (400, "text/plain", vec![], "400 malformed DNS query\r\n".into()),
    }
}

/// 解码 GET dns 参数：先做最小 percent-decode，再按 base64url（容忍 padding）
/// 解码；个别客户端会发送标准 base64，回退尝试一次
fn decode_dns_param(raw: &str) -> Result<Vec<u8>, ()> {
    let decoded = percent_decode(raw);
    let s = String::from_utf8_lossy(&decoded);
    let s = s.trim_end_matches('=');
    URL_SAFE_NO_PAD
        .decode(s.as_bytes())
        .or_else(|_| STANDARD_NO_PAD.decode(s.as_bytes()))
        .map_err(|_| ())
}

fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        _ => "Unknown",
    }
}

async fn write_response<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    extra_headers: &[&str],
    body: Vec<u8>,
    keep_alive: bool,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason(status));
    head += &format!("Content-Type: {content_type}\r\n");
    for h in extra_headers {
        head += &format!("{h}\r\n");
    }
    head += &format!("Content-Length: {}\r\n", body.len());
    head += if keep_alive {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    };
    head += "\r\n";

    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

fn find(buf: &[u8], needle: &[u8]) -> Option<usize> {
    buf.windows(needle.len()).position(|w| w == needle)
}
