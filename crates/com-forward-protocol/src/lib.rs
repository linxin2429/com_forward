mod frame;
mod hello;
mod message;
mod state;
mod timing;

pub use frame::*;
pub use hello::*;
pub use message::*;
pub use state::*;
pub use timing::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireError(pub &'static str);

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for WireError {}

pub type WireResult<T> = Result<T, WireError>;
