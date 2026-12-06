use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Corrupt(String),
    Syntax(String),
    Query(String),
    Schema(String),
    Quota(String),
    NotFound(String),
    /// A bug in the engine was caught while serving a request.
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Corrupt(s) => write!(f, "corrupt: {s}"),
            Error::Syntax(s) => write!(f, "syntax: {s}"),
            Error::Query(s) => write!(f, "query: {s}"),
            Error::Schema(s) => write!(f, "schema: {s}"),
            Error::Quota(s) => write!(f, "quota: {s}"),
            Error::NotFound(s) => write!(f, "not found: {s}"),
            Error::Internal(s) => write!(f, "internal: {s}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
impl Error {
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Io(_) => "io",
            Error::Corrupt(_) => "corrupt",
            Error::Syntax(_) => "syntax",
            Error::Query(_) => "query",
            Error::Schema(_) => "schema",
            Error::Quota(_) => "quota",
            Error::NotFound(_) => "not_found",
            Error::Internal(_) => "internal",
        }
    }
}
pub fn q<T>(s: impl Into<String>) -> Result<T> {
    Err(Error::Query(s.into()))
}
