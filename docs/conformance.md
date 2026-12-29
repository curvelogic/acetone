# openCypher conformance

acetone's query language is a subset of [openCypher][opencypher]. This page
says how large a subset, measured against the [openCypher TCK][tck] (Technology
Compatibility Kit), a corpus of executable scenarios. The tables are generated
from a run of the whole corpus, and CI fails when they are out of date.

## The figure

<!-- generated:figure -->

**2,223 of 3,897 scenarios pass (57.04%), 217 fail and 1,457 are unsupported.**

TCK commit `677cbafabb8c3c5eed458fd3b1ec0daec8d67d23`.

| Outcome | Scenarios | Share | Meaning |
|---|---|---|---|
| passed, by running the query | 1,916 | 49.17% | the rows, the side effects and any control query matched |
| passed, by refusing the query | 307 | 7.88% | the TCK demands a compile-time error, and acetone gave it |
| **failed**, accepted | 209 | 5.36% | the TCK demands a compile-time error, and acetone accepted the query |
| **failed**, refused | 7 | 0.18% | the query is valid, and acetone refused it |
| **failed**, wrong result | 1 | 0.03% | wrong rows, wrong side effects, or an error when run |
| unsupported, deferred syntax | 1,125 | 28.87% | acetone refused syntax or a function it does not claim to support |
| unsupported, different error | 65 | 1.67% | acetone refused the query, as the TCK demands, with a different error |
| unsupported, not run | 267 | 6.85% | the harness cannot run or check the scenario, or acetone declined it when run |

<!-- /generated:figure -->

By area of the corpus:

<!-- generated:areas -->

| Area | Scenarios | Passed | Failed | Unsupported | Pass rate |
|---|---|---|---|---|---|
| clauses | 1,251 | 966 | 48 | 237 | 77.22% |
| expressions | 2,616 | 1,246 | 169 | 1,201 | 47.63% |
| useCases | 30 | 11 | 0 | 19 | 36.67% |

<!-- /generated:areas -->

## What it runs against

Each scenario builds its graph in memory, with **no schema**, and runs its
query on that. It is not run against a repository. The same parser, binder and
executor serve both, but three things a repository adds are outside the figure:

- **The schema.** A repository that declares a schema refuses a label or
  relationship type it does not declare, and needs a key on every node it
  stores. The TCK's graphs have neither, so many of its queries need a
  declaration first when run through `acetone query`.
- **Storage and indexes.** Reading through an index, and saving a change to
  the store, are covered by acetone's own tests.
- **The extensions**: `AT <version>` and the `CALL acetone.*` procedures, which
  openCypher does not have.

## What counts as what

- A scenario **passes** when the rows, the side effects and any control query
  match what the TCK expects. Side effects are taken from the graph before and
  after, not from acetone's own counters. Where the TCK expects a compile-time
  error, the scenario passes when acetone gives it.
- A scenario **fails** when acetone and the TCK disagree. acetone accepted a
  query that the TCK refuses at compile time, refused a query that is valid, or
  gave a wrong result. A query that acetone accepts and that would then fail
  when run still counts as failed: whether the error comes depends on the data.
- A scenario is **unsupported** when acetone declines something it does not
  claim to support, when it rightly refuses a query but names a different
  error, or when the harness cannot run or check the scenario.

No scenario is treated by name: there is no list of expected failures. The
rules are in `tck/src/classify.rs`.

## Failures

Most failures are queries with a type error, which openCypher refuses before
running them. acetone has no type checker. It finds the error when it evaluates
the expression, so the same query gives an error on some graphs and an empty
result on others.

<!-- generated:failures -->

| Error the TCK demands, for a query acetone accepts | Scenarios |
|---|---|
| `SyntaxError: InvalidArgumentType` | 149 |
| `SyntaxError: VariableTypeConflict` | 17 |
| `TypeError: InvalidArgumentType` | 12 |
| `SyntaxError: UnexpectedSyntax` | 11 |
| `SyntaxError: InvalidParameterUse` | 4 |
| `SyntaxError: NegativeIntegerArgument` | 4 |
| `SyntaxError: NonConstantExpression` | 3 |
| `SyntaxError: InvalidDelete` | 2 |
| `SyntaxError: UndefinedVariable` | 2 |
| `SyntaxError: VariableAlreadyBound` | 2 |
| `SyntaxError: AmbiguousAggregationExpression` | 1 |
| `SyntaxError: FloatingPointOverflow` | 1 |
| `SyntaxError: RelationshipUniquenessViolation` | 1 |

| Other failure | Scenario |
|---|---|
| refused | `clauses/create/Create3` [2] WITH-CREATE |
| refused | `clauses/create/Create3` [3] MATCH-CREATE-WITH-CREATE |
| refused | `clauses/merge/Merge5` [11] Use outgoing direction when unspecified |
| refused | `clauses/merge/Merge5` [12] Match outgoing relationship when direction unspecified |
| refused | `clauses/merge/Merge5` [13] Match both incoming and outgoing relationships when direction unspecified |
| refused | `clauses/set/Set1` [3] Set a property by selecting the node using a simple expression |
| refused | `clauses/set/Set1` [4] Set a property by selecting the relationship using a simple expression |
| wrong result | `expressions/graph/Graph8` [8] Using `keys()` and `IN` to check property existence |

<!-- /generated:failures -->

## Unsupported features

- **Temporal types and functions** (`date`, `time`, `localtime`, `datetime`,
  `localdatetime`, `duration`) are about nine in ten of the deferred
  scenarios, and the largest gap in acetone's conformance.
- **Other functions**: `rand`, `percentileCont` and `percentileDisc`.
- **`UNION`**, and **`EXISTS`** as a function or a subquery.
- **Two forms refused when the query runs**, and so counted as "not run":
  a variable-length relationship in a pattern predicate, and an aggregate
  function outside `RETURN` and `WITH`.
- **`FOREACH`, `CALL {}` subqueries, shortest-path functions and map
  projections** are deferred by the specification too. The corpus has no
  scenarios for them, so they do not affect the figure.

Such a query is refused with an error. It is never run as something else.

## What the parser refuses

<!-- generated:parse-rejections -->

The parser accepts 3,846 of the 3,897 queries under test and refuses 51.

| Outcome | Feature | Count | Scenarios |
|---|---|---|---|
| passed | `clauses/call/Call5` | 1 | 7 |
| passed | `clauses/match/Match4` | 2 | 9, 10 |
| passed | `expressions/literals/Literals2` | 4 | 9, 10, 11, 12 |
| passed | `expressions/literals/Literals3` | 5 | 12, 13, 14, 16, 17 |
| passed | `expressions/literals/Literals4` | 2 | 9, 10 |
| passed | `expressions/literals/Literals6` | 1 | 13 |
| passed | `expressions/literals/Literals7` | 3 | 19, 20, 21 |
| passed | `expressions/literals/Literals8` | 8 | 19, 20, 21, 23, 24, 25, 26, 27 |
| passed | `expressions/mathematical/Mathematical3` | 1 | 1 |
| **failed** | `clauses/set/Set1` | 2 | 3, 4 |
| unsupported | `clauses/union/Union1` | 5 | 1, 2, 3, 4, 5 |
| unsupported | `clauses/union/Union2` | 5 | 1, 2, 3, 4, 5 |
| unsupported | `clauses/union/Union3` | 2 | 1, 2 |
| unsupported | `expressions/existentialSubqueries/ExistentialSubquery1` | 4 | 1, 2, 3, 4 |
| unsupported | `expressions/existentialSubqueries/ExistentialSubquery2` | 3 | 1, 2, 3 |
| unsupported | `expressions/existentialSubqueries/ExistentialSubquery3` | 3 | 1, 2, 3 |

<!-- /generated:parse-rejections -->

- **Passed**: the query is malformed, and the TCK demands a syntax error. These
  are bad numbers, unclosed brackets, bad map keys and escapes, bad
  variable-length bounds, an en dash for a minus, and `YIELD *` in the middle
  of a query.
- **Unsupported**: `UNION`, and existential subqueries (`EXISTS { … }`).
- **Failed**: valid queries that acetone's parser does not accept.

## What the figure does not verify

These can count a fault as a pass:

- **The reason for a parse error.** The parser does not say which of the TCK's
  errors it found, so any parse error passes a scenario that expects a syntax
  error. Errors after parsing are compared by name.
- **Which node or relationship came back.** Expected ones are compared by
  labels, type and properties. A wrong one that looks the same passes.

These can leave a fault uncounted, as unsupported:

- a scenario that expects an error when the query runs;
- a scenario that needs query parameters, a named graph or a stub procedure;
- a scenario whose expected lists may come in any order, or whose expected path
  has a relationship with no direction;
- a scenario whose own set-up queries acetone cannot run.

## Reading a change

More failures or fewer passes is a regression unless the change says why.
Passes that turn into unsupported scenarios are a regression too, even though
the failures stay the same.

To run the corpus and update the tables on this page:

```bash
cargo run --release -p acetone-tck --bin tck_runner -- --bless-page docs/conformance.md
```

CI also runs the corpus on every commit, in the job "openCypher TCK
conformance report", and publishes the full report, which names each failure.

[opencypher]: https://opencypher.org/
[tck]: https://github.com/opencypher/openCypher/tree/master/tck
