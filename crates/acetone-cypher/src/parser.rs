//! Recursive-descent parser with Pratt-style expression precedence for the
//! v0.1 read subset (spec §5.1 Level R), the `AT <ref>` extension and
//! `CALL ... YIELD` (spec §5.2).
//!
//! Hard properties, enforced by fuzz tests:
//! - never panics on any input;
//! - expression nesting is bounded by an explicit depth limit (queries are
//!   untrusted input; unbounded recursion is a stack-overflow abort);
//! - every error carries a byte span into the source.

use crate::ast::*;
use crate::error::ParseError;
use crate::exec::value::Value;
use crate::lex::{Token, TokenKind, lex};
use crate::span::Span;

/// Maximum parse-time recursion depth (parenthesis/list/map/argument
/// nesting). Deep enough for any query a human or the TCK writes; shallow
/// enough that the ~13 recursive-descent frames per nesting level stay
/// comfortably inside a 2 MiB stack (the Rust test-thread default) even in
/// debug builds, where frames are at their fattest.
pub const MAX_DEPTH: usize = 64;

/// The longest query text [`parse`] accepts: 1 MiB (ADR-0087). Bulk data
/// belongs in parameters, which this does not count.
pub const MAX_QUERY_BYTES: usize = 1 << 20;

/// Maximum total AST depth [`parse`] will return, enforced by an
/// iterative post-parse measurement ([`Query::depth`]). Loop-folded
/// operator chains (`a + b + ...`, `NOT NOT ...`, `x.a.b...`) nest the
/// AST without recursing at parse time, so a parse-time recursion guard
/// alone cannot bound this. The bound is what makes recursive walks over
/// the AST (binder, planner) safe; teardown of deeper transients inside
/// `parse` itself is safe regardless because `Expr::drop` is iterative.
/// Loose enough for machine-generated queries with a few hundred chained
/// terms.
pub const MAX_AST_DEPTH: usize = 256;

/// Cap on the total size of the operands a chained comparison duplicates
/// (`a < b < c` evaluates `b` in both conjuncts). Without it a ~160-byte
/// query of nested chains expands to gigabytes of AST *during parsing*,
/// before any Governor exists (Phase 9 security review). Denominated in
/// `allocated_size` units — expression nodes PLUS string payload bytes
/// (acetone-7qw.8): counting a 4MB string literal as one node left a ~780x
/// gap between this bound and the real allocation, so a query inside the
/// cap could still transiently allocate gigabytes.
pub const MAX_CHAIN_EXPANSION: usize = 4096;

/// Words that cannot be used as variable names, aliases or yield items
/// unless backquoted. Labels, relationship types, property names, map keys
/// and procedure names are deliberately not restricted — openCypher keeps
/// keywords legal in those positions.
const RESERVED: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ASC",
    "ASCENDING",
    "BY",
    "CALL",
    "CASE",
    "CONTAINS",
    "CREATE",
    "DELETE",
    "DESC",
    "DESCENDING",
    "DETACH",
    "DISTINCT",
    "ELSE",
    "END",
    "ENDS",
    "EXISTS",
    "FALSE",
    "IN",
    "IS",
    "LIMIT",
    "MATCH",
    "MERGE",
    "NOT",
    "NULL",
    "ON",
    "OPTIONAL",
    "OR",
    "ORDER",
    "REMOVE",
    "RETURN",
    "SET",
    "SKIP",
    "STARTS",
    "THEN",
    "TRUE",
    "UNION",
    "UNWIND",
    "WHEN",
    "WHERE",
    "WITH",
    "XOR",
    "YIELD",
];

/// What to do without allShortestPaths().
pub(crate) const ALL_SHORTEST_PATHS_INSTEAD: &str = "match a variable-length path with \
     `ORDER BY length(p)`, then keep the paths as short as the first";

/// What to do without shortestPath().
pub(crate) const SHORTEST_PATH_INSTEAD: &str =
    "match a variable-length path, then `ORDER BY length(p) LIMIT 1`";

fn is_reserved(word: &str) -> bool {
    RESERVED.iter().any(|r| word.eq_ignore_ascii_case(r))
}

/// Parse a single openCypher query into a spanned AST.
///
/// Guarantees, whatever the input: no panics, bounded parse-time
/// recursion ([`MAX_DEPTH`]), nothing longer than [`MAX_QUERY_BYTES`]
/// accepted, and any returned `Query` has expression nesting no deeper than
/// [`MAX_AST_DEPTH`].
pub fn parse(input: &str) -> Result<Query, ParseError> {
    // Before lexing, because tokens and the tree take many times the size of
    // the text.
    if input.len() > MAX_QUERY_BYTES {
        return Err(ParseError::QueryStructure {
            message: format!(
                "the query text is {} bytes, over the limit of {MAX_QUERY_BYTES}; \
                 pass large values as parameters",
                input.len()
            ),
            span: Span::new(0, 0),
        });
    }
    let tokens = lex(input)?;
    let mut parser = Parser {
        source: input,
        tokens,
        pos: 0,
        depth: 0,
        chain_expansion: 0,
    };
    let query = parser.query()?;
    parser.expect_end()?;
    // Parsing stopped at MAX_DEPTH brackets, so what goes past this is chained
    // operators.
    if let Some((depth, span)) = query.deepest()
        && depth > MAX_AST_DEPTH
    {
        return Err(ParseError::ExpressionTooLong {
            limit: MAX_AST_DEPTH,
            span,
        });
    }
    Ok(query)
}

/// Parse `input` as a single openCypher **literal value** — the parser
/// behind CLI and shell parameter binding (`--param KEY=VALUE`, `:param`).
///
/// Accepts exactly the language's literal grammar, so quoting and typing
/// match a literal written inline in a query: integers, floats, `true`,
/// `false`, `null` (case-insensitive), single- or double-quoted strings,
/// sign-prefixed numbers, and lists/maps of literals. Anything else — a
/// bare unquoted word, an operator expression, a `$parameter` — is an
/// error, never silently a string: a typo'd `tru` or an unquoted `billing`
/// must fail loudly rather than bind a string and match nothing.
///
/// Same hard properties as [`parse`]: no panics on any input, and nesting
/// bounded by [`MAX_AST_DEPTH`] (measured iteratively before the recursive
/// fold, so untrusted input cannot overflow the stack).
pub fn parse_literal(input: &str) -> Result<Value, ParseError> {
    let tokens = lex(input)?;
    let mut parser = Parser {
        source: input,
        tokens,
        pos: 0,
        depth: 0,
        chain_expansion: 0,
    };
    let expr = parser.expression()?;
    parser.expect_end()?;
    // Sign prefixes are loop-collected (`--5` nests without parse-time
    // recursion), so bound the AST depth iteratively before folding —
    // the same two-stage guard `parse` uses.
    let mut max = 0usize;
    let mut stack: Vec<(&Expr, usize)> = vec![(&expr, 1)];
    while let Some((e, depth)) = stack.pop() {
        max = max.max(depth);
        for child in e.children() {
            stack.push((child, depth + 1));
        }
    }
    if max > MAX_AST_DEPTH {
        return Err(ParseError::RecursionLimit {
            limit: MAX_AST_DEPTH,
            span: expr.span(),
        });
    }
    literal_value(&expr)
}

/// Fold a parsed expression into a [`Value`], accepting only the literal
/// grammar (recursion bounded by the caller's depth check).
fn literal_value(expr: &Expr) -> Result<Value, ParseError> {
    let not_a_literal = |span: Span| ParseError::QueryStructure {
        message: "expected a literal value (a number, a quoted string, true, \
                  false, null, or a list/map of literals)"
            .to_string(),
        span,
    };
    match expr {
        Expr::Literal { value, .. } => Ok(match value {
            Literal::Null => Value::Null,
            Literal::Boolean(b) => Value::Bool(*b),
            Literal::Integer(n) => Value::Int(*n),
            Literal::Float(x) => Value::Float(*x),
            Literal::String(s) => Value::String(s.clone()),
        }),
        Expr::Unary { op, operand, span } => {
            let inner = literal_value(operand)?;
            match (op, inner) {
                (UnaryOp::Minus, Value::Int(n)) => {
                    n.checked_neg().map(Value::Int).ok_or(ParseError::Lex {
                        message: format!(
                            "integer literal {n} cannot be negated (integers span \
                             -9223372036854775808 to 9223372036854775807)"
                        ),
                        span: *span,
                    })
                }
                (UnaryOp::Minus, Value::Float(x)) => Ok(Value::Float(-x)),
                (UnaryOp::Plus, value @ (Value::Int(_) | Value::Float(_))) => Ok(value),
                _ => Err(not_a_literal(*span)),
            }
        }
        Expr::ListLiteral { items, .. } => items
            .iter()
            .map(literal_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::List),
        Expr::MapLiteral { entries, .. } => {
            let mut map = std::collections::BTreeMap::new();
            for (key, value) in entries {
                map.insert(key.clone(), literal_value(value)?);
            }
            Ok(Value::Map(map))
        }
        // A bare word parses as a variable — the classic unquoted-string
        // mistake, so the error teaches the quoting idiom.
        Expr::Variable { name, span } => Err(ParseError::QueryStructure {
            message: format!("bare word '{name}' is not a literal — quote strings: \"{name}\""),
            span: *span,
        }),
        other => Err(not_a_literal(other.span())),
    }
}

/// The quantifier keyword, if `name` names one.
fn quantifier_kind(name: &str) -> Option<QuantifierKind> {
    match () {
        _ if name.eq_ignore_ascii_case("all") => Some(QuantifierKind::All),
        _ if name.eq_ignore_ascii_case("any") => Some(QuantifierKind::Any),
        _ if name.eq_ignore_ascii_case("none") => Some(QuantifierKind::None),
        _ if name.eq_ignore_ascii_case("single") => Some(QuantifierKind::Single),
        _ => None,
    }
}

struct Parser<'a> {
    /// The query text the tokens were lexed from, for diagnostics that
    /// quote raw source (e.g. the bare-refspec suggestion after `AT`).
    source: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    /// Total operand size the chained-comparison desugar has committed to
    /// duplicating in this parse. Cumulative, so sibling chains cannot each
    /// sit just under the cap and compose (PR #219 review blocker 1).
    chain_expansion: usize,
}

impl Parser<'_> {
    // --- token plumbing ----------------------------------------------------

    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, n: usize) -> &Token {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    fn bump(&mut self) -> Token {
        let token = self.peek().clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        token
    }

    fn at(&self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind, expected: &str) -> Result<Token, ParseError> {
        if self.at(kind) {
            Ok(self.bump())
        } else {
            Err(self.unexpected(expected))
        }
    }

    fn unexpected(&self, expected: &str) -> ParseError {
        ParseError::Unexpected {
            expected: expected.into(),
            found: self.peek().kind.describe(),
            span: self.peek().span,
        }
    }

    fn prev_span(&self) -> Span {
        self.tokens[self.pos.saturating_sub(1)].span
    }

    /// Non-backquoted keyword check, case-insensitive, without consuming.
    fn at_kw(&self, kw: &str) -> bool {
        matches!(
            &self.peek().kind,
            TokenKind::Ident { name, backquoted: false } if name.eq_ignore_ascii_case(kw)
        )
    }

    fn at_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(
            &self.peek_at(n).kind,
            TokenKind::Ident { name, backquoted: false } if name.eq_ignore_ascii_case(kw)
        )
    }

    fn at_kw2(&self, kw1: &str, kw2: &str) -> bool {
        self.at_kw(kw1) && self.at_kw_at(1, kw2)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.at_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<Token, ParseError> {
        if self.at_kw(kw) {
            Ok(self.bump())
        } else {
            Err(self.unexpected(kw))
        }
    }

    /// Any identifier, keyword or not. For positions where openCypher
    /// leaves keywords legal: labels, relationship types, property names,
    /// map keys, procedure names.
    fn any_name(&mut self, expected: &str) -> Result<(String, Span), ParseError> {
        match self.peek().kind.clone() {
            TokenKind::Ident { name, .. } => {
                let span = self.bump().span;
                Ok((name, span))
            }
            _ => Err(self.unexpected(expected)),
        }
    }

    /// An identifier in a binding position: reserved words rejected unless
    /// backquoted.
    fn binding_name(
        &mut self,
        expected: &str,
        usage: &'static str,
    ) -> Result<(String, Span), ParseError> {
        match self.peek().kind.clone() {
            TokenKind::Ident { name, backquoted } => {
                if !backquoted && is_reserved(&name) {
                    return Err(ParseError::ReservedWord {
                        word: name,
                        usage,
                        span: self.peek().span,
                    });
                }
                let span = self.bump().span;
                Ok((name, span))
            }
            _ => Err(self.unexpected(expected)),
        }
    }

    fn expect_end(&mut self) -> Result<(), ParseError> {
        self.eat(&TokenKind::Semicolon);
        if self.at(&TokenKind::Eof) {
            Ok(())
        } else {
            Err(self.unexpected("end of query"))
        }
    }

    // --- query structure -----------------------------------------------------

    fn query(&mut self) -> Result<Query, ParseError> {
        let start = self.peek().span;
        let mut clauses = Vec::new();
        while !self.at(&TokenKind::Eof) && !self.at(&TokenKind::Semicolon) {
            // Before the check on RETURN, as UNION follows one.
            self.refuse_unsupported_clause()?;
            if let Some(previous) = clauses.last()
                && matches!(previous, Clause::Return(_))
            {
                return Err(ParseError::QueryStructure {
                    message: "no clause may follow RETURN".into(),
                    span: self.peek().span,
                });
            }
            clauses.push(self.clause()?);
        }
        let span = start.to(self.prev_span());
        // `YIELD *` is only legal when the CALL is the whole query
        // (openCypher; TCK Call5 [7][8]) — an in-query call must name its
        // yield columns so the projection is explicit.
        if clauses.len() > 1
            && let Some(call_span) = clauses.iter().find_map(|clause| match clause {
                Clause::Call(call) if call.yield_all => Some(call.span),
                _ => None,
            })
        {
            return Err(ParseError::QueryStructure {
                message: "YIELD * is only allowed in a standalone CALL".into(),
                span: call_span,
            });
        }
        match clauses.last() {
            None => Err(ParseError::QueryStructure {
                message: "empty query".into(),
                span: Span::new(0, 0),
            }),
            // A query ends on RETURN, a standalone CALL, or a write clause
            // (a bare `CREATE ...` with no trailing projection).
            Some(Clause::Return(_)) | Some(Clause::Call(_)) => Ok(Query { clauses, span }),
            Some(clause) if clause.is_write() => Ok(Query { clauses, span }),
            Some(other) => Err(ParseError::QueryStructure {
                message: "query must end with RETURN, a write clause, or a standalone CALL".into(),
                span: other.span(),
            }),
        }
    }

    fn unsupported<T>(
        &self,
        construct: &'static str,
        instead: &'static str,
    ) -> Result<T, ParseError> {
        Err(ParseError::Unsupported {
            construct,
            instead,
            span: self.peek().span,
        })
    }

    /// Name the openCypher clauses that acetone does not run.
    fn refuse_unsupported_clause(&self) -> Result<(), ParseError> {
        if self.at_kw("UNION") {
            return self.unsupported("UNION", "run each query on its own");
        }
        if self.at_kw("FOREACH") {
            return self.unsupported("FOREACH", "UNWIND the list and write for each row");
        }
        if self.at_kw2("LOAD", "CSV") {
            return self.unsupported(
                "LOAD CSV",
                "use `acetone import`, or pass the rows as a parameter and UNWIND them",
            );
        }
        if self.at_kw("CALL")
            && matches!(self.peek_at(1).kind, TokenKind::LBrace | TokenKind::LParen)
        {
            return self.unsupported(
                "a CALL subquery (`CALL { … }`)",
                "write its clauses in the query itself, with WITH between the steps",
            );
        }
        Ok(())
    }

    /// Name a subquery expression: `EXISTS { … }`, `COUNT { … }` or
    /// `COLLECT { … }`.
    fn refuse_subquery_expression(&self) -> Result<(), ParseError> {
        // `count{.x}` is a map projection of a variable called `count`.
        if self.peek_at(1).kind != TokenKind::LBrace
            || matches!(self.peek_at(2).kind, TokenKind::Dot | TokenKind::RBrace)
        {
            return Ok(());
        }
        if self.at_kw("EXISTS") {
            return self.unsupported(
                "an EXISTS subquery (`EXISTS { … }`)",
                "test the pattern itself, as in `WHERE (n)-[:R]->()`",
            );
        }
        if self.at_kw("COUNT") {
            return self.unsupported(
                "a COUNT subquery (`COUNT { … }`)",
                "take `size([(n)-[:R]->(m) | m])`, or MATCH the pattern and use count()",
            );
        }
        if self.at_kw("COLLECT") {
            return self.unsupported(
                "a COLLECT subquery (`COLLECT { … }`)",
                "take `[(n)-[:R]->(m) | m]`, or MATCH the pattern and use collect()",
            );
        }
        Ok(())
    }

    /// Name an ORDER BY, SKIP, LIMIT or WHERE left over once a projection has
    /// taken those that stand in order.
    fn refuse_misplaced_row_clause(&self, is_with: bool) -> Result<(), ParseError> {
        let keyword = if self.at_kw2("ORDER", "BY") {
            "ORDER BY"
        } else if self.at_kw("SKIP") {
            "SKIP"
        } else if self.at_kw("LIMIT") {
            "LIMIT"
        } else if self.at_kw("WHERE") {
            "WHERE"
        } else {
            return Ok(());
        };
        let message = match (is_with, keyword) {
            (false, "WHERE") => "WHERE cannot follow RETURN: put it after MATCH, or filter with \
                                 `WITH … WHERE …` before the RETURN"
                .to_string(),
            (false, _) => format!(
                "{keyword} is out of place: after RETURN come ORDER BY, SKIP and LIMIT, in that \
                 order and once each"
            ),
            (true, _) => format!(
                "{keyword} is out of place: after WITH come ORDER BY, SKIP, LIMIT and WHERE, in \
                 that order and once each"
            ),
        };
        Err(ParseError::QueryStructure {
            message,
            span: self.peek().span,
        })
    }

    fn clause(&mut self) -> Result<Clause, ParseError> {
        if self.at_kw2("OPTIONAL", "MATCH") {
            let start = self.bump().span;
            self.bump();
            return self.match_clause(true, start);
        }
        if self.at_kw("MATCH") {
            let start = self.bump().span;
            return self.match_clause(false, start);
        }
        if self.at_kw("UNWIND") {
            let start = self.bump().span;
            let expr = self.expression()?;
            self.expect_kw("AS")?;
            let (alias, end) = self.binding_name("alias after AS", "an alias")?;
            return Ok(Clause::Unwind(UnwindClause {
                expr,
                alias,
                span: start.to(end),
            }));
        }
        if self.at_kw("WITH") {
            let start = self.bump().span;
            return Ok(Clause::With(self.projection(start, true)?));
        }
        if self.at_kw("RETURN") {
            let start = self.bump().span;
            return Ok(Clause::Return(self.projection(start, false)?));
        }
        if self.at_kw("CALL") {
            return self.call_clause();
        }
        if self.at_kw("CREATE") {
            let start = self.bump().span;
            let patterns = self.pattern_list()?;
            return Ok(Clause::Create(CreateClause {
                patterns,
                span: start.to(self.prev_span()),
            }));
        }
        if self.at_kw("SET") {
            let start = self.bump().span;
            let mut items = vec![self.set_item()?];
            while self.eat(&TokenKind::Comma) {
                items.push(self.set_item()?);
            }
            return Ok(Clause::Set(SetClause {
                items,
                span: start.to(self.prev_span()),
            }));
        }
        if self.at_kw("REMOVE") {
            let start = self.bump().span;
            let mut items = vec![self.remove_item()?];
            while self.eat(&TokenKind::Comma) {
                items.push(self.remove_item()?);
            }
            return Ok(Clause::Remove(RemoveClause {
                items,
                span: start.to(self.prev_span()),
            }));
        }
        if self.at_kw2("DETACH", "DELETE") {
            let start = self.bump().span;
            self.bump();
            return self.delete_clause(true, start);
        }
        if self.at_kw("DELETE") {
            let start = self.bump().span;
            return self.delete_clause(false, start);
        }
        if self.at_kw("MERGE") {
            return self.merge_clause();
        }
        Err(self.unexpected(
            "a clause (MATCH, OPTIONAL MATCH, UNWIND, WITH, RETURN, CALL, CREATE, MERGE, SET, REMOVE, DELETE or DETACH DELETE)",
        ))
    }

    /// `MERGE <pattern> (ON CREATE SET ... | ON MATCH SET ...)*`.
    fn merge_clause(&mut self) -> Result<Clause, ParseError> {
        let start = self.expect_kw("MERGE")?.span;
        let pattern = self.path_pattern()?;
        let mut on_create = Vec::new();
        let mut on_match = Vec::new();
        loop {
            if self.at_kw2("ON", "CREATE") {
                self.bump();
                self.bump();
                self.expect_kw("SET")?;
                on_create.push(self.set_item()?);
                while self.eat(&TokenKind::Comma) {
                    on_create.push(self.set_item()?);
                }
            } else if self.at_kw2("ON", "MATCH") {
                self.bump();
                self.bump();
                self.expect_kw("SET")?;
                on_match.push(self.set_item()?);
                while self.eat(&TokenKind::Comma) {
                    on_match.push(self.set_item()?);
                }
            } else {
                break;
            }
        }
        Ok(Clause::Merge(MergeClause {
            pattern,
            on_create,
            on_match,
            span: start.to(self.prev_span()),
        }))
    }

    /// `DELETE e1, e2, ...` — the targets are ordinary expressions that must
    /// evaluate to nodes, relationships or paths.
    fn delete_clause(&mut self, detach: bool, start: Span) -> Result<Clause, ParseError> {
        let mut targets = vec![self.expression()?];
        while self.eat(&TokenKind::Comma) {
            targets.push(self.expression()?);
        }
        Ok(Clause::Delete(DeleteClause {
            detach,
            targets,
            span: start.to(self.prev_span()),
        }))
    }

    /// The variable a SET or REMOVE item writes to, in any number of
    /// parentheses: `n` or `(n)`. openCypher allows any expression that gives
    /// a node or relationship; the others are named as unsupported.
    fn write_target(&mut self, usage: &'static str) -> Result<(String, Span), ParseError> {
        let start = self.peek().span;
        let mut open = 0usize;
        while self.eat(&TokenKind::LParen) {
            open += 1;
        }
        let expression = Err(ParseError::Unsupported {
            construct: "writing to an expression",
            instead: "name the node or relationship with WITH, then write to that name",
            span: start,
        });
        // `(CASE)` is a reserved word used as a name; a longer CASE is not.
        let case = self.at_kw("CASE") && self.peek_at(1).kind != TokenKind::RParen;
        if open > 0 && (case || !matches!(self.peek().kind, TokenKind::Ident { .. })) {
            return expression;
        }
        let (name, _) = self.binding_name("a variable", usage)?;
        for _ in 0..open {
            if !self.eat(&TokenKind::RParen) {
                return expression;
            }
        }
        Ok((name, start.to(self.prev_span())))
    }

    /// One `SET` assignment: `x.key = v`, `x = map`, `x += map`, or `x:A:B`.
    fn set_item(&mut self) -> Result<SetItem, ParseError> {
        let (var, var_span) = self.write_target("a SET target")?;
        if self.at(&TokenKind::Colon) {
            let mut labels = Vec::new();
            while self.eat(&TokenKind::Colon) {
                labels.push(self.any_name("a label")?.0);
            }
            return Ok(SetItem::AddLabels {
                var,
                labels,
                span: var_span.to(self.prev_span()),
            });
        }
        if self.eat(&TokenKind::Dot) {
            let (key, _) = self.any_name("a property name after '.'")?;
            self.expect(&TokenKind::Eq, "'=' in a SET assignment")?;
            let value = self.expression()?;
            return Ok(SetItem::Property {
                var,
                key,
                value,
                span: var_span.to(self.prev_span()),
            });
        }
        // `+=` lexes as Plus then Eq (there is no combined token).
        if self.at(&TokenKind::Plus) && self.peek_at(1).kind == TokenKind::Eq {
            self.bump();
            self.bump();
            let value = self.expression()?;
            return Ok(SetItem::Merge {
                var,
                value,
                span: var_span.to(self.prev_span()),
            });
        }
        self.expect(
            &TokenKind::Eq,
            "'.property', ':Label', '=' or '+=' after a SET target",
        )?;
        let value = self.expression()?;
        Ok(SetItem::Replace {
            var,
            value,
            span: var_span.to(self.prev_span()),
        })
    }

    /// One `REMOVE` item: `x.key` or `x:A:B`.
    fn remove_item(&mut self) -> Result<RemoveItem, ParseError> {
        let (var, var_span) = self.write_target("a REMOVE target")?;
        if self.at(&TokenKind::Colon) {
            let mut labels = Vec::new();
            while self.eat(&TokenKind::Colon) {
                labels.push(self.any_name("a label")?.0);
            }
            return Ok(RemoveItem::Labels {
                var,
                labels,
                span: var_span.to(self.prev_span()),
            });
        }
        self.expect(
            &TokenKind::Dot,
            "'.property' or ':Label' after a REMOVE target",
        )?;
        let (key, _) = self.any_name("a property name after '.'")?;
        Ok(RemoveItem::Property {
            var,
            key,
            span: var_span.to(self.prev_span()),
        })
    }

    fn match_clause(&mut self, optional: bool, start: Span) -> Result<Clause, ParseError> {
        let patterns = self.pattern_list()?;
        // Acetone extension (spec §5.2): `AT <refspec>` suffixes the MATCH
        // clause group, before any WHERE. One token of lookahead; `AT` is
        // not a reserved word — in this position no bare identifier can
        // follow a pattern list, so the grammar stays unambiguous.
        let at_ref = if self.at_kw("AT") {
            self.bump();
            match self.peek().kind.clone() {
                TokenKind::Str(value) => {
                    let span = self.bump().span;
                    Some(AtRef::Refspec { value, span })
                }
                TokenKind::Parameter(name) => {
                    let span = self.bump().span;
                    Some(AtRef::Parameter { name, span })
                }
                _ => return Err(self.bare_refspec_error()),
            }
        } else {
            None
        };
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(Clause::Match(MatchClause {
            optional,
            patterns,
            at_ref,
            where_clause,
            span: start.to(self.prev_span()),
        }))
    }

    /// The error for a non-string, non-parameter token after `AT`
    /// (acetone-dm3). A bare commit hash or branch name — which may lex as
    /// several adjacent tokens: `3db804f9` is integer `3` then ident
    /// `db804f9` — gets an actionable suggestion quoting the raw source
    /// text. Anything else (a reserved word, punctuation, end of input)
    /// keeps the generic message: the refspec is missing, not unquoted.
    fn bare_refspec_error(&self) -> ParseError {
        let refspec_like = match &self.peek().kind {
            TokenKind::Integer(_) | TokenKind::IntegerTooLarge(_) | TokenKind::Float(_) => true,
            TokenKind::Ident {
                name,
                backquoted: false,
            } => !is_reserved(name),
            _ => false,
        };
        if !refspec_like {
            return self.unexpected("a refspec string or parameter after AT");
        }
        // Reassemble the refspec the user wrote: the run of tokens with no
        // intervening whitespace, sliced from the source (token-level
        // reconstruction would be lossy — `4e5c0148` lexes through a
        // float).
        let start = self.peek().span;
        let mut end = start;
        let mut n = 1;
        loop {
            let next = self.peek_at(n);
            if next.kind == TokenKind::Eof || next.span.start != end.end {
                break;
            }
            end = next.span;
            n += 1;
        }
        let raw = &self.source[start.start..end.end];
        ParseError::QueryStructure {
            message: format!(
                "a refspec after AT must be a string literal or a parameter \
                 — try AT '{raw}' (or AT $ref)"
            ),
            span: Span::new(start.start, end.end),
        }
    }

    fn projection(&mut self, start: Span, is_with: bool) -> Result<Projection, ParseError> {
        let distinct = self.eat_kw("DISTINCT");
        let mut items = Vec::new();
        loop {
            if self.at(&TokenKind::Star) {
                let span = self.bump().span;
                items.push(ProjectionItem::Star { span });
            } else {
                let expr = self.expression()?;
                let alias = if self.eat_kw("AS") {
                    Some(self.binding_name("alias after AS", "an alias")?.0)
                } else {
                    None
                };
                let span = expr.span().to(self.prev_span());
                items.push(ProjectionItem::Expr { expr, alias, span });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let mut order_by = Vec::new();
        if self.at_kw2("ORDER", "BY") {
            self.bump();
            self.bump();
            loop {
                let expr = self.expression()?;
                let descending = if self.eat_kw("DESC") || self.eat_kw("DESCENDING") {
                    true
                } else {
                    let _ = self.eat_kw("ASC") || self.eat_kw("ASCENDING");
                    false
                };
                order_by.push(SortItem { expr, descending });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let skip = if self.eat_kw("SKIP") {
            Some(self.expression()?)
        } else {
            None
        };
        let limit = if self.eat_kw("LIMIT") {
            Some(self.expression()?)
        } else {
            None
        };
        let where_clause = if is_with && self.eat_kw("WHERE") {
            Some(self.expression()?)
        } else {
            None
        };
        self.refuse_misplaced_row_clause(is_with)?;
        Ok(Projection {
            distinct,
            items,
            order_by,
            skip,
            limit,
            where_clause,
            span: start.to(self.prev_span()),
        })
    }

    fn call_clause(&mut self) -> Result<Clause, ParseError> {
        let start = self.expect_kw("CALL")?.span;
        let (name, name_start) = self.any_name("a procedure name")?;
        let mut procedure = vec![name];
        while self.eat(&TokenKind::Dot) {
            procedure.push(self.any_name("a procedure name segment")?.0);
        }
        let name_span = name_start.to(self.prev_span());
        let mut args = Vec::new();
        if self.eat(&TokenKind::LParen) {
            if !self.at(&TokenKind::RParen) {
                loop {
                    args.push(self.expression()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(&TokenKind::RParen, "')' after procedure arguments")?;
        }
        let mut yield_items = Vec::new();
        let mut yield_all = false;
        if self.eat_kw("YIELD") {
            if self.eat(&TokenKind::Star) {
                yield_all = true;
            } else {
                loop {
                    let (column, column_span) =
                        self.binding_name("a yield column", "a yield item")?;
                    let alias = if self.eat_kw("AS") {
                        Some(self.binding_name("an alias after AS", "a yield alias")?.0)
                    } else {
                        None
                    };
                    yield_items.push(YieldItem {
                        column,
                        alias,
                        span: column_span.to(self.prev_span()),
                    });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
        }
        let where_clause = if self.eat_kw("WHERE") {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(Clause::Call(CallClause {
            procedure,
            name_span,
            args,
            yield_items,
            yield_all,
            where_clause,
            span: start.to(self.prev_span()),
        }))
    }

    // --- patterns ----------------------------------------------------------

    fn pattern_list(&mut self) -> Result<Vec<PathPattern>, ParseError> {
        let mut patterns = vec![self.path_pattern()?];
        while self.eat(&TokenKind::Comma) {
            patterns.push(self.path_pattern()?);
        }
        Ok(patterns)
    }

    fn path_pattern(&mut self) -> Result<PathPattern, ParseError> {
        let variable = if matches!(self.peek().kind, TokenKind::Ident { .. })
            && self.peek_at(1).kind == TokenKind::Eq
        {
            let (name, _) = self.binding_name("a path variable", "a path variable")?;
            self.bump(); // =
            Some(name)
        } else {
            None
        };
        for (function, construct, instead) in [
            ("shortestPath", "shortestPath()", SHORTEST_PATH_INSTEAD),
            (
                "allShortestPaths",
                "allShortestPaths()",
                ALL_SHORTEST_PATHS_INSTEAD,
            ),
        ] {
            if self.at_kw(function) && self.peek_at(1).kind == TokenKind::LParen {
                return self.unsupported(construct, instead);
            }
        }
        let start_span = self.peek().span;
        let start = self.node_pattern()?;
        let mut steps = Vec::new();
        while self.at(&TokenKind::Minus)
            || self.at(&TokenKind::LArrow)
            || self.at(&TokenKind::Arrow)
        {
            let rel = self.rel_pattern()?;
            let node = self.node_pattern()?;
            steps.push((rel, node));
        }
        Ok(PathPattern {
            variable,
            start,
            steps,
            span: start_span.to(self.prev_span()),
        })
    }

    fn node_pattern(&mut self) -> Result<NodePattern, ParseError> {
        let open = self.expect(&TokenKind::LParen, "'(' to open a node pattern")?;
        let variable = if matches!(self.peek().kind, TokenKind::Ident { .. }) {
            Some(self.binding_name("a variable", "a variable")?.0)
        } else {
            None
        };
        let mut labels = Vec::new();
        while self.eat(&TokenKind::Colon) {
            labels.push(self.any_name("a label")?.0);
        }
        let properties = self.pattern_properties()?;
        let close = self.expect(&TokenKind::RParen, "')' to close the node pattern")?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
            span: open.span.to(close.span),
        })
    }

    fn rel_pattern(&mut self) -> Result<RelPattern, ParseError> {
        let start = self.peek().span;
        let incoming = self.eat(&TokenKind::LArrow);
        if !incoming {
            self.expect(&TokenKind::Minus, "'-' to open a relationship pattern")?;
        }

        let mut variable = None;
        let mut types = Vec::new();
        let mut var_length = None;
        let mut properties = None;

        if self.eat(&TokenKind::LBracket) {
            if matches!(self.peek().kind, TokenKind::Ident { .. }) {
                variable = Some(self.binding_name("a variable", "a variable")?.0);
            }
            if self.eat(&TokenKind::Colon) {
                types.push(self.any_name("a relationship type")?.0);
                while self.eat(&TokenKind::Pipe) {
                    // Tolerate the legacy `|:TYPE` alternative form.
                    self.eat(&TokenKind::Colon);
                    types.push(self.any_name("a relationship type")?.0);
                }
            }
            if self.eat(&TokenKind::Star) {
                var_length = Some(self.var_length()?);
            }
            properties = self.pattern_properties()?;
            self.expect(&TokenKind::RBracket, "']' to close the relationship detail")?;
        }

        let outgoing = if self.eat(&TokenKind::Arrow) {
            true
        } else {
            self.expect(
                &TokenKind::Minus,
                "'-' or '->' to close the relationship pattern",
            )?;
            false
        };

        let direction = match (incoming, outgoing) {
            (true, false) => Direction::In,
            (false, true) => Direction::Out,
            // openCypher permits arrows on both ends (`<-[..]->`); the
            // pattern matches either orientation, exactly as the plain
            // undirected form does (TCK Match3/Match5/Match6).
            (false, false) | (true, true) => Direction::Undirected,
        };
        Ok(RelPattern {
            variable,
            types,
            direction,
            var_length,
            properties,
            span: start.to(self.prev_span()),
        })
    }

    /// Property map on a node or relationship pattern: a map literal or a
    /// parameter.
    fn pattern_properties(&mut self) -> Result<Option<Expr>, ParseError> {
        if self.at(&TokenKind::LBrace) {
            return Ok(Some(self.map_literal()?));
        }
        if let TokenKind::Parameter(name) = self.peek().kind.clone() {
            let span = self.bump().span;
            return Ok(Some(Expr::Parameter { name, span }));
        }
        Ok(None)
    }

    /// After a consumed `*`: `*`, `*n`, `*n..m`, `*n..`, `*..m`.
    fn var_length(&mut self) -> Result<VarLength, ParseError> {
        let mut bounds = VarLength::default();
        if let TokenKind::Integer(n) = self.peek().kind {
            let span = self.peek().span;
            let n = u64::try_from(n).map_err(|_| ParseError::Unexpected {
                expected: "a non-negative length bound".into(),
                found: format!("{n}"),
                span,
            })?;
            self.bump();
            bounds.min = Some(n);
            if self.eat(&TokenKind::DotDot) {
                if let TokenKind::Integer(m) = self.peek().kind {
                    let span = self.peek().span;
                    let m = u64::try_from(m).map_err(|_| ParseError::Unexpected {
                        expected: "a non-negative length bound".into(),
                        found: format!("{m}"),
                        span,
                    })?;
                    self.bump();
                    bounds.max = Some(m);
                }
            } else {
                bounds.max = bounds.min;
            }
        } else if self.eat(&TokenKind::DotDot)
            && let TokenKind::Integer(m) = self.peek().kind
        {
            let span = self.peek().span;
            let m = u64::try_from(m).map_err(|_| ParseError::Unexpected {
                expected: "a non-negative length bound".into(),
                found: format!("{m}"),
                span,
            })?;
            self.bump();
            bounds.max = Some(m);
        }
        Ok(bounds)
    }

    // --- expressions ---------------------------------------------------------

    /// The single depth-guarded entry point for expression parsing. All
    /// nested expression positions (parentheses, arguments, list/map
    /// elements, comprehension bodies, index/slice operands) come back
    /// through here, so nesting depth is bounded by [`MAX_DEPTH`].
    ///
    /// Operator chains folded by loops (`a OR b OR ...`, `NOT NOT ...`,
    /// `x.a.b.c...`) nest the AST without recursing here; the total AST
    /// depth they can build is bounded separately by the post-parse
    /// [`ast_depth`] check in [`parse`], and teardown of any transient
    /// deep AST is safe because [`Expr`]'s `Drop` is iterative.
    fn expression(&mut self) -> Result<Expr, ParseError> {
        if self.depth >= MAX_DEPTH {
            return Err(ParseError::RecursionLimit {
                limit: MAX_DEPTH,
                span: self.peek().span,
            });
        }
        self.depth += 1;
        let result = self.expr_or();
        self.depth -= 1;
        result
    }

    fn expr_or(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_xor()?;
        while self.eat_kw("OR") {
            let rhs = self.expr_xor()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op: BinaryOp::Or,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn expr_xor(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_and()?;
        while self.eat_kw("XOR") {
            let rhs = self.expr_and()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op: BinaryOp::Xor,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn expr_and(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_not()?;
        while self.eat_kw("AND") {
            let rhs = self.expr_not()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op: BinaryOp::And,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    /// `NOT` chains are folded iteratively so adversarial `NOT NOT NOT ...`
    /// input cannot recurse.
    fn expr_not(&mut self) -> Result<Expr, ParseError> {
        let mut nots: Vec<Span> = Vec::new();
        while self.at_kw("NOT") {
            nots.push(self.bump().span);
        }
        let mut expr = self.expr_comparison()?;
        for span in nots.into_iter().rev() {
            let full = span.to(expr.span());
            expr = Expr::Unary {
                op: UnaryOp::Not,
                operand: Box::new(expr),
                span: full,
            };
        }
        Ok(expr)
    }

    /// Comparisons chain (openCypher; TCK Comparison3/4): `a < b <= c`
    /// means `a < b AND b <= c`, with every comparison operator — `=`
    /// and `<>` included — participating in the chain. Desugared here
    /// into a conjunction of adjacent pairs. Interior operands are
    /// duplicated: they are side-effect-free, but they evaluate (and
    /// charge the governor) once per conjunct reached that mentions them,
    /// so an expensive interior operand can pay twice. `AND` stops at the
    /// first false conjunct.
    fn expr_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut operands = vec![self.expr_string_list()?];
        let mut ops = Vec::new();
        loop {
            let op = if self.eat(&TokenKind::Eq) {
                BinaryOp::Eq
            } else if self.eat(&TokenKind::Ne) {
                BinaryOp::Ne
            } else if self.eat(&TokenKind::Le) {
                BinaryOp::Le
            } else if self.eat(&TokenKind::Ge) {
                BinaryOp::Ge
            } else if self.eat(&TokenKind::Lt) {
                BinaryOp::Lt
            } else if self.eat(&TokenKind::Gt) {
                BinaryOp::Gt
            } else {
                break;
            };
            ops.push(op);
            operands.push(self.expr_string_list()?);
        }
        if ops.is_empty() {
            return Ok(operands.pop().expect("one operand parsed"));
        }
        if ops.len() == 1 {
            // A plain comparison duplicates nothing: consume the operands.
            let rhs = operands.pop().expect("two operands parsed");
            let lhs = operands.pop().expect("two operands parsed");
            let span = lhs.span().to(rhs.span());
            return Ok(Expr::Binary {
                op: ops[0],
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            });
        }
        // A genuine chain duplicates every interior operand, so the AST it
        // builds is bounded by the size of those operands — and nesting
        // compounds it multiplicatively (`1 < (1 < (…) < 1) < 1` doubles per
        // level). Refuse before building rather than allocate: parsing happens
        // before any Governor exists, so nothing downstream would catch it
        // (Phase 9 security review).
        // Cumulative across the whole parse, not per chain: sibling chains
        // each just under the cap composed to gigabytes otherwise
        // (PR #219 review blocker 1).
        let duplicated: usize = operands[1..operands.len() - 1]
            .iter()
            .map(|operand| operand.allocated_size())
            .sum();
        self.chain_expansion = self.chain_expansion.saturating_add(duplicated);
        if self.chain_expansion > MAX_CHAIN_EXPANSION {
            return Err(ParseError::QueryStructure {
                message: format!(
                    "chained comparisons in this query duplicate more than the \
                     {MAX_CHAIN_EXPANSION}-unit expansion budget, counting \
                     expression nodes and string payload bytes (a chain \
                     evaluates each interior operand twice); bind the shared \
                     operand with WITH and compare it twice instead"
                ),
                span: operands[0].span().to(operands[operands.len() - 1].span()),
            });
        }
        let mut conjuncts = ops.into_iter().enumerate().map(|(i, op)| {
            let lhs = operands[i].clone();
            let rhs = operands[i + 1].clone();
            let span = lhs.span().to(rhs.span());
            Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            }
        });
        let first = conjuncts.next().expect("at least one comparison");
        Ok(conjuncts.fold(first, |acc, next| {
            let span = acc.span().to(next.span());
            Expr::Binary {
                op: BinaryOp::And,
                lhs: Box::new(acc),
                rhs: Box::new(next),
                span,
            }
        }))
    }

    /// String/list operators (`IN`, `STARTS WITH`, `ENDS WITH`,
    /// `CONTAINS`, `=~`) bind tighter than comparison, per openCypher
    /// (TCK Precedence1 [11], Precedence3 [6]: `false = true IN [...]`
    /// is `false = (true IN [...])`). `IS [NOT] NULL` stands at the same
    /// level (grammar rule `StringListNullPredicateExpression`), so it covers
    /// a whole sum and chains with the others left to right.
    fn expr_string_list(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_additive()?;
        loop {
            let negated = self.at_kw2("IS", "NOT") && self.at_kw_at(2, "NULL");
            if negated || self.at_kw2("IS", "NULL") {
                self.bump();
                if negated {
                    self.bump();
                }
                let span = lhs.span().to(self.bump().span);
                lhs = Expr::IsNull {
                    operand: Box::new(lhs),
                    negated,
                    span,
                };
                continue;
            }
            let op = if self.eat(&TokenKind::RegexEq) {
                BinaryOp::RegexMatch
            } else if self.at_kw("IN") {
                self.bump();
                BinaryOp::In
            } else if self.at_kw2("STARTS", "WITH") {
                self.bump();
                self.bump();
                BinaryOp::StartsWith
            } else if self.at_kw2("ENDS", "WITH") {
                self.bump();
                self.bump();
                BinaryOp::EndsWith
            } else if self.at_kw("CONTAINS") {
                self.bump();
                BinaryOp::Contains
            } else {
                break;
            };
            let rhs = self.expr_additive()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn expr_additive(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_multiplicative()?;
        loop {
            let op = if self.eat(&TokenKind::Plus) {
                BinaryOp::Add
            } else if self.eat(&TokenKind::Minus) {
                BinaryOp::Sub
            } else {
                break;
            };
            let rhs = self.expr_multiplicative()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn expr_multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut lhs = self.expr_power()?;
        loop {
            let op = if self.eat(&TokenKind::Star) {
                BinaryOp::Mul
            } else if self.eat(&TokenKind::Slash) {
                BinaryOp::Div
            } else if self.eat(&TokenKind::Percent) {
                BinaryOp::Mod
            } else {
                break;
            };
            let rhs = self.expr_power()?;
            let span = lhs.span().to(rhs.span());
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    /// Left-associative `^` (openCypher/Neo4j semantics, pinned by TCK
    /// Precedence2: `4 ^ (3 * 2) ^ 3` is `(4^6)^3`), folded in a loop.
    fn expr_power(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.expr_unary()?;
        while self.eat(&TokenKind::Caret) {
            let rhs = self.expr_unary()?;
            let span = expr.span().to(rhs.span());
            expr = Expr::Binary {
                op: BinaryOp::Pow,
                lhs: Box::new(expr),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(expr)
    }

    /// Prefix `+`/`-` chains are folded iteratively so `----5` cannot
    /// recurse.
    fn expr_unary(&mut self) -> Result<Expr, ParseError> {
        let mut prefixes: Vec<(UnaryOp, Span)> = Vec::new();
        loop {
            if self.at(&TokenKind::Minus) {
                prefixes.push((UnaryOp::Minus, self.bump().span));
            } else if self.at(&TokenKind::Plus) {
                prefixes.push((UnaryOp::Plus, self.bump().span));
            } else {
                break;
            }
        }
        // openCypher's smallest integer: a magnitude of exactly 2^63 only
        // fits i64 when negated, so the innermost unary minus folds into
        // the literal (TCK Literals2–4 "Return the smallest integer").
        // Folding is token-level, so `- 9223372036854775808` folds too;
        // any other route to an `IntegerTooLarge` token — bare, a larger
        // magnitude, or a *binary* minus — errors in `expr_atom`.
        let mut expr = match self.peek().kind {
            TokenKind::IntegerTooLarge(magnitude)
                if magnitude == i64::MIN.unsigned_abs()
                    && matches!(prefixes.last(), Some((UnaryOp::Minus, _))) =>
            {
                let token_span = self.bump().span;
                let (_, minus_span) = prefixes.pop().expect("last prefix checked above");
                let literal = Expr::Literal {
                    value: Literal::Integer(i64::MIN),
                    span: minus_span.to(token_span),
                };
                self.expr_postfix_from(literal)?
            }
            _ => self.expr_postfix()?,
        };
        for (op, span) in prefixes.into_iter().rev() {
            let full = span.to(expr.span());
            expr = Expr::Unary {
                op,
                operand: Box::new(expr),
                span: full,
            };
        }
        Ok(expr)
    }

    fn expr_postfix(&mut self) -> Result<Expr, ParseError> {
        let atom = self.expr_atom()?;
        self.expr_postfix_from(atom)
    }

    /// The postfix loop (property access, indexing/slicing, label
    /// predicates) applied to an already-parsed head expression.
    fn expr_postfix_from(&mut self, expr: Expr) -> Result<Expr, ParseError> {
        let mut expr = expr;
        loop {
            if self.at(&TokenKind::Dot) {
                self.bump();
                let (key, end) = self.any_name("a property name after '.'")?;
                let span = expr.span().to(end);
                expr = Expr::Property {
                    base: Box::new(expr),
                    key,
                    span,
                };
            } else if self.at(&TokenKind::LBracket) {
                self.bump();
                expr = self.index_or_slice(expr)?;
            } else if self.at(&TokenKind::Colon) {
                // Label predicate in expression position (openCypher):
                // `n:Label1:Label2` is a conjunction over the subject's
                // labels. Unambiguous here — map-literal and pattern
                // colons are consumed by their own parsers.
                let mut labels = Vec::new();
                let mut end = self.peek().span;
                while self.eat(&TokenKind::Colon) {
                    let (label, label_span) = self.any_name("a label name after ':'")?;
                    labels.push(label);
                    end = label_span;
                }
                let span = expr.span().to(end);
                expr = Expr::HasLabels {
                    subject: Box::new(expr),
                    labels,
                    span,
                };
            } else if self.at(&TokenKind::LBrace) && matches!(expr, Expr::Variable { .. }) {
                // `s{.name, .tier}` is an openCypher map projection. It is
                // not supported, but without this arm the `{…}` block falls
                // out of the expression and the caller mis-diagnoses it
                // (e.g. "no clause may follow RETURN" after `RETURN s{…}`) —
                // name the construct instead (acetone-cbl.3). No supported
                // syntax puts `{` directly after a variable expression, so
                // this cannot mask a valid parse.
                return Err(ParseError::QueryStructure {
                    message: "map projections (`s{.name, …}`) are not supported — \
                              return the properties individually instead"
                        .into(),
                    span: self.peek().span,
                });
            } else {
                break;
            }
        }
        Ok(expr)
    }

    /// After a consumed `[`: `[e]`, `[a..b]`, `[..b]`, `[a..]`, `[..]`.
    fn index_or_slice(&mut self, base: Expr) -> Result<Expr, ParseError> {
        if self.eat(&TokenKind::DotDot) {
            let to = if self.at(&TokenKind::RBracket) {
                None
            } else {
                Some(Box::new(self.expression()?))
            };
            let close = self.expect(&TokenKind::RBracket, "']' to close the slice")?;
            let span = base.span().to(close.span);
            return Ok(Expr::Slice {
                base: Box::new(base),
                from: None,
                to,
                span,
            });
        }
        let first = self.expression()?;
        if self.eat(&TokenKind::DotDot) {
            let to = if self.at(&TokenKind::RBracket) {
                None
            } else {
                Some(Box::new(self.expression()?))
            };
            let close = self.expect(&TokenKind::RBracket, "']' to close the slice")?;
            let span = base.span().to(close.span);
            Ok(Expr::Slice {
                base: Box::new(base),
                from: Some(Box::new(first)),
                to,
                span,
            })
        } else {
            let close = self.expect(&TokenKind::RBracket, "']' to close the index")?;
            let span = base.span().to(close.span);
            Ok(Expr::Index {
                base: Box::new(base),
                index: Box::new(first),
                span,
            })
        }
    }

    fn expr_atom(&mut self) -> Result<Expr, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Integer(n) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Literal::Integer(n),
                    span: token.span,
                })
            }
            // Not directly preceded by a foldable unary minus (see
            // `expr_unary`), so this magnitude cannot fit an i64.
            TokenKind::IntegerTooLarge(magnitude) => Err(ParseError::Lex {
                message: format!(
                    "integer literal {magnitude} is out of range \
                     (integers span -9223372036854775808 to 9223372036854775807)"
                ),
                span: token.span,
            }),
            TokenKind::Float(x) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Literal::Float(x),
                    span: token.span,
                })
            }
            TokenKind::Str(s) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Literal::String(s),
                    span: token.span,
                })
            }
            TokenKind::Parameter(name) => {
                self.bump();
                Ok(Expr::Parameter {
                    name,
                    span: token.span,
                })
            }
            TokenKind::LBracket => self.list_literal_or_comprehension(),
            TokenKind::LBrace => self.map_literal(),
            TokenKind::LParen => self.paren_expr_or_pattern_predicate(),
            TokenKind::Ident {
                ref name,
                backquoted,
            } => {
                if !backquoted {
                    if name.eq_ignore_ascii_case("null") {
                        self.bump();
                        return Ok(Expr::Literal {
                            value: Literal::Null,
                            span: token.span,
                        });
                    }
                    if name.eq_ignore_ascii_case("true") {
                        self.bump();
                        return Ok(Expr::Literal {
                            value: Literal::Boolean(true),
                            span: token.span,
                        });
                    }
                    if name.eq_ignore_ascii_case("false") {
                        self.bump();
                        return Ok(Expr::Literal {
                            value: Literal::Boolean(false),
                            span: token.span,
                        });
                    }
                    self.refuse_subquery_expression()?;
                    if name.eq_ignore_ascii_case("case") {
                        return self.case_expression();
                    }
                    // List-predicate quantifiers and reduce have their own
                    // argument grammar (`x IN list WHERE p`, `acc = init,
                    // x IN list | e`), distinguished from a same-named
                    // function only when the parenthesised body opens with
                    // that shape.
                    if let Some(kind) = quantifier_kind(name)
                        && self.at_quantifier_body()
                    {
                        return self.quantifier(kind);
                    }
                    if name.eq_ignore_ascii_case("reduce") && self.at_reduce_body() {
                        return self.reduce_expression();
                    }
                }
                self.variable_or_function_call()
            }
            _ => Err(self.unexpected("an expression")),
        }
    }

    /// `name(...)`, `ns.name(...)`, `count(*)`, `collect(DISTINCT x)` or a
    /// plain variable. Dotted segments become part of the function name
    /// only when the chain ends in `(`; otherwise the postfix loop treats
    /// them as property accesses.
    fn variable_or_function_call(&mut self) -> Result<Expr, ParseError> {
        let mut segments = 0usize;
        loop {
            let is_ident = matches!(self.peek_at(segments * 2).kind, TokenKind::Ident { .. });
            match (is_ident, &self.peek_at(segments * 2 + 1).kind) {
                (true, TokenKind::Dot) => segments += 1,
                (true, TokenKind::LParen) => {
                    return self.function_call(segments + 1);
                }
                _ => break,
            }
        }
        let (name, span) = self.binding_name("a variable", "a variable")?;
        Ok(Expr::Variable { name, span })
    }

    fn function_call(&mut self, segments: usize) -> Result<Expr, ParseError> {
        let start = self.peek().span;
        let mut name = Vec::with_capacity(segments);
        for i in 0..segments {
            name.push(self.any_name("a function name segment")?.0);
            if i < segments - 1 {
                self.expect(&TokenKind::Dot, "'.' in the function name")?;
            }
        }
        self.expect(&TokenKind::LParen, "'(' to open the call")?;
        let mut distinct = false;
        let mut star = false;
        let mut args = Vec::new();
        if self.at(&TokenKind::Star) {
            self.bump();
            star = true;
        } else if !self.at(&TokenKind::RParen) {
            distinct = self.eat_kw("DISTINCT");
            loop {
                args.push(self.expression()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let close = self.expect(&TokenKind::RParen, "')' to close the call")?;
        Ok(Expr::FunctionCall {
            name,
            distinct,
            args,
            star,
            span: start.to(close.span),
        })
    }

    fn case_expression(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw("CASE")?.span;
        let operand = if self.at_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.expression()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let condition = self.expression()?;
            self.expect_kw("THEN")?;
            let value = self.expression()?;
            whens.push((condition, value));
        }
        if whens.is_empty() {
            return Err(self.unexpected("WHEN after CASE"));
        }
        let else_expr = if self.eat_kw("ELSE") {
            Some(Box::new(self.expression()?))
        } else {
            None
        };
        let end = self.expect_kw("END")?.span;
        Ok(Expr::Case {
            operand,
            whens,
            else_expr,
            span: start.to(end),
        })
    }

    /// With the cursor on a quantifier keyword: do the next tokens open a
    /// quantifier body `( name IN ...`?
    fn at_quantifier_body(&self) -> bool {
        self.peek_at(1).kind == TokenKind::LParen
            && matches!(self.peek_at(2).kind, TokenKind::Ident { .. })
            && self.at_kw_at(3, "IN")
    }

    /// With the cursor on `reduce`: do the next tokens open `( name = `?
    fn at_reduce_body(&self) -> bool {
        self.peek_at(1).kind == TokenKind::LParen
            && matches!(self.peek_at(2).kind, TokenKind::Ident { .. })
            && self.peek_at(3).kind == TokenKind::Eq
    }

    /// `all|any|none|single ( variable IN list WHERE predicate )`.
    fn quantifier(&mut self, kind: QuantifierKind) -> Result<Expr, ParseError> {
        let start = self.bump().span; // the quantifier keyword
        self.expect(&TokenKind::LParen, "'(' to open the quantifier")?;
        let (variable, _) = self.binding_name("a quantifier variable", "a quantifier variable")?;
        self.expect_kw("IN")?;
        let list = Box::new(self.expression()?);
        self.expect_kw("WHERE")?;
        let predicate = Box::new(self.expression()?);
        let close = self.expect(&TokenKind::RParen, "')' to close the quantifier")?;
        Ok(Expr::Quantifier {
            kind,
            variable,
            list,
            predicate,
            span: start.to(close.span),
        })
    }

    /// `reduce ( accumulator = init , variable IN list | expr )`.
    fn reduce_expression(&mut self) -> Result<Expr, ParseError> {
        let start = self.bump().span; // `reduce`
        self.expect(&TokenKind::LParen, "'(' to open reduce")?;
        let (accumulator, _) = self.binding_name("an accumulator", "an accumulator")?;
        self.expect(&TokenKind::Eq, "'=' in reduce")?;
        let init = Box::new(self.expression()?);
        self.expect(&TokenKind::Comma, "',' in reduce")?;
        let (variable, _) = self.binding_name("a reduce variable", "a reduce variable")?;
        self.expect_kw("IN")?;
        let list = Box::new(self.expression()?);
        self.expect(&TokenKind::Pipe, "'|' in reduce")?;
        let expr = Box::new(self.expression()?);
        let close = self.expect(&TokenKind::RParen, "')' to close reduce")?;
        Ok(Expr::Reduce {
            accumulator,
            init,
            variable,
            list,
            expr,
            span: start.to(close.span),
        })
    }

    /// After seeing `[` at atom position: a list literal, or a list
    /// comprehension when the next tokens are `name IN`.
    fn list_literal_or_comprehension(&mut self) -> Result<Expr, ParseError> {
        let open = self.expect(&TokenKind::LBracket, "'['")?;
        let is_comprehension =
            matches!(self.peek().kind, TokenKind::Ident { .. }) && self.at_kw_at(1, "IN");
        if is_comprehension {
            let (variable, _) =
                self.binding_name("a comprehension variable", "a comprehension variable")?;
            self.expect_kw("IN")?;
            let list = Box::new(self.expression()?);
            let where_clause = if self.eat_kw("WHERE") {
                Some(Box::new(self.expression()?))
            } else {
                None
            };
            let map = if self.eat(&TokenKind::Pipe) {
                Some(Box::new(self.expression()?))
            } else {
                None
            };
            let close = self.expect(&TokenKind::RBracket, "']' to close the comprehension")?;
            return Ok(Expr::ListComprehension {
                variable,
                list,
                where_clause,
                map,
                span: open.span.to(close.span),
            });
        }
        if self.bracket_starts_pattern_comprehension() {
            // `[ p = (a)-[r:T]->(b) WHERE pred | expr ]` — the same
            // node-shape + connector commitment as pattern predicates:
            // a committed head that then fails to parse is a hard error.
            let pattern = self.path_pattern()?;
            if pattern.steps.is_empty() {
                return Err(self.unexpected("a relationship pattern"));
            }
            let where_clause = if self.eat_kw("WHERE") {
                Some(Box::new(self.expression()?))
            } else {
                None
            };
            self.expect(
                &TokenKind::Pipe,
                "'|' before the pattern comprehension's map expression",
            )?;
            let map = Box::new(self.expression()?);
            let close = self.expect(
                &TokenKind::RBracket,
                "']' to close the pattern comprehension",
            )?;
            return Ok(Expr::PatternComprehension {
                pattern: Box::new(pattern),
                where_clause,
                map,
                span: open.span.to(close.span),
            });
        }
        let mut items = Vec::new();
        if !self.at(&TokenKind::RBracket) {
            loop {
                items.push(self.expression()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let close = self.expect(&TokenKind::RBracket, "']' to close the list")?;
        Ok(Expr::ListLiteral {
            items,
            span: open.span.to(close.span),
        })
    }

    /// With the cursor just past `[`: does a pattern comprehension head
    /// follow — `(node)connector…` or `var = (node)connector…`? The same
    /// linear-scan commitment discipline as
    /// [`Self::paren_group_starts_pattern`].
    fn bracket_starts_pattern_comprehension(&self) -> bool {
        let open = if matches!(self.peek().kind, TokenKind::Ident { .. })
            && self.peek_at(1).kind == TokenKind::Eq
        {
            2
        } else {
            0
        };
        if self.peek_at(open).kind != TokenKind::LParen {
            return false;
        }
        let Some(close) = self.matching_close(open, &TokenKind::LParen, &TokenKind::RParen) else {
            return false;
        };
        self.connector_follows(close) && self.node_shaped_interior_at(open, close)
    }

    fn map_literal(&mut self) -> Result<Expr, ParseError> {
        let open = self.expect(&TokenKind::LBrace, "'{' to open a map")?;
        let mut entries = Vec::new();
        if !self.at(&TokenKind::RBrace) {
            loop {
                let (key, _) = self.any_name("a map key")?;
                self.expect(&TokenKind::Colon, "':' after the map key")?;
                entries.push((key, self.expression()?));
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let close = self.expect(&TokenKind::RBrace, "'}' to close the map")?;
        Ok(Expr::MapLiteral {
            entries,
            span: open.span.to(close.span),
        })
    }

    /// `(` at atom position opens either a parenthesised expression or a
    /// pattern predicate (`(h)-[:RUNS]->(:Software)`). Decided by linear
    /// token scans — NOT by speculative parsing, which is exponential on
    /// nested parentheses, and NOT by parse-then-fallback, which
    /// resurrects the same blow-up when every nesting level fails late
    /// and re-parses. We commit to a pattern only when the group is
    /// node-shaped AND a relationship connector follows; committed
    /// patterns that then fail to parse are hard errors.
    ///
    /// Known deliberate divergence (matches the Neo4j reading): a
    /// node-shaped group followed by a connector is always a pattern, so
    /// arithmetic that mimics one — `(a) - -(b)`, `(xs) - [0] - 1` — is
    /// rejected or read as a pattern. Subtraction with an unambiguous
    /// right-hand side (`(1) - -2`, `(1+2) - [0]`, `(1) - -(2+3)`) parses
    /// as arithmetic because the shape checks disambiguate it.
    fn paren_expr_or_pattern_predicate(&mut self) -> Result<Expr, ParseError> {
        if self.paren_group_starts_pattern() {
            let pattern = self.path_pattern()?;
            if pattern.steps.is_empty() {
                return Err(self.unexpected("a relationship pattern"));
            }
            let span = pattern.span;
            return Ok(Expr::PatternPredicate {
                pattern: Box::new(pattern),
                span,
            });
        }
        let open = self.expect(&TokenKind::LParen, "'('")?;
        let mut inner = self.expression()?;
        let close = self.expect(&TokenKind::RParen, "')' to close the expression")?;
        // The expression's span covers the parentheses, so derived
        // column names (`RETURN (x)`) render faithfully.
        inner.set_span(open.span.to(close.span));
        Ok(inner)
    }

    /// With the cursor on `(`: is this group a node pattern followed by a
    /// relationship connector? Linear in the distance to the close paren.
    fn paren_group_starts_pattern(&self) -> bool {
        debug_assert!(self.at(&TokenKind::LParen));
        let Some(close) = self.matching_close(0, &TokenKind::LParen, &TokenKind::RParen) else {
            return false;
        };
        self.connector_follows(close) && self.node_shaped_interior(close)
    }

    /// Offset of the token that closes the group opened at `offset`
    /// (tracking nesting of the same delimiter kind), or `None` if input
    /// ends first.
    fn matching_close(&self, offset: usize, open: &TokenKind, close: &TokenKind) -> Option<usize> {
        debug_assert!(&self.peek_at(offset).kind == open);
        let mut at = offset;
        let mut depth = 0usize;
        loop {
            let kind = &self.peek_at(at).kind;
            if kind == open {
                depth += 1;
            } else if kind == close {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            } else if kind == &TokenKind::Eof {
                return None;
            }
            at += 1;
        }
    }

    /// Does a relationship connector follow the group closing at `close`?
    /// `<-` always does; `-` only as `-->`, as `--` followed by `(`
    /// (undirected step into a node — a lone `- -` is double negation),
    /// or as `-[...]` whose bracket group is closed by `-` or `->`
    /// (relationship detail — otherwise it is subtraction of a list).
    fn connector_follows(&self, close: usize) -> bool {
        match &self.peek_at(close + 1).kind {
            TokenKind::LArrow => true,
            TokenKind::Minus => match &self.peek_at(close + 2).kind {
                TokenKind::Arrow => true,
                TokenKind::Minus => self.peek_at(close + 3).kind == TokenKind::LParen,
                TokenKind::LBracket => {
                    match self.matching_close(close + 2, &TokenKind::LBracket, &TokenKind::RBracket)
                    {
                        Some(bracket_close) => matches!(
                            &self.peek_at(bracket_close + 1).kind,
                            TokenKind::Minus | TokenKind::Arrow
                        ),
                        None => false,
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Do the tokens inside the group closing at `close` match the node
    /// pattern grammar `[variable] (':' label)* [properties]`? A group
    /// like `(1+2)` cannot be a node, so a trailing `-`-shape after it is
    /// arithmetic, not a pattern.
    fn node_shaped_interior(&self, close: usize) -> bool {
        self.node_shaped_interior_at(0, close)
    }

    /// As [`Self::node_shaped_interior`], for a group opening at `open`
    /// rather than at the cursor.
    fn node_shaped_interior_at(&self, open: usize, close: usize) -> bool {
        let mut at = open + 1;
        if matches!(self.peek_at(at).kind, TokenKind::Ident { .. }) {
            at += 1;
        }
        while self.peek_at(at).kind == TokenKind::Colon
            && matches!(self.peek_at(at + 1).kind, TokenKind::Ident { .. })
        {
            at += 2;
        }
        match &self.peek_at(at).kind {
            TokenKind::Parameter(_) => at += 1,
            TokenKind::LBrace => {
                match self.matching_close(at, &TokenKind::LBrace, &TokenKind::RBrace) {
                    Some(brace_close) => at = brace_close + 1,
                    None => return false,
                }
            }
            _ => {}
        }
        at == close
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(input: &str) -> Query {
        match parse(input) {
            Ok(q) => q,
            Err(e) => panic!("{input:?} should parse, got: {e}"),
        }
    }

    fn parse_err(input: &str) -> ParseError {
        match parse(input) {
            Ok(_) => panic!("{input:?} should not parse"),
            Err(e) => e,
        }
    }

    fn only_return_expr(query: &Query) -> &Expr {
        let Some(Clause::Return(p)) = query.clauses.last() else {
            panic!("expected a RETURN clause");
        };
        let ProjectionItem::Expr { expr, .. } = &p.items[0] else {
            panic!("expected an expression item");
        };
        expr
    }

    // --- parse_literal (parameter binding) --------------------------------

    /// `Value` has deliberate Cypher comparison semantics rather than a
    /// derived `PartialEq`, so the tests compare Debug renderings.
    fn literal_ok(input: &str) -> String {
        match parse_literal(input) {
            Ok(v) => format!("{v:?}"),
            Err(e) => panic!("{input:?} should parse as a literal, got: {e}"),
        }
    }

    fn literal_err(input: &str) -> ParseError {
        match parse_literal(input) {
            Ok(v) => panic!("{input:?} should not parse as a literal, got {v:?}"),
            Err(e) => e,
        }
    }

    #[test]
    fn parse_literal_scalars() {
        assert_eq!(literal_ok("42"), format!("{:?}", Value::Int(42)));
        assert_eq!(literal_ok("-7"), format!("{:?}", Value::Int(-7)));
        assert_eq!(literal_ok("+7"), format!("{:?}", Value::Int(7)));
        assert_eq!(literal_ok("--7"), format!("{:?}", Value::Int(7)));
        assert_eq!(literal_ok("3.5"), format!("{:?}", Value::Float(3.5)));
        assert_eq!(literal_ok("-2.5e2"), format!("{:?}", Value::Float(-250.0)));
        assert_eq!(literal_ok("true"), format!("{:?}", Value::Bool(true)));
        assert_eq!(literal_ok("FALSE"), format!("{:?}", Value::Bool(false)));
        assert_eq!(literal_ok("null"), format!("{:?}", Value::Null));
        // Both quote styles, exactly as the language lexes them.
        let billing = format!("{:?}", Value::String("billing".into()));
        assert_eq!(literal_ok("'billing'"), billing);
        assert_eq!(literal_ok("\"billing\""), billing);
        assert_eq!(
            literal_ok(r"'it\'s'"),
            format!("{:?}", Value::String("it's".into()))
        );
        // Surrounding whitespace is fine; empty string is a value.
        assert_eq!(
            literal_ok("  ''  "),
            format!("{:?}", Value::String(String::new()))
        );
    }

    #[test]
    fn parse_literal_extreme_integers() {
        // i64::MIN folds at the token level, like an inline query literal.
        assert_eq!(
            literal_ok("-9223372036854775808"),
            format!("{:?}", Value::Int(i64::MIN))
        );
        let e = literal_err("9223372036854775808");
        assert!(e.to_string().contains("out of range"), "{e}");
        // Negating the folded i64::MIN would overflow — an error, not a panic.
        let e = literal_err("--9223372036854775808");
        assert!(e.to_string().contains("cannot be negated"), "{e}");
    }

    #[test]
    fn parse_literal_collections() {
        assert_eq!(
            literal_ok("[1, 'two', true, null]"),
            format!(
                "{:?}",
                Value::List(vec![
                    Value::Int(1),
                    Value::String("two".into()),
                    Value::Bool(true),
                    Value::Null,
                ])
            )
        );
        let expected: std::collections::BTreeMap<String, Value> = [
            ("name".to_string(), Value::String("db1".into())),
            ("port".to_string(), Value::Int(5432)),
            (
                "tags".to_string(),
                Value::List(vec![Value::String("a".into())]),
            ),
        ]
        .into();
        assert_eq!(
            literal_ok("{name: 'db1', port: 5432, tags: ['a']}"),
            format!("{:?}", Value::Map(expected))
        );
        // A non-literal buried inside a collection still errors.
        literal_err("[1, x]");
        literal_err("{a: 1 + 2}");
    }

    #[test]
    fn parse_literal_rejects_non_literals() {
        // The classic unquoted string: the error teaches the quoting idiom.
        let e = literal_err("billing");
        assert!(
            e.to_string().contains("quote strings: \"billing\""),
            "unexpected message: {e}"
        );
        literal_err("1 + 2"); // an expression, not a literal
        literal_err("$other"); // a parameter cannot bind a parameter
        literal_err("size([1])"); // no function calls
        literal_err("-'a'"); // a sign on a non-number
        literal_err("42 extra"); // trailing garbage
        literal_err(""); // nothing at all
    }

    #[test]
    fn parse_literal_bounds_depth_without_panicking() {
        // Sign prefixes nest the AST without parse-time recursion; the
        // iterative depth check must reject this rather than overflow later.
        let deep = format!("{}1", "-".repeat(100_000));
        let e = literal_err(&deep);
        assert!(matches!(e, ParseError::RecursionLimit { .. }), "{e}");
        // At MAX_DEPTH the parser's own recursion guard kicks in first for
        // bracketed nesting — either way: an error, never a crash.
        let nested = format!("{}1{}", "[".repeat(1000), "]".repeat(1000));
        literal_err(&nested);
    }

    #[test]
    fn call_yield_supports_aliases_and_star() {
        // `YIELD col AS alias` list (TCK Call5).
        let q = parse_ok("CALL acetone.diff('a', 'b') YIELD kind AS k, key RETURN k, key");
        let Clause::Call(c) = &q.clauses[0] else {
            panic!("expected CALL");
        };
        assert!(!c.yield_all);
        assert_eq!(c.yield_items.len(), 2);
        assert_eq!(c.yield_items[0].column, "kind");
        assert_eq!(c.yield_items[0].alias.as_deref(), Some("k"));
        assert_eq!(c.yield_items[1].column, "key");
        assert_eq!(c.yield_items[1].alias, None);

        // `YIELD *` requests every declared column.
        let q = parse_ok("CALL acetone.log('main') YIELD *");
        let Clause::Call(c) = &q.clauses[0] else {
            panic!("expected CALL");
        };
        assert!(c.yield_all);
        assert!(c.yield_items.is_empty());
    }

    #[test]
    fn in_query_yield_star_is_rejected() {
        // `YIELD *` is standalone-only (TCK Call5 [7][8]): a call combined
        // with any other clause must name its yield columns.
        for input in [
            "CALL acetone.log('main') YIELD * RETURN commit",
            "MATCH (n) CALL acetone.diff('a', 'b') YIELD * RETURN n",
            "CALL acetone.diff('a', 'b') YIELD * WITH kind RETURN kind",
        ] {
            let err = parse_err(input);
            assert!(
                matches!(err, ParseError::QueryStructure { .. }),
                "{input}: {err:?}"
            );
            assert!(err.to_string().contains("standalone CALL"), "{input}");
        }
        // A trailing WHERE stays within the standalone call.
        parse_ok("CALL acetone.diff('a', 'b') YIELD * WHERE kind = 'added'");
    }

    #[test]
    fn chain_expansion_counts_string_payload_bytes() {
        // acetone-7qw.8: a chain duplicates its interior operands, and an
        // interior operand carrying a long string used to count as ONE
        // node — a 4MB literal inside the 4096-unit budget transiently
        // allocated gigabytes. Bytes now count, so an 8KB interior string
        // refuses…
        let big = "x".repeat(8192);
        let q = format!("RETURN 1 < '{big}' < 3");
        assert!(matches!(parse(&q), Err(ParseError::QueryStructure { .. })));
        // …while the same string OUTSIDE a chain parses fine (the cap
        // governs duplication, not query size)…
        let q = format!("RETURN '{big}'");
        parse(&q).expect("an un-duplicated long string is not capped");
        // …and short-operand chains are untouched.
        parse("MATCH (n) WHERE 1 < n.num < 3 RETURN n").expect("short chain unaffected");
    }

    #[test]
    fn chain_expansion_counts_identifier_payload_bytes() {
        // PR #242 review blocker 1: binder-position identifiers and
        // pattern variables are unbounded and cloned by the desugar
        // exactly like string literals — each position must weigh its
        // bytes. One case per formerly-missed arm.
        let id = "v".repeat(8192);
        for q in [
            // Reduce accumulator and variable.
            format!("RETURN 1 < reduce({id} = 0, y IN [1] | 0) < 3"),
            format!("RETURN 1 < reduce(a = 0, {id} IN [1] | 0) < 3"),
            // Quantifier variable.
            format!("RETURN 1 < size([x IN [1] WHERE all({id} IN [1] WHERE true) | x]) < 3"),
            // List-comprehension variable.
            format!("RETURN 1 < size([{id} IN [1] | 0]) < 3"),
            // Pattern variable inside a pattern comprehension.
            format!("RETURN 1 < size([({id})-->() | 1]) < 3"),
            // Every other name in a pattern: path, relationship, types, labels.
            format!("RETURN 1 < size([{id} = ()-->() | 1]) < 3"),
            format!("RETURN 1 < size([()-[{id}]->() | 1]) < 3"),
            format!("RETURN 1 < size([()-[:{id}]->() | 1]) < 3"),
            format!("RETURN 1 < size([(:{id})-->() | 1]) < 3"),
            format!("RETURN 1 < size([()-->(:{id}) | 1]) < 3"),
            format!("MATCH (n) WHERE 1 < (n)-[:{id}]->() < 3 RETURN n"),
            // And in an expression.
            format!("RETURN 1 < {id} < 3"),
            format!("RETURN 1 < ${id} < 3"),
            format!("RETURN 1 < {id}(1) < 3"),
            format!("RETURN 1 < n.{id} < 3"),
            format!("RETURN 1 < {{{id}: 1}} < 3"),
            format!("RETURN 1 < (n:{id}) < 3"),
        ] {
            assert!(
                matches!(parse(&q), Err(ParseError::QueryStructure { .. })),
                "an 8KB identifier duplicated by a chain must refuse: {}",
                q.replace(&id, "ID")
            );
            // It is the long name that is refused, not the query's shape.
            parse(&q.replace(&id, "v")).expect("the same query with a short name parses");
        }
        // Positive control: the same positions un-duplicated are fine.
        let q = format!("RETURN reduce({id} = 0, y IN [1] | 0)");
        parse(&q).expect("un-duplicated long identifier is not capped");
    }

    #[test]
    fn chained_comparisons_desugar_to_conjunctions() {
        // `1 < x < 3` means `1 < x AND x < 3` (openCypher chained
        // comparison, TCK Comparison3/4) — never `(1 < x) < 3`.
        let q = parse_ok("MATCH (n) WHERE 1 < n.num < 3 RETURN n.num");
        let Clause::Match(m) = &q.clauses[0] else {
            panic!("expected MATCH");
        };
        let Some(Expr::Binary {
            op: BinaryOp::And,
            lhs,
            rhs,
            ..
        }) = &m.where_clause
        else {
            panic!("expected AND, got {:?}", m.where_clause);
        };
        assert!(matches!(
            &**lhs,
            Expr::Binary {
                op: BinaryOp::Lt,
                ..
            }
        ));
        let Expr::Binary {
            op: BinaryOp::Lt,
            lhs: mid,
            ..
        } = &**rhs
        else {
            panic!("expected Lt, got {rhs:?}");
        };
        // The middle operand is duplicated into both conjuncts.
        assert!(matches!(&**mid, Expr::Property { key, .. } if key == "num"));

        // Longer mixed chains fold left-to-right pairwise (Comparison4).
        let q = parse_ok("MATCH (n)-->(m) WHERE n.p1 < m.p1 = n.p2 <> m.p2 RETURN m");
        let Clause::Match(m) = &q.clauses[0] else {
            panic!("expected MATCH");
        };
        let mut conjuncts = 0;
        let mut stack = vec![m.where_clause.as_ref().unwrap()];
        while let Some(expr) = stack.pop() {
            match expr {
                Expr::Binary {
                    op: BinaryOp::And,
                    lhs,
                    rhs,
                    ..
                } => {
                    stack.push(lhs);
                    stack.push(rhs);
                }
                _ => conjuncts += 1,
            }
        }
        assert_eq!(conjuncts, 3);

        // Single comparisons are unchanged.
        let q = parse_ok("RETURN 1 < 2 AS b");
        let Clause::Return(ret) = &q.clauses[0] else {
            panic!("expected RETURN");
        };
        let ProjectionItem::Expr { expr, .. } = &ret.items[0] else {
            panic!("expected item");
        };
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::Lt,
                ..
            }
        ));
    }

    #[test]
    fn pattern_comprehension_parses() {
        // Simple head, no bindings (TCK List6).
        parse_ok("MATCH (n:X) RETURN size([(n)-->() | 1]) AS length");
        parse_ok("MATCH (a:X) RETURN size([(a)-[:T|OTHER]->() | 1]) AS length");
        // Fresh relationship/node variables and a WHERE filter (Pattern2).
        parse_ok("MATCH (n) RETURN [(n)-[r:T]->(b) WHERE b.x > 1 | r.name] AS names");
        // Path-variable form, shape-checked.
        let q = parse_ok("MATCH (n) RETURN [p = (n)-->() | p] AS list");
        let Clause::Return(ret) = &q.clauses[1] else {
            panic!("expected RETURN");
        };
        let ProjectionItem::Expr { expr, .. } = &ret.items[0] else {
            panic!("expected item");
        };
        let Expr::PatternComprehension { pattern, map, .. } = expr else {
            panic!("expected PatternComprehension, got {expr:?}");
        };
        assert_eq!(pattern.variable.as_deref(), Some("p"));
        assert_eq!(pattern.steps.len(), 1);
        assert!(matches!(&**map, Expr::Variable { name, .. } if name == "p"));
        // Var-length, WITH position, nesting (Pattern2 [9][8], List6 [7]).
        parse_ok("MATCH (a:A), (b:B) RETURN [p = (a)-[*]->(b) | p] AS paths");
        parse_ok("MATCH (n)-->(b) WITH [p = (n)-->() | p] AS ps, count(b) AS c RETURN ps, c");
        parse_ok("MATCH p = (n:X)-->() RETURN n, [x IN nodes(p) | size([(x)-->(:Y) | 1])] AS list");
        // The map expression is mandatory.
        assert!(matches!(
            parse_err("MATCH (n) RETURN [(n)-->()] AS l"),
            ParseError::Unexpected { .. } | ParseError::QueryStructure { .. }
        ));
        // Ordinary lists and comprehensions are untouched.
        parse_ok("RETURN [(1 + 2), 3] AS l");
        parse_ok("RETURN [x IN [1, 2] | x] AS l");
        parse_ok("RETURN [1, 2][0] AS first");
    }

    #[test]
    fn label_predicate_parses_in_expression_position() {
        // `WHERE a:A:B` — postfix label conjunction (TCK Graph5 [3][4]).
        let q = parse_ok("MATCH (a) WHERE a:A:B RETURN a");
        let Clause::Match(m) = &q.clauses[0] else {
            panic!("expected MATCH");
        };
        let Some(Expr::HasLabels {
            subject, labels, ..
        }) = &m.where_clause
        else {
            panic!("expected HasLabels, got {:?}", m.where_clause);
        };
        assert!(matches!(&**subject, Expr::Variable { name, .. } if name == "a"));
        assert_eq!(labels, &vec!["A".to_string(), "B".to_string()]);

        // Projection position, aliased and parenthesised (Graph5 [1],
        // Return2), and mixed into a larger predicate (MatchWhere5).
        parse_ok("MATCH (a) RETURN a, a:B AS result");
        parse_ok("MATCH (n) RETURN (n:Foo)");
        parse_ok("MATCH (i:TextNode) WHERE i.var > 'te' AND i:TextNode RETURN i");
        // WITH ... WHERE (WithWhere5) and OPTIONAL MATCH WHERE (MatchWhere6).
        parse_ok("MATCH (i) WITH i WHERE i.var > 'te' AND i:TextNode RETURN i");
        parse_ok("MATCH (n) OPTIONAL MATCH (n)-[r]-(m) WHERE m:NonExistent RETURN r");
        // A label test on a relationship variable (Graph5 [2] shape).
        parse_ok("MATCH ()-[r]->() RETURN r, r:T2 AS result");
        // Map literals are untouched: the colon there is a key separator.
        parse_ok("RETURN {a: 1, b: 'x'} AS m");
    }

    #[test]
    fn bidirectional_relationship_parses_as_undirected() {
        // openCypher permits `<-[..]->`; it matches either orientation,
        // exactly as the undirected form does (TCK Match3/Match5/Match6).
        let q = parse_ok("MATCH (a)-->(x)<-->(b) RETURN x");
        let Clause::Match(m) = &q.clauses[0] else {
            panic!("expected MATCH");
        };
        let dirs: Vec<Direction> = m.patterns[0]
            .steps
            .iter()
            .map(|(r, _)| r.direction)
            .collect();
        assert_eq!(dirs, vec![Direction::Out, Direction::Undirected]);

        // Variable-length and typed forms too.
        parse_ok("MATCH (a:A) MATCH (a)-[:LIKES]->()<-[:LIKES*3]->(c) RETURN c.name");
        parse_ok("MATCH p = (n)<-->(k)<--(n) RETURN p");
    }

    #[test]
    fn map_projection_is_named_not_misdiagnosed() {
        // `s{.name}` is an openCypher map projection — unsupported, but the
        // error must say so rather than mis-diagnose the query's clause
        // structure (acetone-cbl.3).
        for input in [
            "MATCH (s:Host) RETURN s{.name, .tier}",
            "MATCH (s:Host) WITH s{.name} AS m RETURN m",
        ] {
            let err = parse_err(input);
            let msg = err.to_string();
            assert!(msg.contains("map projection"), "{input:?}: {msg}");
            assert!(!msg.contains("no clause may follow"), "{input:?}: {msg}");
        }
        // Map literals and node-pattern properties still parse.
        parse_ok("RETURN {name: 'a'} AS m");
        parse_ok("MATCH (s:Host {name: 'a'}) RETURN s");
    }

    /// Where `needle` first stands in `query`.
    fn at(query: &str, needle: &str) -> usize {
        query.find(needle).expect(needle)
    }

    #[test]
    fn unsupported_forms_are_named_where_they_stand() {
        for (query, named, place) in [
            (
                "MATCH (n) RETURN n UNION MATCH (m) RETURN m",
                "UNION",
                "UNION",
            ),
            ("RETURN 1 AS x union ALL RETURN 2 AS x", "UNION", "union"),
            ("MATCH (n) UNION RETURN 1", "UNION", "UNION"),
            ("FOREACH (x IN [1] | CREATE (:N))", "FOREACH", "FOREACH"),
            (
                "MATCH (n) FOREACH (x IN [1] | SET n.x = x)",
                "FOREACH",
                "FOREACH",
            ),
            ("LOAD CSV FROM 'f' AS row RETURN row", "LOAD CSV", "LOAD"),
            (
                "MATCH (n) CALL { RETURN 1 AS x } RETURN x",
                "CALL subquery",
                "CALL",
            ),
            (
                "MATCH (n) CALL (n) { RETURN 1 AS x } RETURN x",
                "CALL subquery",
                "CALL",
            ),
            (
                "MATCH (n) WHERE EXISTS { (n)-->() } RETURN n",
                "EXISTS subquery",
                "EXISTS",
            ),
            (
                "MATCH (n) WHERE NOT exists { MATCH (n)-->() } RETURN n",
                "EXISTS subquery",
                "exists",
            ),
            (
                "MATCH (n) RETURN 1 + COUNT { (n)-->() }",
                "COUNT subquery",
                "COUNT",
            ),
            (
                "MATCH (n) RETURN COLLECT { MATCH (n) RETURN n }",
                "COLLECT subquery",
                "COLLECT",
            ),
            (
                "MATCH p = shortestPath((a)-[*]-(b)) RETURN p",
                "shortestPath",
                "shortestPath",
            ),
            (
                "MATCH allShortestPaths((a)-[*]-(b)) RETURN a",
                "allShortestPaths() is not supported: match a variable-length path with",
                "allShortest",
            ),
            (
                "MATCH (n) SET (n + 1).x = 1",
                "writing to an expression",
                "(n + 1)",
            ),
            (
                "MATCH (n) SET (CASE WHEN true THEN n END).x = 1",
                "writing to an expression",
                "(CASE",
            ),
            (
                "MATCH (n) REMOVE (n.m).x",
                "writing to an expression",
                "(n.m)",
            ),
            (
                "MATCH (n) SET ([n][0]).x = 1",
                "writing to an expression",
                "([n]",
            ),
        ] {
            let err = parse_err(query);
            assert!(
                matches!(err, ParseError::Unsupported { .. }),
                "{query}: {err}"
            );
            assert!(err.to_string().contains(named), "{query}: {err}");
            assert_eq!(err.span().start, at(query, place), "{query}");
        }
        // The same words as names.
        parse_ok("MATCH (load) RETURN load");
        parse_ok("MATCH (n) RETURN count(n) AS count");
        parse_ok("MATCH (shortestPath) RETURN shortestPath");
        parse_ok("MATCH (n:UNION {FOREACH: 1}) RETURN n.LOAD");
        let err = parse_err("UNWIND [{x: 1}] AS count RETURN count{.x}");
        assert!(err.to_string().contains("map projection"), "{err}");
    }

    #[test]
    fn row_clauses_out_of_order_are_named_where_they_stand() {
        for (query, keyword) in [
            ("MATCH (n) RETURN n LIMIT 1 SKIP 2", "SKIP"),
            ("MATCH (n) RETURN n SKIP 1 ORDER BY n.x", "ORDER BY"),
            ("MATCH (n) WITH n LIMIT 1 ORDER BY n.x RETURN n", "ORDER BY"),
            ("MATCH (n) WITH n WHERE n.x = 1 LIMIT 1 RETURN n", "LIMIT"),
            ("MATCH (n) RETURN n WHERE n.x = 1", "WHERE"),
        ] {
            let err = parse_err(query);
            assert!(err.to_string().starts_with(keyword), "{query}: {err}");
            assert_eq!(err.span().start, at(query, keyword), "{query}");
        }
        let query = "RETURN 1 LIMIT 1 LIMIT 2";
        assert_eq!(parse_err(query).span().start, query.rfind("LIMIT").unwrap());
        parse_ok("MATCH (n) WITH n ORDER BY n.x SKIP 1 LIMIT 2 WHERE n.x = 1 RETURN n");
    }

    #[test]
    fn a_long_flat_chain_is_refused_for_its_length() {
        let terms = |op: &str| vec!["n.x = 1"; 1000].join(op);
        for query in [
            format!("MATCH (n) WHERE {} RETURN n", terms(" AND ")),
            format!("MATCH (n) WHERE {} RETURN n", terms(" OR ")),
            format!(
                "MATCH (n) WHERE 1 = 1 + {} RETURN n",
                vec!["2"; 1000].join(" + ")
            ),
        ] {
            let err = parse_err(&query);
            assert!(
                matches!(err, ParseError::ExpressionTooLong { limit, .. } if limit == MAX_AST_DEPTH),
                "{err}"
            );
            assert!(!err.to_string().contains("nest"), "{err}");
            // The chain, not the start of the query.
            assert_eq!(err.span().start, "MATCH (n) WHERE ".len());
        }
    }

    #[test]
    fn a_write_target_may_stand_in_parentheses() {
        let q = parse_ok("MATCH (n) SET (n).x = 1, ((n)) += {y: 2}, (n):L REMOVE (n).z");
        let Clause::Set(set) = &q.clauses[1] else {
            panic!("expected SET");
        };
        for item in &set.items {
            let (SetItem::Property { var, .. }
            | SetItem::Merge { var, .. }
            | SetItem::Replace { var, .. }
            | SetItem::AddLabels { var, .. }) = item;
            assert_eq!(var, "n");
        }
        // Counted, not recursed into.
        let deep = format!(
            "MATCH (n) SET {}n{}.x = 1",
            "(".repeat(9000),
            ")".repeat(9000)
        );
        parse_ok(&deep);
    }

    #[test]
    fn create_clause_can_terminate_a_query() {
        // A bare CREATE with no trailing RETURN is a complete query.
        let q = parse_ok("CREATE (a:Host {name: 'h1'})");
        assert!(matches!(q.clauses.last(), Some(Clause::Create(_))));

        // CREATE may precede RETURN and follow MATCH.
        let q = parse_ok("MATCH (a:Host) CREATE (a)-[:RUNS]->(s:Software) RETURN s");
        assert!(matches!(q.clauses[0], Clause::Match(_)));
        assert!(matches!(q.clauses[1], Clause::Create(_)));
        assert!(matches!(q.clauses[2], Clause::Return(_)));
    }

    #[test]
    fn create_relationship_pattern_parses() {
        let q = parse_ok("CREATE (a:A)-[r:R {w: 2}]->(b:B)");
        let Some(Clause::Create(c)) = q.clauses.last() else {
            panic!("expected CREATE");
        };
        let pattern = &c.patterns[0];
        assert_eq!(pattern.start.labels, vec!["A"]);
        assert_eq!(pattern.steps.len(), 1);
        assert_eq!(pattern.steps[0].0.direction, Direction::Out);
    }

    #[test]
    fn set_and_remove_clauses_parse() {
        let q = parse_ok("MATCH (n) SET n.x = 1, n = {a: 1}, n += {b: 2}, n:Label");
        let Some(Clause::Set(c)) = q.clauses.last() else {
            panic!("expected SET");
        };
        assert_eq!(c.items.len(), 4);
        assert!(matches!(c.items[0], SetItem::Property { .. }));
        assert!(matches!(c.items[1], SetItem::Replace { .. }));
        assert!(matches!(c.items[2], SetItem::Merge { .. }));
        assert!(matches!(c.items[3], SetItem::AddLabels { .. }));

        let q = parse_ok("MATCH (n) REMOVE n.x, n:Label");
        let Some(Clause::Remove(c)) = q.clauses.last() else {
            panic!("expected REMOVE");
        };
        assert_eq!(c.items.len(), 2);
        assert!(matches!(c.items[0], RemoveItem::Property { .. }));
        assert!(matches!(c.items[1], RemoveItem::Labels { .. }));
    }

    #[test]
    fn merge_clause_parses_with_on_actions() {
        let q = parse_ok("MERGE (a:N {k: 1}) ON CREATE SET a.x = 1 ON MATCH SET a.y = 2, a.z = 3");
        let Some(Clause::Merge(c)) = q.clauses.last() else {
            panic!("expected MERGE");
        };
        assert!(c.pattern.start.labels == vec!["N"]);
        assert_eq!(c.on_create.len(), 1);
        assert_eq!(c.on_match.len(), 2);

        // A bare MERGE terminates a query.
        let q = parse_ok("MERGE (a:N {k: 1})");
        assert!(matches!(q.clauses.last(), Some(Clause::Merge(_))));
    }

    #[test]
    fn delete_clauses_parse() {
        let q = parse_ok("MATCH (n) DELETE n");
        let Some(Clause::Delete(c)) = q.clauses.last() else {
            panic!("expected DELETE");
        };
        assert!(!c.detach);
        assert_eq!(c.targets.len(), 1);

        let q = parse_ok("MATCH (a)-[r]->(b) DETACH DELETE a, b");
        let Some(Clause::Delete(c)) = q.clauses.last() else {
            panic!("expected DETACH DELETE");
        };
        assert!(c.detach);
        assert_eq!(c.targets.len(), 2);
    }

    #[test]
    fn bare_match_is_not_a_complete_query() {
        // A non-write, non-RETURN terminal clause is still rejected.
        let err = parse_err("MATCH (n)");
        assert!(matches!(err, ParseError::QueryStructure { .. }));
    }

    #[test]
    fn precedence_add_mul() {
        let q = parse_ok("RETURN 1 + 2 * 3");
        let Expr::Binary {
            op: BinaryOp::Add,
            rhs,
            ..
        } = only_return_expr(&q)
        else {
            panic!("expected + at the top");
        };
        assert!(matches!(
            **rhs,
            Expr::Binary {
                op: BinaryOp::Mul,
                ..
            }
        ));
    }

    #[test]
    fn power_is_right_associative_over_unary_minus() {
        // openCypher grammar: unary minus is an operand of ^, so -2^2 is (-2)^2.
        let q = parse_ok("RETURN -2 ^ 2");
        let Expr::Binary {
            op: BinaryOp::Pow,
            lhs,
            ..
        } = only_return_expr(&q)
        else {
            panic!("expected ^ at the top");
        };
        assert!(matches!(
            **lhs,
            Expr::Unary {
                op: UnaryOp::Minus,
                ..
            }
        ));

        // Left-associative per openCypher (TCK Precedence2).
        let q = parse_ok("RETURN 2 ^ 3 ^ 4");
        let Expr::Binary {
            op: BinaryOp::Pow,
            lhs: pow_lhs,
            ..
        } = only_return_expr(&q)
        else {
            panic!("expected ^ at the top");
        };
        assert!(matches!(
            **pow_lhs,
            Expr::Binary {
                op: BinaryOp::Pow,
                ..
            }
        ));
    }

    #[test]
    fn boolean_layering() {
        let q = parse_ok("RETURN true OR false XOR true AND NOT false");
        let Expr::Binary {
            op: BinaryOp::Or,
            rhs,
            ..
        } = only_return_expr(&q)
        else {
            panic!("expected OR at the top");
        };
        let Expr::Binary {
            op: BinaryOp::Xor,
            rhs,
            ..
        } = &**rhs
        else {
            panic!("expected XOR under OR");
        };
        let Expr::Binary {
            op: BinaryOp::And,
            rhs,
            ..
        } = &**rhs
        else {
            panic!("expected AND under XOR");
        };
        assert!(matches!(
            &**rhs,
            Expr::Unary {
                op: UnaryOp::Not,
                ..
            }
        ));
    }

    #[test]
    fn quantifiers_and_reduce_parse() {
        // Quantifiers use list-predicate syntax, not function-call args.
        for (query, kind) in [
            ("RETURN all(x IN xs WHERE x > 0)", QuantifierKind::All),
            ("RETURN any(x IN xs WHERE x > 0)", QuantifierKind::Any),
            ("RETURN none(x IN xs WHERE x > 0)", QuantifierKind::None),
            ("RETURN single(x IN xs WHERE x > 0)", QuantifierKind::Single),
        ] {
            let q = parse_ok(query);
            let Expr::Quantifier { kind: k, .. } = only_return_expr(&q) else {
                panic!("expected a quantifier for {query}");
            };
            assert_eq!(*k, kind);
        }
        // reduce has its own accumulator grammar.
        let q = parse_ok("RETURN reduce(acc = 0, x IN xs | acc + x)");
        assert!(matches!(only_return_expr(&q), Expr::Reduce { .. }));

        // The same names remain callable as ordinary functions when not
        // followed by the quantifier body shape.
        let q = parse_ok("RETURN any([1, 2])");
        assert!(matches!(only_return_expr(&q), Expr::FunctionCall { .. }));
    }

    #[test]
    fn subtraction_vs_pattern() {
        let q = parse_ok("RETURN (1) - (2)");
        assert!(matches!(
            only_return_expr(&q),
            Expr::Binary {
                op: BinaryOp::Sub,
                ..
            }
        ));

        let q = parse_ok("MATCH (h) WHERE (h)--(x) RETURN h");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        assert!(matches!(
            m.where_clause,
            Some(Expr::PatternPredicate { .. })
        ));
    }

    /// Arithmetic whose surface mimics relationship connectors must stay
    /// arithmetic (PR #30 review finding 5): the shape checks look at
    /// both sides of the `-`.
    #[test]
    fn connector_lookalike_arithmetic_parses() {
        for query in [
            "RETURN (1) - -2",
            "RETURN (a.x) - -1",
            "RETURN (1) - -(2 + 3)",
            "RETURN (1 + 2) - [0]",
            "RETURN (xs) - [0]",
            "RETURN (1) * -2",
            "RETURN (1) + -2",
        ] {
            let q = parse_ok(query);
            assert!(
                !matches!(only_return_expr(&q), Expr::PatternPredicate { .. }),
                "parsed as pattern: {query}"
            );
        }
    }

    /// The deliberate residual divergence: a node-shaped group followed
    /// by a genuine connector shape always reads as a pattern, matching
    /// Neo4j. `(a) - -(b)` is therefore the undirected pattern
    /// `(a)--(b)`, not `a - (-b)`; and rel-detail-shaped brackets after a
    /// node-shaped group commit to a pattern even when their contents
    /// then fail to parse as one.
    #[test]
    fn node_shaped_group_with_connector_is_a_pattern() {
        let q = parse_ok("MATCH (n) WHERE (a) - -(b) RETURN n");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        assert!(matches!(
            m.where_clause,
            Some(Expr::PatternPredicate { .. })
        ));

        // Committed pattern whose bracket contents are not a relationship
        // detail: hard error, not silent reinterpretation as arithmetic.
        assert!(parse("RETURN (xs) - [0] - 1").is_err());
    }

    #[test]
    fn at_ref_forms() {
        let q = parse_ok("MATCH (n:Host) AT 'main~5' RETURN n");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        assert!(matches!(&m.at_ref, Some(AtRef::Refspec { value, .. }) if value == "main~5"));

        let q = parse_ok("MATCH (n) AT $ref WHERE n.x = 1 RETURN n");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        assert!(matches!(&m.at_ref, Some(AtRef::Parameter { name, .. }) if name == "ref"));
        assert!(m.where_clause.is_some());
    }

    #[test]
    fn at_bare_refspec_error_suggests_quoting() {
        // A digit-leading abbreviated commit hash lexes as integer + ident;
        // the error must reproduce the raw text and tell the user to quote.
        let e = parse_err("MATCH (n) AT 3db804f9 RETURN n");
        assert!(e.to_string().contains("AT '3db804f9'"), "{e}");

        // A full 40-hex-character hash.
        let e = parse_err("MATCH (n) AT 4cdc014851d5c50e2bfa9b3d4a2e1a2b3c4d5e6f RETURN n");
        assert!(
            e.to_string()
                .contains("AT '4cdc014851d5c50e2bfa9b3d4a2e1a2b3c4d5e6f'"),
            "{e}"
        );

        // A hash whose leading digits form a float-looking prefix (4e5...).
        let e = parse_err("MATCH (n) AT 4e5c014851 RETURN n");
        assert!(e.to_string().contains("AT '4e5c014851'"), "{e}");

        // An unquoted branch name gets the same suggestion.
        let e = parse_err("MATCH (n) AT main RETURN n");
        assert!(e.to_string().contains("AT 'main'"), "{e}");

        // Punctuated refspecs are reassembled from the adjacent-token run.
        let e = parse_err("MATCH (n) AT feature/foo-1.2 RETURN n");
        assert!(e.to_string().contains("AT 'feature/foo-1.2'"), "{e}");
    }

    #[test]
    fn at_without_refspec_keeps_the_generic_error() {
        // A reserved word after AT means the refspec is missing, not
        // unquoted — suggesting AT 'RETURN' would mislead.
        let e = parse_err("MATCH (n) AT RETURN n");
        assert!(
            e.to_string()
                .contains("a refspec string or parameter after AT"),
            "{e}"
        );
        let e = parse_err("MATCH (n) AT");
        assert!(
            e.to_string()
                .contains("a refspec string or parameter after AT"),
            "{e}"
        );
    }

    #[test]
    fn i64_min_literal_parses_in_all_bases() {
        for q in [
            "RETURN -9223372036854775808 AS literal",
            "RETURN -0x8000000000000000 AS literal",
            "RETURN -0o1000000000000000000000 AS literal",
            // Folding is token-level, so whitespace after '-' is allowed.
            "RETURN - 9223372036854775808 AS literal",
        ] {
            let query = parse_ok(q);
            let expr = only_return_expr(&query);
            assert!(
                matches!(
                    expr,
                    Expr::Literal {
                        value: Literal::Integer(n),
                        ..
                    } if *n == i64::MIN
                ),
                "{q} should fold to i64::MIN, got {expr:?}"
            );
        }
    }

    #[test]
    fn double_minus_folds_the_inner_minus_only() {
        // `--2^63` is -(i64::MIN): parses (one minus folds into the
        // literal), and the remaining negation overflows at runtime.
        let q = parse_ok("RETURN --9223372036854775808");
        let Expr::Unary {
            op: UnaryOp::Minus,
            operand,
            ..
        } = only_return_expr(&q)
        else {
            panic!("expected an outer unary minus");
        };
        assert!(matches!(
            **operand,
            Expr::Literal {
                value: Literal::Integer(i64::MIN),
                ..
            }
        ));
    }

    #[test]
    fn out_of_range_integers_error_cleanly() {
        for q in [
            // 2^63 with no unary minus to fold.
            "RETURN 9223372036854775808",
            "RETURN 0x8000000000000000",
            "RETURN 0o1000000000000000000000",
            // One below i64::MIN.
            "RETURN -9223372036854775809",
            "RETURN -0x8000000000000001",
            // Binary minus is subtraction, not literal negation.
            "RETURN 1-9223372036854775808",
            // u64::MAX negated.
            "RETURN -18446744073709551615",
        ] {
            let e = parse_err(q);
            assert!(e.to_string().contains("out of range"), "{q}: {e}");
        }
    }

    #[test]
    fn reserved_words_are_rejected_in_binding_positions() {
        assert!(matches!(
            parse_err("MATCH (return) RETURN 1"),
            ParseError::ReservedWord { .. }
        ));
        assert!(matches!(
            parse_err("MATCH (n) RETURN n.x AS match"),
            ParseError::ReservedWord { .. }
        ));
        assert!(matches!(
            parse_err("UNWIND [1] AS limit RETURN limit"),
            ParseError::ReservedWord { .. }
        ));
        // The spike's known false-accept: RETURN must not parse as a variable.
        assert!(parse("MATCH (n) WHERE n.x > RETURN n").is_err());
    }

    #[test]
    fn backquoting_lifts_reservation() {
        parse_ok("MATCH (`return`) RETURN `return`");
        parse_ok("MATCH (n) RETURN n.x AS `match`");
    }

    #[test]
    fn keywords_stay_legal_as_labels_types_and_property_names() {
        parse_ok("MATCH (n:Return)-[:CONTAINS]->(m) RETURN n.merge, m");
        parse_ok("RETURN {order: 1}.order");
    }

    #[test]
    fn clause_order_is_validated() {
        assert!(matches!(
            parse_err("MATCH (n)"),
            ParseError::QueryStructure { .. }
        ));
        assert!(matches!(
            parse_err("MATCH (n) RETURN n MATCH (m) RETURN m"),
            ParseError::QueryStructure { .. }
        ));
        assert!(matches!(parse_err(""), ParseError::QueryStructure { .. }));
        assert!(matches!(
            parse_err("   "),
            ParseError::QueryStructure { .. }
        ));
        // Standalone CALL needs no RETURN.
        parse_ok("CALL acetone.log('main')");
        // WITH cannot end a query.
        assert!(matches!(
            parse_err("MATCH (n) WITH n"),
            ParseError::QueryStructure { .. }
        ));
    }

    /// Recursion-guarded nesting: deep parens/lists error cleanly on a
    /// normal test stack. (MAX_DEPTH levels of debug-build parser frames
    /// legitimately need on the order of 1 MiB, so callers are expected to
    /// provide an ordinary >= 2 MiB stack; the guard's job is bounding
    /// depth *beyond* that.)
    #[test]
    fn depth_limit_is_an_error_not_a_stack_overflow() {
        let deep = format!("RETURN {}1{}", "(".repeat(10_000), ")".repeat(10_000));
        assert!(matches!(
            parse(&deep),
            Err(ParseError::RecursionLimit { .. })
        ));

        let deep_lists = format!("RETURN {}1{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(matches!(
            parse(&deep_lists),
            Err(ParseError::RecursionLimit { .. })
        ));
    }

    /// Loop-folded operator chains build deep ASTs with *constant*
    /// parse-time recursion; the post-parse depth check must reject them
    /// and — the point of the 128 KiB stack — tearing the transient deep
    /// AST down must not recurse either (iterative `Expr::drop`). Before
    /// that Drop was iterative, several of these aborted the process from
    /// inside a successful-looking parse.
    #[test]
    fn deep_operator_chains_are_rejected_and_dropped_on_a_tiny_stack() {
        let inputs = vec![
            format!("RETURN {} true", "NOT ".repeat(10_000)),
            format!("RETURN {}1", "-".repeat(10_000)),
            format!("RETURN 1{}", " + 1".repeat(10_000)),
            format!("RETURN 1{}", " ^ 1".repeat(10_000)),
            format!("RETURN true{}", " OR true".repeat(10_000)),
            format!("RETURN x{}", ".p".repeat(10_000)),
            format!("RETURN x{}", "[0]".repeat(10_000)),
            // Mixed precedence levels compounding on one spine (the shape
            // that defeated a per-level chain budget in review).
            format!("RETURN 1{}", " + 1 * -2 ^ x.p".repeat(5_000)),
        ];
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                for pathological in &inputs {
                    assert!(
                        matches!(
                            parse(pathological),
                            Err(ParseError::ExpressionTooLong { .. })
                        ),
                        "expected ExpressionTooLong for: {}...",
                        &pathological[..40]
                    );
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Regression for the exponential-backtracking DoS found in review: a
    /// ~176-byte query of nested parenthesised map values took 10 s under
    /// speculative pattern parsing (2^n). With the token-scan decision it
    /// is linear; at depth 500 an exponential parser would never return,
    /// so this test completing at all is the assertion.
    #[test]
    fn nested_paren_map_values_parse_in_linear_time() {
        let depth = 500;
        let query = format!("RETURN {}1{}", "({a: ".repeat(depth), "})".repeat(depth));
        // Two expression levels per textual level: exceeds MAX_DEPTH and
        // must fail fast with the recursion guard, not hang.
        assert!(matches!(
            parse(&query),
            Err(ParseError::RecursionLimit { .. })
        ));

        // A shallow instance of the same shape parses fine.
        let depth = 20;
        let query = format!("RETURN {}1{}", "({a: ".repeat(depth), "})".repeat(depth));
        parse_ok(&query);
    }

    #[test]
    fn depth_limit_leaves_reasonable_queries_alone() {
        let nested = format!("RETURN {}1{}", "(".repeat(60), ")".repeat(60));
        parse_ok(&nested);
        let chain = format!("RETURN 1{}", " + 1".repeat(200));
        parse_ok(&chain);
        let nots = format!("RETURN {} true", "NOT ".repeat(50));
        parse_ok(&nots);
    }

    /// The returned AST's depth is bounded by MAX_AST_DEPTH exactly: a
    /// chain just inside the bound parses, one just past it is rejected.
    #[test]
    fn ast_depth_bound_is_exact() {
        let ok = format!("RETURN 1{}", " + 1".repeat(MAX_AST_DEPTH - 1));
        let query = parse_ok(&ok);
        assert!(query.depth() <= MAX_AST_DEPTH);

        let too_deep = format!("RETURN 1{}", " + 1".repeat(MAX_AST_DEPTH));
        assert!(matches!(
            parse(&too_deep),
            Err(ParseError::ExpressionTooLong { limit, .. }) if limit == MAX_AST_DEPTH
        ));
    }

    #[test]
    fn var_length_bounds() {
        let q = parse_ok("MATCH (a)-[:R*2..5]->(b) RETURN a");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        let (rel, _) = &m.patterns[0].steps[0];
        assert_eq!(
            rel.var_length,
            Some(VarLength {
                min: Some(2),
                max: Some(5)
            })
        );

        let q = parse_ok("MATCH (a)-[*3]->(b) RETURN a");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        let (rel, _) = &m.patterns[0].steps[0];
        assert_eq!(
            rel.var_length,
            Some(VarLength {
                min: Some(3),
                max: Some(3)
            })
        );

        let q = parse_ok("MATCH (a)-[*..4]->(b) RETURN a");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        let (rel, _) = &m.patterns[0].steps[0];
        assert_eq!(
            rel.var_length,
            Some(VarLength {
                min: None,
                max: Some(4)
            })
        );

        assert!(parse("MATCH (a)-[*-1]->(b) RETURN a").is_err());
    }

    #[test]
    fn bracketless_relationships() {
        let q = parse_ok("MATCH (a)-->(b)<--(c)--(d) RETURN a");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        let dirs: Vec<Direction> = m.patterns[0]
            .steps
            .iter()
            .map(|(r, _)| r.direction)
            .collect();
        assert_eq!(
            dirs,
            vec![Direction::Out, Direction::In, Direction::Undirected]
        );
    }

    #[test]
    fn parameters_as_pattern_properties() {
        let q = parse_ok("MATCH (n:Host $props) RETURN n");
        let Some(Clause::Match(m)) = q.clauses.first() else {
            panic!()
        };
        assert!(matches!(
            m.patterns[0].start.properties,
            Some(Expr::Parameter { .. })
        ));
    }

    #[test]
    fn count_star_and_distinct_aggregates() {
        parse_ok("MATCH (n) RETURN count(*) AS n_total, count(DISTINCT n.name) AS names");
    }

    #[test]
    fn errors_carry_spans_and_render_line_col() {
        let source = "MATCH (n)\nRETURN n.";
        let err = parse_err(source);
        assert!(err.span().start >= 10);
        let rendered = err.render(source);
        assert!(rendered.starts_with("line 2"), "got: {rendered}");
    }

    #[test]
    fn is_null_forms() {
        let q = parse_ok("RETURN null IS NULL, 1 IS NOT NULL");
        let Some(Clause::Return(p)) = q.clauses.last() else {
            panic!()
        };
        assert_eq!(p.items.len(), 2);
        let ProjectionItem::Expr { expr, .. } = &p.items[1] else {
            panic!()
        };
        assert!(matches!(expr, Expr::IsNull { negated: true, .. }));
    }

    /// An expression with every operation in brackets, spans left out.
    fn bracketed(expr: &Expr) -> String {
        match expr {
            Expr::Variable { name, .. } => name.clone(),
            Expr::Literal { value, .. } => format!("{value:?}"),
            Expr::ListLiteral { items, .. } => {
                let items: Vec<String> = items.iter().map(bracketed).collect();
                format!("[{}]", items.join(", "))
            }
            Expr::Unary { op, operand, .. } => format!("({op:?} {})", bracketed(operand)),
            Expr::Binary { op, lhs, rhs, .. } => {
                format!("({} {op:?} {})", bracketed(lhs), bracketed(rhs))
            }
            Expr::IsNull {
                operand, negated, ..
            } => format!("({} null {negated})", bracketed(operand)),
            Expr::Property { base, key, .. } => format!("({}.{key})", bracketed(base)),
            Expr::Index { base, index, .. } => {
                format!("({}[{}])", bracketed(base), bracketed(index))
            }
            Expr::HasLabels {
                subject, labels, ..
            } => format!("({}:{})", bracketed(subject), labels.join(":")),
            other => panic!("not in the table: {other:?}"),
        }
    }

    /// Every pair of neighbouring levels, loosest first, both ways round,
    /// against the same source with its brackets written out.
    #[test]
    fn operator_precedence_table() {
        for (source, explicit) in [
            // OR, XOR, AND, NOT, comparison.
            ("a OR b XOR c", "a OR (b XOR c)"),
            ("a XOR b OR c", "(a XOR b) OR c"),
            ("a XOR b AND c", "a XOR (b AND c)"),
            ("a AND b XOR c", "(a AND b) XOR c"),
            ("NOT a AND b", "(NOT a) AND b"),
            ("a AND NOT b", "a AND (NOT b)"),
            ("NOT a = b", "NOT (a = b)"),
            // Comparison and the string, list and null predicates.
            ("a = b IN c", "a = (b IN c)"),
            ("a IN b = c", "(a IN b) = c"),
            ("a = b STARTS WITH c", "a = (b STARTS WITH c)"),
            ("a < b ENDS WITH c", "a < (b ENDS WITH c)"),
            ("a CONTAINS b <> c", "(a CONTAINS b) <> c"),
            ("a =~ b = c", "(a =~ b) = c"),
            ("a = b IS NULL", "a = (b IS NULL)"),
            ("a IS NULL = b", "(a IS NULL) = b"),
            ("a IS NOT NULL = b IS NULL", "(a IS NOT NULL) = (b IS NULL)"),
            ("NOT a IS NULL", "NOT (a IS NULL)"),
            (
                "a IS NULL AND b IS NOT NULL",
                "(a IS NULL) AND (b IS NOT NULL)",
            ),
            // Those predicates with each other, left to right.
            ("a IN b IS NULL", "(a IN b) IS NULL"),
            ("a IS NULL IN b", "(a IS NULL) IN b"),
            (
                "a STARTS WITH b IS NOT NULL",
                "(a STARTS WITH b) IS NOT NULL",
            ),
            ("a IS NULL IS NOT NULL", "(a IS NULL) IS NOT NULL"),
            // Those predicates and + -.
            ("a + b IS NOT NULL", "(a + b) IS NOT NULL"),
            ("a - b IS NULL", "(a - b) IS NULL"),
            ("a + b IN c", "(a + b) IN c"),
            ("a IN b + c", "a IN (b + c)"),
            ("a + b STARTS WITH c + d", "(a + b) STARTS WITH (c + d)"),
            // + -, * / %, ^, unary, postfix.
            ("a + b * c", "a + (b * c)"),
            ("a * b - c", "(a * b) - c"),
            ("a - b - c", "(a - b) - c"),
            ("a / b * c % d", "((a / b) * c) % d"),
            ("a * b ^ c", "a * (b ^ c)"),
            ("a ^ b / c", "(a ^ b) / c"),
            ("a ^ b ^ c", "(a ^ b) ^ c"),
            ("-a ^ b", "(-a) ^ b"),
            ("a ^ -b", "a ^ (-b)"),
            ("-a.b", "-(a.b)"),
            ("-a[0]", "-(a[0])"),
            // The tighter levels under the null predicate.
            ("a * b IS NULL", "(a * b) IS NULL"),
            ("a ^ b IS NULL", "(a ^ b) IS NULL"),
            ("-a IS NULL", "(-a) IS NULL"),
            ("a.b IS NULL", "(a.b) IS NULL"),
            ("a[0] IS NOT NULL", "(a[0]) IS NOT NULL"),
            ("a:L IS NULL", "(a:L) IS NULL"),
        ] {
            let shape = |text: &str| {
                let query = parse_ok(&format!("RETURN {text}"));
                bracketed(only_return_expr(&query))
            };
            assert_eq!(shape(source), shape(explicit), "{source}");
        }
        // The span runs from the start of the sum to NULL.
        let query = parse_ok("RETURN 1 + a IS NOT NULL");
        let span = only_return_expr(&query).span();
        assert_eq!((span.start, span.end), (7, 24));
    }

    #[test]
    fn return_star_and_order_by() {
        parse_ok("MATCH (n) RETURN * ORDER BY n.name ASC, n.age DESCENDING SKIP 1 LIMIT 2");
    }

    #[test]
    fn with_where_then_return() {
        parse_ok("MATCH (v)<-[:S]-(s) WITH v, count(s) AS n WHERE n > 3 RETURN v.name, n");
    }

    #[test]
    fn trailing_semicolon_is_allowed() {
        parse_ok("RETURN 1;");
        assert!(parse("RETURN 1; RETURN 2").is_err());
    }
}
