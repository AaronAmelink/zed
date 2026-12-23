use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::TryStreamExt as _;
use mongodb::{
    Client, ClientSession, Collection, IndexModel,
    bson::{Bson, Document, doc},
    error::ErrorKind,
    options::ClientOptions,
};

use crate::{
    ConnectError, ConnectionConfig, ExplorerNode, MAX_RESULT_BYTES, NodeKind, QueryOutput,
    TableSchema,
    cell_edit::{CellEdit, DocumentId},
    row_changes::{AppliedCell, AppliedRow, RowChange, execution_order, updated_cell},
    statements,
    table_structure::{INDEX_HEADERS, StructureRow, StructureSection, TableStructure},
};

const SERVER_SELECTION_TIMEOUT: Duration = Duration::from_secs(10);
const DATABASE_FIELD: &str = "$db";
const CURSOR_COMMANDS: &[&str] = &["aggregate", "find", "listCollections", "listIndexes"];
const READ_ONLY_COMMANDS: &[&str] = &[
    "aggregate",
    "buildInfo",
    "collStats",
    "count",
    "dbStats",
    "distinct",
    "explain",
    "find",
    "hello",
    "listCollections",
    "listDatabases",
    "listIndexes",
    "ping",
    "serverStatus",
];

#[derive(Clone)]
pub struct MongoClient {
    client: Client,
    default_database: Option<String>,
    read_only: bool,
}

impl MongoClient {
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<String>,
    ) -> Result<Self, ConnectError> {
        if password.is_none() && config.accepts_password() && !config.url.contains("authMechanism=")
        {
            return Err(ConnectError::Authentication(anyhow!(
                "a password is required"
            )));
        }
        let mut options = ClientOptions::parse(&config.url)
            .await
            .context("invalid MongoDB url")?;
        options
            .server_selection_timeout
            .get_or_insert(SERVER_SELECTION_TIMEOUT);
        if let Some(password) = password
            && let Some(credential) = &mut options.credential
        {
            credential.password = Some(password);
        }
        let default_database = options.default_database.clone();
        let client = Client::with_options(options).context("invalid MongoDB options")?;
        client
            .database(default_database.as_deref().unwrap_or("admin"))
            .run_command(doc! { "ping": 1 })
            .await
            .map_err(|error| {
                if matches!(*error.kind, ErrorKind::Authentication { .. }) {
                    ConnectError::Authentication(error.into())
                } else {
                    ConnectError::Other(error.into())
                }
            })?;
        Ok(Self {
            client,
            default_database,
            read_only: config.read_only,
        })
    }

    pub async fn children(&self, path: &[String]) -> Result<Vec<ExplorerNode>> {
        let (mut names, kind) = match path {
            [] => (self.client.list_database_names().await?, NodeKind::Schema),
            [database] => (
                self.client
                    .database(database)
                    .list_collection_names()
                    .await?,
                NodeKind::Collection,
            ),
            _ => bail!("{} has no children", path.join("/")),
        };
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| ExplorerNode::new(name, kind))
            .collect())
    }

    /// A collection has indexes, but declares no fields.
    pub async fn table_structure(&self, path: &[String]) -> Result<TableStructure> {
        let (database, collection) = match path {
            [database, collection] => (database.as_str(), collection),
            [collection] => (
                self.default_database
                    .as_deref()
                    .context("the connection names no database")?,
                collection,
            ),
            _ => bail!("{} is not a collection", path.join("/")),
        };
        let indexes = async {
            let cursor = self
                .client
                .database(database)
                .collection::<Document>(collection)
                .list_indexes()
                .await?;
            let indexes = cursor.try_collect::<Vec<_>>().await?;
            Ok(indexes.into_iter().map(index_row).collect())
        }
        .await;
        Ok(TableStructure {
            sections: vec![StructureSection::new("Indexes", INDEX_HEADERS, indexes)],
            definition: None,
            note: Some("Fields aren't declared in MongoDB"),
        })
    }

    pub async fn table_schemas(&self) -> Result<Vec<TableSchema>> {
        let Some(database) = &self.default_database else {
            return Ok(Vec::new());
        };
        let names = self
            .client
            .database(database)
            .list_collection_names()
            .await?;
        Ok(names
            .into_iter()
            .map(|name| TableSchema {
                schema: None,
                name,
                columns: Vec::new(),
            })
            .collect())
    }

    pub async fn run(&self, text: &str, max_rows: usize) -> Result<QueryOutput> {
        let MongoCommand {
            name,
            database,
            document,
        } = MongoCommand::parse(text)?;
        if self.read_only {
            ensure_read_only(&name, &document)?;
        }
        let database = database.or_else(|| self.default_database.clone()).context(
            "no database selected; add one to the connection url or set \"$db\" in the command",
        )?;
        let database = self.client.database(&database);

        let mut documents = Vec::new();
        let mut document_ids = Vec::new();
        let mut truncated = false;
        if CURSOR_COMMANDS.contains(&name.as_str()) {
            let mut cursor = database.run_cursor_command(document).await?;
            let mut result_bytes = 0;
            while let Some(document) = cursor.try_next().await? {
                if documents.len() >= max_rows || result_bytes >= MAX_RESULT_BYTES {
                    truncated = true;
                    break;
                }
                document_ids.push(document.get("_id").cloned().map(DocumentId));
                let cells = document
                    .into_iter()
                    .map(|(field, value)| (field, cell_text(value)))
                    .collect::<Vec<_>>();
                result_bytes += cells
                    .iter()
                    .filter_map(|(_, text)| text.as_ref().map(String::len))
                    .sum::<usize>();
                documents.push(cells);
            }
        } else {
            let document = database.run_command(document).await?;
            documents.push(
                document
                    .into_iter()
                    .map(|(field, value)| (field, cell_text(value)))
                    .collect(),
            );
        }
        Ok(QueryOutput {
            truncated,
            document_ids,
            ..tabulate(documents)
        })
    }

    pub async fn update_cell(&self, edit: &CellEdit) -> Result<Option<String>> {
        let change = RowChange::Update {
            row: edit.row.clone(),
            document_id: edit.document_id.clone(),
            values: vec![(edit.column, edit.value.clone())],
        };
        let applied = self
            .apply_changes(&edit.statement, &edit.columns, &[change])
            .await?;
        Ok(updated_cell(applied, edit))
    }

    pub async fn change_statements(
        &self,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<String>> {
        let plan = self.plan_changes(statement, columns, changes).await?;
        Ok(plan
            .writes
            .into_iter()
            .map(|(_, write)| {
                let command = write.command(&plan.database, &plan.collection);
                Bson::Document(command).into_relaxed_extjson().to_string()
            })
            .collect())
    }

    /// Without a replica set there are no transactions, and a failure leaves the changes before
    /// it applied.
    pub async fn apply_changes(
        &self,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<AppliedRow>> {
        ensure!(!self.read_only, "this connection is read-only");
        let plan = self.plan_changes(statement, columns, changes).await?;
        let collection = self
            .client
            .database(&plan.database)
            .collection::<Document>(&plan.collection);
        let total = plan.writes.len();
        let mut session = if total > 1 && self.supports_transactions().await? {
            let mut session = self.client.start_session().await?;
            session.start_transaction().await?;
            Some(session)
        } else {
            None
        };

        let mut written_ids = Vec::with_capacity(total);
        for (applied_count, (change_index, write)) in plan.writes.into_iter().enumerate() {
            match write.execute(&collection, session.as_mut()).await {
                Ok(id) => written_ids.push((change_index, id)),
                Err(error) => {
                    if let Some(mut session) = session {
                        session
                            .abort_transaction()
                            .await
                            .with_context(|| format!("aborting after: {error:#}"))?;
                        return Err(error);
                    }
                    if total > 1 {
                        bail!(
                            "{error:#}; {applied_count} of {total} changes had already been applied"
                        );
                    }
                    return Err(error);
                }
            }
        }
        if let Some(mut session) = session {
            session
                .commit_transaction()
                .await
                .context("committing the changes failed")?;
        }

        written_ids.sort_by_key(|(change_index, _)| *change_index);
        let mut applied = Vec::with_capacity(total);
        for (_, id) in written_ids {
            let Some(id) = id else {
                applied.push(AppliedRow::default());
                continue;
            };
            // The write went through, so failing to read it back must not look like a failure.
            let document = collection
                .find_one(doc! { "_id": id.clone() })
                .await
                .ok()
                .flatten();
            applied.push(AppliedRow {
                cells: document.map(|document| document_cells(&document, columns)),
                document_id: Some(DocumentId(id)),
            });
        }
        Ok(applied)
    }

    async fn supports_transactions(&self) -> Result<bool> {
        let hello = self
            .client
            .database("admin")
            .run_command(doc! { "hello": 1 })
            .await?;
        Ok(hello.contains_key("setName") || hello.get_str("msg") == Ok("isdbgrid"))
    }

    async fn plan_changes(
        &self,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<MongoPlan> {
        let (database, collection) = edit_source(statement)?;
        let database = database
            .or_else(|| self.default_database.clone())
            .context("no database selected")?;
        let documents = self
            .client
            .database(&database)
            .collection::<Document>(&collection);

        let mut writes = Vec::with_capacity(changes.len());
        for (change_index, change) in execution_order(changes) {
            let write = match change {
                RowChange::Delete { document_id, .. } => MongoWrite::Delete {
                    id: required_id(document_id)?,
                },
                RowChange::Update {
                    document_id,
                    values,
                    ..
                } => {
                    ensure!(!values.is_empty(), "there are no values to change");
                    let id = required_id(document_id)?;
                    let current = documents
                        .find_one(doc! { "_id": id.clone() })
                        .await?
                        .with_context(|| format!("no document has the _id {id}"))?;
                    let mut set = Document::new();
                    for (column, value) in values {
                        let field = editable_field(columns, *column)?;
                        set.insert(field, parse_value(current.get(field), value.as_deref())?);
                    }
                    MongoWrite::Update { id, set }
                }
                RowChange::Insert { values } => MongoWrite::Insert {
                    document: new_document(columns, values)?,
                },
            };
            writes.push((change_index, write));
        }
        Ok(MongoPlan {
            database,
            collection,
            writes,
        })
    }
}

struct MongoPlan {
    database: String,
    collection: String,
    /// Each write with the index of the change that asked for it, in the order to apply them.
    writes: Vec<(usize, MongoWrite)>,
}

enum MongoWrite {
    Delete { id: Bson },
    Update { id: Bson, set: Document },
    Insert { document: Document },
}

impl MongoWrite {
    fn command(&self, database: &str, collection: &str) -> Document {
        let mut command = match self {
            MongoWrite::Delete { id } => doc! {
                "delete": collection,
                "deletes": [{ "q": { "_id": id.clone() }, "limit": 1 }],
            },
            MongoWrite::Update { id, set } => doc! {
                "update": collection,
                "updates": [{ "q": { "_id": id.clone() }, "u": { "$set": set.clone() } }],
            },
            MongoWrite::Insert { document } => doc! {
                "insert": collection,
                "documents": [document.clone()],
            },
        };
        command.insert(DATABASE_FIELD, database);
        command
    }

    /// Returns the id of the document that now holds the written values.
    async fn execute(
        self,
        collection: &Collection<Document>,
        session: Option<&mut ClientSession>,
    ) -> Result<Option<Bson>> {
        match self {
            MongoWrite::Delete { id } => {
                let action = collection.delete_one(doc! { "_id": id.clone() });
                let outcome = match session {
                    Some(session) => action.session(session).await?,
                    None => action.await?,
                };
                ensure!(outcome.deleted_count == 1, "no document has the _id {id}");
                Ok(None)
            }
            MongoWrite::Update { id, set } => {
                let action =
                    collection.update_one(doc! { "_id": id.clone() }, doc! { "$set": set });
                let outcome = match session {
                    Some(session) => action.session(session).await?,
                    None => action.await?,
                };
                ensure!(outcome.matched_count == 1, "no document has the _id {id}");
                Ok(Some(id))
            }
            MongoWrite::Insert { document } => {
                let action = collection.insert_one(document);
                let outcome = match session {
                    Some(session) => action.session(session).await?,
                    None => action.await?,
                };
                Ok(Some(outcome.inserted_id))
            }
        }
    }
}

fn required_id(document_id: &Option<DocumentId>) -> Result<Bson> {
    let DocumentId(id) = document_id
        .as_ref()
        .context("include _id in the query to edit its result")?;
    Ok(id.clone())
}

fn new_document(columns: &[String], values: &[(usize, Option<String>)]) -> Result<Document> {
    let mut document = Document::new();
    for (column, value) in values {
        let field = columns.get(*column).context("no such column")?;
        let field = if field == "_id" {
            field
        } else {
            editable_field(columns, *column)?
        };
        document.insert(field, parse_value(None, value.as_deref())?);
    }
    Ok(document)
}

fn document_cells(document: &Document, columns: &[String]) -> Vec<AppliedCell> {
    columns
        .iter()
        .map(|column| {
            AppliedCell::Stored(match document.get(column) {
                Some(value) => cell_text(value.clone()),
                None => Some(String::new()),
            })
        })
        .collect()
}

fn index_row(index: IndexModel) -> StructureRow {
    let method = index
        .keys
        .values()
        .find_map(Bson::as_str)
        .unwrap_or("btree")
        .to_string();
    let keys = index
        .keys
        .iter()
        .map(|(field, order)| format!("{field}: {order}"))
        .collect::<Vec<_>>()
        .join(", ");
    let options = index.options.unwrap_or_default();
    let is_unique = options.unique.unwrap_or(false);
    let condition = options
        .partial_filter_expression
        .map_or_else(String::new, |filter| {
            Bson::Document(filter).into_relaxed_extjson().to_string()
        });
    StructureRow::new(vec![
        options.name.unwrap_or_default(),
        keys,
        if is_unique { "yes" } else { "no" }.to_string(),
        method,
        condition,
    ])
}

pub(crate) fn can_rerun(text: &str) -> bool {
    let split = statements::mongo_commands(text);
    split.error.is_none()
        && split.ranges.len() == 1
        && MongoCommand::parse(text).is_ok_and(|command| {
            matches!(command.name.as_str(), "find" | "aggregate")
                && !pipeline_writes(&command.document)
        })
}

pub(crate) fn ensure_filterable(text: &str) -> Result<()> {
    ensure!(
        can_rerun(text) && MongoCommand::parse(text)?.name == "find",
        "only the result of a find command can be filtered on the server"
    );
    Ok(())
}

/// Combines the filter of a `find` command with `condition`, which must be a filter document.
pub(crate) fn filtered_command(text: &str, condition: &str) -> Result<String> {
    ensure_filterable(text)?;
    let condition: serde_json::Value =
        serde_json_lenient::from_str(condition).context("the filter is not valid JSON")?;
    ensure!(
        condition.is_object(),
        "the filter must be a document, such as {{ \"name\": \"Ada\" }}"
    );
    let mut command: serde_json::Map<String, serde_json::Value> =
        serde_json_lenient::from_str(text).context("the command is not valid JSON")?;
    let filter = match command.get("filter") {
        Some(existing) => serde_json::json!({ "$and": [existing, condition] }),
        None => condition,
    };
    command.insert("filter".to_string(), filter);
    serde_json::to_string(&command).context("encoding the filtered command")
}

pub(crate) fn is_write(text: &str) -> bool {
    let split = statements::mongo_commands(text);
    split.error.is_some()
        || split.ranges.into_iter().any(|range| {
            !text.get(range).is_some_and(|text| {
                MongoCommand::parse(text)
                    .is_ok_and(|command| ensure_read_only(&command.name, &command.document).is_ok())
            })
        })
}

pub(crate) fn risks(text: &str) -> Vec<String> {
    let split = statements::mongo_commands(text);
    let read_end = split.ranges.last().map_or(0, |range| range.end);
    let mut risks = Vec::new();
    let mut unreadable = Vec::new();
    for command in split.ranges.into_iter().filter_map(|range| text.get(range)) {
        match MongoCommand::parse(command) {
            Ok(command) => risks.extend(command_risk(&command)),
            Err(_) => unreadable.push(command),
        }
    }
    if split.error.is_some() {
        unreadable.extend(text.get(read_end..));
    }
    for text in unreadable {
        for word in ["delete", "update", "drop"] {
            if text.to_ascii_lowercase().contains(word) {
                risks.push(format!("a command that can't be read mentions {word}"));
            }
        }
    }
    risks
}

fn matches_everything(entry: &Document) -> bool {
    entry.get_document("q").is_ok_and(Document::is_empty)
}

fn command_risk(command: &MongoCommand) -> Option<String> {
    let MongoCommand { name, document, .. } = command;
    let target = document.get_str(name).unwrap_or("a collection");
    let has_entry = |list: &str, is_risky: fn(&Document) -> bool| {
        document
            .get_array(list)
            .is_ok_and(|entries| entries.iter().filter_map(Bson::as_document).any(is_risky))
    };
    match name.as_str() {
        "delete"
            if has_entry("deletes", |entry| {
                matches_everything(entry)
                    && !matches!(entry.get("limit"), Some(Bson::Int32(1) | Bson::Int64(1)))
            }) =>
        {
            Some(format!("delete of every document in {target}"))
        }
        "update"
            if has_entry("updates", |entry| {
                matches_everything(entry) && entry.get_bool("multi") == Ok(true)
            }) =>
        {
            Some(format!("update of every document in {target}"))
        }
        "drop" => Some(format!("drop of the collection {target}")),
        "dropDatabase" => Some("drop of the database".to_string()),
        _ => None,
    }
}

/// The database, if the command names one, and the collection whose documents it returns as is.
pub(crate) fn edit_source(statement: &str) -> Result<(Option<String>, String)> {
    let MongoCommand {
        name,
        database,
        document,
    } = MongoCommand::parse(statement)?;
    ensure!(
        name == "find",
        "only the result of a find command can be edited"
    );
    if let Some(projection) = document.get("projection") {
        let keeps_whole_fields = projection.as_document().is_some_and(|projection| {
            projection.iter().all(|(field, value)| {
                !field.contains('.')
                    && matches!(
                        value,
                        Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
                    )
            })
        });
        ensure!(
            keeps_whole_fields,
            "the result can't be edited because its projection changes the documents"
        );
    }
    let collection = document
        .get_str("find")
        .context("the find command names no collection")?;
    Ok((database, collection.to_string()))
}

pub(crate) fn editable_field(columns: &[String], column: usize) -> Result<&str> {
    let field = columns.get(column).context("no such column")?;
    ensure!(field != "_id", "the _id of a document can't be changed");
    ensure!(
        !field.is_empty() && !field.contains('.') && !field.starts_with('$'),
        "the field name {field:?} can't be used in an update"
    );
    Ok(field)
}

/// Reads edited text as the type that the field already has.
fn parse_value(current: Option<&Bson>, text: Option<&str>) -> Result<Bson> {
    let Some(text) = text else {
        return Ok(Bson::Null);
    };
    let trimmed = text.trim();
    let parse_json = || -> Result<Bson> {
        let value: serde_json::Value = serde_json_lenient::from_str(text)?;
        Ok(Bson::try_from(value)?)
    };
    Ok(match current {
        Some(Bson::String(_)) => Bson::String(text.to_string()),
        Some(Bson::ObjectId(_)) => Bson::ObjectId(trimmed.parse().context("not a valid ObjectId")?),
        Some(Bson::Decimal128(_)) => Bson::Decimal128(
            trimmed
                .parse()
                .map_err(|error| anyhow!("not a valid decimal: {error}"))?,
        ),
        Some(Bson::DateTime(_)) => Bson::DateTime(
            mongodb::bson::DateTime::parse_rfc3339_str(trimmed)
                .context("not a valid date, such as 2026-01-31T12:00:00Z")?,
        ),
        Some(Bson::Boolean(_)) => Bson::Boolean(trimmed.parse().context("not true or false")?),
        Some(Bson::Int32(_)) => trimmed
            .parse()
            .map(Bson::Int32)
            .or_else(|_| trimmed.parse().map(Bson::Int64))
            .or_else(|_| trimmed.parse().map(Bson::Double))
            .context("not a number")?,
        Some(Bson::Int64(_)) => trimmed
            .parse()
            .map(Bson::Int64)
            .or_else(|_| trimmed.parse().map(Bson::Double))
            .context("not a number")?,
        Some(Bson::Double(_)) => Bson::Double(trimmed.parse().context("not a number")?),
        None | Some(Bson::Null | Bson::Undefined) => {
            parse_json().unwrap_or_else(|_| Bson::String(text.to_string()))
        }
        Some(current) => {
            let mut value = parse_json().context("not valid extended JSON")?;
            keep_number_types(current, &mut value);
            value
        }
    })
}

/// Displayed documents don't tell 64-bit integers from 32-bit ones.
fn keep_number_types(current: &Bson, value: &mut Bson) {
    match (current, value) {
        (Bson::Int64(_), value) => {
            if let Bson::Int32(number) = *value {
                *value = Bson::Int64(number.into());
            }
        }
        (Bson::Document(current), Bson::Document(document)) => {
            for (field, value) in document.iter_mut() {
                if let Some(current) = current.get(field) {
                    keep_number_types(current, value);
                }
            }
        }
        (Bson::Array(current), Bson::Array(values)) => {
            for (current, value) in current.iter().zip(values) {
                keep_number_types(current, value);
            }
        }
        _ => {}
    }
}

struct MongoCommand {
    name: String,
    database: Option<String>,
    document: Document,
}

impl MongoCommand {
    fn parse(text: &str) -> Result<Self> {
        let value: serde_json::Value =
            serde_json_lenient::from_str(text).context("the command is not valid JSON")?;
        let serde_json::Value::Object(mut fields) = value else {
            bail!("a command must be a JSON object, such as {{ \"find\": \"users\" }}");
        };
        // `shift_remove` keeps the order of the remaining fields. MongoDB takes the first one
        // as the command name.
        let database = match fields.shift_remove(DATABASE_FIELD) {
            Some(serde_json::Value::String(database)) => Some(database),
            Some(_) => bail!("\"$db\" must be a string"),
            None => None,
        };
        let mut document =
            Document::try_from(fields).context("the command is not valid extended JSON")?;
        let name = document
            .keys()
            .next()
            .context("the command is empty")?
            .clone();
        if name == "aggregate" && !document.contains_key("cursor") {
            document.insert("cursor", Document::new());
        }
        Ok(Self {
            name,
            database,
            document,
        })
    }
}

fn ensure_read_only(name: &str, document: &Document) -> Result<()> {
    ensure!(
        READ_ONLY_COMMANDS.contains(&name),
        "{name:?} is not allowed on a read-only connection"
    );
    ensure!(
        !pipeline_writes(document),
        "$out and $merge are not allowed on a read-only connection"
    );
    Ok(())
}

fn pipeline_writes(document: &Document) -> bool {
    document.get_array("pipeline").is_ok_and(|pipeline| {
        pipeline
            .iter()
            .filter_map(Bson::as_document)
            .any(|stage| stage.contains_key("$out") || stage.contains_key("$merge"))
    })
}

fn cell_text(value: Bson) -> Option<String> {
    match value {
        Bson::Null => None,
        Bson::String(text) => Some(text),
        Bson::ObjectId(id) => Some(id.to_hex()),
        Bson::Decimal128(number) => Some(number.to_string()),
        Bson::DateTime(date) => Some(
            date.try_to_rfc3339_string()
                .unwrap_or_else(|_| date.timestamp_millis().to_string()),
        ),
        value => Some(value.into_relaxed_extjson().to_string()),
    }
}

/// Lines documents up into a table with one column per field, in the order fields first appear.
fn tabulate(documents: Vec<Vec<(String, Option<String>)>>) -> QueryOutput {
    let mut column_indices = std::collections::HashMap::new();
    let mut columns = Vec::new();
    for (field, _) in documents.iter().flatten() {
        if !column_indices.contains_key(field) {
            column_indices.insert(field.clone(), columns.len());
            columns.push(field.clone());
        }
    }
    let rows = documents
        .into_iter()
        .map(|document| {
            // An empty cell, unlike a null, means that the document lacks the field.
            let mut row = vec![Some(String::new()); columns.len()];
            for (field, text) in document {
                if let Some(cell) = column_indices
                    .get(&field)
                    .and_then(|&index| row.get_mut(index))
                {
                    *cell = text;
                }
            }
            row
        })
        .collect();
    QueryOutput {
        columns,
        rows,
        ..QueryOutput::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_command() {
        let command = MongoCommand::parse(
            r#"{ "$db": "shop", "find": "orders", "filter": { "_id": { "$oid": "507f1f77bcf86cd799439011" } } }"#,
        )
        .unwrap();
        assert_eq!(command.name, "find");
        assert_eq!(command.database.as_deref(), Some("shop"));
        assert!(!command.document.contains_key("$db"));
        let filter = command.document.get_document("filter").unwrap();
        assert!(filter.get_object_id("_id").is_ok());

        let command = MongoCommand::parse(r#"{ "aggregate": "orders", "pipeline": [] }"#).unwrap();
        assert!(command.document.contains_key("cursor"));
        assert!(MongoCommand::parse("[]").is_err());
        assert!(MongoCommand::parse("{}").is_err());
    }

    #[test]
    fn test_read_only_commands() {
        for (text, allowed) in [
            (r#"{ "find": "orders" }"#, true),
            (
                r#"{ "aggregate": "orders", "pipeline": [{ "$match": {} }] }"#,
                true,
            ),
            (
                r#"{ "aggregate": "orders", "pipeline": [{ "$out": "copy" }] }"#,
                false,
            ),
            (r#"{ "delete": "orders", "deletes": [] }"#, false),
            (r#"{ "dropDatabase": 1 }"#, false),
        ] {
            let command = MongoCommand::parse(text).unwrap();
            assert_eq!(
                ensure_read_only(&command.name, &command.document).is_ok(),
                allowed,
                "{text}"
            );
        }
    }

    #[test]
    fn test_edit_source() {
        assert_eq!(
            edit_source(r#"{ "$db": "shop", "find": "orders", "projection": { "total": 1 } }"#)
                .unwrap(),
            (Some("shop".to_string()), "orders".to_string())
        );
        for statement in [
            r#"{ "aggregate": "orders", "pipeline": [] }"#,
            r#"{ "find": "orders", "projection": { "total": "$price" } }"#,
            r#"{ "find": "orders", "projection": { "address.city": 1 } }"#,
        ] {
            assert!(edit_source(statement).is_err(), "{statement}");
        }
        let columns = ["_id", "name", "a.b"].map(str::to_string);
        assert!(editable_field(&columns, 0).is_err());
        assert_eq!(editable_field(&columns, 1).unwrap(), "name");
        assert!(editable_field(&columns, 2).is_err());
    }

    #[test]
    fn test_edited_values_keep_their_type() {
        let nested = Bson::Document(doc! { "count": 5_i64, "tags": [1_i64] });
        for (current, text, expected) in [
            (
                Some(Bson::String("a".into())),
                "5",
                Bson::String("5".into()),
            ),
            (Some(Bson::Int32(1)), "5", Bson::Int32(5)),
            (
                Some(Bson::Int32(1)),
                "5000000000",
                Bson::Int64(5_000_000_000),
            ),
            (Some(Bson::Int64(1)), "5", Bson::Int64(5)),
            (Some(Bson::Int64(1)), "5.5", Bson::Double(5.5)),
            (Some(Bson::Double(1.0)), "5", Bson::Double(5.0)),
            (Some(Bson::Boolean(true)), "false", Bson::Boolean(false)),
            (
                Some(nested),
                r#"{ "count": 6, "tags": [2], "new": 1 }"#,
                Bson::Document(doc! { "count": 6_i64, "tags": [2_i64], "new": 1 }),
            ),
            (None, "true", Bson::Boolean(true)),
            (
                Some(Bson::Null),
                "some text",
                Bson::String("some text".into()),
            ),
        ] {
            assert_eq!(parse_value(current.as_ref(), Some(text)).unwrap(), expected);
        }
        assert!(parse_value(Some(&Bson::Int32(1)), Some("five")).is_err());
        assert!(parse_value(Some(&Bson::Boolean(true)), Some("1")).is_err());
        assert_eq!(
            parse_value(Some(&Bson::Int32(1)), None).unwrap(),
            Bson::Null
        );
    }

    #[test]
    fn test_change_commands() {
        let id = Bson::Int64(7);
        let command = MongoWrite::Update {
            id: id.clone(),
            set: doc! { "name": "Ada" },
        }
        .command("shop", "users");
        assert_eq!(
            Bson::Document(command).into_relaxed_extjson().to_string(),
            r#"{"update":"users","updates":[{"q":{"_id":7},"u":{"$set":{"name":"Ada"}}}],"$db":"shop"}"#
        );
        let command = MongoWrite::Delete { id }.command("shop", "users");
        assert!(risks(&Bson::Document(command).into_relaxed_extjson().to_string()).is_empty());

        let columns = ["_id", "name", "age", "note", "a.b"].map(str::to_string);
        let values = [
            (0, Some(r#"{ "$oid": "507f1f77bcf86cd799439011" }"#)),
            (1, Some("Ada")),
            (2, Some("36")),
            (3, None),
        ]
        .map(|(column, value)| (column, value.map(str::to_string)));
        let document = new_document(&columns, &values).unwrap();
        assert!(document.get_object_id("_id").is_ok());
        assert_eq!(document.get_str("name").unwrap(), "Ada");
        assert_eq!(
            cell_text(document.get("age").unwrap().clone()).unwrap(),
            "36"
        );
        assert_eq!(document.get("note"), Some(&Bson::Null));
        assert!(new_document(&columns, &[(4, None)]).is_err());
    }

    #[test]
    fn test_tabulate_documents_with_different_fields() {
        let output = tabulate(vec![
            vec![("_id".into(), Some("1".into())), ("name".into(), None)],
            vec![
                ("_id".into(), Some("2".into())),
                ("age".into(), Some("3".into())),
            ],
        ]);
        assert_eq!(output.columns, ["_id", "name", "age"]);
        let text = |text: &str| Some(text.to_string());
        assert_eq!(output.rows[0], [text("1"), None, text("")]);
        assert_eq!(output.rows[1], [text("2"), text(""), text("3")]);
    }
}
