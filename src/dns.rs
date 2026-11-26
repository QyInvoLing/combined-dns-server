//! 对 DNS 报文做最小化的解析（仅解析头部与 Question 段），
//! 转发时保留原始字节，不做完整编解码。

pub const RCODE_FORMERR: u8 = 1;
pub const RCODE_SERVFAIL: u8 = 2;
pub const RCODE_NXDOMAIN: u8 = 3;
pub const RCODE_NOTIMP: u8 = 4;
pub const RCODE_REFUSED: u8 = 5;

pub fn header_id(wire: &[u8]) -> u16 {
    u16::from_be_bytes([wire[0], wire[1]])
}

pub fn rcode(wire: &[u8]) -> u8 {
    wire[3] & 0x0F
}

pub fn answer_count(wire: &[u8]) -> u16 {
    u16::from_be_bytes([wire[6], wire[7]])
}

/// 是否为应答报文（QR 位为 1）
pub fn is_response(wire: &[u8]) -> bool {
    wire[2] & 0x80 != 0
}

/// 跳过 Header(12 字节) + Question 段，返回 Question 段结束的位置
fn question_end(wire: &[u8]) -> Option<usize> {
    let mut pos = 12;
    loop {
        let len = *wire.get(pos)? as usize;
        if len == 0 {
            break;
        }
        // 查询报文里的域名不会出现压缩指针
        if len & 0xC0 != 0 {
            return None;
        }
        pos += 1 + len;
    }
    // 根标签的 0 字节 + QTYPE(2) + QCLASS(2)
    let end = pos + 5;
    if end > wire.len() {
        return None;
    }
    Some(end)
}

/// 解析 Question 段中的 QTYPE
pub fn question_type(wire: &[u8]) -> Option<u16> {
    let end = question_end(wire)?;
    Some(u16::from_be_bytes([wire[end - 4], wire[end - 3]]))
}

/// QTYPE 数值的常用名称，用于日志输出
pub fn qtype_name(t: u16) -> String {
    match t {
        1 => "A".into(),
        2 => "NS".into(),
        5 => "CNAME".into(),
        6 => "SOA".into(),
        12 => "PTR".into(),
        15 => "MX".into(),
        16 => "TXT".into(),
        28 => "AAAA".into(),
        33 => "SRV".into(),
        65 => "HTTPS".into(),
        255 => "ANY".into(),
        _ => format!("TYPE{t}"),
    }
}

/// 解析 Question 段中的域名，用于日志输出
pub fn question_name(wire: &[u8]) -> String {
    let mut pos = 12;
    let mut labels = Vec::new();
    loop {
        let Some(&len) = wire.get(pos) else {
            break;
        };
        if len == 0 || len & 0xC0 != 0 {
            break;
        }
        let Some(s) = wire.get(pos + 1..pos + 1 + len as usize) else {
            break;
        };
        labels.push(String::from_utf8_lossy(s).into_owned());
        pos += 1 + len as usize;
    }
    if labels.is_empty() {
        "(unknown)".to_string()
    } else {
        labels.join(".")
    }
}

/// 构造 SERVFAIL 应答：复制原查询的 ID、Opcode、RD 位和 Question 段，
/// 用于所有上游都失败时兜底回复客户端
pub fn servfail_response(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let end = question_end(query)?;
    let mut resp = Vec::with_capacity(end);
    resp.extend_from_slice(&query[0..2]); // ID
    resp.push(0x80 | (query[2] & 0x79)); // QR=1，保留 Opcode 与 RD
    resp.push(0x80 | RCODE_SERVFAIL); // RA=1，RCODE=SERVFAIL
    resp.extend_from_slice(&query[4..6]); // QDCOUNT
    resp.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // ANCOUNT/NSCOUNT/ARCOUNT
    resp.extend_from_slice(&query[12..end]); // Question 段
    Some(resp)
}
