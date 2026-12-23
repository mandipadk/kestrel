//! One session, carried by many links that come and go.
//!
//! Elsewhere in this repository a session *is* a connection: `picomux` puts
//! many streams on one pipe, and when that pipe dies every stream dies with
//! it. Here the session is what lasts. A link is only a way of getting bytes
//! across for the moment: there can be several at once, of different kinds,
//! and any of them may be cut off, frozen or replaced at any time without a
//! stream losing a byte or noticing more than a pause.
//!
//! - [`Session::attach`] adds a link: any authenticated, encrypted pipe.
//! - Every piece of a stream says where it belongs, so it can go over any link,
//!   arrive in any order, and arrive twice ([`frame`]).
//! - A link gets only as much as it has shown it can carry ([`pace`]); the rest
//!   waits in the session, and goes to whichever link has it there soonest.
//! - When a link goes quiet for longer than it should, what it was carrying is
//!   sent again on the others before anyone knows whether it's dead ([`core`]).
//!
//! Who may attach a link to which session is for the caller to decide; this
//! crate assumes both ends of every link have proved who they are.

mod closed;
pub mod core;
pub mod frame;
pub mod greeting;
mod mux;
pub mod pace;
mod session;
pub mod ticket;

pub use crate::core::{Config, Ending, Event, LinkId, LinkInfo, LinkOptions, Role};
pub use mux::MuxStream;
pub use session::{Packets, Session, Stream};
