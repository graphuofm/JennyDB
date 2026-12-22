//! JennyDB core: the object model and its frozen byte format (SPEC section 4).
//!
//! This crate does no IO and does not depend on tokio. Everything here is a pure
//! function of its inputs, so the same content always gets the same id.
//!
//! Layout:
//! - [`id`]: object ids and type tags (4.1)
//! - [`cbor`]: canonical CBOR (4.2)
//! - [`content`]: chunking and Blobs (4.3)
//! - [`json`], [`split`]: strict JSON, JCS, JSON structural splitting (4.4)
//! - [`node`], [`commit`]: Node and Commit bodies (4.5, 4.6)
//! - [`compress`]: storage compression, not part of the hash (4.7)
//! - [`prepare`]: `put_node` up to the point where the database is touched (6.1)
//! - [`link`]: links between Nodes, which are Nodes themselves (A.15)
//! - [`error`]: the shared error codes (section 10)

pub mod cbor;
pub mod commit;
pub mod compress;
pub mod content;
pub mod error;
pub mod id;
pub mod json;
pub mod link;
pub mod node;
pub mod prepare;
pub mod split;
pub mod text;

pub use commit::Commit;
pub use content::{Blob, ContentRef, ContentTag, ObjectSet, PendingObject};
pub use error::{Error, ErrorCode};
pub use id::{FORMAT_VERSION, ObjectId, ObjectType, object_id};
pub use link::{LINK_KIND, Link, prepare_link};
pub use node::{Node, Payload, PayloadEncoding};
pub use prepare::{NodeInput, PreparedNode, prepare_node, read_payload};
