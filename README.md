# combined-dns-server

[English](README_EN.md) | 中文

一个用 Rust 编写的可配置 DNS 层级转发服务：接受DNS请求，然后按配置的优先级依次将请求转发给上游 DNS 服务器（同时支持普通 DNS 服务器以及 DoH），并且内置 DoH 服务端。

## 特性

- 同时监听 UDP 53 与 TCP 53，可作为系统/路由器的 DNS 服务器
- 内置 DoH 服务端，并可配置本地 `.crt`/`.key` 直接提供 HTTPS
- 按优先级层级转发，依次尝试直到最终成功/失败

## 编译

```powershell
cargo build --release
# 产物：target/release/dns-forwarder.exe
```

开发此项目时，我使用了2024年的 rustc 1.79 ，因此固定了一些依赖版本。如升级了工具链，可解除 Cargo.toml 中的固定。

## 运行

```powershell
.\target\release\dns-forwarder.exe [配置文件路径]
# 不带参数时默认读取当前目录下的 config.toml
```

- 日志级别通过环境变量 `RUST_LOG` 控制（默认 `info`，如 `RUST_LOG=debug`）

## 配置说明

结构见 `config.example.toml`



## 注意事项

- 为 DoH 服务端同时配置 `cert` 与 `key`（均为 PEM 格式）后直接提供 **HTTPS**；两者必须同时出现，只配一个会在启动时报错。
- DoH 服务端未配置 cert/key 时为明文 HTTP。浏览器等要求 DoH 必须走 HTTPS 的客户端，可启用 TLS 或将其置于 TLS 反向代理（Nginx/Caddy 等）之后；**如需在本地启动服务，请使用 mkcert 生成根证书和自签证书，并准备一条指向 `127.0.0.1` 的域名 DNS 记录**。

## 项目结构

- `src/main.rs`：入口，加载配置、初始化日志
- `src/config.rs`：TOML 配置解析
- `src/dns.rs`：DNS 报文最小解析（头部/Question 段）、SERVFAIL 兜底应答构造
- `src/upstream.rs`：三种上游（UDP/TCP/DoH）的查询实现
- `src/server.rs`：UDP/TCP 监听与优先级转发核心逻辑
- `src/doh_server.rs`：内置 DoH 服务端（RFC 8484），基于 tokio 的最小 HTTP/1.1 实现，可选 TLS（rustls）

## 已知限制

- 无缓存，每个查询都转发到上游
- 内置 DoH 服务端未实现 HTTP/2（RFC 8484 建议但非必须）
- 未实现 EDNS 子网（ECS）改写，按客户端原始报文透传
