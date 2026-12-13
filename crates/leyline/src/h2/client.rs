#[cfg(feature = "websocket")]
mod connect_stream;
mod driver;
mod handle;
mod slot;

#[cfg(feature = "websocket")]
pub use connect_stream::H2ConnectStream;
pub(crate) use handle::WeakH2Client;
pub use handle::{H2Client, Slot};
pub(crate) use slot::ResponseRx;

pub(crate) use driver::RequestHead;
pub use driver::{Head, start};
