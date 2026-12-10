//! Axum Server entrypoint.

use solana_sdk::pubkey;
use std::net::SocketAddr;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use trading_server::create_app;
use trading_server::state::AppState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "trading_server=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    trading_server::solana_rpc::load_server_dotenv();

    // Default platform treasury wallet configured for mainnet fee collection
    let default_fee_wallet = pubkey!("AnWnLUpa1ohdgp3WRmhPpxXEusmcEDZNtYTsCM8qq9eH");
    let rpc_url = std::env::var("HELIUS_RPC_URL")
        .map_err(|_| anyhow::anyhow!("Set HELIUS_RPC_URL to the server-side Helius endpoint"))?;

    // Fails startup if durable storage or KMS encryption key is unavailable
    let state = AppState::new(default_fee_wallet, rpc_url)?;

    // Start supervised keeper background task with graceful shutdown
    let cancel_token = CancellationToken::new();
    let keeper_cancel = cancel_token.clone();
    let keeper_handle = state.inner.keeper.clone().start_supervised(keeper_cancel);

    let app = create_app(state);

    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_string())
        .parse::<u16>()
        .unwrap_or(8080);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("Starting trading strategy server on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;

    // Serve with graceful shutdown on Ctrl-C
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C signal handler");
        tracing::info!("Received Ctrl+C, initiating graceful shutdown of server and keeper...");
        cancel_token.cancel();
    })
    .await?;

    let _ = keeper_handle.await;
    tracing::info!("Server and keeper stopped cleanly.");

    Ok(())
}
