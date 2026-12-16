use serde::Serialize;
use std::fmt;

/// Error returned by the Convex mock engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConvexError {
    pub name: String,
    pub message: String,
}

impl ConvexError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            name: "Error".to_string(),
            message: message.into(),
        }
    }

    pub fn with_name(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConvexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ConvexError {}

pub type Result<T> = std::result::Result<T, ConvexError>;
