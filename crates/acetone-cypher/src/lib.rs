//! The openCypher query layer (spec §5).
//!
//! The parser produces a spanned AST; the binder resolves it against the
//! schema catalogue into the bound IR, noting where an index or a key can
//! serve a pattern; the executor runs the bound clauses as a pipeline over a
//! provider-pluggable graph source, choosing each pattern's anchor as it
//! starts to match it (ADR-0100). There is no separate planner. For a write,
//! [`persist`] then replays the net effect into a graph transaction.
//! [`session::Session`] ties these together over a repository.
//!
//! Conformance is measured against the openCypher TCK and the pass rate is
//! published per release.

#![forbid(unsafe_code)]

pub mod ast;
pub mod bind;
pub mod error;
pub mod exec;
pub mod lex;
pub mod parser;
pub mod persist;
pub mod session;
pub mod span;
pub mod suggest;

pub use error::ParseError;
pub use parser::{parse, parse_literal};
pub use span::Span;
