use std::{future::Future, io};

use forge_objects::ImmutableObjectStore;
use tokio::net::TcpListener;

use super::{ServerDependencies, serve_with_store};

/// Serves Forge on isolated HTTP and gRPC listeners until `shutdown` completes.
///
/// # Errors
///
/// Returns an I/O error if either server cannot serve its listener.
pub async fn serve_protocols(
    http_listener: TcpListener,
    grpc_listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
    dependencies: ServerDependencies<ImmutableObjectStore>,
) -> io::Result<()> {
    let (stop_tx, _) = tokio::sync::broadcast::channel(1);
    let mut http_stop = stop_tx.subscribe();
    let mut grpc_stop = stop_tx.subscribe();
    let mut http_server = Box::pin(serve_with_store(
        http_listener,
        async move {
            let _result = http_stop.recv().await;
        },
        dependencies.clone(),
    ));
    let mut grpc_server = Box::pin(serve_with_store(
        grpc_listener,
        async move {
            let _result = grpc_stop.recv().await;
        },
        dependencies,
    ));
    let mut shutdown = Box::pin(shutdown);

    tokio::select! {
        result = &mut http_server => {
            let _receiver_count = stop_tx.send(());
            let grpc_result = grpc_server.await;
            result?;
            grpc_result
        }
        result = &mut grpc_server => {
            let _receiver_count = stop_tx.send(());
            let http_result = http_server.await;
            result?;
            http_result
        }
        () = &mut shutdown => {
            let _receiver_count = stop_tx.send(());
            let (http_result, grpc_result) = tokio::join!(http_server, grpc_server);
            http_result?;
            grpc_result
        }
    }
}
