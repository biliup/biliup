//! Danmaku (live chat) recording client for various streaming platforms.
//!
//! This crate provides a Rust implementation for recording live stream chat
//! messages (danmaku) from various platforms including Twitch, Twitcasting,
//! Bilibili, Douyu, Huya, Douyin, and YouTube.
//!
//! # Supported Platforms
//!
//! - **Twitch**: IRC over WebSocket
//! - **Twitcasting**: JSON over WebSocket
//! - **Bilibili**: Binary protocol with zlib/brotli compression and Protobuf gifts
//! - **Douyu**: STT protocol over TCP
//! - **Huya**: TARS protocol over WebSocket
//! - **Douyin**: Protobuf protocol over WebSocket
//! - **YouTube**: HTTP live chat polling
//!
//! # Example
//!
//! ```no_run
//! use danmaku::{DanmakuRecorder, RecorderConfig};
//!
//! #[tokio::main]
//! async fn main() -> danmaku::Result<()> {
//!     let config = RecorderConfig::new(
//!         "https://www.twitch.tv/shroud",
//!         "/tmp/danmaku_%Y%m%d_%H%M%S"
//!     );
//!
//!     let recorder = DanmakuRecorder::new(config)?;
//!     let handle = recorder.start();
//!
//!     // ... do other work ...
//!
//!     // Stop recording
//!     handle.stop().await?;
//!     Ok(())
//! }
//! ```

pub mod client;
pub mod codec;
pub mod error;
pub mod message;
pub mod output;
pub mod protocols;

/// Ensures `rustls` has a process-wide default `CryptoProvider` (`ring`) installed
/// before constructing `reqwest` or `tokio-tungstenite` TLS clients.
pub fn ensure_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// Re-exports
pub use client::{DanmakuRecorder, RecorderConfig, RecorderHandle};
pub use error::{DanmakuError, Result};
pub use message::{ChatMessage, DanmakuEvent, GiftMessage, GuardBuyMessage, SuperChatMessage};
pub use output::XmlWriter;
pub use protocols::{
    ConnectionInfo, DecodeResult, HeartbeatConfig, Platform, PlatformContext, create_platform,
};
