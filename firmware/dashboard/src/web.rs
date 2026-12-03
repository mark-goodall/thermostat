//! HTTP server tasks on port 80, as the thermostat's.

use dashboard_core::web;
use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, with_timeout};

use crate::device::Handle;

/// Concurrent connections served; a connection arriving while every task is busy is refused.
pub const TASKS: usize = 2;

#[embassy_executor::task(pool_size = TASKS)]
pub async fn task(stack: Stack<'static>, dev: Handle) {
    let mut rx = [0u8; 2048];
    let mut tx = [0u8; 2048];
    let mut buf = [0u8; web::BUF_LEN];
    let mut dev = dev;
    loop {
        let mut sock = TcpSocket::new(stack, &mut rx, &mut tx);
        sock.set_timeout(Some(Duration::from_secs(20)));
        if sock.accept(80).await.is_err() {
            continue;
        }
        if let Err(e) = web::handle(&mut sock, &mut dev, &mut buf).await {
            log::debug!("http: {e:?}");
        }
        sock.close();
        // Let the response and FIN go out, but don't hold the slot if the client has vanished.
        let _ = with_timeout(Duration::from_secs(2), sock.flush()).await;
    }
}
