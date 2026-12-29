//! Parser errors. Every variant carries a [`Span`] into the query source;
//! none of the front end panics on any input (enforced by fuzz tests).

use crate::span::Span;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error("{message}")]
    Lex { message: String, span: Span },

    #[error("expected {expected}, found {found}")]
    Unexpected {
        expected: String,
        found: String,
        span: Span,
    },

    #[error(
        "'{word}' is a reserved word and cannot be used as {usage} (backquote it to use it as a name)"
    )]
    ReservedWord {
        word: String,
        usage: &'static str,
        span: Span,
    },

    #[error("expression nesting exceeds the depth limit ({limit})")]
    RecursionLimit { limit: usize, span: Span },

    /// More operators applied one on another than the limit, as a long flat
    /// `a AND b AND …` is.
    #[error(
        "this expression chains too many operators (the limit is {limit} levels): test a list with IN or any(), add \
         one up with reduce(), or work in steps through WITH"
    )]
    ExpressionTooLong { limit: usize, span: Span },

    /// openCypher that acetone does not run, named as such.
    #[error("{construct} is not supported: {instead}")]
    Unsupported {
        construct: &'static str,
        instead: &'static str,
        span: Span,
    },

    #[error("{message}")]
    QueryStructure { message: String, span: Span },
}

impl ParseError {
    pub fn span(&self) -> Span {
        match self {
            ParseError::Lex { span, .. }
            | ParseError::Unexpected { span, .. }
            | ParseError::ReservedWord { span, .. }
            | ParseError::RecursionLimit { span, .. }
            | ParseError::ExpressionTooLong { span, .. }
            | ParseError::Unsupported { span, .. }
            | ParseError::QueryStructure { span, .. } => *span,
        }
    }

    /// Render the error with 1-based line/column against the source it
    /// came from, for human-facing output.
    pub fn render(&self, source: &str) -> String {
        let (line, col) = self.span().line_col(source);
        format!("line {line}, column {col}: {self}")
    }
}
