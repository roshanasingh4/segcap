use segcap_server::config::Config;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn,aws=warn,tower_http=info")),
        )
        .init();
    let config = Config::from_env()?;
    tracing::info!(?config, "starting segcap-server");
    segcap_server::run(config).await
}
