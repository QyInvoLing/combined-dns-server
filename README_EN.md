# combined-dns-server

A configurable DNS hierarchical forwarder written in Rust: it accepts DNS requests and forwards them to upstream DNS servers in the configured priority order (supporting both regular DNS servers and DoH), with a built-in DoH server.

[中文说明](README.md)

## Features

- Listens on both UDP 53 and TCP 53, and can serve as the DNS server for a system/router
- Built-in DoH server, with support for configuring a local `.crt`/`.key` to serve HTTPS directly
- Forwards by priority tiers, trying each tier in order until final success/failure

## Build

```powershell
cargo build --release
# Output: target/release/dns-forwarder.exe
```

This project was developed with rustc 1.79 (2024), so some dependency versions are pinned. If you upgrade your toolchain, you may unpin them in `Cargo.toml`.

## Run

```powershell
.\target\release\dns-forwarder.exe [path/to/config]
# Without arguments, config.toml in the current directory is read by default
```

- Log level is controlled by the `RUST_LOG` environment variable (default `info`, e.g. `RUST_LOG=debug`)

## Configuration

The structure is documented in `config.example.toml`.

### Rules for "unavailable, try the next upstream"

| Upstream response | Action |
|---|---|
| Network error / timeout | Try the next upstream |
| FORMERR / SERVFAIL / NOTIMP / REFUSED | Try the next upstream |
| NOERROR with 0 answer records (NODATA, common for HTTPS/TLSA record types) | Controlled by `retry_on_empty_answer` (default: try the next upstream); if **all** upstreams return empty answers, that negative response is returned to the client (instead of SERVFAIL) |
| NXDOMAIN | Controlled by `retry_on_nxdomain` (default: return immediately) |
| Any other normal response | Returned to the client immediately |

### Domain routing rules ([[rules]])

- Rules are matched in configuration order, and the **first match wins**; once matched, only the upstreams listed in that rule's `upstreams` are used (resolved in the order written within the rule), with no fallback to any upstream outside the rule
- Domains that match no rule use all upstreams (the original priority behavior)
- `domains` uses suffix matching: `"tp-link.com"` is equivalent to `"*.tp-link.com"`, matching the domain itself and subdomains at any depth (e.g. `www.tp-link.com`, `a.b.tp-link.com`), but not `tp-link.com.hk` (list each level explicitly, or write `"*.tp-link.com.hk"`)
- `upstreams` references the upstream's `name` field; upstreams without a configured name default to `"udp:<addr>"` / `"tcp:<addr>"` / `"doh:<url>"`. Validated at startup: names must be unique, and names referenced by rules must exist

## Built-in DoH Server (server.doh)

When `[server.doh]` is configured, a DoH HTTP server is started in addition to UDP/TCP, sharing the same priority-forwarding configuration as the UDP/TCP listeners:

| Request | Description |
|---|---|
| `GET {path}?dns=<base64url>` | The query message is placed in the `dns` parameter, encoded as base64url (no padding) |
| `POST {path}` | The request body is the raw DNS message, with `Content-Type: application/dns-message` |
| Success response | `200`, `Content-Type: application/dns-message`, body is the raw response message |

Error semantics: invalid HTTP request → `400`; path mismatch → `404`; unsupported method → `405`; message too large → `413`; wrong `Content-Type` → `415`.

Notes:

- When both `cert` and `key` are configured (both PEM format), HTTPS is served directly; both must be present — configuring only one causes a startup error.
- Without cert/key it runs as plain HTTP. Clients such as browsers that require DoH over HTTPS can either enable TLS or place it behind a TLS reverse proxy (Nginx/Caddy, etc.); **to start the service locally, use mkcert to generate a root certificate and a self-signed certificate, and prepare a DNS record pointing the domain to `127.0.0.1`**.

## Project Structure

- `src/main.rs`: entry point, loads configuration and initializes logging
- `src/config.rs`: TOML configuration parsing
- `src/dns.rs`: minimal DNS message parsing (header/Question section) and SERVFAIL fallback response construction
- `src/upstream.rs`: query implementations for the three upstream types (UDP/TCP/DoH)
- `src/server.rs`: UDP/TCP listeners and the core priority-forwarding logic
- `src/doh_server.rs`: built-in DoH server (RFC 8484), a minimal HTTP/1.1 implementation based on tokio, with optional TLS (rustls)

## Known Limitations

- No caching; every query is forwarded to upstream
- The built-in DoH server does not implement HTTP/2 (recommended but not required by RFC 8484)
- EDNS Client Subnet (ECS) rewriting is not implemented; the client's original message is forwarded as-is
