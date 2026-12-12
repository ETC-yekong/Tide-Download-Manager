//! Tide's download engine.
//!
//! The engine is deliberately independent of the daemon and the UI: it owns
//! jobs, connections, resume state and progress, and exposes an async API that
//! mirrors the IPC surface. That makes it usable from the daemon, from tests and
//! from a future embedding (e.g. a Tauri sidecar or a library consumer).
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use tide_core::Manager;
//! use tide_ipc::Settings;
//! use tide_ipc::AddParams;
//!
//! let manager = Manager::load(
//!     Settings::default(),
//!     std::env::temp_dir().join("tide-demo"),
//!     std::env::temp_dir().join("tide-demo/settings.json"),
//! )
//! .await?;
//! let job = manager
//!     .add(AddParams {
//!         url: "https://example.com/big.iso".into(),
//!         connections: Some(8),
//!         ..Default::default()
//!     })
//!     .await?;
//! println!("{} -> {}", job.id, job.filename);
//! # Ok(())
//! # }
//! ```

pub mod error;
pub mod job;
pub mod limiter;
pub mod manager;
pub mod net;
pub mod segment;
pub mod util;

pub use error::{Error, Result};
pub use job::{Ctx, Job};
pub use limiter::RateLimiter;
pub use manager::Manager;
pub use util::{human_bytes, human_eta, human_progress, human_speed};
