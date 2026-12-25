//! The node's JSON-RPC API (the "RPC API" part of the implementation design): what a wallet or
//! an explorer asks a node, and how it submits a transaction.
//!
//! JSON-RPC 2.0 over HTTP, with parameters by name: `POST /v0/submit` for a transaction's
//! submission, one per request, and `POST /v0` for every other method; `GET /health` for a load
//! balancer. Every node can serve it; whoever starts the process chooses the address, and a
//! public one belongs behind a load balancer that ends TLS and limits clients. Nothing here is
//! authenticated: the reads show what the requirements make public, and the one method that
//! changes anything submits a transaction, which any peer may send.
//!
//! Conventions: hashes and addresses are `0x` and 64 lowercase hex digits, and byte strings
//! are `0x` and lowercase hex. An integer wider than 32 bits is a canonical decimal string,
//! since a JSON number is exact only up to 2^53 in most clients: amounts and prices, and
//! heights, times, nonces and gas. An integer of 32 bits or fewer is a JSON
//! number. Each type of the ledger has its one JSON form, and a 64-bit number without a type
//! of its own is a [`decimal_u64::DecimalU64`]. The reads of an account
//! and of a transaction's status name the head they were made at, and take an optional `at`, a
//! block hash: the read fails with [`api_error::ApiError::HeadMoved`] if the head is another
//! block. A block is read by its own hash or height, and takes no `at`.
//!
//! - [`rpc_methods`]: the methods, on a node's [`starknet_pq_net::service::NodeHandle`].
//! - [`method_params`] and [`method_results`]: what they take and return, as JSON; an
//!   account's policy is [`policy_state_result`]'s.
//! - [`api_error`]: the errors, one code per reason the node refuses a transaction.
//! - [`network_info`]: what `spq_getNetwork` answers, most of which the process supplies.
//! - [`http_layer`]: the paths, the health check and the CORS headers in front of the methods.
//! - [`body_deadline`]: the time a request's body has to arrive.
//! - [`path_rules`]: which methods each JSON-RPC path serves.
//! - [`api_server`]: the server and its limits.
//! - [`api_counters`]: the time its calls took, the outcomes of submissions and, with
//!   [`sender_window`], how many accounts sent one lately.
//!
//! The calls of mining pools (design §6.8) are served apart, on a port of their own that asks
//! its callers for a credential:
//!
//! - [`mining_credential`]: what a caller presents, and whether it is asked to.
//! - [`aux_calls`]: the calls of the mining port: `createauxblock` and `submitauxblock`, and
//!   beside them `help` and `getnetworkinfo`.
//! - [`coinbase_value`]: a candidate's credit in the unit pool software reads it in.
//! - [`help_call`]: `help`, which tells a caller the methods the port serves.
//! - [`mining_call`]: one call on the mining port and its answer, as pool software writes
//!   and reads them.
//! - [`mining_call_service`]: the HTTP service that reads a call, hands it to what answers
//!   the port's calls and writes the answer.
//! - [`mining_cookie`]: a credential the process makes for itself and writes to a file.
//! - [`mining_counters`]: counts of the port's calls, their outcomes and its refusals.
//! - [`mining_http_layer`]: the path, the method and HTTP basic authentication in front of them.
//! - [`mining_server`]: their server.
//! - [`node_build`]: `getnetworkinfo`, which tells a caller the node's build and connections.

pub mod api_counters;
pub mod api_error;
pub mod api_server;
pub mod aux_calls;
pub mod body_deadline;
pub mod coinbase_value;
mod connection_server;
pub mod decimal_u64;
pub mod help_call;
pub mod hex_param;
pub mod http_layer;
pub mod method_params;
pub mod method_results;
pub mod mining_call;
pub mod mining_call_service;
pub mod mining_cookie;
pub mod mining_counters;
pub mod mining_credential;
pub mod mining_http_layer;
pub mod mining_server;
pub mod network_info;
pub mod node_build;
pub mod path_rules;
pub mod policy_state_result;
pub mod rpc_methods;
pub mod sender_window;
