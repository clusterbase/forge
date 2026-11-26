use std::{io, net::SocketAddr};

use tokio::net::TcpListener;

pub(crate) async fn protocol_listeners() -> io::Result<(TcpListener, TcpListener, SocketAddr)> {
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let grpc = TcpListener::bind("127.0.0.1:0").await?;
    let address = grpc.local_addr()?;
    Ok((http, grpc, address))
}
