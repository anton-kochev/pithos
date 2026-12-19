//! Shared HTTP/1.1 `CONNECT` proxy primitives used by the GitHub and LLM
//! brokers. Each broker owns its own CA, port, policy and secret handling.

pub(crate) mod connect;
pub(crate) mod http;
pub(crate) mod tls;
