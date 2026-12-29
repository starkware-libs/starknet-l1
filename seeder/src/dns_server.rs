//! The DNS server on its sockets, UDP and TCP on one address. It logs no query and no client: who
//! looks for peers is nobody's business, and Bitcoin asks as much of seed operators.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tracing::warn;

use crate::query_limit::QueryLimit;
use crate::seed_zone::{DnsTransport, SeedZone};
use crate::served_addresses::ServedAddresses;

/// The longest UDP query read. One name and an OPT record take far less.
const MAX_UDP_QUERY_BYTES: usize = 1_232;
/// The longest TCP query read, whose length the client says before it sends it.
const MAX_TCP_QUERY_BYTES: u16 = 1_232;
/// The most TCP connections open at once. More wait to be accepted.
const MAX_TCP_CONNECTIONS: usize = 64;
/// How long a TCP client has for each query, and to read its answer.
const TCP_TIMEOUT: Duration = Duration::from_secs(5);
/// The most queries answered on one TCP connection.
const MAX_QUERIES_PER_TCP_CONNECTION: usize = 10;
/// The pause after a socket error, so that one that persists does not spin.
const ERROR_PAUSE: Duration = Duration::from_millis(100);

/// A DNS server that is bound and not yet answering.
#[derive(Debug)]
pub struct DnsServer {
    zone: Arc<SeedZone>,
    udp_socket: UdpSocket,
    tcp_listener: TcpListener,
    served: watch::Receiver<ServedAddresses>,
}

impl DnsServer {
    /// Binds `listen` for UDP and TCP, to answer for `zone` with the addresses in `served`. With
    /// port 0 both get the port the system picks for TCP.
    ///
    /// # Errors
    ///
    /// The address could not be bound.
    pub async fn bind(
        listen: SocketAddr,
        zone: SeedZone,
        served: watch::Receiver<ServedAddresses>,
    ) -> io::Result<Self> {
        let tcp_listener = TcpListener::bind(listen).await?;
        let udp_socket = UdpSocket::bind(tcp_listener.local_addr()?).await?;
        Ok(Self {
            zone: Arc::new(zone),
            udp_socket,
            tcp_listener,
            served,
        })
    }

    /// The address both sockets are bound to.
    ///
    /// # Errors
    ///
    /// The system does not say.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.udp_socket.local_addr()
    }

    /// Answers queries until dropped.
    pub async fn run(self) {
        let Self {
            zone,
            udp_socket,
            tcp_listener,
            served,
        } = self;
        tokio::join!(
            answer_udp(&zone, &udp_socket, &served),
            accept_tcp(&zone, &tcp_listener, &served),
        );
    }
}

async fn answer_udp(
    zone: &SeedZone,
    socket: &UdpSocket,
    served: &watch::Receiver<ServedAddresses>,
) {
    let mut limit = QueryLimit::new(Instant::now());
    let mut buffer = [0; MAX_UDP_QUERY_BYTES];
    loop {
        let (num_bytes, client) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            Err(error) => {
                warn!(target: "seeder::dns", %error, "receiving a query failed");
                tokio::time::sleep(ERROR_PAUSE).await;
                continue;
            }
        };
        let query = &buffer[..num_bytes];
        let answer = if limit.allow(client.ip(), Instant::now()) {
            zone.answer(query, DnsTransport::Udp, &served.borrow(), &mut rand::rng())
        } else {
            SeedZone::retry_over_tcp(query)
        };
        if let Some(answer) = answer {
            // An answer that cannot be sent is lost, as any datagram may be, and the client asks
            // again.
            let _ = socket.send_to(&answer, client).await;
        }
    }
}

async fn accept_tcp(
    zone: &Arc<SeedZone>,
    listener: &TcpListener,
    served: &watch::Receiver<ServedAddresses>,
) {
    let connection_slots = Arc::new(Semaphore::new(MAX_TCP_CONNECTIONS));
    loop {
        let slot = Arc::clone(&connection_slots)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(target: "seeder::dns", %error, "accepting a connection failed");
                tokio::time::sleep(ERROR_PAUSE).await;
                continue;
            }
        };
        let zone = Arc::clone(zone);
        let served = served.clone();
        tokio::spawn(async move {
            answer_tcp(&zone, stream, &served).await;
            drop(slot);
        });
    }
}

/// Answers the queries of one connection until the client leaves, is too slow, or has asked
/// enough.
async fn answer_tcp(
    zone: &SeedZone,
    mut stream: TcpStream,
    served: &watch::Receiver<ServedAddresses>,
) {
    for _ in 0..MAX_QUERIES_PER_TCP_CONNECTION {
        match timeout(TCP_TIMEOUT, answer_one_tcp(zone, &mut stream, served)).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false) | Err(_)) | Err(_) => return,
        }
    }
}

/// Answers one query. Returns whether to go on: not after one that gets no answer.
async fn answer_one_tcp(
    zone: &SeedZone,
    stream: &mut TcpStream,
    served: &watch::Receiver<ServedAddresses>,
) -> io::Result<bool> {
    let num_bytes = stream.read_u16().await?;
    if num_bytes > MAX_TCP_QUERY_BYTES {
        return Ok(false);
    }
    let mut query = vec![0; usize::from(num_bytes)];
    stream.read_exact(&mut query).await?;
    let answer = zone.answer(
        &query,
        DnsTransport::Tcp,
        &served.borrow(),
        &mut rand::rng(),
    );
    let Some(answer) = answer else {
        return Ok(false);
    };
    let answer_len = u16::try_from(answer.len()).map_err(io::Error::other)?;
    let mut frame = answer_len.to_be_bytes().to_vec();
    frame.extend_from_slice(&answer);
    stream.write_all(&frame).await?;
    Ok(true)
}

#[cfg(test)]
#[path = "dns_server_test.rs"]
mod dns_server_test;
