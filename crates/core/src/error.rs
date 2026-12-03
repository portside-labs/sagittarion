/// An error reported by the database server, with the details servers give.
///
/// Drivers return it wrapped in `anyhow::Error`; the app downcasts to show the position in the editor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbError {
    pub message: String,
    /// SQLSTATE or the server's own error number.
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// 1-based character position in the statement.
    pub position: Option<usize>,
}

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        DbError { message: message.into(), ..Default::default() }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        if let Some(d) = &self.detail {
            write!(f, "\nDetail: {d}")?;
        }
        if let Some(h) = &self.hint {
            write!(f, "\nHint: {h}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DbError {}

/// The character position an error points at, if it carries one.
pub fn error_position(e: &anyhow::Error) -> Option<usize> {
    e.downcast_ref::<DbError>().and_then(|d| d.position)
}

/// The error as one message: its context chain joined, without backtraces.
pub fn error_message(e: &anyhow::Error) -> String {
    format!("{e:#}")
}
