#[cfg(feature = "full")]
pub mod tokio {
    pub use ::tokio::*;
    // UI snapshots exercise the workspace macro even without workspace patches.
    pub use tokio_macros::main;
}

#[cfg(all(feature = "tokio", not(feature = "full")))]
pub use tokio;
