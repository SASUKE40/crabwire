pub mod app;
pub mod blocks;
pub mod bus;
pub mod cli;
pub mod companion;
pub mod companion_server;
pub mod config;
pub mod core;
pub mod error;
pub mod http;
pub mod mcp;
pub mod net;
pub mod seal;
pub mod store;
pub mod text;
pub mod types;
pub mod util;

pub use error::{Error, Result};
