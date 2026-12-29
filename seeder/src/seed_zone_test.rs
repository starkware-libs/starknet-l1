use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use domain::base::iana::{Class, Opcode, Rcode, Rtype};
use domain::base::{Message, MessageBuilder, Name};
use domain::rdata::{A, Aaaa, Ns, Soa};
use proptest::prelude::*;
use rand::SeedableRng;
use rand::rngs::StdRng;

use super::{DnsTransport, MAX_ADDRESSES_PER_ANSWER, SeedZone};
use crate::served_addresses::ServedAddresses;

const SEED_NAME: &str = "seed.example.com";

fn zone() -> SeedZone {
    SeedZone {
        seed_name: SEED_NAME.parse().unwrap(),
        server_name: "ns.example.com".parse().unwrap(),
        contact: "hostmaster.example.com".parse().unwrap(),
    }
}

/// 100 addresses of each IP version.
fn served() -> ServedAddresses {
    ServedAddresses {
        ipv4: (0..100)
            .map(|group| Ipv4Addr::new(8, group, 0, 1))
            .collect(),
        ipv6: (0..100)
            .map(|group| Ipv6Addr::new(0x2a00, group, 0, 0, 0, 0, 0, 1))
            .collect(),
    }
}

/// A query for `name`, with an OPT record that announces `udp_payload_size` if it is given.
fn query(name: &str, rtype: Rtype, udp_payload_size: Option<u16>) -> Vec<u8> {
    let mut question = MessageBuilder::new_vec().question();
    question.header_mut().set_id(77);
    question.header_mut().set_rd(true);
    question
        .push((name.parse::<Name<Vec<u8>>>().unwrap(), rtype))
        .unwrap();
    let mut additional = question.additional();
    if let Some(size) = udp_payload_size {
        additional
            .opt(|opt| {
                opt.set_udp_payload_size(size);
                Ok(())
            })
            .unwrap();
    }
    additional.finish()
}

fn answer_over(query: &[u8], transport: DnsTransport) -> Option<Message<Vec<u8>>> {
    let mut random = StdRng::seed_from_u64(1);
    zone()
        .answer(query, transport, &served(), &mut random)
        .map(|bytes| Message::from_octets(bytes).unwrap())
}

fn answer(query: &[u8]) -> Message<Vec<u8>> {
    answer_over(query, DnsTransport::Udp).unwrap()
}

fn ipv4_answers(message: &Message<Vec<u8>>) -> BTreeSet<Ipv4Addr> {
    message
        .answer()
        .unwrap()
        .limit_to::<A>()
        .map(|record| record.unwrap().data().addr())
        .collect()
}

/// The codes, the numbers of answers and of authority records, and whether the authority is an SOA
/// record.
fn outcome(message: &Message<Vec<u8>>) -> (Rcode, u16, u16) {
    let counts = message.header_counts();
    let num_soa = message
        .authority()
        .unwrap()
        .limit_to::<Soa<_>>()
        .filter(Result::is_ok)
        .count();
    assert_eq!(usize::from(counts.nscount()), num_soa);
    (message.header().rcode(), counts.ancount(), counts.nscount())
}

#[test]
fn a_query_gets_distinct_served_addresses() {
    let message = answer(&query("SEED.example.com", Rtype::A, None));
    assert!(message.header().qr() && message.header().aa() && message.header().rd());
    assert_eq!(message.header().id(), 77);
    assert_eq!(outcome(&message), (Rcode::NOERROR, 20, 0));
    let addresses = ipv4_answers(&message);
    assert_eq!(addresses.len(), MAX_ADDRESSES_PER_ANSWER);
    assert!(addresses.iter().all(|ip| served().ipv4.contains(ip)));
    // The name comes back in the case it was asked in.
    let question = message.sole_question().unwrap();
    assert_eq!(question.qname().to_string(), "SEED.example.com");
}

#[test]
fn an_answer_stays_within_what_the_client_takes() {
    // 20 AAAA records take 560 bytes, more than a client without EDNS takes.
    let plain = query(SEED_NAME, Rtype::AAAA, None);
    let message = answer(&plain);
    assert_eq!(outcome(&message), (Rcode::NOERROR, 16, 0));
    assert!(message.as_slice().len() <= 512);
    for size in [1_232, u16::MAX] {
        let message = answer(&query(SEED_NAME, Rtype::AAAA, Some(size)));
        assert_eq!(outcome(&message), (Rcode::NOERROR, 20, 0));
        assert_eq!(message.opt().unwrap().udp_payload_size(), 1_232);
    }
    // A client that announces less than the least there is gets the least.
    assert_eq!(
        outcome(&answer(&query(SEED_NAME, Rtype::AAAA, Some(0)))),
        (Rcode::NOERROR, 16, 0)
    );
    let over_tcp = answer_over(&plain, DnsTransport::Tcp).unwrap();
    assert_eq!(outcome(&over_tcp), (Rcode::NOERROR, 20, 0));
    let ipv6 = over_tcp.answer().unwrap().limit_to::<Aaaa>();
    assert_eq!(ipv6.count(), 20);
}

#[test]
fn the_zone_names_its_server_and_its_operator() {
    let message = answer(&query(SEED_NAME, Rtype::NS, None));
    let servers: Vec<String> = message
        .answer()
        .unwrap()
        .limit_to::<Ns<_>>()
        .map(|record| record.unwrap().data().nsdname().to_string())
        .collect();
    assert_eq!(servers, ["ns.example.com"]);
    let message = answer(&query(SEED_NAME, Rtype::SOA, None));
    let contacts: Vec<String> = message
        .answer()
        .unwrap()
        .limit_to::<Soa<_>>()
        .map(|record| record.unwrap().data().rname().to_string())
        .collect();
    assert_eq!(contacts, ["hostmaster.example.com"]);
}

#[test]
fn a_query_without_an_answer_gets_a_reason() {
    // No such records, no such name, and a name of someone else.
    let text = answer(&query(SEED_NAME, Rtype::TXT, None));
    assert_eq!(outcome(&text), (Rcode::NOERROR, 0, 1));
    let below = answer(&query("x9.seed.example.com", Rtype::A, None));
    assert_eq!(outcome(&below), (Rcode::NXDOMAIN, 0, 1));
    let elsewhere = answer(&query("example.com", Rtype::A, None));
    assert_eq!(outcome(&elsewhere), (Rcode::REFUSED, 0, 0));
    assert!(!elsewhere.header().aa());
    let nothing_served = zone()
        .answer(
            &query(SEED_NAME, Rtype::A, None),
            DnsTransport::Udp,
            &ServedAddresses::default(),
            &mut StdRng::seed_from_u64(1),
        )
        .unwrap();
    let nothing_served = Message::from_octets(nothing_served).unwrap();
    assert_eq!(outcome(&nothing_served), (Rcode::NOERROR, 0, 1));
}

#[test]
fn a_query_the_server_does_not_understand_is_refused() {
    let mut another_class = MessageBuilder::new_vec().question();
    let name: Name<Vec<u8>> = SEED_NAME.parse().unwrap();
    another_class.push((&name, Rtype::A, Class::CH)).unwrap();
    assert_eq!(
        outcome(&answer(&another_class.finish())),
        (Rcode::REFUSED, 0, 0)
    );

    let mut two_questions = MessageBuilder::new_vec().question();
    two_questions.push((&name, Rtype::A)).unwrap();
    two_questions.push((&name, Rtype::AAAA)).unwrap();
    assert_eq!(
        outcome(&answer(&two_questions.finish())),
        (Rcode::FORMERR, 0, 0)
    );

    let mut update = MessageBuilder::new_vec().question();
    update.header_mut().set_opcode(Opcode::UPDATE);
    update.push((&name, Rtype::SOA)).unwrap();
    assert_eq!(outcome(&answer(&update.finish())), (Rcode::NOTIMP, 0, 0));
}

#[test]
fn an_answer_and_a_truncated_header_get_no_answer() {
    let query = query(SEED_NAME, Rtype::A, None);
    let its_answer = answer(&query);
    assert!(answer_over(its_answer.as_slice(), DnsTransport::Udp).is_none());
    assert!(answer_over(&query[..11], DnsTransport::Udp).is_none());
    // With its header whole and its question cut short.
    let message = answer(&query[..query.len() - 1]);
    assert_eq!(outcome(&message), (Rcode::FORMERR, 0, 0));
}

#[test]
fn a_client_over_its_limit_gets_its_question_back_cut_short() {
    let asked_without_opt = query(SEED_NAME, Rtype::A, None);
    let query = query(SEED_NAME, Rtype::A, Some(4096));
    let reply = Message::from_octets(SeedZone::retry_over_tcp(&query).unwrap()).unwrap();
    let asked = Message::from_slice(&query).unwrap();
    assert!(reply.header().qr() && reply.header().tc());
    assert_eq!(reply.header().id(), asked.header().id());
    assert_eq!(
        reply.sole_question().unwrap(),
        asked.sole_question().unwrap()
    );
    assert_eq!(outcome(&reply), (Rcode::NOERROR, 0, 0));
    assert_eq!(reply.opt().unwrap().udp_payload_size(), 1_232);
    assert!(reply.as_slice().len() <= query.len());
    // Without an OPT record in the query there is none in the reply.
    let plain_reply = SeedZone::retry_over_tcp(&asked_without_opt).unwrap();
    let plain_reply = Message::from_octets(plain_reply).unwrap();
    assert!(plain_reply.header().tc());
    assert_eq!(plain_reply.header_counts().arcount(), 0);

    assert_eq!(SeedZone::retry_over_tcp(reply.as_slice()), None);
    assert_eq!(SeedZone::retry_over_tcp(&query[..11]), None);
    // A header alone comes back alone.
    assert_eq!(
        SeedZone::retry_over_tcp(&query[..12]).map(|reply| reply.len()),
        Some(12)
    );
}

proptest! {
    /// No bytes get a client over its limit more bytes back than it sent.
    #[test]
    fn a_reply_to_a_client_over_its_limit_is_no_longer_than_its_query(
        query in proptest::collection::vec(any::<u8>(), 0..600),
    ) {
        if let Some(reply) = SeedZone::retry_over_tcp(&query) {
            prop_assert!(reply.len() <= query.len());
        }
    }
}

proptest! {
    /// No bytes make the server panic, or answer with more than the client takes.
    #[test]
    fn any_bytes_get_a_bounded_answer(
        bytes in proptest::collection::vec(any::<u8>(), 0..200),
        cut in 0_usize..60,
        flipped in proptest::collection::vec((0_usize..60, any::<u8>()), 0..4),
    ) {
        let mut mutated = query(SEED_NAME, Rtype::A, Some(1_232));
        for (index, byte) in flipped {
            if let Some(place) = mutated.get_mut(index) {
                *place = byte;
            }
        }
        mutated.truncate(cut);
        for query in [bytes, mutated] {
            if let Some(message) = answer_over(&query, DnsTransport::Udp) {
                prop_assert!(message.as_slice().len() <= 1_232);
            }
        }
    }
}
