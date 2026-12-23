use super::*;
use crate::{MAX_QUERY_ROWS, sql::tests::sqlite_client, statement_risk};
use DatabaseKind::{Mongo, MySql, Postgres, Sqlite};

const ALL_SQL: [DatabaseKind; 3] = [Postgres, MySql, Sqlite];

fn rewritten(kind: DatabaseKind, sql: &str) -> Option<(String, Vec<String>)> {
    parameterized_statement(kind, sql)
        .unwrap()
        .map(|parameterized| (parameterized.statement, parameterized.names))
}

fn expected(statement: &str, names: &[&str]) -> Option<(String, Vec<String>)> {
    Some((
        statement.to_string(),
        names.iter().map(|name| name.to_string()).collect(),
    ))
}

#[test]
fn test_rewrites_parameters_per_dialect() {
    let sql = "SELECT * FROM t WHERE a = :id AND b = :_b2 OR c = :id";
    assert_eq!(
        rewritten(Postgres, sql),
        expected(
            "SELECT * FROM t WHERE a = $1 AND b = $2 OR c = $1",
            &["id", "_b2"]
        )
    );
    for kind in [MySql, Sqlite] {
        let parameterized = parameterized_statement(kind, sql).unwrap().unwrap();
        assert_eq!(
            parameterized.statement,
            "SELECT * FROM t WHERE a = ? AND b = ? OR c = ?"
        );
        assert_eq!(parameterized.names, ["id", "_b2"]);
        assert_eq!(parameterized.occurrences, [0, 1, 0]);
    }
    assert_eq!(rewritten(Mongo, "{ \"find\": \":a\" }"), None);
    assert_eq!(
        rewritten(Postgres, "SELECT 'é', :a,\n  :b"),
        expected("SELECT 'é', $1,\n  $2", &["a", "b"])
    );
    assert_eq!(
        rewritten(Postgres, "SELECT 1 LIMIT:n"),
        expected("SELECT 1 LIMIT $1", &["n"])
    );
}

#[test]
fn test_ignores_colons_that_are_not_parameters() {
    for kind in ALL_SQL {
        for sql in [
            "SELECT ':a', 'it''s :b'",
            "SELECT \":a\" FROM t",
            "SELECT 1 -- :a",
            "SELECT 1 /* :a */",
            "SET @a := 1",
            "SELECT '12:30:00'",
            "SELECT 1 : 2",
            "SELECT : a",
            "SELECT :1",
            "SELECT ?",
            "SELECT 'unterminated :a",
        ] {
            assert_eq!(rewritten(kind, sql), None, "{kind:?}: {sql}");
        }
    }
    for sql in [
        "SELECT a::text, b::int4 FROM t",
        "SELECT a[1:n], a[:n], a[lo:], a[f(x):n] FROM t",
        "SELECT $$ :a $$, $tag$ :b $tag$",
        "SELECT E'\\' :a'",
        "SELECT /* /* :a */ :b */ 1",
        "DO $body$ BEGIN x := :a; END $body$",
    ] {
        assert_eq!(rewritten(Postgres, sql), None, "{sql}");
    }
    for sql in [r"SELECT 'a\' :a'", "SELECT `:a`", "SELECT 1 # :a"] {
        assert_eq!(rewritten(MySql, sql), None, "{sql}");
    }
    assert_eq!(rewritten(Sqlite, "SELECT [:a], `:b` FROM t"), None);
}

#[test]
fn test_finds_parameters_in_postgres_brackets() {
    assert_eq!(
        rewritten(Postgres, "SELECT ARRAY[:a, :b], ARRAY[[:c], [:d]]"),
        expected(
            "SELECT ARRAY[$1, $2], ARRAY[[$3], [$4]]",
            &["a", "b", "c", "d"]
        )
    );
    assert_eq!(
        rewritten(Postgres, "SELECT a[(:i)], a[1 : :n], :x::uuid"),
        expected("SELECT a[($1)], a[1 : $2], $3::uuid", &["i", "n", "x"])
    );
}

#[test]
fn test_refuses_statements_that_can_not_be_bound() {
    for (kind, sql) in [
        (Postgres, "SELECT $1, :a"),
        (MySql, "SELECT ?, :a"),
        (Sqlite, "SELECT @b, :a"),
        (Sqlite, "SELECT $b, :a"),
        (Sqlite, "SELECT ?1, :a"),
        (Postgres, "SELECT :a; DELETE FROM t"),
    ] {
        assert!(parameterized_statement(kind, sql).is_err(), "{sql}");
    }
    assert_eq!(
        rewritten(MySql, "SELECT @b, :a;"),
        expected("SELECT @b, ?;", &["a"])
    );
}

#[test]
fn test_values_are_read_by_type() {
    use ParameterType::{Boolean, Null, Number, Text};
    let parse = |parameter_type, text| ParameterValue::parse(parameter_type, text);
    assert_eq!(
        parse(Text, " a ").unwrap(),
        ParameterValue::Text(" a ".into())
    );
    assert_eq!(
        parse(Number, " 12345678901234567890.5 ").unwrap(),
        ParameterValue::Number("12345678901234567890.5".into())
    );
    assert_eq!(parse(Boolean, "T").unwrap(), ParameterValue::Boolean(true));
    assert_eq!(parse(Null, "ignored").unwrap(), ParameterValue::Null);
    for text in ["", "1 OR 1=1", "inf", "NaN", "0x10"] {
        assert!(parse(Number, text).is_err(), "{text}");
    }
    assert!(parse(Boolean, "maybe").is_err());
}

#[test]
fn test_mysql_values_keep_their_type() {
    let assignment = |number: &str| mysql_assignment(&ParameterValue::Number(number.into()));
    assert_eq!(assignment("-3").1, MySqlValue::Signed(-3));
    assert_eq!(
        assignment("18446744073709551615").1,
        MySqlValue::Unsigned(u64::MAX)
    );
    assert_eq!(assignment("1e3").1, MySqlValue::Float(1000.));
    assert_eq!(
        assignment("0.10"),
        (
            "CAST(? AS DECIMAL(65, 2))".to_string(),
            MySqlValue::Text(Some("0.10".into()))
        )
    );
    let text = r"a'\; DROP TABLE t; --";
    assert_eq!(
        mysql_assignment(&ParameterValue::Text(text.into())),
        ("?".to_string(), MySqlValue::Text(Some(text.into())))
    );
}

#[test]
fn test_postgres_types_are_asked_with_their_modifier_unset() {
    assert!(
        postgres_types_statement("zed_parameters_0")
            .contains("format_type(types.type_id::oid, -1)")
    );
}

#[test]
fn test_checks_see_the_rewritten_statement() {
    for kind in ALL_SQL {
        let delete = parameterized_statement(kind, "DELETE FROM t WHERE a = :a")
            .unwrap()
            .unwrap();
        assert!(statement_risk::is_write(kind, &delete.statement));
        assert_eq!(
            statement_risk::risky_operation(kind, &delete.statement),
            None
        );
        let update = parameterized_statement(kind, "UPDATE t SET a = :a")
            .unwrap()
            .unwrap();
        assert_eq!(
            statement_risk::risky_operation(kind, &update.statement).as_deref(),
            Some("UPDATE without WHERE on t")
        );
        // The statement as written must read back too, for loading more rows and filtering.
        let select = "SELECT * FROM t WHERE a = :a ORDER BY a LIMIT :n";
        assert!(statement_risk::can_rerun(kind, select), "{kind:?}");
        assert_eq!(
            crate::filtered_statement(kind, select, "b = 1").unwrap(),
            "SELECT * FROM t WHERE (a = :a) AND (b = 1) ORDER BY a LIMIT :n"
        );
    }
}

fn parameter(name: &str, value: ParameterValue) -> Parameter {
    Parameter {
        name: name.to_string(),
        value,
    }
}

#[tokio::test]
async fn test_sqlite_binds_values() {
    let directory = tempfile::tempdir().unwrap();
    let client = sqlite_client(directory.path(), false).await.unwrap();
    let session = QuerySession::default();
    client
        .run(
            &session,
            "CREATE TABLE t (id INTEGER, name TEXT)",
            MAX_QUERY_ROWS,
        )
        .await
        .unwrap();
    let run = async |sql: &str, parameters: &[Parameter]| {
        let parameterized = parameterized_statement(Sqlite, sql).unwrap().unwrap();
        client
            .run_parameterized(&session, &parameterized, parameters, MAX_QUERY_ROWS)
            .await
    };
    let injection = r#"'); DROP TABLE t; --\ " "#;
    for (id, name) in [
        ("1", ParameterValue::Text(injection.to_string())),
        ("2", ParameterValue::Null),
        ("3", ParameterValue::Text("NULL".to_string())),
    ] {
        let output = run(
            "INSERT INTO t VALUES (:id, :name)",
            &[
                parameter("id", ParameterValue::Number(id.to_string())),
                parameter("name", name),
            ],
        )
        .await
        .unwrap();
        assert_eq!(output.rows_affected, Some(1));
    }
    let output = run(
        "SELECT id, name, name IS NULL FROM t WHERE name = :name OR id = :id OR name = :name ORDER BY id",
        &[
            parameter("name", ParameterValue::Text(injection.to_string())),
            parameter("id", ParameterValue::Number("2".into())),
        ],
    )
    .await
    .unwrap();
    let text = |text: &str| Some(text.to_string());
    assert_eq!(
        output.rows,
        [
            vec![text("1"), text(injection), text("0")],
            vec![text("2"), None, text("1")],
        ]
    );

    let empty = run(
        "SELECT id FROM t WHERE name = :name",
        &[parameter(
            "name",
            ParameterValue::Text("x' OR '1'='1".into()),
        )],
    )
    .await
    .unwrap();
    assert_eq!(empty.columns, ["id"]);
    assert!(empty.rows.is_empty());

    let error = run("SELECT :missing", &[]).await.unwrap_err();
    assert!(error.to_string().contains(":missing"), "{error}");

    let read_only = sqlite_client(directory.path(), true).await.unwrap();
    let parameterized = parameterized_statement(Sqlite, "DELETE FROM t WHERE id = :id")
        .unwrap()
        .unwrap();
    let error = read_only
        .run_parameterized(
            &QuerySession::default(),
            &parameterized,
            &[parameter("id", ParameterValue::Number("1".into()))],
            MAX_QUERY_ROWS,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("readonly"), "{error}");
}
