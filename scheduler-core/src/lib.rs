mod backend;
mod core;
mod runner;
pub use backend::PulseSource;
pub use core::*;
pub use runner::*;
pub type Result<T> = std::result::Result<T, String>;
