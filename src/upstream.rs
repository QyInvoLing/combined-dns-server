use crate::config::UpstreamConfig;
use crate::dns;
use anyhow::{anyhow, bail, Context, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

pub struct Upstream {
    /// 用于日志显示的名字
    pub name: String,
    pub timeout: Duration,
    kind: Kind,
}

enum Kind {
    Udp { addr: String },
    Tcp { addr: String },
    DoH { url: String, agent: ureq::Agent },
}

impl Upstream {
    pub fn build(cfg: &UpstreamConfig) -> Result<Self> {
        // 显示名即引用名（显式配置的 name，否则按类型与地址生成）
        let name = cfg.ref_name();
        match cfg {
            UpstreamConfig::Udp { addr, timeout_ms, .. } => Ok(Self {
                name,
                timeout: Duration::from_millis(*timeout_ms),
                kind: Kind::Udp { addr: addr.clone() },
            }),
            UpstreamConfig::Tcp { addr, timeout_ms, .. } => Ok(Self {
                name,
                timeout: Duration::from_millis(*timeout_ms),
                kind: Kind::Tcp { addr: addr.clone() },
            }),
            UpstreamConfig::DoH { url, timeout_ms, .. } => {
                let agent = ureq::AgentBuilder::new()
                    .timeout(Duration::from_millis(*timeout_ms))
                    .build();
                Ok(Self {
                    name,
                    timeout: Duration::from_millis(*timeout_ms),
                    kind: Kind::DoH {
                        url: url.clone(),
                        agent,
                    },
                })
            }
        }
    }

    /// 把客户端的原始 DNS 查询报文发给该上游，返回原始应答报文。
    /// 网络错误、超时、应答 ID 不匹配都会返回 Err，由调用方决定是否尝试下一个上游。
    pub async fn query(&self, wire: &[u8], id: u16) -> Result<Vec<u8>> {
        let resp = match &self.kind {
            Kind::Udp { addr } => self.query_udp(addr, wire).await?,
            Kind::Tcp { addr } => self.query_tcp(addr, wire).await?,
            Kind::DoH { url, agent } => self.query_doh(url, agent, wire).await?,
        };
        if resp.len() < 12 || dns::header_id(&resp) != id {
            bail!("应答报文无效（长度不足或事务 ID 不匹配）");
        }
        Ok(resp)
    }

    async fn query_udp(&self, addr: &str, wire: &[u8]) -> Result<Vec<u8>> {
        // 每次查询使用独立的临时 socket，天然隔离不同客户端请求
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0")
            .await
            .context("绑定本地 UDP 端口失败")?;
        sock.connect(addr).await.context(format!("连接 {addr} 失败"))?;
        sock.send(wire).await.context("发送 UDP 查询失败")?;

        let deadline = Instant::now() + self.timeout;
        let mut buf = vec![0u8; 65535];
        loop {
            let n = tokio::time::timeout_at(deadline, sock.recv(&mut buf))
                .await
                .map_err(|_| anyhow!("UDP 响应超时 ({addr})"))?
                .context("接收 UDP 响应失败")?;
            let pkt = &buf[..n];
            // 丢弃超时窗口内收到的 ID 不匹配的迟到报文
            if pkt.len() >= 12 && dns::header_id(pkt) == wire_id(wire) {
                return Ok(pkt.to_vec());
            }
        }
    }

    async fn query_tcp(&self, addr: &str, wire: &[u8]) -> Result<Vec<u8>> {
        tokio::time::timeout(self.timeout, async {
            let mut stream = TcpStream::connect(addr)
                .await
                .context(format!("连接 {addr} 失败"))?;
            // DNS over TCP：2 字节大端长度前缀
            stream
                .write_all(&(wire.len() as u16).to_be_bytes())
                .await
                .context("发送长度前缀失败")?;
            stream.write_all(wire).await.context("发送查询失败")?;

            let mut len_buf = [0u8; 2];
            stream
                .read_exact(&mut len_buf)
                .await
                .context("读取应答长度失败")?;
            let n = u16::from_be_bytes(len_buf) as usize;
            let mut resp = vec![0u8; n];
            stream
                .read_exact(&mut resp)
                .await
                .context("读取应答内容失败")?;
            Ok(resp)
        })
        .await
        .map_err(|_| anyhow!("TCP 请求超时 ({addr})"))?
    }

    async fn query_doh(&self, url: &str, agent: &ureq::Agent, wire: &[u8]) -> Result<Vec<u8>> {
        // ureq 是阻塞式 HTTP 客户端，放入阻塞线程池执行
        let agent = agent.clone();
        let url = url.to_string();
        let body = wire.to_vec();
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let resp = agent
                .post(&url)
                .set("Content-Type", "application/dns-message")
                .set("Accept", "application/dns-message")
                .send_bytes(&body)
                .map_err(|e| anyhow!("DoH 请求失败: {e}"))?;
            let mut out = Vec::new();
            resp.into_reader()
                .read_to_end(&mut out)
                .context("读取 DoH 响应失败")?;
            Ok(out)
        })
        .await
        .context("DoH 任务异常退出")?
    }
}

fn wire_id(wire: &[u8]) -> u16 {
    u16::from_be_bytes([wire[0], wire[1]])
}
