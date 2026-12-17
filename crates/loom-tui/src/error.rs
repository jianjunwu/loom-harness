//! Error types shared by the terminal frontend engine.

use loom_app_client::ClientError;

/// Errors produced by terminal setup, drawing, and app-client integration.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// Terminal state or lifecycle failure that is not an I/O error.
    #[error("terminal error: {0}")]
    Terminal(String),
    /// Underlying terminal, stream, or filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Error reported by the app-server client.
    #[error(transparent)]
    Client(#[from] ClientError),
}

impl TuiError {
    /// Build a terminal error from a displayable message.
    pub fn terminal(message: impl Into<String>) -> Self {
        Self::Terminal(message.into())
    }

    /// Convert a crossterm command failure. Crossterm 0.29 reports failures as
    /// `std::io::Error`, so this maps onto the I/O variant.
    pub fn from_crossterm(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::TuiError;

    #[test]
    fn terminal_error_displays_message() {
        let error = TuiError::terminal("not a tty");
        assert_eq!(error.to_string(), "terminal error: not a tty");
    }

    #[test]
    fn crossterm_error_maps_to_io() {
        let error = TuiError::from_crossterm(std::io::Error::other("write failed"));
        assert!(matches!(error, TuiError::Io(_)));
        assert!(error.to_string().contains("write failed"));
    }
}
