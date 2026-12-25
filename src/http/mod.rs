//! HTTP surface: composition of every router and the listening server.

use crate::{Result, app::SharedApp};
use axum::Router;
use std::net::SocketAddr;

pub mod api;
pub mod console;
pub mod guard;
pub mod health;
pub mod inbox;
pub mod login;
pub mod oauth;

/// The complete application. Tests drive this with `tower::ServiceExt::oneshot`.
pub fn router(app: SharedApp) -> Router {
    let mut r = Router::new()
        .merge(health::routes())
        .merge(oauth::routes())
        .merge(login::routes())
        .merge(inbox::routes())
        .merge(api::routes())
        .merge(crate::core::claims::routes())
        .merge(crate::core::pairing::routes())
        .merge(crate::core::files::routes())
        .merge(crate::core::delivery::routes())
        .merge(crate::companion_server::routes());
    if app.blocks().values().any(|b| b.cfg().kind == "mcp") {
        r = r.merge(crate::mcp::routes());
    }
    for block in app.blocks().values() {
        if let Some(routes) = block.routes() {
            r = r.merge(routes);
        }
    }
    let r = r.merge(console::routes()).fallback(guard::not_found);
    guard::layers(app.clone(), crate::core::avatars::layer(app.clone(), r)).with_state(app)
}

/// Serves until `stop` resolves, then gives open requests 5 s.
pub async fn serve(
    app: SharedApp,
    listener: tokio::net::TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, service).with_graceful_shutdown(async move {
        stop.await;
        let _ = tx.send(());
    });
    tokio::select! {
        r = server => r?,
        _ = async { let _ = rx.await; tokio::time::sleep(std::time::Duration::from_secs(5)).await } => {}
    }
    Ok(())
}
