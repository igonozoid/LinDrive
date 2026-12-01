//! LinDrive core: platform-independent model, metadata store, content cache, file system
//! rules and synchronization engine.

pub mod cache;
pub mod error;
pub mod fake;
pub mod model;
pub mod remote;
pub mod store;
pub mod sync;
pub mod vfs;

pub use error::{Error, RemoteErrorKind, Result};
pub use remote::RemoteDrive;
