use super::*;
use crate::{MAX_QUERY_ROWS, QuerySession, sql::tests::sqlite_client};

fn path(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn cells<'structure>(
    structure: &'structure TableStructure,
    title: &str,
) -> Vec<Vec<&'structure str>> {
    let section = structure
        .sections
        .iter()
        .find(|section| section.title == title)
        .unwrap();
    section
        .rows
        .as_ref()
        .unwrap()
        .iter()
        .map(|row| row.cells.iter().map(String::as_str).collect())
        .collect()
}

#[tokio::test]
async fn test_sqlite_structure() {
    let directory = tempfile::tempdir().unwrap();
    let client = sqlite_client(directory.path(), false).await.unwrap();
    let session = QuerySession::default();
    client
        .run(
            &session,
            "CREATE TABLE teams (id INTEGER PRIMARY KEY); \
             CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, \
               team INTEGER DEFAULT 1 REFERENCES teams ON DELETE CASCADE, \
               manager INTEGER REFERENCES people, \
               loud TEXT GENERATED ALWAYS AS (upper(name)) VIRTUAL, \
               CONSTRAINT named CHECK (length(name) > (0))); \
             CREATE INDEX people_lower ON people (lower(name), team) WHERE team > 1; \
             CREATE TRIGGER people_trigger AFTER INSERT ON people BEGIN SELECT 1; END;",
            MAX_QUERY_ROWS,
        )
        .await
        .unwrap();

    let structure = client.table_structure(&path(&["people"])).await.unwrap();
    assert_eq!(
        cells(&structure, "Columns")[..3],
        [
            vec!["id", "INTEGER", "yes", "", "yes", ""],
            vec!["name", "TEXT", "no", "", "", ""],
            vec!["team", "INTEGER", "yes", "1", "", ""],
        ]
    );
    assert_eq!(cells(&structure, "Columns")[4][5], "virtual");
    assert_eq!(
        cells(&structure, "Indexes"),
        [
            vec![
                "people_lower",
                "lower(name), team",
                "no",
                "btree",
                "team > 1"
            ],
            vec!["sqlite_autoindex_people_1", "name", "yes", "btree", ""],
        ]
    );
    let mut foreign_keys = cells(&structure, "Foreign Keys");
    foreign_keys.sort();
    assert_eq!(
        foreign_keys,
        [
            vec!["manager", "people(id)", "NO ACTION", "NO ACTION"],
            vec!["team", "teams(id)", "NO ACTION", "CASCADE"],
        ]
    );
    assert_eq!(
        cells(&structure, "Referenced By"),
        [vec!["people(manager)", "id", "NO ACTION", "NO ACTION"]]
    );
    assert_eq!(
        cells(&structure, "Constraints"),
        [
            vec!["sqlite_autoindex_people_1", "unique", "name"],
            vec!["named", "check", "CHECK (length(name) > (0))"],
        ]
    );
    let definition = structure.definition.as_ref().unwrap().as_ref().unwrap();
    assert!(definition.text.starts_with("CREATE TABLE people"));
    assert!(definition.text.contains("CREATE INDEX people_lower"));
    assert!(definition.text.contains("CREATE TRIGGER people_trigger"));

    let referenced = client.table_structure(&path(&["teams"])).await.unwrap();
    let section = &referenced.sections[3];
    assert_eq!(
        section.rows.as_ref().unwrap()[0].target,
        Some(path(&["people"]))
    );

    let missing = client.table_structure(&path(&["gone"])).await.unwrap();
    assert!(missing.sections[0].rows.is_err());
    assert_eq!(missing.sections[1].rows, Ok(Vec::new()));
    assert!(missing.definition.unwrap().is_err());
}

#[test]
fn test_catalog_statements_quote_names() {
    let table = path(&["app", r#"o'br"ien"#]);
    for statement in [
        columns_statement(SqlDialect::Postgres, &table).unwrap(),
        indexes_statement(SqlDialect::Postgres, &table, true).unwrap(),
        constraints_statement(SqlDialect::Postgres, &table).unwrap(),
    ]
    .into_iter()
    .chain(postgres_definition_statements(&table).unwrap())
    {
        assert!(
            statement.contains(r#"to_regclass('"app"."o''br""ien"')"#),
            "{statement}"
        );
    }
    for statement in [
        columns_statement(SqlDialect::MySql, &table).unwrap(),
        indexes_statement(SqlDialect::MySql, &table, true).unwrap(),
        constraints_statement(SqlDialect::MySql, &table).unwrap(),
    ] {
        assert!(statement.contains("TABLE_SCHEMA = 'app'"), "{statement}");
        assert!(statement.contains(r#"'o''br"ien'"#), "{statement}");
    }
    let unqualified = indexes_statement(SqlDialect::MySql, &path(&["users"]), false).unwrap();
    assert!(unqualified.contains("TABLE_SCHEMA = DATABASE()"));
    assert!(!unqualified.contains("EXPRESSION"));
}

#[test]
fn test_assembles_postgres_definition() {
    let row = |cells: &[&str]| {
        cells
            .iter()
            .map(|cell| Some(cell.to_string()))
            .collect::<Vec<_>>()
    };
    let definition = assemble_postgres_table(
        r#""public"."t""#,
        &vec![
            row(&["id", "bigint", "NOT NULL", "", "a", ""]),
            row(&["name", "text", "", "'x'::text", "", ""]),
            row(&["loud", "text", "", "upper(name)", "", "s"]),
        ],
        &vec![row(&["t_pkey", "PRIMARY KEY (id)"])],
        &vec![row(&["CREATE INDEX t_name ON public.t USING btree (name)"])],
    );
    assert_eq!(
        definition,
        "CREATE TABLE \"public\".\"t\" (\n    id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,\n    \
         name text DEFAULT 'x'::text,\n    loud text GENERATED ALWAYS AS (upper(name)) STORED,\n    \
         CONSTRAINT t_pkey PRIMARY KEY (id)\n);\n\nCREATE INDEX t_name ON public.t USING btree (name);"
    );
}
