use super::*;

pub(super) async fn dispatch_router<S>(mut service: S, request: axum::extract::Request) -> axum::response::Response
where S: axum::ServiceExt<axum::extract::Request, Response = axum::response::Response, Error = std::convert::Infallible> {
    std::future::poll_fn(|context| service.poll_ready(context)).await.unwrap();
    service.call(request).await.unwrap()
}

pub(super) async fn wait_for_shutdown_request(mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

