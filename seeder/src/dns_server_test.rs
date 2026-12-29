use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use domain::base::iana::Rtype;
use domain::base::{Message, MessageBuilder, Name};
use domain::rdata::A;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::time::timeout;

use super::{DnsServer, MAX_TCP_QUERY_BYTES};
use crate::query_limit::MAX_QUERIES_PER_CLIENT;
use crate::seed_zone::{DomainName, SeedZone};
use crate::served_addresses::ServedAddresses;

const SERVED_IP: Ipv4Addr = Ipv4Addr::new(8, 1, 0, 1);
const WAIT: Duration = Duration::from_secs(20);

/// A server on localhost that serves [`SERVED_IP`].
async fn spawn_server() -> SocketAddr {
    let zone = SeedZone {
        seed_name: "seed.example.com".parse().unwrap(),
        server_name: "ns.example.com".parse().unwrap(),
        contact: "hostmaster.example.com".parse().unwrap(),
    };
    let served = ServedAddresses {
        ipv4: vec![SERVED_IP],
        ipv6: Vec::new(),
    };
    let (sender, receiver) = watch::channel(served);
    let server = DnsServer::bind("127.0.0.1:0".parse().unwrap(), zone, receiver)
        .await
        .unwrap();
    let address = server.local_addr().unwrap();
    tokio::spawn(async move {
        server.run().await;
        drop(sender);
    });
    address
}

fn query() -> Vec<u8> {
    let name: DomainName = Name::vec_from_str("seed.example.com").unwrap();
    let mut question = MessageBuilder::new_vec().question();
    question.push((name, Rtype::A)).unwrap();
    question.finish()
}

fn answered_ips(answer: &[u8]) -> Vec<Ipv4Addr> {
    let answer = Message::from_slice(answer).unwrap().answer().unwrap();
    let records = answer.limit_to::<A>();
    records
        .map(|record| record.unwrap().data().addr())
        .collect()
}

#[tokio::test]
async fn udp_queries_are_answered_up_to_the_limit() {
    let server = spawn_server().await;
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(server).await.unwrap();
    let mut buffer = [0; 512];
    client.send(&query()).await.unwrap();
    let num_bytes = timeout(WAIT, client.recv(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answered_ips(&buffer[..num_bytes]), [SERVED_IP]);

    // Far more than the limit, sent at once: at most two periods' worth is answered, since they
    // are sent in less than one. The others are told to ask over TCP.
    for _ in 0..10 * MAX_QUERIES_PER_CLIENT {
        client.send(&query()).await.unwrap();
    }
    let mut num_answers = 0;
    let mut num_told_to_use_tcp = 0;
    // The server answers in order, so a wait without an answer, to show that none is coming, ends
    // the count.
    while timeout(Duration::from_millis(500), client.recv(&mut buffer))
        .await
        .is_ok()
    {
        let reply = Message::from_slice(&buffer).unwrap();
        if reply.header().tc() {
            assert_eq!(reply.header_counts().ancount(), 0);
            num_told_to_use_tcp += 1;
        } else {
            num_answers += 1;
        }
    }
    assert!(num_answers <= 2 * MAX_QUERIES_PER_CLIENT, "{num_answers}");
    assert!(num_told_to_use_tcp > 0);
}

#[tokio::test]
async fn tcp_queries_are_answered_on_one_connection() {
    let server = spawn_server().await;
    let mut client = TcpStream::connect(server).await.unwrap();
    for _ in 0..2 {
        let query = query();
        let query_len = u16::try_from(query.len()).unwrap();
        client.write_u16(query_len).await.unwrap();
        client.write_all(&query).await.unwrap();
        let answer_len = timeout(WAIT, client.read_u16()).await.unwrap().unwrap();
        let mut answer = vec![0; usize::from(answer_len)];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(answered_ips(&answer), [SERVED_IP]);
    }
}

#[tokio::test]
async fn a_tcp_query_too_long_ends_the_connection() {
    let server = spawn_server().await;
    let mut client = TcpStream::connect(server).await.unwrap();
    client.write_u16(MAX_TCP_QUERY_BYTES + 1).await.unwrap();
    let num_bytes = timeout(WAIT, client.read(&mut [0; 1])).await.unwrap();
    assert_eq!(num_bytes.unwrap(), 0);
}
