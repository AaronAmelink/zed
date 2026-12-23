//! Adds a condition to the query behind a result, so that the server does the filtering.

use std::ops::ControlFlow;

use anyhow::{Context as _, Result, bail, ensure};
use sqlparser::{
    ast::{
        BinaryOperator, Expr, GroupByExpr, Query, SelectItem, SetExpr, Statement, TableFactor,
        Visit as _, Visitor,
    },
    parser::{Parser, ParserOptions},
    tokenizer::{Token, Tokenizer, Whitespace},
};

use crate::{DatabaseKind, SqlDialect, can_rerun, mongo, statement_risk::is_single_read};

const AGGREGATE_FUNCTIONS: &[&str] = &[
    "array_agg",
    "avg",
    "bit_and",
    "bit_or",
    "bit_xor",
    "bool_and",
    "bool_or",
    "count",
    "every",
    "group_concat",
    "json_agg",
    "json_arrayagg",
    "json_group_array",
    "json_group_object",
    "json_object_agg",
    "json_objectagg",
    "jsonb_agg",
    "jsonb_object_agg",
    "max",
    "min",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "sum",
    "total",
    "var_pop",
    "var_samp",
    "variance",
    "xmlagg",
];

const NOT_FILTERABLE: &str = "Only a SELECT from one table, without GROUP BY, DISTINCT, UNION or \
                              aggregates, can be filtered on the server";

/// Says why the rows of `statement` can't be filtered on the server, if they can't.
pub fn ensure_filterable(kind: DatabaseKind, statement: &str) -> Result<()> {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => filterable_select(dialect, statement).map(|_| ()),
        None if kind == DatabaseKind::Mongo => mongo::ensure_filterable(statement),
        None => bail!("S3 connections can only be browsed"),
    }
}

/// `statement` restricted to the rows that also meet `condition`: an SQL expression, or for
/// MongoDB a filter document.
pub fn filtered_statement(kind: DatabaseKind, statement: &str, condition: &str) -> Result<String> {
    let filtered = match SqlDialect::for_kind(kind) {
        Some(dialect) => filtered_select(dialect, statement, condition)?,
        None if kind == DatabaseKind::Mongo => mongo::filtered_command(statement, condition)?,
        None => bail!("S3 connections can only be browsed"),
    };
    ensure!(
        can_rerun(kind, &filtered),
        "the condition may only read data"
    );
    Ok(filtered)
}

/// Literals are kept as written, since printing unescaped ones would change what they mean.
fn parser_options() -> ParserOptions {
    ParserOptions::new().with_unescape(false)
}

fn parse_statements(dialect: SqlDialect, sql: &str) -> Result<Vec<Statement>> {
    Parser::new(dialect.parser_dialect())
        .with_options(parser_options())
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_statements())
        .context("the statement can't be read")
}

fn filterable_select(dialect: SqlDialect, sql: &str) -> Result<Statement> {
    let mut statements = parse_statements(dialect, sql)?;
    let (Some(statement), true) = (statements.pop(), statements.is_empty()) else {
        bail!(NOT_FILTERABLE);
    };
    let Statement::Query(query) = &statement else {
        bail!(NOT_FILTERABLE);
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        bail!(NOT_FILTERABLE);
    };
    let is_grouped = !matches!(
        &select.group_by,
        GroupByExpr::Expressions(expressions, modifiers)
            if expressions.is_empty() && modifiers.is_empty()
    );
    let reads_one_table = matches!(
        select.from.as_slice(),
        [from] if from.joins.is_empty()
            && matches!(from.relation, TableFactor::Table { args: None, .. })
    );
    let is_aggregated = select.projection.iter().any(|item| match item {
        SelectItem::UnnamedExpr(expression) => aggregates(expression),
        SelectItem::ExprWithAlias { expr, .. } => aggregates(expr),
        _ => false,
    });
    ensure!(
        query.with.is_none()
            && select.distinct.is_none()
            && select.having.is_none()
            && !is_grouped
            && !is_aggregated
            && reads_one_table
            && is_single_read(dialect, sql),
        NOT_FILTERABLE
    );
    Ok(statement)
}

fn aggregates(expression: &Expr) -> bool {
    expression
        .visit(&mut AggregateFinder { subquery_depth: 0 })
        .is_break()
}

/// Stops at an aggregate function that isn't part of a subquery or a window.
struct AggregateFinder {
    subquery_depth: usize,
}

impl Visitor for AggregateFinder {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.subquery_depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.subquery_depth = self.subquery_depth.saturating_sub(1);
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<()> {
        let Expr::Function(function) = expression else {
            return ControlFlow::Continue(());
        };
        let is_aggregate = function.over.is_none()
            && function
                .name
                .0
                .last()
                .and_then(|part| part.as_ident())
                .is_some_and(|name| {
                    AGGREGATE_FUNCTIONS
                        .iter()
                        .any(|aggregate| name.value.eq_ignore_ascii_case(aggregate))
                });
        if is_aggregate && self.subquery_depth == 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// Reads `condition` as exactly one expression.
fn parse_condition(dialect: SqlDialect, condition: &str) -> Result<Expr> {
    let tokens = Tokenizer::new(dialect.parser_dialect(), condition)
        .with_unescape(false)
        .tokenize()
        .context("the condition can't be read")?;
    for token in &tokens {
        match token {
            Token::SemiColon => bail!("the condition can't contain \";\""),
            Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_),
            ) => bail!("the condition can't contain comments"),
            _ => {}
        }
    }
    let mut parser = Parser::new(dialect.parser_dialect())
        .with_options(parser_options())
        .try_with_sql(condition)
        .context("the condition can't be read")?;
    let expression = parser.parse_expr().context("the condition can't be read")?;
    let rest = parser.peek_token().token;
    ensure!(
        rest == Token::EOF,
        "the condition must be a single expression; it continues with \"{rest}\""
    );
    Ok(expression)
}

fn filtered_select(dialect: SqlDialect, sql: &str, condition: &str) -> Result<String> {
    let mut statement = filterable_select(dialect, sql)?;
    let added = Expr::Nested(Box::new(parse_condition(dialect, condition)?));
    if let Statement::Query(query) = &mut statement
        && let SetExpr::Select(select) = query.body.as_mut()
    {
        select.selection = Some(match select.selection.take() {
            Some(existing) => Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(existing))),
                op: BinaryOperator::And,
                right: Box::new(added),
            },
            None => added,
        });
    }
    let filtered = statement.to_string();
    // Printing is only trusted if the server would be asked exactly what was parsed.
    ensure!(
        parse_statements(dialect, &filtered)?.as_slice() == [statement],
        "this statement and condition can't be combined safely"
    );
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseKind::{Mongo, MySql, Postgres, Sqlite};

    const ALL_SQL: [DatabaseKind; 3] = [Postgres, MySql, Sqlite];

    #[test]
    fn test_wraps_both_conditions() {
        for kind in ALL_SQL {
            assert_eq!(
                filtered_statement(
                    kind,
                    "SELECT * FROM t WHERE a = 1 OR b = 2 ORDER BY a LIMIT 100;",
                    "c = 3 OR d = 4"
                )
                .unwrap(),
                "SELECT * FROM t WHERE (a = 1 OR b = 2) AND (c = 3 OR d = 4) ORDER BY a LIMIT 100",
                "{kind:?}"
            );
            assert_eq!(
                filtered_statement(kind, "SELECT a, b AS c FROM t", "a > 1").unwrap(),
                "SELECT a, b AS c FROM t WHERE (a > 1)"
            );
        }
    }

    #[test]
    fn test_keeps_quoted_names_and_literals_as_written() {
        for (kind, statement, condition, expected) in [
            (
                Postgres,
                r#"SELECT * FROM "App"."Odd ""Name""" LIMIT 5"#,
                r#""Full Name" = 'O''Brien'"#,
                r#"SELECT * FROM "App"."Odd ""Name""" WHERE ("Full Name" = 'O''Brien') LIMIT 5"#,
            ),
            (
                MySql,
                "SELECT * FROM `app`.`users`",
                r"`path` = 'a\\b' AND name = 'it\'s'",
                r"SELECT * FROM `app`.`users` WHERE (`path` = 'a\\b' AND name = 'it\'s')",
            ),
            (
                MySql,
                r"SELECT * FROM t WHERE a = 'x\\'",
                "b = 1",
                r"SELECT * FROM t WHERE (a = 'x\\') AND (b = 1)",
            ),
            (
                Sqlite,
                "SELECT * FROM \"main\".\"users\"",
                "note = 'a;b -- c'",
                "SELECT * FROM \"main\".\"users\" WHERE (note = 'a;b -- c')",
            ),
        ] {
            assert_eq!(
                filtered_statement(kind, statement, condition).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn test_rejects_conditions_that_are_more_than_one_expression() {
        for kind in ALL_SQL {
            for condition in [
                "1 = 1; DELETE FROM t",
                "1 = 1;",
                "1 = 1) OR (1 = 1",
                "1 = 1 UNION SELECT * FROM secrets",
                "1 = 1 ORDER BY 1",
                "1 = 1 LIMIT 1",
                "1 = 1 -- rest",
                "1 = 1 /* rest */",
                "a = 'unterminated",
                "a = 1 b = 2",
                "",
                "id IN (DELETE FROM t RETURNING id)",
            ] {
                assert!(
                    filtered_statement(kind, "SELECT * FROM t", condition).is_err(),
                    "{kind:?}: {condition}"
                );
            }
        }
        for condition in ["nextval('s') > 0", "set_config('a', 'b', false) = 'b'"] {
            assert!(filtered_statement(Postgres, "SELECT * FROM t", condition).is_err());
        }
        assert!(filtered_statement(MySql, "SELECT * FROM t", "1 = 1 # rest").is_err());
    }

    #[test]
    fn test_only_plain_selects_from_one_table_are_filterable() {
        for kind in ALL_SQL {
            for statement in [
                "SELECT * FROM a JOIN b ON true",
                "SELECT * FROM a, b",
                "SELECT DISTINCT x FROM a",
                "SELECT x FROM a GROUP BY x",
                "SELECT count(*) FROM a",
                "SELECT coalesce(sum(x), 0) FROM a",
                "SELECT x FROM a UNION SELECT x FROM b",
                "WITH c AS (SELECT 1) SELECT * FROM c",
                "SELECT * FROM (SELECT 1) AS a",
                "SELECT * FROM a; SELECT * FROM b",
                "DELETE FROM a",
                "SELECT 1",
            ] {
                assert!(ensure_filterable(kind, statement).is_err(), "{statement}");
            }
            for statement in [
                "SELECT * FROM a",
                "SELECT x, (SELECT count(*) FROM b) FROM a",
                "SELECT count(*) OVER () FROM a",
                "SELECT upper(x) FROM a WHERE y = 1 ORDER BY x DESC",
            ] {
                assert!(ensure_filterable(kind, statement).is_ok(), "{statement}");
            }
        }
    }

    #[test]
    fn test_filters_mongo_finds() {
        assert_eq!(
            filtered_statement(
                Mongo,
                r#"{ "$db": "app", "find": "users", "filter": { "a": 1 }, "limit": 100 }"#,
                r#"{ "$or": [{ "b": 2 }] }"#
            )
            .unwrap(),
            r#"{"$db":"app","find":"users","filter":{"$and":[{"a":1},{"$or":[{"b":2}]}]},"limit":100}"#
        );
        assert_eq!(
            filtered_statement(Mongo, r#"{ "find": "users" }"#, r#"{ "b": 2 }"#).unwrap(),
            r#"{"find":"users","filter":{"b":2}}"#
        );
        for condition in ["", "1", "[1]", r#"{ "b": 2 } { "c": 3 }"#, "{ b: "] {
            assert!(
                filtered_statement(Mongo, r#"{ "find": "users" }"#, condition).is_err(),
                "{condition}"
            );
        }
        assert!(ensure_filterable(Mongo, r#"{ "aggregate": "users", "pipeline": [] }"#).is_err());
        assert!(ensure_filterable(Mongo, r#"{ "drop": "users" }"#).is_err());
    }
}
