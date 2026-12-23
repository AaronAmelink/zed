//! The statements that were run on each connection, kept in the app's local database.
//!
//! Statements may hold sensitive values, so they are never logged.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use database_client::Parameter;
use db::{
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use gpui::App;

use crate::{connection_store::ConnectionId, error_message};

const MAX_STATEMENTS_PER_CONNECTION: i64 = 1_000;

pub struct QueryHistoryDb(ThreadSafeConnection);

impl Domain for QueryHistoryDb {
    const NAME: &str = stringify!(QueryHistoryDb);
    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE IF NOT EXISTS database_query_history(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project TEXT NOT NULL,
            connection TEXT NOT NULL,
            statement TEXT NOT NULL,
            executed_at INTEGER NOT NULL,
            duration_milliseconds INTEGER NOT NULL,
            outcome TEXT NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS database_query_history_connection
            ON database_query_history(project, connection, id);
    )];
}

db::static_connection!(QueryHistoryDb, []);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub statement: String,
    /// Seconds since the Unix epoch.
    pub executed_at: i64,
    pub duration_milliseconds: i64,
    pub outcome: String,
}

/// The empty project stands for connections that every project shows.
fn keys(connection: &ConnectionId) -> (String, String) {
    let project = connection
        .project
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    (project, connection.name.to_string())
}

impl QueryHistoryDb {
    /// Adds a statement, or updates the latest entry if it ran the same one.
    async fn add(&self, connection: &ConnectionId, entry: HistoryEntry) -> Result<()> {
        let (project, name) = keys(connection);
        self.write(move |database| {
            database.with_savepoint("add_query_history", || {
                let latest =
                    database.select_row_bound::<(String, String), (i64, String)>(sql!(
                        SELECT id, statement FROM database_query_history
                        WHERE project = ? AND connection = ?
                        ORDER BY id DESC LIMIT 1
                    ))?((project.clone(), name.clone()))?;
                match latest {
                    Some((id, statement)) if statement == entry.statement => {
                        database.exec_bound(sql!(
                            UPDATE database_query_history
                            SET executed_at = ?, duration_milliseconds = ?, outcome = ?
                            WHERE id = ?
                        ))?((
                            entry.executed_at,
                            entry.duration_milliseconds,
                            entry.outcome.clone(),
                            id,
                        ))?;
                    }
                    _ => {
                        database.exec_bound(sql!(
                            INSERT INTO database_query_history
                                (project, connection, statement, executed_at,
                                 duration_milliseconds, outcome)
                            VALUES (?, ?, ?, ?, ?, ?)
                        ))?((
                            project.clone(),
                            name.clone(),
                            entry.statement.clone(),
                            entry.executed_at,
                            entry.duration_milliseconds,
                            entry.outcome.clone(),
                        ))?;
                        database.exec_bound(sql!(
                            DELETE FROM database_query_history
                            WHERE project = ? AND connection = ? AND id <= (
                                SELECT id FROM database_query_history
                                WHERE project = ? AND connection = ?
                                ORDER BY id DESC LIMIT ?, 1
                            )
                        ))?((
                            project.clone(),
                            name.clone(),
                            project.clone(),
                            name.clone(),
                            MAX_STATEMENTS_PER_CONNECTION,
                        ))?;
                    }
                }
                Ok(())
            })
        })
        .await
    }

    /// The statements run on a connection, newest first.
    pub fn statements(&self, connection: &ConnectionId) -> Result<Vec<HistoryEntry>> {
        let rows = self.select_bound::<(String, String), (String, i64, i64, String)>(sql!(
            SELECT statement, executed_at, duration_milliseconds, outcome
            FROM database_query_history
            WHERE project = ? AND connection = ?
            ORDER BY id DESC
        ))?(keys(connection))?;
        Ok(rows
            .into_iter()
            .map(
                |(statement, executed_at, duration_milliseconds, outcome)| HistoryEntry {
                    statement,
                    executed_at,
                    duration_milliseconds,
                    outcome,
                },
            )
            .collect())
    }
}

/// Remembers that a statement ran, without waiting for it to be written.
pub fn record(
    connection: ConnectionId,
    statement: String,
    duration: Duration,
    outcome: String,
    cx: &App,
) {
    let history = QueryHistoryDb::global(cx);
    let entry = HistoryEntry {
        statement,
        executed_at: unix_seconds(),
        duration_milliseconds: i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        outcome,
    };
    db::write_and_log(
        cx,
        move || async move { history.add(&connection, entry).await },
    );
}

/// What to remember about a failed statement. A server's error may quote the values of
/// parameters, which are never written to disk.
pub fn failed_outcome(error: &anyhow::Error, parameters: &[Parameter]) -> String {
    if parameters.is_empty() {
        format!("failed: {}", error_message(error))
    } else {
        "failed".to_string()
    }
}

pub fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(statement: &str, outcome: &str) -> HistoryEntry {
        HistoryEntry {
            statement: statement.to_string(),
            executed_at: 0,
            duration_milliseconds: 1,
            outcome: outcome.to_string(),
        }
    }

    #[gpui::test]
    async fn test_merges_repeats_and_caps_each_connection() {
        let history = QueryHistoryDb::open_test_db("test_query_history_cap").await;
        let connection = |name: &'static str, project: Option<&str>| ConnectionId {
            project: project.map(std::path::PathBuf::from),
            name: name.into(),
        };
        let first = connection("first", None);
        let other = connection("first", Some("/code/shop"));
        history.add(&other, entry("kept", "1 row")).await.unwrap();
        for index in 0..MAX_STATEMENTS_PER_CONNECTION + 2 {
            history
                .add(&first, entry(&format!("SELECT {index}"), "1 row"))
                .await
                .unwrap();
        }
        history
            .add(&first, entry("SELECT 1001", "failed"))
            .await
            .unwrap();

        let statements = history.statements(&first).unwrap();
        assert_eq!(statements.len() as i64, MAX_STATEMENTS_PER_CONNECTION);
        assert_eq!(statements[0], entry("SELECT 1001", "failed"));
        assert_eq!(statements[1].statement, "SELECT 1000");
        assert_eq!(
            history.statements(&other).unwrap(),
            [entry("kept", "1 row")]
        );
    }
}
