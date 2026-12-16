use std::fmt;
use std::path::PathBuf;

/// Errors from loading, parsing, validating, or discovering eval scenarios.
#[derive(Debug)]
pub enum EvalError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: Option<PathBuf>,
        message: String,
    },
    Invalid {
        path: Option<PathBuf>,
        message: String,
    },
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::Io { path, source } => {
                write!(f, "failed to read {}: {source}", path.display())
            }
            EvalError::Parse { path, message } => match path {
                Some(path) => write!(f, "failed to parse {}: {message}", path.display()),
                None => write!(f, "failed to parse scenario: {message}"),
            },
            EvalError::Invalid { path, message } => match path {
                Some(path) => write!(f, "invalid scenario {}: {message}", path.display()),
                None => write!(f, "invalid scenario: {message}"),
            },
        }
    }
}

impl std::error::Error for EvalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EvalError::Io { source, .. } => Some(source),
            EvalError::Parse { .. } | EvalError::Invalid { .. } => None,
        }
    }
}
