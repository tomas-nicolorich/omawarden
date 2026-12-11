use std::io;
use std::sync::{Arc, Mutex};

use super::provider::TypingProvider;

/// An in-memory typing provider for deterministic tests.
#[derive(Debug, Default, Clone)]
pub struct MockTypingProvider {
    typed: Arc<Mutex<String>>,
}

impl MockTypingProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything typed so far, with named keys in angle brackets.
    pub fn typed(&self) -> String {
        self.typed.lock().unwrap().clone()
    }
}

impl TypingProvider for MockTypingProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn unavailable_reason(&self) -> Option<String> {
        None
    }

    fn type_text(&self, part: &str) -> io::Result<()> {
        self.typed.lock().unwrap().push_str(part);
        Ok(())
    }

    fn press_key(&self, key: &str) -> io::Result<()> {
        self.typed.lock().unwrap().push_str(&format!("<{key}>"));
        Ok(())
    }
}
