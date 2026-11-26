mod config;
mod dns;
mod doh_server;
mod server;
mod upstream;

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config.toml".to_string());

    let cfg = match config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("加载配置失败：{e:#}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(e) = server::run(cfg).await {
        eprintln!("服务运行失败：{e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
