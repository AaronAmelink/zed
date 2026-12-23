//! Asks the server how it would run a statement, without running it.

use anyhow::{Result, bail, ensure};
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::{DatabaseKind, SqlDialect, statements};

/// Words that a statement to explain may start with. Anything else could be read as an option of
/// `EXPLAIN`, such as `ANALYZE`, which runs the statement.
const EXPLAINABLE: &[&str] = &[
    "DELETE", "INSERT", "MERGE", "REPLACE", "SELECT", "TABLE", "UPDATE", "VALUES", "WITH",
];

pub fn explain_statement(kind: DatabaseKind, text: &str) -> Result<String> {
    let Some(dialect) = SqlDialect::for_kind(kind) else {
        if kind == DatabaseKind::Mongo {
            bail!("MongoDB queries can't be explained here");
        }
        bail!("S3 connections can only be browsed");
    };
    let split = statements::sql_statements(text, dialect.parser_dialect());
    if let Some(error) = split.error {
        return Err(error.context("the statement can't be read"));
    }
    let [range] = split.ranges.as_slice() else {
        bail!("explain one statement at a time");
    };
    let Some(statement) = text.get(range.clone()) else {
        bail!("the statement can't be read");
    };
    let first_word = Tokenizer::new(dialect.parser_dialect(), statement)
        .tokenize()?
        .into_iter()
        .find(|token| !matches!(token, Token::Whitespace(_) | Token::LParen))
        .and_then(|token| match token {
            Token::Word(word) if word.quote_style.is_none() => {
                Some(word.value.to_ascii_uppercase())
            }
            _ => None,
        });
    ensure!(
        first_word.as_deref() != Some("EXPLAIN"),
        "the statement is already an EXPLAIN; run it as it is"
    );
    ensure!(
        first_word.is_some_and(|word| EXPLAINABLE.contains(&word.as_str())),
        "only queries and statements that change rows can be explained"
    );
    Ok(match dialect {
        SqlDialect::Sqlite => format!("EXPLAIN QUERY PLAN {statement}"),
        SqlDialect::Postgres | SqlDialect::MySql => format!("EXPLAIN {statement}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseKind::{Mongo, MySql, Postgres, Sqlite};

    #[test]
    fn test_prefixes_one_statement() {
        for (kind, statement, expected) in [
            (Postgres, "SELECT 1;", "EXPLAIN SELECT 1;"),
            (MySql, "  delete from a", "EXPLAIN delete from a"),
            (
                Sqlite,
                "-- why\nWITH b AS (SELECT 1) SELECT * FROM b",
                "EXPLAIN QUERY PLAN WITH b AS (SELECT 1) SELECT * FROM b",
            ),
        ] {
            assert_eq!(explain_statement(kind, statement).unwrap(), expected);
        }
    }

    #[test]
    fn test_never_explains_what_could_run() {
        for kind in [Postgres, MySql, Sqlite] {
            for statement in [
                "EXPLAIN SELECT 1",
                "explain analyze delete from a",
                "ANALYZE DELETE FROM a",
                "analyze verbose select 1",
                "(ANALYZE) DELETE FROM a",
                "(analyze true, verbose) delete from a",
                "VERBOSE DELETE FROM a",
                "SELECT 1; DELETE FROM a",
                "SELECT 'open",
                "",
                "DROP TABLE a",
            ] {
                assert!(explain_statement(kind, statement).is_err(), "{statement}");
            }
        }
        assert_eq!(
            explain_statement(Mongo, "{ \"find\": \"a\" }")
                .unwrap_err()
                .to_string(),
            "MongoDB queries can't be explained here"
        );
    }
}
