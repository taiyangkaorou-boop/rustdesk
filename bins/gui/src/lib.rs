//! Headless-testable logic backing the RustDesk-Next desktop GUI wrapper.
//!
//! # Examples
//!
//! ```
//! use gui::invite::InviteUri;
//! use std::net::SocketAddr;
//!
//! let addr: SocketAddr = "192.168.1.20:9443".parse().unwrap();
//! let invite = InviteUri {
//!     addr,
//!     token: "ABC-DEF-234".to_owned(),
//!     cert_fingerprint: Some("a".repeat(64)),
//!     rendezvous: None,
//!     peer_id: None,
//!     relay: None,
//! };
//! let encoded = invite.format();
//! let decoded = InviteUri::parse(&encoded).unwrap();
//! assert_eq!(decoded, invite);
//! ```

pub mod invite;
pub mod log_parser;
pub mod process_mgr;
pub mod profiles;
mod win32_net;
