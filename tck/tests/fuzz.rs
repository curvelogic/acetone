//! Fuzzing of the whole query path, on stable Rust: the TCK's queries, cut up at
//! their tokens and put together wrongly, are parsed, bound and run under tight
//! limits. Most of what comes out is close enough to a query to get past the
//! parser, which random text is not.
//!
//! A few hundred on each push; the weekly run makes many more
//! (`.github/workflows/weekly-tests.yml`). To run a query that failed, put it in
//! [`these_queries_are_handled`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

use acetone_cypher::bind::{BindMode, Catalogue, bind};
use acetone_cypher::exec::{
    ExecError, MemoryGraph, QueryLimits, QueryResult, SingleVersion, Value, execute_write,
    execute_write_with_limits,
};
use acetone_cypher::lex::{TokenKind, lex};
use acetone_cypher::parse;
use acetone_tck::scenario;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::{TestError, TestRunner};

/// As much as the main thread of a program has.
const STACK: usize = 8 << 20;

/// The limits hold a query to far less than this, in a debug build too.
const TOO_LONG: Duration = Duration::from_secs(20);

/// Values at the edges of what a value can be.
const VALUES: &[&str] = &[
    "null ",
    "0 ",
    "-1 ",
    "9223372036854775807 ",
    "(-9223372036854775808) ",
    "1e308 ",
    "(0.0/0.0) ",
    "'' ",
    "'\u{1F600}\u{0301}' ",
    "[] ",
    "[[1, null], 'a'] ",
    "{} ",
    "{a: null} ",
    "$p ",
];

const OPERATORS: &[&str] = &[
    "+ ",
    "- ",
    "* ",
    "/ ",
    "% ",
    "^ ",
    "= ",
    "<> ",
    "< ",
    ">= ",
    "AND ",
    "XOR ",
    "IN ",
    "STARTS WITH ",
];

const PUNCTUATION: &[&str] = &[
    "( ",
    ") ",
    "[ ",
    "] ",
    "* ",
    "- ",
    ".. ",
    "DISTINCT ",
    "AT 'main' ",
];

/// Clauses that an edit can put in.
const CLAUSES: &[&str] = &[
    "MATCH (n) ",
    "MATCH (big1), (big2), (big3), (big4) ",
    "OPTIONAL MATCH (n)-[many*0..]-(m) ",
    "WITH * ",
    "WITH collect(1) AS n ",
    "SET n = {} ",
    "DETACH DELETE n ",
    "MERGE (n)-[:R]-(m) ",
    "RETURN * ",
];

/// Clauses that make more rows, or longer lists, than the limits allow.
const COSTLY: &[&str] = &[
    "UNWIND range(1, 1999) AS x UNWIND range(1, 1999) AS y ",
    "UNWIND range(1, 1999) AS x WITH *, collect(range(1, 1999)) AS n ",
    "UNWIND range(0, 1000000000) AS z ",
];

/// The words a clause can start with.
const CLAUSE_WORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "WITH", "RETURN", "CREATE", "MERGE", "SET", "REMOVE", "DELETE",
    "DETACH", "CALL", "UNION",
];

/// A token, with the space after it.
#[derive(Debug, Clone)]
struct Token {
    text: String,
    class: Class,
}

/// Tokens of one class can mostly stand in for each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Literal,
    Other,
}

impl Token {
    fn starts_clause(&self) -> bool {
        let word = self.text.trim().to_uppercase();
        CLAUSE_WORDS.contains(&word.as_str())
    }
}

fn token(text: &str, class: Class) -> Token {
    Token {
        text: text.to_owned(),
        class,
    }
}

struct Seed {
    tokens: Vec<Token>,
    graph: MemoryGraph,
    parameters: BTreeMap<String, Value>,
}

/// The graph that a scenario's own queries build, as far as acetone runs them.
fn graph(setup: &[String]) -> MemoryGraph {
    let mut graph = MemoryGraph::new();
    for query in setup {
        let Ok(parsed) = parse(query) else { break };
        let Ok(bound) = bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient) else {
            break;
        };
        let version = SingleVersion::new(&graph);
        let Ok((_, changes)) = execute_write(&bound, &version, &BTreeMap::new()) else {
            break;
        };
        graph.apply(&changes);
    }
    graph
}

fn seeds() -> Vec<Seed> {
    let features = Path::new(env!("CARGO_MANIFEST_DIR")).join("features");
    let plans = scenario::load_all(&features).expect("the corpus");
    let seeds: Vec<Seed> = plans
        .into_iter()
        .filter_map(|plan| {
            let query = plan.query?;
            let lexed = lex(&query).ok()?;
            let starts: Vec<usize> = lexed.iter().map(|token| token.span.start).collect();
            let tokens: Vec<Token> = lexed
                .iter()
                .zip(starts.iter().skip(1))
                .filter(|(token, _)| !matches!(token.kind, TokenKind::Eof))
                .map(|(lexed, next)| {
                    let class = match lexed.kind {
                        TokenKind::Ident { .. } => Class::Word,
                        TokenKind::Integer(_) | TokenKind::Float(_) | TokenKind::Str(_) => {
                            Class::Literal
                        }
                        _ => Class::Other,
                    };
                    token(&query[lexed.span.start..*next], class)
                })
                .collect();
            (!tokens.is_empty()).then(|| Seed {
                tokens,
                graph: graph(&plan.setup_queries),
                parameters: plan.parameters,
            })
        })
        .collect();
    assert!(seeds.len() > 3_000, "only {} queries", seeds.len());
    seeds
}

/// One change to a list of tokens. The first three keep most of the syntax.
#[derive(Debug, Clone)]
enum Edit {
    /// Put a token of another query in the place of one of the same class.
    Substitute {
        at: Index,
        query: Index,
        from: Index,
    },
    /// Put a clause of another query before one of this one's, or in its place.
    Clause {
        at: Index,
        query: Index,
        from: Index,
        replace: bool,
    },
    /// Put one of [`CLAUSES`] before a clause: after the last, `RETURN`, none may follow.
    KnownClause {
        at: Index,
        clause: Index,
    },
    /// Put one of [`COSTLY`] first, for the rest of the query to run on.
    Costly {
        clause: Index,
    },
    Delete {
        at: Index,
        count: usize,
    },
    Repeat {
        at: Index,
        count: usize,
        times: usize,
    },
    Swap {
        one: Index,
        other: Index,
    },
    /// Put in some tokens of another query, in the place of as many.
    Splice {
        at: Index,
        query: Index,
        from: Index,
        count: usize,
        replace: bool,
    },
    /// Put one of [`VALUES`] in the place of a literal, or operate on that literal
    /// with it.
    Value {
        at: Index,
        value: Index,
        operator: Option<Index>,
    },
    Punctuation {
        at: Index,
        mark: Index,
        replace: bool,
    },
}

fn edit() -> impl Strategy<Value = Edit> {
    let index = any::<Index>;
    prop_oneof![
        6 => (index(), index(), index()).prop_map(|(at, query, from)| Edit::Substitute {
            at,
            query,
            from
        }),
        6 => (index(), index(), index(), any::<bool>()).prop_map(
            |(at, query, from, replace)| Edit::Clause { at, query, from, replace }
        ),
        4 => (index(), index()).prop_map(|(at, clause)| Edit::KnownClause { at, clause }),
        3 => index().prop_map(|clause| Edit::Costly { clause }),
        1 => (index(), 1..4usize).prop_map(|(at, count)| Edit::Delete { at, count }),
        1 => (index(), 1..12usize, 1..20usize).prop_map(|(at, count, times)| Edit::Repeat {
            at,
            count,
            times
        }),
        1 => (index(), index()).prop_map(|(one, other)| Edit::Swap { one, other }),
        1 => (index(), index(), index(), 1..12usize, any::<bool>()).prop_map(
            |(at, query, from, count, replace)| Edit::Splice {
                at,
                query,
                from,
                count,
                replace
            }
        ),
        4 => (index(), index(), proptest::option::of(index())).prop_map(
            |(at, value, operator)| Edit::Value { at, value, operator }
        ),
        1 => (index(), index(), any::<bool>()).prop_map(
            |(at, mark, replace)| Edit::Punctuation { at, mark, replace }
        ),
    ]
}

/// Where each clause starts, and the end.
fn clauses(tokens: &[Token]) -> Vec<usize> {
    let starts = (0..tokens.len()).filter(|&i| tokens[i].starts_clause());
    starts.chain([tokens.len()]).collect()
}

fn apply(seeds: &[Seed], tokens: &mut Vec<Token>, edit: &Edit) {
    if tokens.is_empty() {
        return;
    }
    let len = tokens.len();
    let end = |at: usize, count: usize, len: usize| (at + count).min(len);
    match edit {
        Edit::Substitute { at, query, from } => {
            let at = at.index(len);
            let source = &query.get(seeds).tokens;
            let alike: Vec<&Token> = (source.iter())
                .filter(|token| token.class == tokens[at].class && !token.starts_clause())
                .collect();
            if !alike.is_empty() && !tokens[at].starts_clause() {
                let mut new = (*from.get(&alike)).clone();
                new.text.push(' ');
                tokens[at] = new;
            }
        }
        Edit::Clause {
            at,
            query,
            from,
            replace,
        } => {
            let source = &query.get(seeds).tokens;
            let theirs = clauses(source);
            let ours = clauses(tokens);
            let from = from.index(theirs.len());
            let at = at.index(ours.len());
            let (Some(&start), Some(&stop)) = (theirs.get(from), theirs.get(from + 1)) else {
                return;
            };
            let to = if *replace { at + 1 } else { at };
            let to = ours[to.min(ours.len() - 1)];
            let mut piece = source[start..stop].to_vec();
            piece.push(token("\n", Class::Other));
            tokens.splice(ours[at]..to, piece);
        }
        Edit::KnownClause { at, clause } => {
            let ours = clauses(tokens);
            let at = ours[at.index((ours.len() - 1).max(1))];
            tokens.splice(at..at, [token(clause.get(CLAUSES), Class::Other)]);
        }
        Edit::Costly { clause } => {
            tokens.insert(0, token(clause.get(COSTLY), Class::Other));
        }
        Edit::Delete { at, count } => {
            let at = at.index(len);
            tokens.drain(at..end(at, *count, len));
        }
        Edit::Repeat { at, count, times } => {
            let at = at.index(len);
            let end = end(at, *count, len);
            let piece = vec![tokens[at..end].to_vec(); *times].concat();
            tokens.splice(end..end, piece);
        }
        Edit::Swap { one, other } => tokens.swap(one.index(len), other.index(len)),
        Edit::Splice {
            at,
            query,
            from,
            count,
            replace,
        } => {
            let source = &query.get(seeds).tokens;
            let from = from.index(source.len());
            let piece = source[from..end(from, *count, source.len())].to_vec();
            let at = at.index(len);
            let to = if *replace { end(at, *count, len) } else { at };
            tokens.splice(at..to, piece);
        }
        Edit::Value {
            at,
            value,
            operator,
        } => {
            let literals: Vec<usize> = (0..len)
                .filter(|&i| tokens[i].class == Class::Literal)
                .collect();
            if literals.is_empty() {
                return;
            }
            let literal = &mut tokens[*at.get(&literals)].text;
            let value = value.get(VALUES);
            *literal = match operator {
                Some(operator) => format!("{literal} {}{value}", operator.get(OPERATORS)),
                None => (*value).to_owned(),
            };
        }
        Edit::Punctuation { at, mark, replace } => {
            let at = at.index(len);
            let to = if *replace { at + 1 } else { at };
            tokens.splice(at..to, [token(mark.get(PUNCTUATION), Class::Other)]);
        }
    }
}

/// How far a query got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    Refused,
    Parsed,
    Bound,
    Ran,
    Limited,
}

fn limits() -> QueryLimits {
    QueryLimits::default()
        .with_max_work_units(20_000)
        .with_max_result_rows(500)
        .with_max_expansion_steps(5_000)
        .with_max_scanned_candidates(5_000)
        .with_max_collection_len(2_000)
        .with_max_memory_bytes(4 << 20)
}

/// Take `query` as far as it goes. A panic is for the caller to notice.
fn handle(
    query: &str,
    graph: &MemoryGraph,
    parameters: &BTreeMap<String, Value>,
) -> Result<Reached, String> {
    // An error points into the query, and can be shown.
    let within = |what: &str, start: usize, end: usize, shown: String| {
        if start <= end && end <= query.len() && !shown.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "a {what} error at {start}..{end} of {}",
                query.len()
            ))
        }
    };
    let parsed = match parse(query) {
        Ok(parsed) => parsed,
        Err(e) => {
            within("parse", e.span().start, e.span().end, e.render(query))?;
            return Ok(Reached::Refused);
        }
    };
    // Strict refuses nearly all of these, as nothing is declared.
    if let Err(e) = bind(query, &parsed, &Catalogue::empty(), BindMode::Strict) {
        within("strict bind", e.span().start, e.span().end, e.render(query))?;
    }
    let bound = match bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient) {
        Ok(bound) => bound,
        Err(e) => {
            within("bind", e.span().start, e.span().end, e.render(query))?;
            return Ok(Reached::Parsed);
        }
    };
    let run = || {
        let version = SingleVersion::new(graph);
        execute_write_with_limits(&bound, &version, parameters, &limits())
    };
    let (first, second) = (run(), run());
    // What is created gets an id that is never used again.
    let upper = query.to_uppercase();
    let creates = upper.contains("CREATE") || upper.contains("MERGE");
    let shown = |result: &Result<(QueryResult, _), ExecError>| match result {
        Ok((result, _)) if creates => result.rows.len().to_string(),
        Ok((result, _)) => format!("{result:?}"),
        Err(e) => format!("{e:?}"),
    };
    if shown(&first) != shown(&second) {
        return Err("two runs differ".to_owned());
    }
    match first {
        Ok((result, _)) if result.rows.len() > 500 => Err("more rows than allowed".to_owned()),
        Ok(_) => Ok(Reached::Ran),
        Err(e) => {
            within("run", e.span().start, e.span().end, e.render(query))?;
            match e {
                ExecError::ResourceExceeded { .. } => Ok(Reached::Limited),
                _ => Ok(Reached::Bound),
            }
        }
    }
}

fn on_a_program_s_stack(run: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
    if let Err(panic) = thread.expect("spawn").join() {
        std::panic::resume_unwind(panic);
    }
}

thread_local! {
    /// What the last panic said, while [`catch`] is looking for one.
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Make a panic an error that says where it was. Nothing is printed: making a
/// failure smaller can panic a thousand times.
fn catch<T>(run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let caught = PANIC.with_borrow_mut(|panic| {
                let looking = panic.is_some();
                if looking {
                    *panic = Some(info.to_string());
                }
                looking
            });
            if !caught {
                print(info);
            }
        }));
    });
    PANIC.set(Some(String::new()));
    let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let said = PANIC.take().unwrap_or_default();
    got.unwrap_or(Err(said))
}

/// Where the query being run is kept, for one that takes the whole process down.
fn last_query() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("fuzz-last-query.txt")
}

#[test]
fn queries_cut_up_and_put_together_are_handled() {
    on_a_program_s_stack(|| {
        let seeds = seeds();
        let mut config = acetone_testkit::cases(400);
        config.failure_persistence = None;
        let cases = config.cases;
        let reached = RefCell::new(BTreeMap::<Reached, u32>::new());
        let edits = (any::<Index>(), proptest::collection::vec(edit(), 0..4));
        let outcome = TestRunner::new(config).run(&edits, |(seed, edits)| {
            let seed = seed.get(&seeds);
            let mut tokens = seed.tokens.clone();
            for edit in &edits {
                apply(&seeds, &mut tokens, edit);
            }
            let query: String = tokens.iter().map(|token| token.text.as_str()).collect();
            std::fs::write(last_query(), &query).expect("write");
            let start = Instant::now();
            let got = catch(|| handle(&query, &seed.graph, &seed.parameters));
            let got = got.map_err(|e| TestCaseError::fail(format!("{e}: {query}")))?;
            prop_assert!(start.elapsed() < TOO_LONG, "too long: {query}");
            *reached.borrow_mut().entry(got).or_default() += 1;
            Ok(())
        });
        match outcome {
            Ok(()) => {}
            Err(TestError::Fail(why, _)) => panic!("{why}"),
            Err(e) => panic!("{e}"),
        }
        // Each stage has to see its share, or this tests only the parser. At 400
        // cases about 80 run and 15 meet a limit.
        let reached = reached.into_inner();
        println!("{reached:?}");
        for (stage, one_in) in [
            (Reached::Refused, 20),
            (Reached::Parsed, 20),
            (Reached::Ran, 20),
            (Reached::Limited, 200),
        ] {
            let count = reached.get(&stage).copied().unwrap_or(0);
            assert!(count * one_in >= cases, "too few {stage:?}: {reached:?}");
        }
    });
}

/// Queries that this test has found a fault with, and some it should reach.
#[test]
fn these_queries_are_handled() {
    on_a_program_s_stack(|| {
        for query in [
            "MATCH (n) RETURN n",
            "UNWIND range(0, 1000000000) AS x RETURN x",
            "RETURN 9223372036854775807 + 1",
        ] {
            let mut graph = MemoryGraph::new();
            graph.add_node(["A".to_owned()], BTreeMap::new());
            let got = handle(query, &graph, &BTreeMap::new());
            assert!(got.is_ok(), "{query}: {got:?}");
        }
    });
}
