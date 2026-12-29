//! The seeder's DNS zone, one name, and the answer to one query of it, without I/O.
//!
//! Adapted from the DNS server of `dnsseedrs` (see `THIRD_PARTY_NOTICES.md`), on the same DNS
//! library, without its DNSSEC signing and its names per service flag: a node of this network
//! announces no services.

use domain::base::iana::{Class, Opcode, Rcode, Rtype};
use domain::base::message_builder::{AnswerBuilder, AuthorityBuilder, PushError, StaticCompressor};
use domain::base::{Message, MessageBuilder, Name, ParsedName, Question, Serial, Ttl};
use domain::rdata::{A, Aaaa, Ns, Soa};
use rand::Rng;
use rand::seq::IndexedRandom;

use crate::served_addresses::ServedAddresses;

/// A name of the zone, or one the zone's records hold.
pub type DomainName = Name<Vec<u8>>;

/// The most addresses in one answer, as many as `dnsseedrs` gives.
pub const MAX_ADDRESSES_PER_ANSWER: usize = 20;
/// The largest UDP answer to a client that announces no larger one (RFC 1035, 4.2.1).
const MIN_UDP_ANSWER_BYTES: u16 = 512;
/// The largest UDP answer at all: one that no path fragments (DNS flag day 2020).
const MAX_UDP_ANSWER_BYTES: u16 = 1_232;
/// The bytes of an OPT record without options.
const OPT_RECORD_BYTES: usize = 11;
/// How long a resolver may keep an answer. Bitcoin asks seed operators for a minute at least.
const ADDRESS_TTL: Ttl = Ttl::from_secs(60);
/// How long it may keep that there is none.
const NEGATIVE_TTL: Ttl = Ttl::from_secs(60);
const SOA_TTL: Ttl = Ttl::from_secs(900);
const NS_TTL: Ttl = Ttl::from_secs(86_400);

/// What carried a query, which bounds its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsTransport {
    Udp,
    Tcp,
}

/// Where an answer is written, each name that repeats as a pointer to the first.
type AnswerBytes = StaticCompressor<Vec<u8>>;

/// The zone of one seed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedZone {
    /// The name nodes look up.
    pub seed_name: DomainName,
    /// The name of the host this server runs on, which the parent zone delegates to.
    pub server_name: DomainName,
    /// The operator's mail address as a name, its `@` written as a dot.
    pub contact: DomainName,
}

impl SeedZone {
    /// The answer to `query`, which came over `transport`, with a random choice of `served`.
    /// `None` if it is to be left unanswered: it is no DNS message or is an answer itself, which a
    /// server that answered could be made to exchange with another without end.
    pub fn answer(
        &self,
        query: &[u8],
        transport: DnsTransport,
        served: &ServedAddresses,
        random: &mut impl Rng,
    ) -> Option<Vec<u8>> {
        let query = Message::from_slice(query).ok()?;
        if query.header().qr() {
            return None;
        }
        let edns = query.opt();
        let max_bytes = match (transport, &edns) {
            (DnsTransport::Tcp, _) => u16::MAX,
            (DnsTransport::Udp, None) => MIN_UDP_ANSWER_BYTES,
            (DnsTransport::Udp, Some(opt)) => opt
                .udp_payload_size()
                .clamp(MIN_UDP_ANSWER_BYTES, MAX_UDP_ANSWER_BYTES),
        };
        let mut builder = MessageBuilder::from_target(StaticCompressor::new(Vec::new())).ok()?;
        builder.set_push_limit(
            usize::from(max_bytes)
                .checked_sub(OPT_RECORD_BYTES)
                .expect("max_bytes is at least MIN_UDP_ANSWER_BYTES"),
        );
        let mut additional = self.response(builder, query, served, random).additional();
        if edns.is_some() {
            additional.clear_push_limit();
            additional
                .opt(|opt| {
                    opt.set_udp_payload_size(MAX_UDP_ANSWER_BYTES);
                    Ok(())
                })
                .ok()?;
        }
        Some(additional.finish().into_target())
    }

    /// What a UDP client over its limit of queries is sent in place of an answer: its question back,
    /// marked as cut short, so that a resolver asks again over TCP, which a forged source cannot,
    /// with an OPT record if the query has one (RFC 6891 section 6.1.1).
    /// Without that reply, whoever forges a client's address has the server ignore that client. `None`
    /// where [`Self::answer`] gives none, and where this would be longer than `query`: it must be
    /// of no use for sending a victim more than was sent.
    pub fn retry_over_tcp(query: &[u8]) -> Option<Vec<u8>> {
        let num_query_bytes = query.len();
        let query = Message::from_slice(query).ok()?;
        if query.header().qr() {
            return None;
        }
        let mut response = MessageBuilder::new_vec()
            .start_error(query, Rcode::NOERROR)
            .additional();
        response.header_mut().set_tc(true);
        if query.opt().is_some() {
            response
                .opt(|opt| {
                    opt.set_udp_payload_size(MAX_UDP_ANSWER_BYTES);
                    Ok(())
                })
                .ok()?;
        }
        let response = response.finish();
        (response.len() <= num_query_bytes).then_some(response)
    }

    /// The response to `query` but for its OPT record.
    fn response(
        &self,
        builder: MessageBuilder<AnswerBytes>,
        query: &Message<[u8]>,
        served: &ServedAddresses,
        random: &mut impl Rng,
    ) -> AuthorityBuilder<AnswerBytes> {
        if query.header().opcode() != Opcode::QUERY {
            return builder.start_error(query, Rcode::NOTIMP).authority();
        }
        let Ok(question) = query.sole_question() else {
            return builder.start_error(query, Rcode::FORMERR).authority();
        };
        let name = question.qname();
        if !name.ends_with(&self.seed_name) || question.qclass() != Class::IN {
            return builder.start_error(query, Rcode::REFUSED).authority();
        }
        let rcode = if *name == self.seed_name {
            Rcode::NOERROR
        } else {
            Rcode::NXDOMAIN
        };
        let mut response = builder.start_error(query, rcode);
        response.header_mut().set_aa(true);
        if rcode == Rcode::NOERROR {
            self.push_records(&mut response, &question, served, random);
        }
        let has_answer = response.counts().ancount() > 0;
        let mut authority = response.authority();
        if !has_answer {
            // It fits: the question and one record of three names are less than 512 bytes, unless
            // the names are absurdly long, and then a resolver only keeps the answer less well.
            let _ = authority.push((&self.seed_name, Class::IN, NEGATIVE_TTL, self.soa()));
        }
        authority
    }

    /// Adds the records `question` asks for, as many as fit: any part of a random choice is one.
    fn push_records(
        &self,
        response: &mut AnswerBuilder<AnswerBytes>,
        question: &Question<ParsedName<&[u8]>>,
        served: &ServedAddresses,
        random: &mut impl Rng,
    ) {
        // The name as the client wrote it, whose upper and lower case it may check.
        let name = question.qname();
        // An error says that the answer is full, which is no fault: it goes as it is.
        let _: Result<(), PushError> = match question.qtype() {
            Rtype::A => served
                .ipv4
                .sample(random, MAX_ADDRESSES_PER_ANSWER)
                .try_for_each(|ip| response.push((name, Class::IN, ADDRESS_TTL, A::new(*ip)))),
            Rtype::AAAA => served
                .ipv6
                .sample(random, MAX_ADDRESSES_PER_ANSWER)
                .try_for_each(|ip| response.push((name, Class::IN, ADDRESS_TTL, Aaaa::new(*ip)))),
            Rtype::NS => response.push((name, Class::IN, NS_TTL, Ns::new(&self.server_name))),
            Rtype::SOA => response.push((name, Class::IN, SOA_TTL, self.soa())),
            _ => Ok(()),
        };
    }

    /// The zone's SOA record. No server transfers the zone, so its serial never changes, and its
    /// last field alone matters: how long a resolver keeps that there is no answer.
    fn soa(&self) -> Soa<&DomainName> {
        Soa::new(
            &self.server_name,
            &self.contact,
            Serial(1),
            Ttl::from_secs(3_600),
            Ttl::from_secs(3_600),
            Ttl::from_secs(86_400),
            NEGATIVE_TTL,
        )
    }
}

#[cfg(test)]
#[path = "seed_zone_test.rs"]
mod seed_zone_test;
