use std::{io, time::Duration};

use axum::{Router, body::Body, http::Request, serve::Listener};
use bot_core::ShutdownSignal;
use hyper::{body::Incoming, server::conn::http1};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tower::ServiceExt as _;
use tracing::warn;

pub(super) async fn serve(
    mut listener: TcpListener,
    app: Router,
    mut shutdown: ShutdownSignal,
    limit: usize,
    header_timeout: Duration,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if result.is_err() {
                    warn!("plugin webhook connection task failed");
                }
            },
            (stream, _) = Listener::accept(&mut listener), if connections.len() < limit => {
                connections.spawn(connection(stream, app.clone(), shutdown.clone(), header_timeout));
            }
        }
    }
    while let Some(result) = connections.join_next().await {
        if result.is_err() {
            warn!("plugin webhook connection task failed during shutdown");
        }
    }
    Ok(())
}

async fn connection(
    stream: TcpStream,
    app: Router,
    mut shutdown: ShutdownSignal,
    header_timeout: Duration,
) {
    let service = TowerToHyperService::new(
        app.map_request(|request: Request<Incoming>| request.map(Body::new)),
    );
    let conn = http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(conn);
    let result = tokio::select! {
        result = &mut conn => result,
        () = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(%error, "plugin webhook connection closed with a protocol error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn incomplete_header_times_out_even_while_the_peer_is_sending_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, signal) = bot_core::shutdown_channel();
        let app = Router::new().route("/", get(|| async { "ok" }));
        let server = tokio::spawn(serve(listener, app, signal, 1, Duration::from_millis(100)));
        let mut incomplete = TcpStream::connect(address).await.unwrap();
        incomplete
            .write_all(b"GET / HTTP/1.1\r\nX-Slow: ")
            .await
            .unwrap();
        let mut healthy = TcpStream::connect(address).await.unwrap();
        healthy
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let writer = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(15)).await;
                if incomplete.write_all(b"x").await.is_err() {
                    break;
                }
            }
        });
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), healthy.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        writer.abort();
        stop.shutdown();
        server.await.unwrap().unwrap();
    }
}
