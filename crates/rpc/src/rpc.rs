pub mod proto;
pub mod auth;
mod conn;
mod message_stream;
mod notification;
mod peer;

pub use conn::Connection;
pub use notification::*;
pub use peer::*;
pub use crate::proto::{Receipt, TypedEnvelope, error::*};

#[cfg(feature = "gpui")]
mod proto_client;
#[cfg(feature = "gpui")]
pub use proto_client::*;

pub const PROTOCOL_VERSION: u32 = 68;
