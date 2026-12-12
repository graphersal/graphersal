//! [`ErrorCode`]: the numeric class of an engine error, the same number in every front end.
//!
//! The numbers belong to ONE code table, kept by the HTTP layer of the workspace
//! (`graphersal-session`'s `problem` module, which adds a stable title, an HTTP status and
//! whether a retry can help, and generates the book page "HTTP API errors" from it). The engine
//! itself knows only the numbers of the errors it raises, here, so that a script's error keeps
//! its class on its way out (a Rhai runtime error carries the code as the tag of its
//! [`Dynamic`](rhai::Dynamic) payload, see `script::error_code_of`) and no front end re-parses a
//! diagnostic text to find it.
//!
//! Ranges: `0001`-`0999` general and protocol, `1000` validation before execution, `2000`
//! security, `3000` execution, `4000` persistence and durability, `5000` data integrity and
//! schema, `6000` resources and limits, `7000` database state, `8000` transactions (reserved),
//! `9000` administration (reserved). The `x000` code of each group is its generic code. The
//! sub-ranges `x500`-`x999` and `9500`-`9999` belong to hosts (a server built on the engine).
//! New codes may be added at any time; a code's meaning never changes.

#[cfg(feature = "persist")]
use crate::persist::{PersistError, StoreFailure};
use crate::value::EmbedError;

use super::{
    DefinitionError, GraphError, IOError, OperatorFailure, SchemaError, ScriptError,
    TraverserError, ValueError,
};

/// The numeric class of an engine error (module docs): `#[non_exhaustive]` newtype over the
/// number, with one associated constant per code the engine raises. Compare codes with `==` or
/// read the number with [`ErrorCode::get`]; [`ErrorCode::ALL`] lists the engine's codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct ErrorCode(u16);

macro_rules! error_codes {
    ($($(#[$doc:meta])* $name:ident = $code:literal, $text:literal;)+) => {
        impl ErrorCode {
            $($(#[$doc])* pub const $name: ErrorCode = ErrorCode($code);)+

            /// Every code the engine raises, in ascending order.
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$name),+];

            /// The code's name in snake_case (`syntax_error`), the same name the HTTP layer's
            /// table gives it; `None` for a number the engine does not raise.
            pub fn name(self) -> Option<&'static str> {
                match self.0 {
                    $($code => Some($text),)+
                    _ => None,
                }
            }
        }
    };
}

error_codes! {
    /// `0001`: an unexpected failure (the general code).
    INTERNAL_ERROR = 1, "internal_error";
    /// `1000`: a request that cannot be served as asked (the generic validation code).
    INVALID_REQUEST = 1000, "invalid_request";
    /// `1001`: a query text that does not parse (Rhai, GQL syntax).
    SYNTAX_ERROR = 1001, "syntax_error";
    /// `1002`: a call of a function or step the DSL does not have.
    UNKNOWN_FUNCTION = 1002, "unknown_function";
    /// `1003`: a GQL query that parses but means nothing (an unknown variable, a misplaced
    /// aggregate).
    GQL_SEMANTIC_ERROR = 1003, "gql_semantic_error";
    /// `1004`: an invalid query parameter (name, value, depth).
    INVALID_PARAMETER = 1004, "invalid_parameter";
    /// `1005`: a parameter the saved query needs and the call does not give.
    MISSING_PARAMETER = 1005, "missing_parameter";
    /// `1006`: a parameter the saved query does not declare.
    UNKNOWN_PARAMETER = 1006, "unknown_parameter";
    /// `1007`: a parameter value of the wrong type for its declaration.
    INVALID_ARGUMENT = 1007, "invalid_argument";
    /// `1010`: a saved query that does not exist.
    UNKNOWN_SAVED_QUERY = 1010, "unknown_saved_query";
    /// `1011`: a saved query whose definition is invalid (body, declared parameters).
    INVALID_SAVED_QUERY = 1011, "invalid_saved_query";
    /// `1012`: a catalog definition (index, job, rule) that does not exist.
    UNKNOWN_DEFINITION = 1012, "unknown_definition";
    /// `1020`: a schema document that is not valid.
    INVALID_SCHEMA_DOCUMENT = 1020, "invalid_schema_document";
    /// `1030`: an invalid, locked or too high option.
    INVALID_OPTION = 1030, "invalid_option";
    /// `1040`: a definition with invalid fields (name, folder, field, parameter).
    INVALID_DEFINITION = 1040, "invalid_definition";
    /// `1050`: a traversal built wrongly (a misplaced step, a modulator without its step, an
    /// undeclared step label).
    INVALID_TRAVERSAL = 1050, "invalid_traversal";
    /// `2000`: a request refused for a security reason (the generic security code).
    FORBIDDEN = 2000, "forbidden";
    /// `2004`: the access policy (the host's `Authorizer`) denies the operation.
    PERMISSION_DENIED = 2004, "permission_denied";
    /// `3000`: an operation that failed while it ran (the generic execution code).
    OPERATION_FAILED = 3000, "operation_failed";
    /// `3001`: a value of the wrong type for the operation.
    TYPE_ERROR = 3001, "type_error";
    /// `3002`: a property that the element does not have.
    PROPERTY_NOT_FOUND = 3002, "property_not_found";
    /// `3003`: a step, construct or operation that is not supported.
    UNSUPPORTED = 3003, "unsupported";
    /// `3004`: a `merge_v` whose vertex cannot be resolved.
    MERGE_VERTEX_UNRESOLVED = 3004, "merge_vertex_unresolved";
    /// `3005`: an invalid merge map or override.
    INVALID_MERGE = 3005, "invalid_merge";
    /// `3006`: a vertex or edge that does not exist.
    ELEMENT_NOT_FOUND = 3006, "element_not_found";
    /// `3007`: an arithmetic failure (overflow, division by zero, a `math()` expression).
    ARITHMETIC_ERROR = 3007, "arithmetic_error";
    /// `3008`: an invalid value for the operation (a JSON path, a pattern, a temporal value).
    INVALID_VALUE = 3008, "invalid_value";
    /// `3009`: the query ran into a `fail()` step.
    FAIL_STEP = 3009, "fail_step";
    /// `3010`: any other failure of a script.
    SCRIPT_ERROR = 3010, "script_error";
    /// `3011`: an embedding model or embedder that failed or is missing.
    EMBEDDER_ERROR = 3011, "embedder_error";
    /// `3012`: a file a script reads or writes failed.
    FILE_ERROR = 3012, "file_error";
    /// `4000`: a persistence failure (the generic persistence code).
    PERSISTENCE_FAILED = 4000, "persistence_failed";
    /// `4001`: the storage or the file system failed.
    STORAGE_FAILED = 4001, "storage_failed";
    /// `4002`: the disk is full.
    DISK_FULL = 4002, "disk_full";
    /// `4003`: the store is damaged or in maintenance mode.
    STORE_DAMAGED = 4003, "store_damaged";
    /// `4004`: a commit could not be made durable (journal, sync).
    COMMIT_FAILED = 4004, "commit_failed";
    /// `4005`: a rollback failed; the graph is poisoned.
    ROLLBACK_FAILED = 4005, "rollback_failed";
    /// `4006`: the store is locked by another process.
    STORE_LOCKED = 4006, "store_locked";
    /// `4007`: a format or version this release cannot read or write.
    UNSUPPORTED_FORMAT = 4007, "unsupported_format";
    /// `4008`: a backup stopped on damage.
    BACKUP_FAILED = 4008, "backup_failed";
    /// `5000`: a data integrity conflict (the generic data code).
    DATA_CONFLICT = 5000, "data_conflict";
    /// `5001`: a write the schema refuses.
    SCHEMA_VIOLATION = 5001, "schema_violation";
    /// `5002`: a schema that the graph's existing data violates.
    EXISTING_DATA_VIOLATES_SCHEMA = 5002, "existing_data_violates_schema";
    /// `5003`: an element removed in the meantime.
    ELEMENT_REMOVED = 5003, "element_removed";
    /// `5004`: an id that is already taken.
    DUPLICATE_ID = 5004, "duplicate_id";
    /// `5005`: a value a unique index already holds.
    UNIQUE_VIOLATION = 5005, "unique_violation";
    /// `5006`: a write of a property a vector rule computes.
    DERIVED_PROPERTY = 5006, "derived_property";
    /// `5007`: an invalid property value, property path or label.
    INVALID_PROPERTY_VALUE = 5007, "invalid_property_value";
    /// `5008`: a commit a commit hook vetoed.
    COMMIT_REJECTED = 5008, "commit_rejected";
    /// `5011`: a definition that conflicts with another (or with the data, for a unique index).
    DEFINITION_CONFLICT = 5011, "definition_conflict";
    /// `5012`: a vector rule that could not fill its property.
    VECTOR_RULE_FAILED = 5012, "vector_rule_failed";
    /// `6000`: a limit was reached (the generic limits code).
    LIMIT_EXCEEDED = 6000, "limit_exceeded";
    /// `6001`: the run was cancelled.
    CANCELLED = 6001, "cancelled";
    /// `6002`: the run took longer than its time budget.
    TIMEOUT = 6002, "timeout";
    /// `6003`: the memory budget was exceeded.
    MEMORY_BUDGET = 6003, "memory_budget";
    /// `6004`: a script or traversal limit was reached (operations, sizes, depth, repeats).
    SCRIPT_LIMIT = 6004, "script_limit";
    /// `6007`: too many definitions of one kind.
    TOO_MANY_DEFINITIONS = 6007, "too_many_definitions";
    /// `7000`: an operation the database's state does not allow (the generic state code).
    STATE_CONFLICT = 7000, "state_conflict";
    /// `7003`: the database is read-only.
    READ_ONLY = 7003, "read_only";
    /// `7007`: an operation that conflicts with one running (a backup, a job, a prune).
    OPERATION_RUNNING = 7007, "operation_running";
}

impl ErrorCode {
    /// The code of `number`, also one the engine does not raise itself (a host's own code).
    pub const fn new(number: u16) -> ErrorCode {
        ErrorCode(number)
    }

    /// The number (`1001`).
    pub const fn get(self) -> u16 {
        self.0
    }

    /// The generic code of this code's group (`1001` -> `1000`, `0007` -> `0001`).
    pub const fn generic(self) -> ErrorCode {
        if self.0 < 1000 {
            ErrorCode(1)
        } else {
            ErrorCode(self.0 / 1000 * 1000)
        }
    }
}

/// `0001`, `1001`: four digits, as the documentation writes codes.
impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}", self.0)
    }
}

impl TraverserError {
    /// The [`ErrorCode`] of the error: the code of its root cause (a failed step's cause, the
    /// error behind a respelled diagnostic).
    pub fn code(&self) -> ErrorCode {
        match self {
            TraverserError::Value(err) => err.code(),
            TraverserError::Graph(err) => err.code(),
            TraverserError::Io(err) => err.code(),
            TraverserError::Script(err) => err.code(),
            TraverserError::Schema(err) => err.code(),
            TraverserError::StepFailed { source, .. } | TraverserError::Spelled { source, .. } => {
                source.code()
            }
            TraverserError::QueryExecution { .. } => ErrorCode::OPERATION_FAILED,
            TraverserError::NotImplemented { .. }
            | TraverserError::UnsupportedCardinality { .. } => ErrorCode::UNSUPPORTED,
            TraverserError::PathArenaExhausted { .. }
            | TraverserError::SackArenaExhausted { .. }
            | TraverserError::RepeatLimitExceeded { .. }
            | TraverserError::BulkOverflow { .. }
            | TraverserError::BulkExpansionLimit { .. } => ErrorCode::SCRIPT_LIMIT,
            TraverserError::Timeout { .. } => ErrorCode::TIMEOUT,
            TraverserError::Cancelled { .. } => ErrorCode::CANCELLED,
            TraverserError::Embed(err) => err.code(),
            TraverserError::InvalidOption { .. }
            | TraverserError::LockedOption { .. }
            | TraverserError::OptionAboveCeiling { .. } => ErrorCode::INVALID_OPTION,
            TraverserError::PermissionDenied { .. } => ErrorCode::PERMISSION_DENIED,
            TraverserError::ResourceLimitExceeded { limit, .. } => {
                if limit.contains("memory") || limit.contains("materialized") {
                    ErrorCode::MEMORY_BUDGET
                } else {
                    ErrorCode::SCRIPT_LIMIT
                }
            }
            TraverserError::UnknownLoopName { .. }
            | TraverserError::RepeatWithoutBody { .. }
            | TraverserError::RepeatInject { .. }
            | TraverserError::OptionWithoutBranch { .. }
            | TraverserError::OtherVWithoutOrigin { .. }
            | TraverserError::InvalidRange { .. }
            | TraverserError::InvalidModulator { .. }
            | TraverserError::SourceStepInChild { .. }
            | TraverserError::UnknownLayerOrigin { .. }
            | TraverserError::TokenPropertyOutsideAdd { .. } => ErrorCode::INVALID_TRAVERSAL,
            TraverserError::InvalidMergeMap { .. } | TraverserError::MergeOverride { .. } => {
                ErrorCode::INVALID_MERGE
            }
            TraverserError::MergeVertexUnresolved { .. } => ErrorCode::MERGE_VERTEX_UNRESOLVED,
            TraverserError::Fail { .. } => ErrorCode::FAIL_STEP,
            TraverserError::MathExpression { .. } => ErrorCode::ARITHMETIC_ERROR,
            #[cfg(feature = "gql")]
            TraverserError::Gql { kind, .. } => match kind {
                super::GqlErrorKind::Syntax => ErrorCode::SYNTAX_ERROR,
                super::GqlErrorKind::Semantic => ErrorCode::GQL_SEMANTIC_ERROR,
                super::GqlErrorKind::Refused | super::GqlErrorKind::NotYet => {
                    ErrorCode::UNSUPPORTED
                }
                super::GqlErrorKind::Limit => ErrorCode::SCRIPT_LIMIT,
                super::GqlErrorKind::Data => ErrorCode::ARITHMETIC_ERROR,
            },
        }
    }
}

impl ValueError {
    /// The [`ErrorCode`] of the error.
    pub fn code(&self) -> ErrorCode {
        match self {
            ValueError::CastException { .. }
            | ValueError::IncomparableValues { .. }
            | ValueError::InvalidTypeOperation { .. }
            | ValueError::LocalElementType { .. }
            | ValueError::LabelStepElementKind { .. }
            | ValueError::ListFunctionInput { .. }
            | ValueError::StringFunctionInput { .. }
            | ValueError::TemporalInput { .. } => ErrorCode::TYPE_ERROR,
            ValueError::PropertyNotFound { .. } => ErrorCode::PROPERTY_NOT_FOUND,
            ValueError::UndeclaredLabel { .. } => ErrorCode::INVALID_TRAVERSAL,
            ValueError::InvalidNumber { .. } => ErrorCode::ARITHMETIC_ERROR,
            ValueError::UnsupportedCastTarget { .. } => ErrorCode::UNSUPPORTED,
            ValueError::OperatorFailed { kind, .. } => match kind {
                OperatorFailure::Overflow | OperatorFailure::DivisionByZero => {
                    ErrorCode::ARITHMETIC_ERROR
                }
                OperatorFailure::IncompatibleOperands { .. } => ErrorCode::TYPE_ERROR,
            },
            ValueError::PathNotDefined
            | ValueError::SampleWeight { .. }
            | ValueError::ShortestPathDistance { .. }
            | ValueError::InvalidJsonPath { .. }
            | ValueError::InvalidGlobPattern { .. }
            | ValueError::InvalidRegex { .. }
            | ValueError::NumericIdComparison { .. }
            | ValueError::TemporalParse { .. }
            | ValueError::Temporal { .. }
            | ValueError::Vector { .. } => ErrorCode::INVALID_VALUE,
        }
    }
}

impl GraphError {
    /// The [`ErrorCode`] of the error. A commit a hook vetoed takes the code of the hook's
    /// refusal ([`HookRefusal::with_code`](crate::changes::HookRefusal::with_code), such as a
    /// read-only gate's [`ErrorCode::READ_ONLY`]), or [`ErrorCode::COMMIT_FAILED`] when the
    /// journal behind the hook failed, else [`ErrorCode::COMMIT_REJECTED`].
    pub fn code(&self) -> ErrorCode {
        match self {
            GraphError::VertexNotFound { .. } | GraphError::EdgeNotFound { .. } => {
                ErrorCode::ELEMENT_NOT_FOUND
            }
            GraphError::VertexIdUniqueConstraint { .. }
            | GraphError::EdgeIdUniqueConstraint { .. } => ErrorCode::DUPLICATE_ID,
            GraphError::ElementRemoved { .. } => ErrorCode::ELEMENT_REMOVED,
            GraphError::InvalidElementState { .. } | GraphError::UnitNotHeld { .. } => {
                ErrorCode::OPERATION_FAILED
            }
            GraphError::InvalidLabel { .. }
            | GraphError::InvalidPropertyValue { .. }
            | GraphError::InvalidPropertyPath { .. } => ErrorCode::INVALID_PROPERTY_VALUE,
            GraphError::Schema(err) => err.code(),
            GraphError::Definition(err) => err.code(),
            GraphError::CommitRejected { source, .. } => {
                hook_error_code(source.as_ref()).unwrap_or(ErrorCode::COMMIT_REJECTED)
            }
            GraphError::MarkUnavailable { .. }
            | GraphError::MarkRejected { .. }
            | GraphError::GraphViewHeld { .. } => ErrorCode::STATE_CONFLICT,
            GraphError::Unsupported { .. } => ErrorCode::UNSUPPORTED,
            GraphError::StorageFailed { source, .. } => {
                if chain_has_storage_full(source.as_ref()) {
                    ErrorCode::DISK_FULL
                } else {
                    ErrorCode::STORAGE_FAILED
                }
            }
            GraphError::RollbackFailed { .. } | GraphError::Poisoned { .. } => {
                ErrorCode::ROLLBACK_FAILED
            }
            GraphError::SequenceOverflow { .. } => ErrorCode::LIMIT_EXCEEDED,
            GraphError::InvalidChangeSet { .. } => ErrorCode::INVALID_REQUEST,
            GraphError::ResourceLimitExceeded { .. } => ErrorCode::MEMORY_BUDGET,
            GraphError::DerivedProperty { .. } => ErrorCode::DERIVED_PROPERTY,
            GraphError::VectorRuleFailed { .. } | GraphError::VectorRuleModelMissing { .. } => {
                ErrorCode::VECTOR_RULE_FAILED
            }
            GraphError::UniqueViolation { .. } => ErrorCode::UNIQUE_VIOLATION,
        }
    }
}

/// The code a commit hook's error names: a [`HookRefusal`](crate::changes::HookRefusal) with a
/// code, a persistence failure (the journal), or `None` for any other veto.
fn hook_error_code(source: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(source);
    while let Some(err) = current {
        if let Some(refusal) = err.downcast_ref::<crate::graph::HookRefusal>() {
            return refusal.code();
        }
        #[cfg(feature = "persist")]
        if let Some(err) = err.downcast_ref::<PersistError>() {
            return Some(match err.code() {
                ErrorCode::READ_ONLY | ErrorCode::DISK_FULL | ErrorCode::STORE_DAMAGED => {
                    err.code()
                }
                _ => ErrorCode::COMMIT_FAILED,
            });
        }
        if err.downcast_ref::<std::io::Error>().is_some() {
            return Some(if chain_has_storage_full(err) {
                ErrorCode::DISK_FULL
            } else {
                ErrorCode::COMMIT_FAILED
            });
        }
        current = err.source();
    }
    None
}

/// Whether an I/O error in the chain of `err` is a full disk.
fn chain_has_storage_full(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::StorageFull
        {
            return true;
        }
        current = err.source();
    }
    false
}

impl SchemaError {
    /// The [`ErrorCode`] of the error.
    pub fn code(&self) -> ErrorCode {
        match self {
            SchemaError::InvalidSchema { .. } => ErrorCode::INVALID_SCHEMA_DOCUMENT,
            SchemaError::ExistingDataViolatesSchema { .. } => {
                ErrorCode::EXISTING_DATA_VIOLATES_SCHEMA
            }
            SchemaError::UnknownVertexLabel { .. }
            | SchemaError::UnknownEdgeLabel { .. }
            | SchemaError::InvalidEdgeTopology { .. }
            | SchemaError::UndeclaredProperty { .. }
            | SchemaError::MissingRequiredProperty { .. }
            | SchemaError::RequiredPropertyRemoval { .. }
            | SchemaError::TypeMismatch { .. }
            | SchemaError::CoercionFailed { .. }
            | SchemaError::ConstraintViolation { .. }
            | SchemaError::InvalidPattern { .. } => ErrorCode::SCHEMA_VIOLATION,
        }
    }
}

impl DefinitionError {
    /// The [`ErrorCode`] of the error: an unknown saved query is
    /// [`ErrorCode::UNKNOWN_SAVED_QUERY`], an unknown definition of another kind
    /// [`ErrorCode::UNKNOWN_DEFINITION`].
    pub fn code(&self) -> ErrorCode {
        match self {
            DefinitionError::InvalidName { .. }
            | DefinitionError::InvalidFolder { .. }
            | DefinitionError::InvalidField { .. }
            | DefinitionError::InvalidParameter { .. }
            | DefinitionError::Malformed { .. } => ErrorCode::INVALID_DEFINITION,
            DefinitionError::TooManyDefinitions { .. } => ErrorCode::TOO_MANY_DEFINITIONS,
            DefinitionError::NotFound { kind, .. } => {
                if kind == "query" {
                    ErrorCode::UNKNOWN_SAVED_QUERY
                } else {
                    ErrorCode::UNKNOWN_DEFINITION
                }
            }
            DefinitionError::Conflict { .. }
            | DefinitionError::IndexTypeMismatch { .. }
            | DefinitionError::UniqueIndexDuplicates { .. } => ErrorCode::DEFINITION_CONFLICT,
        }
    }
}

impl ScriptError {
    /// The [`ErrorCode`] of the error.
    pub fn code(&self) -> ErrorCode {
        match self {
            ScriptError::Eval { .. }
            | ScriptError::ReturnedClosure { .. }
            | ScriptError::QueryReturnedWrite { .. } => ErrorCode::SCRIPT_ERROR,
            ScriptError::UnsupportedStep { .. } => ErrorCode::UNSUPPORTED,
            ScriptError::ArgumentMismatch { .. } => ErrorCode::TYPE_ERROR,
            ScriptError::InvalidParameter { .. } => ErrorCode::INVALID_PARAMETER,
            ScriptError::QueryNotAtStart { .. } => ErrorCode::INVALID_TRAVERSAL,
            ScriptError::QueryDepthExceeded { .. } => ErrorCode::SCRIPT_LIMIT,
            ScriptError::UnknownQueryArgument { .. } => ErrorCode::UNKNOWN_PARAMETER,
            ScriptError::MissingQueryArgument { .. } => ErrorCode::MISSING_PARAMETER,
            ScriptError::InvalidQueryArgument { .. } => ErrorCode::INVALID_ARGUMENT,
            ScriptError::InvalidQueryBody { .. }
            | ScriptError::UndeclaredQueryParameter { .. }
            | ScriptError::UnusedQueryParameter { .. } => ErrorCode::INVALID_SAVED_QUERY,
        }
    }
}

impl IOError {
    /// The [`ErrorCode`] of the error: a graph error behind it keeps its own code, every other
    /// I/O failure is [`ErrorCode::FILE_ERROR`].
    pub fn code(&self) -> ErrorCode {
        match self {
            IOError::Graph(err) => err.code(),
            IOError::FileRead { .. }
            | IOError::XmlParse { .. }
            | IOError::FileWrite { .. }
            | IOError::GraphSONParse { .. }
            | IOError::UnsupportedGraphSON { .. }
            | IOError::InputTooLarge { .. }
            | IOError::UnsupportedFormat { .. }
            | IOError::MissingAttribute { .. }
            | IOError::InvalidAttributeValue { .. }
            | IOError::NonFiniteFloat { .. }
            | IOError::AmbiguousContainerImport { .. }
            | IOError::InvalidJsonValue { .. }
            | IOError::DanglingEdges { .. } => ErrorCode::FILE_ERROR,
            #[cfg(feature = "serde")]
            IOError::JsonParse(_) => ErrorCode::FILE_ERROR,
            #[cfg(feature = "persist")]
            IOError::Snapshot { .. } => ErrorCode::FILE_ERROR,
        }
    }
}

impl EmbedError {
    /// The [`ErrorCode`] of the error: a cancelled embedding is [`ErrorCode::CANCELLED`], every
    /// other failure [`ErrorCode::EMBEDDER_ERROR`].
    pub fn code(&self) -> ErrorCode {
        match self {
            EmbedError::Cancelled => ErrorCode::CANCELLED,
            EmbedError::UnknownEmbedder { .. }
            | EmbedError::NotText { .. }
            | EmbedError::NoFeatures { .. }
            | EmbedError::BadOutput { .. }
            | EmbedError::Unavailable { .. }
            | EmbedError::Failed { .. }
            | EmbedError::SchemaNotAttached { .. }
            | EmbedError::NoDeclaredEmbedder { .. }
            | EmbedError::ModelConflict { .. }
            | EmbedError::ModelNotRegistered { .. }
            | EmbedError::TextQueryKey { .. } => ErrorCode::EMBEDDER_ERROR,
        }
    }
}

#[cfg(feature = "persist")]
impl PersistError {
    /// The [`ErrorCode`] of the error.
    pub fn code(&self) -> ErrorCode {
        match self {
            PersistError::Io { source, .. } => {
                if source.kind() == std::io::ErrorKind::StorageFull {
                    ErrorCode::DISK_FULL
                } else {
                    ErrorCode::STORAGE_FAILED
                }
            }
            PersistError::Corrupt { .. }
            | PersistError::Maintenance { .. }
            | PersistError::DamageFound { .. } => ErrorCode::STORE_DAMAGED,
            PersistError::UnsupportedVersion { .. }
            | PersistError::UnsupportedContent { .. }
            | PersistError::OlderFormat { .. } => ErrorCode::UNSUPPORTED_FORMAT,
            PersistError::MemoryBudget { .. } => ErrorCode::MEMORY_BUDGET,
            // A target, base or snapshot kind that does not fit this store: the request
            // asks for a state the store cannot give.
            PersistError::LayerBaseMismatch { .. }
            | PersistError::SnapshotKindMismatch { .. }
            | PersistError::TargetNotReached { .. } => ErrorCode::STATE_CONFLICT,
            PersistError::LineageMismatch { .. }
            | PersistError::Gap { .. }
            | PersistError::Encode { .. }
            | PersistError::NotAStore { .. }
            | PersistError::Journal(_) => ErrorCode::PERSISTENCE_FAILED,
            PersistError::CommitTooLarge { .. } => ErrorCode::LIMIT_EXCEEDED,
            PersistError::Poisoned { .. } => ErrorCode::ROLLBACK_FAILED,
            PersistError::Locked { .. } => ErrorCode::STORE_LOCKED,
            PersistError::DirectoryNotEmpty { .. } => ErrorCode::STATE_CONFLICT,
            PersistError::Store { cause, .. } => store_failure_code(*cause),
            PersistError::ReadOnly { .. } | PersistError::IsBackup { .. } => ErrorCode::READ_ONLY,
            // A refused backup (no damage known for a backup from memory, a target that is no
            // backup of this store): nothing failed, the store's state does not allow it.
            PersistError::BackupRefused { .. } => ErrorCode::STATE_CONFLICT,
            PersistError::BackupDamaged(_) => ErrorCode::BACKUP_FAILED,
            PersistError::Graph(err) => err.code(),
        }
    }
}

/// The code of a refused Store operation, by its cause.
#[cfg(feature = "persist")]
fn store_failure_code(cause: StoreFailure) -> ErrorCode {
    match cause {
        StoreFailure::BackupRunning | StoreFailure::PruneRunning | StoreFailure::FilesInUse => {
            ErrorCode::OPERATION_RUNNING
        }
        StoreFailure::NameTooLong | StoreFailure::InvalidModel => ErrorCode::INVALID_REQUEST,
        StoreFailure::LockPoisoned => ErrorCode::ROLLBACK_FAILED,
        StoreFailure::JournalSyncFailed
        | StoreFailure::ReloadFailed
        | StoreFailure::AutoCheckpointFailed
        | StoreFailure::CopyDoesNotVerify => ErrorCode::PERSISTENCE_FAILED,
        StoreFailure::KeptSnapshotDamaged
        | StoreFailure::BlobDamaged
        | StoreFailure::DamagedSource
        | StoreFailure::UpgradeModelDamaged => ErrorCode::STORE_DAMAGED,
        StoreFailure::MissingCapability => ErrorCode::UNSUPPORTED,
        StoreFailure::Cancelled => ErrorCode::CANCELLED,
        StoreFailure::Closed
        | StoreFailure::NameTaken
        | StoreFailure::SnapshotExists
        | StoreFailure::NoSnapshot
        | StoreFailure::NothingAfterTarget
        | StoreFailure::UnknownAtticEntry
        | StoreFailure::AtticLineageChanged
        | StoreFailure::ChangedSinceRollback
        | StoreFailure::AtticBaseMissing
        | StoreFailure::NotABackup
        | StoreFailure::ChangedConcurrently
        | StoreFailure::Stopped
        | StoreFailure::AlreadyCurrent
        | StoreFailure::UpgradeNeedsCopy
        | StoreFailure::UnknownModel
        | StoreFailure::BlobUnavailable
        | StoreFailure::ModelUnavailable
        | StoreFailure::ModelDoesNotFit
        | StoreFailure::ModelInUse
        | StoreFailure::ModelRevisionExists
        | StoreFailure::LayerStore => ErrorCode::STATE_CONFLICT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_ascending_and_named() {
        for pair in ErrorCode::ALL.windows(2) {
            assert!(pair[0] < pair[1], "{} before {}", pair[0], pair[1]);
        }
        for code in ErrorCode::ALL {
            assert!(code.name().is_some(), "{code}");
            assert!(code.get() >= 1 && code.get() <= 9999, "{code}");
            let generic = code.generic();
            assert!(
                ErrorCode::ALL.contains(&generic),
                "the generic code {generic} of {code} is listed"
            );
        }
        assert_eq!(ErrorCode::SYNTAX_ERROR.to_string(), "1001");
        assert_eq!(ErrorCode::INTERNAL_ERROR.to_string(), "0001");
        assert_eq!(ErrorCode::new(7).generic(), ErrorCode::INTERNAL_ERROR);
    }

    #[test]
    fn a_step_failure_has_the_code_of_its_cause() {
        let err = TraverserError::StepFailed {
            step_name: "math".into(),
            step_index: Some(0),
            child_index: None,
            frame: None,
            element_id: None,
            source: Box::new(TraverserError::Fail {
                message: "boom".into(),
                value: "v[1]".into(),
            }),
            spelling: crate::traversal::Spelling::default(),
        };
        assert_eq!(err.code(), ErrorCode::FAIL_STEP);
    }
}
