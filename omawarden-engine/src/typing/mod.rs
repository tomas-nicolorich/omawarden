//! Typing text and keys into the focused window.

pub mod mock;
pub mod provider;
pub mod wayland;

pub use mock::MockTypingProvider;
pub use provider::{resolve_provider, TypingProvider, UnavailableTypingProvider};
pub use wayland::WtypeProvider;
