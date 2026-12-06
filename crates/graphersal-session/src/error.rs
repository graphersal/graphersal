//! [`SessionError`]: the error of every session method that does not answer in-band JSON.
//!
//! The JSON wire methods ([`Session::execute`](crate::Session::execute) and the other methods
//! that answer `{"ok": false, "error": ..}`) keep their in-band errors; every other method that
//! touches the graph, a Store or a file returns `Result<_, SessionError>` (or the typed error of
//! the graph or Store it forwards), even where it cannot fail today, so a new failure is never a
//! breaking change. `Display` is the text the front ends show (the playground, the dev server,
//! the wasm build): the diagnostic of the failed operation, with its `Help:` line where the
//! engine gives one.

use graphersal::error::{ErrorCode, GraphError};
use graphersal::persist::PersistError;

/// Why a session operation failed. `#[non_exhaustive]`: new kinds are added without a breaking
/// change; match the ones a front end treats specially and show the rest with `Display`.
/// The engine's errors are boxed, so the error stays small. Deliberately not `Serialize`: a JSON answer carries its text (`to_string()`), so a
/// `Result` cannot end up in an answer by mistake.
#[derive(Debug)]
#[non_exhaustive]
pub enum SessionError {
    /// The graph refused the operation: a view the current thread may not have
    /// ([`GraphError::GraphViewHeld`]), an operation the storage does not support, a unit
    /// error. `Display` is the error's message.
    Graph(Box<GraphError>),
    /// A Store operation failed. `Display` is the error's message.
    Persist(Box<PersistError>),
    /// The request cannot be served as asked: malformed JSON, an unknown name, kind or job, a
    /// value out of range. The text says what and how to fix it.
    Invalid(String),
    /// The engine operation failed: the text is its diagnostic (the message, and the `Help:`
    /// line where the engine gives one).
    Failed(String),
    /// An engine operation failed with an error of a known class: its
    /// [`ErrorCode`] and its diagnostic text (as [`SessionError::Failed`]).
    Coded {
        /// The class of the error.
        code: ErrorCode,
        /// The diagnostic (the message, and the `Help:` line where the engine gives one).
        text: String,
    },
    /// An `If-Match` precondition failed: the document has another revision (code 5009).
    RevisionMismatch {
        /// The document's current revision, `None` when it does not exist.
        current: Option<String>,
        /// The message.
        text: String,
    },
    /// An `If-None-Match: *` precondition failed: the document exists already (code 5010).
    /// The payload is the message.
    AlreadyExists(String),
}

impl SessionError {
    /// A request the session cannot serve ([`SessionError::Invalid`]).
    pub fn invalid(text: impl Into<String>) -> Self {
        SessionError::Invalid(text.into())
    }

    /// A failed engine operation with its diagnostic ([`SessionError::Failed`]).
    pub fn failed(text: impl Into<String>) -> Self {
        SessionError::Failed(text.into())
    }

    /// A failed engine operation of a known class ([`SessionError::Coded`]).
    pub fn coded(code: ErrorCode, text: impl Into<String>) -> Self {
        SessionError::Coded {
            code,
            text: text.into(),
        }
    }

    /// The error's class, the code of the HTTP answer (`crate::problem`): a graph or Store error
    /// its own code, [`SessionError::Invalid`] [`ErrorCode::INVALID_REQUEST`],
    /// [`SessionError::Failed`] [`ErrorCode::OPERATION_FAILED`], [`SessionError::Coded`] its
    /// code.
    pub fn code(&self) -> ErrorCode {
        match self {
            SessionError::Graph(err) => err.code(),
            SessionError::Persist(err) => err.code(),
            SessionError::Invalid(_) => ErrorCode::INVALID_REQUEST,
            SessionError::Failed(_) => ErrorCode::OPERATION_FAILED,
            SessionError::Coded { code, .. } => *code,
            SessionError::RevisionMismatch { .. } => {
                ErrorCode::from(crate::problem::codes::REVISION_MISMATCH)
            }
            SessionError::AlreadyExists(_) => {
                ErrorCode::from(crate::problem::codes::ALREADY_EXISTS)
            }
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Graph(err) => write!(f, "{err}"),
            SessionError::Persist(err) => write!(f, "{err}"),
            SessionError::Invalid(text)
            | SessionError::Failed(text)
            | SessionError::RevisionMismatch { text, .. }
            | SessionError::AlreadyExists(text)
            | SessionError::Coded { text, .. } => f.write_str(text),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionError::Graph(err) => Some(&**err),
            SessionError::Persist(err) => Some(&**err),
            SessionError::Invalid(_)
            | SessionError::Failed(_)
            | SessionError::Coded { .. }
            | SessionError::RevisionMismatch { .. }
            | SessionError::AlreadyExists(_) => None,
        }
    }
}

impl From<GraphError> for SessionError {
    fn from(err: GraphError) -> Self {
        SessionError::Graph(Box::new(err))
    }
}

impl From<PersistError> for SessionError {
    fn from(err: PersistError) -> Self {
        SessionError::Persist(Box::new(err))
    }
}

/// A failed engine operation: its code and its diagnostic ([`SessionError::Coded`]).
impl From<graphersal::TraverserError> for SessionError {
    fn from(err: graphersal::TraverserError) -> Self {
        SessionError::coded(err.code(), graphersal::error::format_diagnostic(&err))
    }
}

/// A failed engine operation: its code and its diagnostic ([`SessionError::Coded`]).
impl From<Box<graphersal::TraverserError>> for SessionError {
    fn from(err: Box<graphersal::TraverserError>) -> Self {
        SessionError::coded(err.code(), graphersal::error::format_diagnostic(&*err))
    }
}

/// An engine error type with its [`ErrorCode`] (`code()` of each).
pub(crate) trait EngineError: graphersal::error::DiagnosticError {
    /// The error's class.
    fn error_code(&self) -> ErrorCode;
}

macro_rules! engine_errors {
    ($($ty:ty),+) => {
        $(impl EngineError for $ty {
            fn error_code(&self) -> ErrorCode {
                self.code()
            }
        })+
    };
}

engine_errors!(
    graphersal::TraverserError,
    GraphError,
    graphersal::error::SchemaError,
    graphersal::error::DefinitionError,
    graphersal::error::ScriptError,
    graphersal::error::IOError,
    graphersal::error::ValueError,
    PersistError
);

/// The failure of an engine operation: its code and its rendered diagnostic
/// ([`SessionError::Coded`]), for the operations that answer the diagnostic text.
pub(crate) fn diagnostic<E: EngineError + ?Sized>(err: &E) -> SessionError {
    SessionError::coded(err.error_code(), graphersal::error::format_diagnostic(err))
}

/// A diagnostic text of a failed operation ([`SessionError::Failed`]).
impl From<String> for SessionError {
    fn from(text: String) -> Self {
        SessionError::Failed(text)
    }
}

/// A diagnostic text of a failed operation ([`SessionError::Failed`]).
impl From<&str> for SessionError {
    fn from(text: &str) -> Self {
        SessionError::Failed(text.to_string())
    }
}

/// The text a front end shows ([`Display`](std::fmt::Display)), for the JSON answers that carry
/// errors as strings.
impl From<SessionError> for String {
    fn from(err: SessionError) -> Self {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_keeps_the_text_of_every_kind() {
        assert_eq!(SessionError::invalid("bad").to_string(), "bad");
        assert_eq!(SessionError::failed("worse").to_string(), "worse");
        let view = SessionError::from(GraphError::unsupported("stores"));
        assert_eq!(
            view.to_string(),
            GraphError::unsupported("stores").to_string()
        );
        assert!(std::error::Error::source(&view).is_some());
        assert_eq!(String::from(SessionError::from("x")), "x");
    }
}
