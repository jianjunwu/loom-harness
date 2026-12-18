//! Deterministic core for the external-editor escape hatch.
//!
//! The runner restores the terminal, calls [`edit_text_from_env`], always
//! re-enters the terminal, and then applies the result to the composer. The
//! core keeps environment lookup and process spawning injectable so tests can
//! use fake editors without touching the real terminal.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Failure while resolving the editor, staging the temp file, or running the
/// editor.
#[derive(Debug)]
pub enum ExternalEditorError {
    /// The editor command resolved to no program.
    EmptyCommand,
    /// The editor command has an unterminated quote.
    UnterminatedQuote(String),
    /// Creating or writing the temporary text file failed.
    TempFile(io::Error),
    /// Writing the initial composer text failed.
    Write(io::Error),
    /// Starting or waiting for the editor process failed.
    Spawn {
        /// Program that failed to start.
        program: String,
        /// Underlying IO error.
        error: io::Error,
    },
    /// The editor exited unsuccessfully.
    NonZeroExit(Option<i32>),
    /// Reading the edited text back failed.
    Read(io::Error),
}

impl fmt::Display for ExternalEditorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCommand => f.write_str("editor command is empty"),
            Self::UnterminatedQuote(command) => {
                write!(f, "unterminated quote in editor command `{command}`")
            }
            Self::TempFile(error) => write!(f, "failed to create temp file: {error}"),
            Self::Write(error) => write!(f, "failed to write temp file: {error}"),
            Self::Spawn { program, error } => {
                write!(f, "failed to start editor `{program}`: {error}")
            }
            Self::NonZeroExit(Some(code)) => {
                write!(f, "editor exited with status {code}")
            }
            Self::NonZeroExit(None) => f.write_str("editor terminated by signal"),
            Self::Read(error) => write!(f, "failed to read edited text: {error}"),
        }
    }
}

impl std::error::Error for ExternalEditorError {}

/// Split a simple editor command line into program and arguments.
///
/// Supports whitespace separation, single/double quotes, and backslash escapes
/// outside single quotes. Enough for `$VISUAL`/`$EDITOR` values such as
/// `code --wait` or `"/path with spaces/editor" --flag`.
pub fn split_editor_command(raw: &str) -> Result<Vec<String>, ExternalEditorError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if active == '"' && ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if !current.is_empty() {
                        parts.push(std::mem::take(&mut current));
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return Err(ExternalEditorError::UnterminatedQuote(raw.to_string()));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if parts.is_empty() {
        return Err(ExternalEditorError::EmptyCommand);
    }
    Ok(parts)
}

/// Resolve `$VISUAL`, then `$EDITOR`, then fallback `vi` into argv.
pub fn resolve_editor_command(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, ExternalEditorError> {
    for key in ["VISUAL", "EDITOR"] {
        if let Some(value) = env(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return split_editor_command(trimmed);
            }
        }
    }
    split_editor_command("vi")
}

fn create_temp_file() -> io::Result<(PathBuf, fs::File)> {
    let directory = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..100 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("loom-tui-edit-{pid}-{sequence}.txt"));
        match OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temp editor file",
    ))
}

/// Run the configured editor on `initial` and return the edited text.
///
/// The temp file is always removed before returning, including on editor
/// failure or non-zero exit.
pub fn edit_text(
    initial: &str,
    env: &dyn Fn(&str) -> Option<String>,
    run: &mut dyn FnMut(&Path, &[String]) -> io::Result<ExitStatus>,
) -> Result<String, ExternalEditorError> {
    let command = resolve_editor_command(env)?;
    let (path, mut file) = create_temp_file().map_err(ExternalEditorError::TempFile)?;
    let write_result = file
        .write_all(initial.as_bytes())
        .and_then(|_| file.flush());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&path);
        return Err(ExternalEditorError::Write(error));
    }
    let outcome = run(&path, &command)
        .map_err(|error| ExternalEditorError::Spawn {
            program: command[0].clone(),
            error,
        })
        .and_then(|status| {
            if status.success() {
                fs::read_to_string(&path).map_err(ExternalEditorError::Read)
            } else {
                Err(ExternalEditorError::NonZeroExit(status.code()))
            }
        });
    let _ = fs::remove_file(&path);
    outcome
}

/// Spawn an editor process with inherited stdio, waiting for it to exit.
pub fn spawn_editor(path: &Path, command: &[String]) -> io::Result<ExitStatus> {
    let Some((program, args)) = command.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "editor command is empty",
        ));
    };
    Command::new(program).args(args).arg(path).status()
}

/// Edit `initial` using `$VISUAL`/`$EDITOR` (fallback `vi`) and inherited
/// terminal stdio. Callers restore the terminal before and re-enter after.
pub fn edit_text_from_env(initial: &str) -> Result<String, ExternalEditorError> {
    edit_text(initial, &|key| std::env::var(key).ok(), &mut spawn_editor)
}
