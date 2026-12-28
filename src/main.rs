//! Portal service bootstrap (`SPEC-PORTAL-001` FR-PORTAL-001/002/012).

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn main() {
    init_logging();
    match zbus::block_on(foxycat_portal::portal::run_session_service()) {
        Ok(()) => {}
        Err(message) => {
            tracing::error!(%message, "foxycat-portal failed to start or serve");
            std::process::exit(1);
        }
    }
}
