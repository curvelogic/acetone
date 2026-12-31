//! The binder (spec §5.3): resolves a parsed query's names against the
//! schema catalogue, validates scoping and aggregation placement, and
//! lowers the AST to the bound IR the planner consumes.

pub mod binder;
pub mod bound;
pub mod catalogue;
pub mod error;
pub(crate) mod hints;

pub use binder::{BindMode, bind, bind_with};
pub use bound::{BoundClause, BoundExpr, BoundQuery, EntityKind, IndexHint, VarId};
pub use catalogue::Catalogue;
pub use error::BindError;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;
    use acetone_model::schema::{IndexDef, LabelDef, SchemaEntry};
    use std::collections::BTreeMap;

    fn bind_lenient(query: &str) -> Result<BoundQuery, BindError> {
        let parsed = parse(query).expect("query must parse");
        bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient)
    }

    fn host_catalogue() -> Catalogue {
        let mut types = BTreeMap::new();
        types.insert(
            "hostname".to_string(),
            acetone_model::schema::PropertyType::String,
        );
        types.insert(
            "os".to_string(),
            acetone_model::schema::PropertyType::String,
        );
        let label = LabelDef::new(vec!["hostname".to_string()], types, [], []).unwrap();
        Catalogue::from_entries([
            SchemaEntry::Label {
                name: "Host".into(),
                def: label,
            },
            SchemaEntry::Index {
                name: "host_os".into(),
                def: IndexDef::new("Host", vec!["os".into()]).unwrap(),
            },
        ])
    }

    fn bind_strict(query: &str) -> Result<BoundQuery, BindError> {
        let parsed = parse(query).expect("query must parse");
        bind(query, &parsed, &host_catalogue(), BindMode::Strict)
    }

    #[test]
    fn delete_refuses_what_is_never_an_entity() {
        for (target, detail) in [
            ("n:Person", "InvalidDelete"),
            ("(n:Person)", "InvalidDelete"),
            ("1", "InvalidArgumentType"),
            ("'n'", "InvalidArgumentType"),
            ("1 + 1", "InvalidArgumentType"),
            ("-n.x", "InvalidArgumentType"),
            ("n IS NULL", "InvalidArgumentType"),
            ("[n]", "InvalidArgumentType"),
            ("[n][0..1]", "InvalidArgumentType"),
            ("[x IN [n] | x]", "InvalidArgumentType"),
            ("[(n)-->(m) | m]", "InvalidArgumentType"),
            ("any(x IN [n] WHERE true)", "InvalidArgumentType"),
            ("{a: n}", "InvalidArgumentType"),
        ] {
            let query = format!("MATCH (n) DELETE n, {target}");
            let err = bind_lenient(&query).expect_err(&query);
            assert_eq!(err.tck_detail(), Some(detail), "{query}");
            assert!(err.span().start >= "MATCH (n) DELETE n, ".len(), "{query}");
        }
        for target in [
            "n",
            "null",
            "$n",
            "n.x",
            "[n][0]",
            "{a: n}.a",
            "head([n])",
            "coalesce(null, n)",
            "CASE WHEN true THEN n END",
            "reduce(a = null, x IN [n] | x)",
        ] {
            let query = format!("MATCH (n) DETACH DELETE {target}");
            bind_lenient(&query).expect(&query);
        }
    }

    #[test]
    fn resolves_variables_across_clauses() {
        let bound = bind_lenient("MATCH (n:Host) WHERE n.up RETURN n.hostname AS h").unwrap();
        assert_eq!(bound.variables[0].name, "n");
        assert_eq!(bound.variables[0].kind, EntityKind::Node);
    }

    #[test]
    fn undefined_variable_is_precise() {
        let err = bind_lenient("MATCH (n) RETURN m").unwrap_err();
        let BindError::UndefinedVariable { name, span } = &err else {
            panic!("wrong error: {err}");
        };
        assert_eq!(name, "m");
        assert_eq!(span.start, 17);
        assert_eq!(err.tck_detail(), Some("UndefinedVariable"));
    }

    #[test]
    fn with_rescopes_exactly_to_projected_names() {
        assert!(bind_lenient("MATCH (n), (m) WITH n RETURN n").is_ok());
        let err = bind_lenient("MATCH (n), (m) WITH n RETURN m").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }));
        // ...but WITH's own WHERE still sees the pre-projection scope
        // (TCK WithWhere7: "WHERE sees a variable bound before but not
        // after WITH").
        assert!(bind_lenient("MATCH (a) WITH a.x AS x WHERE a.y = 1 RETURN x").is_ok());
        // A plain-variable projection keeps its entity kind for
        // re-matching.
        assert!(bind_lenient("MATCH (n)-->(m) WITH n AS q MATCH (q)-->(z) RETURN z").is_ok());
    }

    #[test]
    fn with_requires_aliases_for_expressions() {
        assert!(bind_lenient("MATCH (n) WITH n.x AS x RETURN x").is_ok());
        let err = bind_lenient("MATCH (n) WITH n.x RETURN 1").unwrap_err();
        assert!(matches!(err, BindError::NoExpressionAlias { .. }));
    }

    #[test]
    fn return_derives_column_names_from_source() {
        let bound = bind_lenient("MATCH (n) RETURN n.hostname").unwrap();
        let BoundClause::Return(p) = &bound.clauses[1] else {
            panic!()
        };
        assert_eq!(p.items[0].name, "n.hostname");
    }

    #[test]
    fn duplicate_columns_are_rejected() {
        let err = bind_lenient("MATCH (n) RETURN n.x AS a, n.y AS a").unwrap_err();
        assert!(matches!(err, BindError::ColumnNameConflict { .. }));
    }

    #[test]
    fn variable_reuse_follows_opencypher() {
        // Bound relationship variables may reappear in later patterns as
        // equality constraints (TCK Match4/Match7); node reuse is a join.
        assert!(bind_lenient("MATCH (a)-[r]->(b) MATCH (c)-[r]->(d) RETURN r").is_ok());
        assert!(bind_lenient("MATCH (a)-->(b) MATCH (b)-->(c) RETURN a, c").is_ok());
        // Projected values may stand in node/relationship positions
        // (dynamic typing: UNWIND elements, coalesce results).
        assert!(bind_lenient("MATCH (a)-[r]->(b) WITH collect(b) AS bs UNWIND bs AS x                               MATCH (x)-->(y) RETURN y")
            .is_ok());
        // Paths rebind nowhere.
        let err = bind_lenient("MATCH p = (a)-->(b) MATCH p = (c)-->(d) RETURN p").unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
    }

    #[test]
    fn kind_conflicts_are_caught() {
        // Relationship variable in node position (TCK Match1 [9]).
        let err = bind_lenient("MATCH ()-[r]-(r) RETURN r").unwrap_err();
        assert!(matches!(err, BindError::VariableTypeConflict { .. }));
        let err = bind_lenient("MATCH (a)-[r]->(b) MATCH (r) RETURN r").unwrap_err();
        assert!(matches!(err, BindError::VariableTypeConflict { .. }));
        // Node variable in relationship position.
        let err = bind_lenient("MATCH (a)-->(b) MATCH ()-[a]->() RETURN a").unwrap_err();
        assert!(matches!(err, BindError::VariableTypeConflict { .. }));
        // Path variable reused anywhere is AlreadyBound (TCK Match6 [24]).
        let err = bind_lenient("MATCH p = (a)-->(b) MATCH ()-[p]->() RETURN p").unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
    }

    #[test]
    fn var_length_binds_a_relationship_list() {
        let bound = bind_lenient("MATCH (a)-[rs:R*1..3]->(b) RETURN rs").unwrap();
        let rs = bound.variables.iter().find(|v| v.name == "rs").unwrap();
        assert_eq!(rs.kind, EntityKind::RelationshipList);
    }

    #[test]
    fn aggregation_placement_is_validated() {
        assert!(bind_lenient("MATCH (n) RETURN count(n)").is_ok());
        assert!(bind_lenient("MATCH (n) RETURN count(*)").is_ok());
        let err = bind_lenient("MATCH (n) WHERE count(n) > 0 RETURN n").unwrap_err();
        assert!(matches!(err, BindError::InvalidAggregation { .. }));
        let err = bind_lenient("MATCH (n) RETURN sum(count(n))").unwrap_err();
        assert!(matches!(err, BindError::NestedAggregation { .. }));
        let err = bind_lenient("UNWIND count(x) AS y RETURN y").unwrap_err();
        assert!(matches!(err, BindError::InvalidAggregation { .. }));
    }

    #[test]
    fn grouping_key_validation_stays_linear_on_large_queries() {
        // Phase 10 security review MAJOR 2: the whole-match probe measured
        // quadratic in query size (32.8 s at 408 KB), outside the wall
        // clock. The digest index linearises it; this guards the bound
        // with a generous margin — the pre-fix cost at this size was
        // seconds, the post-fix cost milliseconds.
        let mut items = Vec::new();
        let mut orders = Vec::new();
        for i in 0..200 {
            items.push(format!("n.a{i} + n.b{i} + n.c{i} + n.d{i} AS k{i}"));
            orders.push(format!("n.a{i} + n.b{i} + n.c{i} + n.d{i}"));
        }
        let query = format!(
            "MATCH (n) RETURN DISTINCT {} ORDER BY {}",
            items.join(", "),
            orders.join(", ")
        );
        let started = std::time::Instant::now();
        bind_lenient(&query).expect("valid");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "bind took {:?} — the digest index must keep validation linear",
            started.elapsed()
        );
    }

    /// As above, for patterns that differ only in which variable they name
    /// twice, or in where a child stands after them. When these shared a
    /// digest, every sort key was compared with every projected one.
    #[test]
    fn grouping_key_validation_stays_linear_on_patterns() {
        let chain: String = (0..60).map(|i| format!("--(a{i})")).collect();
        let list = |tail: &str, alias: bool| {
            let items: Vec<String> = (0..600)
                .map(|i| {
                    let alias = if alias {
                        format!(" AS k{i}")
                    } else {
                        String::new()
                    };
                    format!("[(n){chain}{tail}]{alias}")
                })
                .collect();
            items.join(", ")
        };
        for (projected, repeated) in [
            ("--(a0) | 1", "--(a1) | 1"),
            (" | [1][0..]", " | [1][..0]"),
            (
                " | CASE 1 WHEN 2 THEN 3 END",
                " | CASE WHEN 1 THEN 2 ELSE 3 END",
            ),
        ] {
            let query = format!(
                "MATCH (n) RETURN DISTINCT n AS z, {} ORDER BY {}",
                list(projected, true),
                list(repeated, false)
            );
            let started = std::time::Instant::now();
            bind_lenient(&query).expect("valid");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{repeated}: bind took {:?}",
                started.elapsed()
            );
        }
    }

    /// Binding a pattern comprehension does not depend on how many names are
    /// in scope (acetone-yljb.13). Copying them all for each of these took
    /// tens of seconds in this build.
    #[test]
    fn pattern_comprehensions_do_not_copy_the_scope() {
        let names: Vec<String> = (0..16_000).map(|i| format!("{i} AS a{i}")).collect();
        let lists = vec!["[(n)-->() | 1]"; 16_000];
        let query = format!(
            "MATCH (n) WITH n, {} RETURN [{}] AS x",
            names.join(", "),
            lists.join(", ")
        );
        let started = std::time::Instant::now();
        bind_lenient(&query).expect("valid");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "bind took {:?}",
            started.elapsed()
        );
    }

    /// What a pattern comprehension introduces is gone after it, and what was
    /// in scope before it is there still, whatever hid it inside.
    #[test]
    fn a_pattern_comprehension_leaves_the_scope_as_it_was() {
        for (list, introduced) in [
            ("[p = (n)-[r]->(b) | b.x]", &["p", "r", "b"][..]),
            ("[(n)-[r]->(b) WHERE r.x > 1 | [b IN [1] | b]]", &["r", "b"]),
            ("[(n)-->(b) | [(b)-->(c) | c.x + m]]", &["b", "c"]),
            ("[(n)-->(b {x: [m IN [1] | m]}) | m]", &["b"]),
        ] {
            let query = |rest: &str| format!("MATCH (n) WITH n, 1 AS m RETURN {list} AS l, {rest}");
            // The same names again, and the outer ones.
            let bound = bind_lenient(&query(&format!("{list} AS l2, m AS o, n AS q")));
            bound.unwrap_or_else(|e| panic!("{list}: {e}"));
            for name in introduced {
                let err = bind_lenient(&query(name)).expect_err(name);
                assert!(
                    matches!(err, BindError::UndefinedVariable { .. }),
                    "{list}: {err}"
                );
            }
        }
    }

    #[test]
    fn order_by_and_aggregation_scoping_families() {
        // acetone-1qj: the four TCK-pinned compile-time error families.
        // (a) aggregate in ORDER BY after a non-aggregating projection.
        let err = bind_lenient("MATCH (n) RETURN n.x ORDER BY count(n)").unwrap_err();
        assert!(matches!(err, BindError::InvalidAggregation { .. }), "{err}");
        // (b) ORDER BY on a non-projected name after DISTINCT.
        let err = bind_lenient("MATCH (n) RETURN DISTINCT n.x AS x ORDER BY n.y").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }), "{err}");
        // (c) post-aggregation ORDER BY referencing a name that reduces to
        // no grouping key.
        let err =
            bind_lenient("MATCH (n) RETURN n.x AS x, count(n) AS c ORDER BY n.y").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }), "{err}");
        // (d) an item mixing an aggregate with an unprojected variable.
        let err = bind_lenient("MATCH (n)--(m) RETURN n.x + count(m)").unwrap_err();
        assert!(
            matches!(err, BindError::AmbiguousAggregation { .. }),
            "{err}"
        );
        // PR #254 re-review optional control: the reject direction for
        // free captures inside PATTERN bodies (the accept direction is
        // pinned by the four valid-shape controls above).
        let err = bind_lenient(
            "MATCH (n)-[:R]->(m) RETURN n.n AS z, \
             size([(n)-[:R]->(b) | m.n]) + count(*) AS c",
        )
        .unwrap_err();
        assert!(
            matches!(err, BindError::AmbiguousAggregation { .. }),
            "{err}"
        );
        // (d) piecewise reference to a COMPLEX projected expression is
        // still ambiguous (With6 [9]).
        let err = bind_lenient(
            "MATCH (n)--(m) WITH n.x + m.x AS grp, n.x + m.x + count(*) AS agg RETURN *",
        )
        .unwrap_err();
        assert!(
            matches!(err, BindError::AmbiguousAggregation { .. }),
            "{err}"
        );

        // The valid shapes stay valid: grouping-key references ([18][19],
        // WithOrderBy2 [22]), aliases, iteration locals over aggregates.
        for query in [
            "MATCH (n)--(m) RETURN n, n.x + count(m)",
            "MATCH (n)--(m) RETURN n.x, n.x + count(m)",
            "MATCH (a) WITH a.name AS name, count(*) AS cnt ORDER BY a.name RETURN name, cnt",
            "MATCH (n) RETURN n.x AS x, count(n) AS c ORDER BY x, c",
            "MATCH p = (n)-->() WITH [x IN collect(p) | x] AS ps, count(n) AS c RETURN ps, c",
            "MATCH (n) RETURN DISTINCT n.x AS x ORDER BY x",
            // PR #254 review blocker: free captures inside PATTERN bodies
            // must keep whole-matching their grouping keys — the digest
            // pass must cover pattern innards (both node kinds, both
            // error modes).
            "MATCH (n)-[:R]->(m) RETURN DISTINCT m.n AS z, \
             [(n)-[:R]->(b) WHERE b.n = m.n | 1] AS l \
             ORDER BY [(n)-[:R]->(b) WHERE b.n = m.n | 1]",
            "MATCH (n)-[:R]->(m) RETURN DISTINCT m.n AS z, \
             [(n)-[:R]->(b {n: m.n}) | 1] AS l \
             ORDER BY [(n)-[:R]->(b {n: m.n}) | 1]",
            "MATCH (n)-[:R]->(m) RETURN n, m.n AS z, \
             size([(n)-[:R]->(b) | m.n]) + count(*) AS c",
            "MATCH (n)-[:R]->(m) RETURN DISTINCT n, m.n AS z \
             ORDER BY CASE WHEN (n)-[:R]->({n: m.n}) THEN 1 ELSE 0 END",
            // PR #244 review major 1: bound-tree matching makes
            // parenthesisation, backticks, whitespace and formatting
            // transparent — the TCK corpus never varies these, so these
            // controls are the only guard for the class.
            "MATCH (n) RETURN n.x AS x, count(n) AS c ORDER BY (n.x)",
            "MATCH (n) RETURN (n.x) AS x, count(n) AS c ORDER BY n.x",
            "MATCH (n) RETURN n.`x` AS x, count(n) AS c ORDER BY n.x",
            "MATCH (n) RETURN n.x AS x, count(n) AS c ORDER BY n .x",
            "MATCH (n) RETURN DISTINCT n.x AS x ORDER BY (n.x)",
            "MATCH (n)\nRETURN n.x\n       + 0 AS v, count(n) AS c\nORDER BY n.x + 0",
            // PR #244 review major 2: star items are grouping keys.
            "MATCH (n) RETURN *, n.x + count(*)",
            "MATCH (n) WITH *, n.x + count(*) AS z RETURN z",
            "MATCH (n) RETURN *, count(*) ORDER BY n.x",
            // PR #244 re-review: iteration constructs whole-match via the
            // comparator's local-correspondence stack, so ORDER BY may
            // repeat a projected comprehension capturing a free outer
            // variable verbatim.
            "MATCH (n) RETURN DISTINCT [q IN [1,2] | q * n.x] AS l \
             ORDER BY [q IN [1,2] | q * n.x]",
            "MATCH (n) RETURN [q IN [1,2] | q * n.x] AS l, count(*) AS c \
             ORDER BY [q IN [1,2] | q * n.x]",
            "MATCH (n) RETURN DISTINCT reduce(a = 0, q IN [1,2] | a + n.x) AS r \
             ORDER BY reduce(a = 0, q IN [1,2] | a + n.x)",
            "MATCH (n) RETURN DISTINCT all(q IN [1,2] WHERE q > n.x) AS b \
             ORDER BY all(q IN [1,2] WHERE q > n.x)",
        ] {
            assert!(bind_lenient(query).is_ok(), "must stay valid: {query}");
        }
    }

    /// acetone-7qw.24: a WHERE after DISTINCT or an aggregation, like ORDER
    /// BY, reads only what the projection kept.
    #[test]
    fn where_after_grouping_reads_only_what_was_projected() {
        for (query, name) in [
            ("MATCH (n) WITH count(*) AS c WHERE n.id = 1 RETURN c", "n"),
            (
                "MATCH (n) WITH n.x AS x, count(n) AS c WHERE n.y > 0 RETURN x",
                "n",
            ),
            (
                "MATCH (n) WITH DISTINCT n.x AS x WHERE n.y > 0 RETURN x",
                "n",
            ),
            (
                "MATCH (n) WITH DISTINCT n.x AS x WHERE n.x > 0 AND n.y > 0 RETURN x",
                "n",
            ),
            // What a pattern names is read too, wherever it stands in it.
            ("MATCH (n) WITH count(*) AS c WHERE (n)-->() RETURN c", "n"),
            (
                "MATCH (n), (m) WITH n, count(*) AS c WHERE (n)-->(m) RETURN c",
                "m",
            ),
            (
                "MATCH (n)-[r]->() WITH n, count(*) AS c WHERE (n)-[r]->() RETURN c",
                "r",
            ),
            (
                "MATCH (n) WITH count(*) AS c WHERE size([(n)-->(b) | b]) > 0 RETURN c",
                "n",
            ),
            (
                "MATCH (n)-->(m) WITH DISTINCT m.x AS x WHERE size([(m)-->(b) | 1]) > 0 RETURN x",
                "m",
            ),
            (
                "MATCH (n)-->(m) RETURN DISTINCT m.x AS x \
                 ORDER BY CASE WHEN (n)-->({x: m.x}) THEN 1 ELSE 0 END",
                "n",
            ),
        ] {
            match bind_lenient(query).unwrap_err() {
                BindError::UndefinedVariable { name: found, .. } => {
                    assert_eq!(found, name, "{query}");
                }
                other => panic!("{query}: {other:?}"),
            }
        }
        let query = "MATCH (n)-->(m) RETURN m.x AS x, size([(n)-->(b) | 1]) + count(*) AS c";
        assert!(matches!(
            bind_lenient(query).unwrap_err(),
            BindError::AmbiguousAggregation { .. }
        ));
        for query in [
            "MATCH (n) WITH n.x AS x, count(*) AS c WHERE n.x > 0 AND c > 1 RETURN x",
            "MATCH (n) WITH DISTINCT n.x + 1 AS x WHERE n.x + 1 > 2 RETURN x",
            "MATCH (n) WITH n, count(*) AS c WHERE n.y > 0 AND (n)-->() RETURN c",
            "MATCH (n) WITH n AS m, count(*) AS c WHERE (n)-->() AND n.x = m.x RETURN c",
            "MATCH (n) WITH n, count(*) AS c WHERE size([(n)-->(b) WHERE b.x = c | b.x]) > 0 RETURN c",
            "MATCH (n) WITH collect(n) AS ns WHERE any(q IN ns WHERE (q)-->()) RETURN ns",
            "MATCH (n) WITH n, count(*) AS c WHERE size([p = (n)-->() | length(p)]) > 0 RETURN c",
            // Without grouping, WHERE may read what WITH drops.
            "MATCH (n) WITH n.x AS x WHERE n.y > 0 AND (n)-->() RETURN x",
        ] {
            assert!(bind_lenient(query).is_ok(), "must stay valid: {query}");
        }
    }

    /// Patterns match a projected key by shape, with the variables they
    /// introduce matched by position (acetone-7qw.24).
    #[test]
    fn a_projected_pattern_may_be_repeated() {
        let bind = |projected: &str, repeated: &str| {
            bind_lenient(&format!(
                "MATCH (n)-[r]->(m) RETURN DISTINCT {projected} AS v ORDER BY {repeated}"
            ))
        };
        let first = "[(n)-[e:A|B*1..2]->(b:L {x: m.x}) WHERE b.y = m.y | b.x + m.y]";
        for (projected, repeated) in [
            (first, first),
            // The names a comprehension introduces do not matter.
            (
                first,
                "[(n)-[f:A|B*1..2]->(c:L {x: m.x}) WHERE c.y = m.y | c.x + m.y]",
            ),
            ("[p = (n)-->() | length(p)]", "[q = (n)-->() | length(q)]"),
            ("[(a)-->(a) | a.x]", "[(b)-->(b) | b.x]"),
            ("(n)-->(m)", "(n)-->(m)"),
            (
                "[q IN [1, 2] | [(n)-->(b) WHERE b.x = q | b.x]]",
                "[s IN [1, 2] | [(n)-->(c) WHERE c.x = s | c.x]]",
            ),
            (
                "[q IN collect(n) | 1]",
                "size([q IN collect(n) | 1]) + count(*)",
            ),
        ] {
            assert!(
                bind(projected, repeated).is_ok(),
                "{projected} / {repeated}"
            );
        }
        for repeated in [
            "[(m)-[e:A|B*1..2]->(b:L {x: m.x}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)<-[e:A|B*1..2]-(b:L {x: m.x}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A*1..2]->(b:L {x: m.x}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A|B*1..3]->(b:L {x: m.x}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A|B*1..2]->(b:K {x: m.x}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A|B*1..2]->(b:L {x: m.y}) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A|B*1..2]->(b:L) WHERE b.y = m.y | b.x + m.y]",
            "[(n)-[e:A|B*1..2]->(b:L {x: m.x}) | b.x + m.y]",
            "[(n)-[e:A|B*1..2]->(b:L {x: m.x}) WHERE b.y = m.y | b.x]",
            "[(n)-[e:A|B*1..2]->(b:L {x: m.x})-->() WHERE b.y = m.y | b.x + m.y]",
        ] {
            assert!(bind(first, repeated).is_err(), "{repeated}");
        }
        for (projected, repeated) in [
            ("[(n)-->(b)-->(c) | b.x]", "[(n)-->(b)-->(c) | c.x]"),
            ("[(n)-->(a)-->(b) | a.x]", "[(n)-->(a)-->(a) | a.x]"),
            ("[(n)-->(a)-->(a) | a.x]", "[(n)-->(a)-->(b) | a.x]"),
            ("[(n)-->(a)-->(a) | 1]", "[(n)-->(a)-->(b) | 1]"),
            ("[(n)-->(a)-->(b) | 1]", "[(n)-->(a)-->(a) | 1]"),
            ("[(n)-->(b) | b.x]", "[(n)-->(m) | m.x]"),
            ("(n)-->(m)", "(m)-->(n)"),
        ] {
            assert!(
                bind(projected, repeated).is_err(),
                "{projected} / {repeated}"
            );
        }
    }

    /// TCK ReturnOrderBy6 [5] and WithOrderBy4 [20], and their neighbours.
    #[test]
    fn a_sort_key_that_aggregates_reads_only_simple_keys() {
        for query in [
            "MATCH (a)--(b) RETURN a.x + b.x, count(*) AS c ORDER BY a.x + b.x + count(*)",
            "MATCH (a)--(b) WITH a.x + b.x AS s, count(*) AS c ORDER BY a.x + b.x + count(*) RETURN s",
        ] {
            assert!(
                matches!(
                    bind_lenient(query).unwrap_err(),
                    BindError::AmbiguousAggregation { .. }
                ),
                "{query}"
            );
        }
        let err = bind_lenient("MATCH (a)--(b) RETURN count(b.x) AS c ORDER BY a.x + count(b.x)")
            .unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }), "{err}");
        for query in [
            "MATCH (a)--(b) RETURN a.x AS x, count(b.x) AS c ORDER BY x + count(b.x)",
            "MATCH (a)--(b) RETURN a.x AS x, count(b.x) AS c ORDER BY a.x + count(b.x)",
            "MATCH (a)--(b) RETURN 1 AS one, a.x + 1 AS y, a.x AS x, count(*) AS c \
             ORDER BY 1 + (a.x + 1) + count(*)",
        ] {
            assert!(bind_lenient(query).is_ok(), "must stay valid: {query}");
        }
    }

    #[test]
    fn aggregates_in_iteration_bodies_are_invalid() {
        // acetone-2ck.7 (TCK List12[7]): comprehension where/map,
        // quantifier predicates and reduce bodies run per element,
        // outside grouping — an aggregate there is InvalidAggregation.
        for query in [
            "MATCH (n) RETURN [x IN [1, 2] | count(x)]",
            "MATCH (n) RETURN [x IN [1, 2] WHERE x > count(n) | x]",
            "MATCH (n) RETURN all(x IN [1, 2] WHERE x >= min(n.num))",
            "MATCH (n) RETURN reduce(a = 0, x IN [1, 2] | a + max(n.num))",
        ] {
            let err = bind_lenient(query).unwrap_err();
            assert!(
                matches!(err, BindError::InvalidAggregation { .. }),
                "{query}: {err:?}"
            );
        }
        // The list operand and reduce's init stay in the surrounding
        // context: aggregating INTO them is legal.
        assert!(bind_lenient("MATCH (n) RETURN [x IN collect(n) | x]").is_ok());
        assert!(bind_lenient("MATCH (n) RETURN reduce(a = count(n), x IN [1] | a)").is_ok());
    }

    #[test]
    fn grouping_keys_are_recorded() {
        let bound = bind_lenient("MATCH (n) RETURN n.dept AS d, count(n) AS c").unwrap();
        let BoundClause::Return(p) = &bound.clauses[1] else {
            panic!()
        };
        assert!(p.aggregating);
        assert_eq!(p.grouping_items, vec![0]);
    }

    #[test]
    fn unknown_function_is_an_error_in_both_modes() {
        let err = bind_lenient("RETURN frobnicate(1)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("UnknownFunction"));
        let err = bind_strict("RETURN frobnicate(1)").unwrap_err();
        assert!(matches!(err, BindError::UnknownFunction { .. }));
    }

    #[test]
    fn function_arity_is_checked() {
        let err = bind_lenient("RETURN size()").unwrap_err();
        assert!(matches!(err, BindError::InvalidNumberOfArguments { .. }));
        let err = bind_lenient("RETURN substring('a', 1, 2, 3)").unwrap_err();
        assert!(matches!(err, BindError::InvalidNumberOfArguments { .. }));
        assert!(bind_lenient("RETURN coalesce(1, 2, 3, 4, 5)").is_ok());
    }

    #[test]
    fn distinct_and_star_are_aggregate_only() {
        let err = bind_lenient("RETURN size(DISTINCT [1])").unwrap_err();
        assert!(matches!(err, BindError::InvalidAggregation { .. }));
        let err = bind_lenient("RETURN sum(*)").unwrap_err();
        assert!(matches!(err, BindError::InvalidNumberOfArguments { .. }));
    }

    #[test]
    fn strict_mode_enforces_the_catalogue() {
        // Known label and property: fine.
        assert!(bind_strict("MATCH (h:Host {hostname: 'a'}) RETURN h").is_ok());
        // Unknown label.
        let err = bind_strict("MATCH (x:Rogue) RETURN x").unwrap_err();
        assert!(matches!(err, BindError::UnknownLabel { .. }));
        // Unknown relationship type.
        let err = bind_strict("MATCH (h:Host)-[:GLUES]->(x:Host) RETURN h").unwrap_err();
        assert!(matches!(err, BindError::UnknownRelType { .. }));
        // Undeclared property on a shaped label: accepted — open shape
        // (ADR-0070) — and collected for the typo advisory instead.
        let bound = bind_strict("MATCH (h:Host {shoe_size: 9}) RETURN h").unwrap();
        assert_eq!(
            bound.undeclared_shape_properties,
            vec![("Host".to_owned(), "shoe_size".to_owned(), None)]
        );
        // The same collection covers SET, closing the old asymmetry.
        let bound = bind_strict("MATCH (h:Host) SET h.shoe_size = 9").unwrap();
        assert_eq!(
            bound.undeclared_shape_properties,
            vec![("Host".to_owned(), "shoe_size".to_owned(), None)]
        );
        // Lenient mode accepts all of these.
        assert!(bind_lenient("MATCH (x:Rogue {shoe_size: 9})-[:GLUES]->(y) RETURN x").is_ok());
    }

    fn suggestion_of(err: &BindError) -> Option<String> {
        match err {
            BindError::UnknownLabel { suggestion, .. }
            | BindError::UnknownRelType { suggestion, .. }
            | BindError::UnknownFunction { suggestion, .. } => suggestion.0.clone(),
            other => panic!("not a suggestion-bearing error: {other}"),
        }
    }

    /// A catalogue with a label, a typed property and a relationship type, so
    /// every "unknown X" suggestion has a candidate to match against.
    fn suggestion_catalogue() -> Catalogue {
        let mut types = BTreeMap::new();
        types.insert(
            "hostname".to_string(),
            acetone_model::schema::PropertyType::String,
        );
        let label = LabelDef::new(vec!["hostname".to_string()], types, [], []).unwrap();
        Catalogue::from_entries([
            SchemaEntry::Label {
                name: "Host".into(),
                def: label,
            },
            SchemaEntry::RelType {
                name: "RUNS".into(),
                def: acetone_model::schema::RelTypeDef::new(None, BTreeMap::new(), []).unwrap(),
            },
        ])
    }

    fn bind_suggest(query: &str) -> BindError {
        let parsed = parse(query).expect("query must parse");
        bind(query, &parsed, &suggestion_catalogue(), BindMode::Strict).unwrap_err()
    }

    #[test]
    fn unknown_label_without_a_near_miss_carries_the_declare_hint() {
        // Parity with the write-time Invariant-#3 path (acetone-cbl.3): when
        // nothing in the schema is close, tell the user how to declare the
        // label instead of leaving a terse "unknown label".
        let err = bind_suggest("MATCH (x:Person) RETURN x");
        assert!(matches!(err, BindError::UnknownLabel { .. }));
        let msg = err.to_string();
        assert!(
            msg.contains(
                "declare it first, e.g. `acetone declare-label Person --key <property> \
                 --type <property>:<type>`, \
                 or with `--no-key`"
            ),
            "declare hint expected: {msg}"
        );
        // A near miss keeps the did-you-mean and gets no declare hint —
        // declaring a typo would be the wrong fix.
        let msg = bind_suggest("MATCH (x:Hst) RETURN x").to_string();
        assert!(msg.contains("did you mean \"Host\"?"), "{msg}");
        assert!(!msg.contains("declare-label"), "{msg}");
    }

    #[test]
    fn near_typos_get_a_did_you_mean_and_nonsense_does_not() {
        // Label: a one-edit typo suggests the declared label; nonsense does not.
        let err = bind_suggest("MATCH (x:Hst) RETURN x");
        assert!(matches!(err, BindError::UnknownLabel { .. }));
        assert_eq!(suggestion_of(&err), Some("Host".to_owned()));
        assert!(err.to_string().contains("did you mean \"Host\"?"));
        assert_eq!(
            suggestion_of(&bind_suggest("MATCH (x:Zzzzzz) RETURN x")),
            None
        );

        // Relationship type.
        let err = bind_suggest("MATCH (h:Host)-[:RUNZ]->(x) RETURN h");
        assert!(matches!(err, BindError::UnknownRelType { .. }));
        assert_eq!(suggestion_of(&err), Some("RUNS".to_owned()));
        assert_eq!(
            suggestion_of(&bind_suggest("MATCH (h:Host)-[:ZZZZZ]->(x) RETURN h")),
            None
        );

        // Property on a shaped label: advisory-side suggestion (ADR-0070 —
        // the miss binds fine; the did-you-mean travels with the advisory).
        let query = "MATCH (h:Host {hstname: 'a'}) RETURN h";
        let parsed = parse(query).expect("query must parse");
        let bound = bind(query, &parsed, &suggestion_catalogue(), BindMode::Strict).unwrap();
        assert_eq!(
            bound.undeclared_shape_properties,
            vec![(
                "Host".to_owned(),
                "hstname".to_owned(),
                Some("hostname".to_owned())
            )]
        );

        // Function (mode-independent).
        let err = bind_suggest("RETURN toUppr('a')");
        assert!(matches!(err, BindError::UnknownFunction { .. }));
        assert_eq!(suggestion_of(&err), Some("toUpper".to_owned()));
        assert_eq!(suggestion_of(&bind_suggest("RETURN frobnicate(1)")), None);
    }

    #[test]
    fn suggested_rel_type_command_escapes_the_typed_name() {
        // The relationship type is echoed into a copy-pasteable
        // `acetone declare-rel-type …` command; a backtick-quoted
        // control-character name must be escaped there so the suggested
        // command carries no raw control bytes.
        let err = bind_suggest("MATCH (h:Host)-[:`ev\u{1b}il`]->(x) RETURN h");
        let rendered = err.to_string();
        let command = &rendered[rendered.find("declare-rel-type").expect("command present")..];
        assert!(
            !command.contains('\u{1b}'),
            "escape leaked into suggested command: {command:?}"
        );
        assert!(
            command.starts_with(r"declare-rel-type $'ev\033il'`"),
            "{command}"
        );
    }

    /// The hints of the first node of the last MATCH, spelled out: `key`, the
    /// index name, or the bounds, then each pin's place and what it reads.
    fn hints(query: &str) -> Vec<String> {
        let bound = bind_strict(query).unwrap();
        let patterns = bound
            .clauses
            .iter()
            .rev()
            .find_map(|clause| match clause {
                BoundClause::Match { patterns, .. } => Some(patterns),
                _ => None,
            })
            .expect("a MATCH");
        let name = |id: &VarId| bound.variables[id.0 as usize].name.clone();
        let pin = |pin: &bound::Pin| {
            let place = match pin.place {
                bound::PinPlace::Inline(index) => format!("map{index}"),
                bound::PinPlace::Where { conjunct, on_left } => {
                    format!("where{conjunct}{}", if on_left { "l" } else { "r" })
                }
            };
            let reads: Vec<String> = pin.reads.iter().map(name).collect();
            let list = if pin.list { "*" } else { "" };
            format!("{place}{list}({})", reads.join(","))
        };
        let all = |pins: &[Vec<bound::Pin>]| -> String {
            pins.iter()
                .map(|pins| pins.iter().map(pin).collect::<Vec<_>>().join("|"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let ends = |bounds: &[(bound::Pin, bool)]| -> String {
            bounds
                .iter()
                .map(|(p, inclusive)| format!("{}{}", pin(p), if *inclusive { "=" } else { "" }))
                .collect::<Vec<_>>()
                .join("|")
        };
        patterns[0]
            .start
            .index_hints
            .iter()
            .map(|hint| match hint {
                IndexHint::KeySeek { pins, .. } => format!("key {}", all(pins)),
                IndexHint::IndexSeek { name, pins, .. } => format!("{name} {}", all(pins)),
                IndexHint::IndexRange {
                    name, lower, upper, ..
                } => format!("{name} [{} .. {}]", ends(lower), ends(upper)),
            })
            .collect()
    }

    #[test]
    fn hints_cover_keys_and_indexes_wherever_the_value_is_written() {
        for (query, expected) in [
            (
                "MATCH (h:Host {hostname: 'web-01'}) RETURN h",
                vec!["key map0()"],
            ),
            (
                "MATCH (h:Host {os: 'debian'}) RETURN h",
                vec!["host_os map0()"],
            ),
            (
                "MATCH (h:Host) WHERE $h = h.hostname RETURN h",
                vec!["key where0l()"],
            ),
            // The map keeps the last of two values for one property.
            (
                "MATCH (h:Host {os: 'a', os: 'b'}) RETURN h",
                vec!["host_os map1()"],
            ),
            // A value from an earlier row, in either place.
            (
                "MATCH (a:Host) MATCH (h:Host {os: a.os}) RETURN h",
                vec!["host_os map0(a)"],
            ),
            (
                "UNWIND $rows AS r MATCH (h:Host) WHERE h.hostname = r.h RETURN h",
                vec!["key where0r(r)"],
            ),
            // What holds for every row is tried before what reads one.
            (
                "MATCH (a:Host) MATCH (h:Host) WHERE h.os = a.os AND h.os = 'x' RETURN h",
                vec!["host_os where1r()|where0r(a)"],
            ),
            (
                "MATCH (h:Host) WHERE h.hostname IN ['a', 'b'] RETURN h",
                vec!["key where0r*()"],
            ),
            // The node's own properties cannot pin it, nor can a list it holds.
            ("MATCH (h:Host) WHERE h.os = h.hostname RETURN h", vec![]),
            ("MATCH (h:Host) WHERE 'x' IN h.os RETURN h", vec![]),
            (
                "MATCH (h:Host) WHERE h.os = 'a' OR h.os = 'b' RETURN h",
                vec![],
            ),
        ] {
            assert_eq!(hints(query), expected, "{query}");
        }
    }

    #[test]
    fn where_range_predicates_hint_an_index_range() {
        for (query, expected) in [
            (
                "MATCH (h:Host) WHERE h.os >= 'a' AND h.os < 'x' RETURN h",
                vec!["host_os [where0r()= .. where1r()]"],
            ),
            // The mirrored spelling bounds the other side.
            (
                "MATCH (h:Host) WHERE $min < h.os RETURN h",
                vec!["host_os [where0l() .. ]"],
            ),
            (
                "MATCH (a:Host) MATCH (h:Host) WHERE h.os <= a.os RETURN h",
                vec!["host_os [ .. where0r(a)=]"],
            ),
            // An equality on the same index is the better lookup.
            (
                "MATCH (h:Host {os: 'b'}) WHERE h.os > 'a' RETURN h",
                vec!["host_os map0()"],
            ),
            ("MATCH (h:Host) WHERE h.hostname > 'a' RETURN h", vec![]),
            (
                "MATCH (h:Host) WHERE h.os > 'a' OR h.os < 'x' RETURN h",
                vec![],
            ),
        ] {
            assert_eq!(hints(query), expected, "{query}");
        }
    }

    #[test]
    fn pattern_predicates_cannot_introduce_variables() {
        assert!(bind_lenient("MATCH (h) WHERE (h)--(x) RETURN h").is_err());
        assert!(bind_lenient("MATCH (h) WHERE (h)--() RETURN h").is_ok());
        let err = bind_lenient("MATCH (h) WHERE (h)--(x) RETURN h").unwrap_err();
        assert_eq!(err.tck_detail(), Some("UndefinedVariable"));
        // Already-bound variables are fine.
        assert!(bind_lenient("MATCH (h), (x) WHERE (h)--(x) RETURN h").is_ok());
    }

    #[test]
    fn procedures_bind_against_the_registry() {
        assert!(bind_lenient("CALL acetone.log('main')").is_ok());
        assert!(
            bind_lenient("CALL acetone.diff('a', 'b') YIELD kind, label RETURN kind, label")
                .is_ok()
        );
        let err = bind_lenient("CALL acetone.nope()").unwrap_err();
        assert_eq!(err.tck_detail(), Some("ProcedureNotFound"));
        let err = bind_lenient("CALL acetone.log('a', 'b')").unwrap_err();
        assert!(matches!(err, BindError::InvalidNumberOfArguments { .. }));
        let err = bind_lenient("CALL acetone.diff('a', 'b') YIELD sandwich RETURN 1").unwrap_err();
        assert!(matches!(err, BindError::UnknownYieldColumn { .. }));
        // Duplicate and shadowing YIELD columns are VariableAlreadyBound
        // (TCK Call5 [5][6], Call1 [15]).
        let err =
            bind_lenient("CALL acetone.diff('a', 'b') YIELD kind, kind RETURN 1").unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
        let err = bind_lenient("MATCH (kind) CALL acetone.diff('a', 'b') YIELD kind RETURN kind")
            .unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
    }

    #[test]
    fn unwind_alias_cannot_shadow() {
        let err = bind_lenient("MATCH (n) UNWIND [1] AS n RETURN n").unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
    }

    #[test]
    fn return_star_projects_scope_and_errors_when_empty() {
        let bound = bind_lenient("MATCH (b), (a) RETURN *").unwrap();
        let BoundClause::Return(p) = &bound.clauses[1] else {
            panic!()
        };
        let names: Vec<&str> = p.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        let err = bind_lenient("RETURN *").unwrap_err();
        assert!(matches!(err, BindError::NoVariablesInScope { .. }));
    }

    #[test]
    fn order_by_sees_both_scopes() {
        assert!(bind_lenient("MATCH (n) RETURN n.x AS y ORDER BY y").is_ok());
        assert!(bind_lenient("MATCH (n) RETURN n.x AS y ORDER BY n.z").is_ok());
    }

    #[test]
    fn comprehension_variable_shadows_and_restores() {
        assert!(bind_lenient("MATCH (x) RETURN [x IN [1, 2] | x * 2] AS l, x").is_ok());
        // The comprehension variable does not leak.
        let err = bind_lenient("RETURN [y IN [1, 2] | y] AS l, y").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }));
    }

    #[test]
    fn create_binds_and_introduces_variables() {
        let bound = bind_lenient("CREATE (a:N {v: 1})-[r:R]->(b:N) RETURN a, r, b").unwrap();
        let BoundClause::Create { patterns, .. } = &bound.clauses[0] else {
            panic!("expected CREATE clause");
        };
        assert_eq!(patterns[0].start.labels, vec!["N"]);
        // a is a node, r a relationship, b a node.
        let a = bound.variables.iter().find(|v| v.name == "a").unwrap();
        let r = bound.variables.iter().find(|v| v.name == "r").unwrap();
        assert_eq!(a.kind, EntityKind::Node);
        assert_eq!(r.kind, EntityKind::Relationship);
    }

    #[test]
    fn create_may_reference_a_bound_node() {
        // A bare reference to a bound node is fine...
        assert!(bind_lenient("MATCH (a:A) CREATE (a)-[:R]->(b:B) RETURN b").is_ok());
        // ...but attaching labels or properties to it is not (openCypher:
        // that is a SET, not a CREATE) — it must not silently vanish.
        let err = bind_lenient("MATCH (a:A) CREATE (a:Extra) RETURN a").unwrap_err();
        assert!(matches!(
            err,
            BindError::CreateBoundNodeWithProperties { .. }
        ));
        assert_eq!(err.tck_detail(), Some("VariableAlreadyBound"));
        let err = bind_lenient("MATCH (a:A) CREATE (a {x: 1}) RETURN a").unwrap_err();
        assert!(matches!(
            err,
            BindError::CreateBoundNodeWithProperties { .. }
        ));
    }

    #[test]
    fn create_relationship_rules_are_enforced() {
        // Undirected relationship in CREATE.
        let err = bind_lenient("CREATE (a)-[:R]-(b)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("RequiresDirectedRelationship"));
        // No / multiple types.
        let err = bind_lenient("CREATE (a)-[:R|S]->(b)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("NoSingleRelationshipType"));
        let err = bind_lenient("CREATE (a)-[]->(b)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("NoSingleRelationshipType"));
        // Variable-length in CREATE.
        let err = bind_lenient("CREATE (a)-[:R*2]->(b)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("CreatingVarLength"));
        // Reusing a bound relationship variable to create is an error.
        let err = bind_lenient("MATCH ()-[r]->() CREATE (a)-[r:R]->(b) RETURN a").unwrap_err();
        assert!(matches!(err, BindError::VariableAlreadyBound { .. }));
    }

    #[test]
    fn set_and_remove_bind() {
        assert!(bind_lenient("MATCH (n) SET n.x = 1 RETURN n").is_ok());
        assert!(bind_lenient("MATCH (n) SET n = {a: 1}, n += {b: 2} RETURN n").is_ok());
        assert!(bind_lenient("MATCH (n) SET n:Label RETURN n").is_ok());
        assert!(bind_lenient("MATCH (n) REMOVE n.x, n:Label RETURN n").is_ok());
        assert!(bind_lenient("MATCH ()-[r]->() SET r.w = 1 RETURN r").is_ok());
        // SET target must be in scope.
        let err = bind_lenient("SET x.p = 1").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }));
        // A relationship carries no labels.
        let err = bind_lenient("MATCH ()-[r]->() SET r:Label RETURN r").unwrap_err();
        assert!(matches!(err, BindError::VariableTypeConflict { .. }));
    }

    #[test]
    fn set_rejects_key_property_modification_in_strict_mode() {
        // Host's key is [hostname]; SET/REMOVE of it is rejected (Invariant #3).
        let err = bind_strict("MATCH (h:Host) SET h.hostname = 'x' RETURN h").unwrap_err();
        assert!(matches!(err, BindError::SetKeyProperty { .. }));
        let err = bind_strict("MATCH (h:Host) REMOVE h.hostname RETURN h").unwrap_err();
        assert!(matches!(err, BindError::SetKeyProperty { .. }));
        // A whole map is judged by its value, when the change is saved.
        assert!(bind_strict("MATCH (h:Host) SET h = {os: 'x'} RETURN h").is_ok());
        assert!(bind_strict("MATCH (h:Host) SET h += {hostname: 'x'} RETURN h").is_ok());
        assert!(bind_strict("MATCH (h:Host) SET h.os = 'debian' RETURN h").is_ok());
        assert!(bind_strict("MATCH (h:Host) SET h += {os: 'debian'} RETURN h").is_ok());
        // Lenient mode (schema-free) has no keys, so nothing is rejected.
        assert!(bind_lenient("MATCH (h:Host) SET h.hostname = 'x' RETURN h").is_ok());
    }

    #[test]
    fn merge_binds_pattern_and_on_actions() {
        assert!(
            bind_lenient("MERGE (a:N {k: 1}) ON CREATE SET a.x = 1 ON MATCH SET a.y = 2 RETURN a")
                .is_ok()
        );
        // The pattern obeys CREATE's relationship rules, but may leave the
        // direction out.
        assert!(bind_lenient("MERGE (a)-[:R]-(b)").is_ok());
        let err = bind_lenient("MERGE (a)-[:R|S]-(b)").unwrap_err();
        assert_eq!(err.tck_detail(), Some("NoSingleRelationshipType"));
        // ON CREATE SET of a key property is rejected in Strict mode.
        let err =
            bind_strict("MERGE (h:Host {hostname: 'x'}) ON MATCH SET h.hostname = 'y' RETURN h")
                .unwrap_err();
        assert!(matches!(err, BindError::SetKeyProperty { .. }));
    }

    #[test]
    fn a_pattern_cannot_read_what_it_has_not_created() {
        for (query, variable) in [
            ("CREATE (a:P {id: 73, name: a.name})", "a"),
            ("CREATE (a {x: size([(a)-->(b) | b])})", "a"),
            ("CREATE (a)-[r:R {x: size([()-[r]->(b) | b])}]->(c)", "r"),
            ("CREATE (a)-[:R]->(b {x: b.y})", "b"),
            ("CREATE (a)-[r:R {x: r.y}]->(b)", "r"),
            ("CREATE (a)-[r:R]->(b {x: r.y})", "r"),
            ("CREATE p = (a {x: length(p)})", "p"),
            ("CREATE p = (a)-[:R {x: length(p)}]->(b)", "p"),
            ("MERGE (a:P {id: a.x})", "a"),
            ("MERGE (a)-[r:R]->(b {x: r.y})", "r"),
        ] {
            let err = bind_lenient(query).unwrap_err();
            assert!(
                matches!(&err, BindError::VariableNotYetCreated { name, .. } if name == variable),
                "{query}: {err}"
            );
            assert_eq!(err.tck_detail(), Some("UndefinedVariable"));
        }
        for query in [
            // What is created by then can be read, in this pattern or a
            // later one.
            "CREATE (a {x: 1})-[r:R {x: a.x}]->(b {x: a.x})-[:R {x: r.x}]->(c {x: r.x})",
            "CREATE (a {x: 1}), (b {x: a.x})",
            "CREATE p = (a {x: 1}), (b {x: length(p)})",
            "MERGE (a {x: 1})-[:R]->(b {x: a.x})",
            "MERGE (a {x: 1}) ON CREATE SET a.y = a.x",
            // A name the map itself introduces is its own.
            "CREATE (a {x: [a IN [1, 2] | a + 1]})",
            "CREATE ({x: [y IN [1, 2] | y + 1]})",
            "MATCH (a) CREATE (a)-[:R]->(b {x: a.x})",
            "MATCH (a {x: a.y}) RETURN a",
        ] {
            if let Err(e) = bind_lenient(query) {
                panic!("should bind: {query}\n  error: {e}");
            }
        }
    }

    #[test]
    fn skip_and_limit_cannot_read_a_row() {
        for query in [
            "MATCH (n) RETURN n LIMIT n.id",
            "MATCH (n) RETURN n SKIP n.id",
            "MATCH (n) WITH n LIMIT n.id RETURN n",
            "MATCH (n) RETURN n SKIP 1 LIMIT n.id",
            "MATCH (n) RETURN n LIMIT size([x IN [1] | n.id])",
            "MATCH (n) RETURN n LIMIT size([(n)-->(b) | b])",
            "MATCH ()-[n]->() RETURN n LIMIT size([()-[n]->(b) | b])",
        ] {
            let err = bind_lenient(query).unwrap_err();
            assert!(
                matches!(&err, BindError::RowVariableInSkipOrLimit { name, .. } if name == "n"),
                "{query}: {err}"
            );
            assert_eq!(err.tck_detail(), Some("NonConstantExpression"));
        }
        let err = bind_lenient("MATCH (n) RETURN n.id AS k LIMIT k").unwrap_err();
        assert!(matches!(err, BindError::UndefinedVariable { .. }), "{err}");
        for query in [
            "MATCH (n) RETURN n SKIP $s LIMIT 1 + $l",
            "MATCH (n) RETURN n LIMIT size([n IN [1, 2] WHERE n > 1])",
            "MATCH (n) RETURN n LIMIT reduce(n = 0, x IN [1, 2] | n + x)",
            // The rows stay readable everywhere else.
            "MATCH (n) RETURN n.id AS i ORDER BY n.x LIMIT 2",
            "MATCH (n) WITH n.id AS i SKIP 1 WHERE n.x = 1 RETURN i",
        ] {
            if let Err(e) = bind_lenient(query) {
                panic!("should bind: {query}\n  error: {e}");
            }
        }
    }

    #[test]
    fn gate_b_corpus_binds_lenient() {
        // Every read query from the Gate B representative set must bind
        // under a lenient empty catalogue.
        for query in [
            "MATCH (n:Host) RETURN n",
            "MATCH (h:Host {hostname: 'web-01'}) RETURN h.hostname, h.os AS os",
            "MATCH (v:Supplier)<-[:SUPPLIED_BY]-(s:Software) WITH v, count(s) AS n \
             WHERE n > 3 RETURN v.name, n ORDER BY n DESC",
            "UNWIND $hostnames AS name MATCH (h:Host {hostname: name}) RETURN h",
            "RETURN size([1, 2, 3]) AS n, toUpper('abc') AS u, substring('hello', 1, 3) AS s, \
             split('a,b,c', ',') AS parts",
            "MATCH (h:Host) WHERE NOT h.decommissioned AND \
             (h.os IN ['debian', 'ubuntu'] OR h.criticality >= 3) RETURN h",
            "RETURN [x IN range(1, 10) WHERE x % 2 = 0 | x * x] AS evens, \
             {name: 'web-01', tags: ['prod', 'dmz']} AS m",
            "MATCH p = (a:Software)-[:DEPENDS_ON*]->(b:Software {name: 'zlib'}) \
             RETURN length(p) AS hops",
            "MATCH (n:Host) AT 'main~5' RETURN n",
            "CALL acetone.diff('main~1', 'main') YIELD kind, label, key \
             WHERE kind = 'node_modified' RETURN label, key",
        ] {
            let parsed = parse(query).expect(query);
            if let Err(e) = bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient) {
                panic!("should bind: {query}\n  error: {e}");
            }
        }
    }
}
