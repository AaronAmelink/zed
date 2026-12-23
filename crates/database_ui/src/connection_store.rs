use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use credentials_provider::CredentialsProvider;
use database_client::{
    ConnectError, ConnectionColor, ConnectionConfig, ConnectionsFile, DatabaseClient, DatabaseKind,
};
use futures::StreamExt as _;
use gpui::{
    App, AsyncApp, Context, Entity, Hsla, SharedString, Subscription, Task, WeakEntity, Window,
};
use gpui_tokio::Tokio;
use project::Project;
use ui::ActiveTheme as _;
use util::ResultExt as _;
use workspace::{
    Toast, Workspace, create_and_open_local_file,
    notifications::{NotificationId, NotifyTaskExt as _},
};

use crate::{
    connections_file::{self, INITIAL_CONNECTIONS},
    credentials::{ENTRY_PREFIX, credentials},
    password_prompt::PasswordPrompt,
};

fn connections_file_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| paths::config_dir().join("databases.json"))
}

/// The keychain entry that holds the password or secret access key of a connection.
pub fn credentials_url(config: &ConnectionConfig) -> String {
    if !matches!(config.kind(), Ok(DatabaseKind::S3)) {
        return format!("{ENTRY_PREFIX}{}", config.url);
    }
    let access_key_id = config.access_key_id.as_deref().unwrap_or_default();
    let endpoint = config
        .endpoint
        .as_deref()
        .map(|endpoint| endpoint.trim_end_matches('/'))
        .filter(|endpoint| !endpoint.is_empty())
        .unwrap_or("amazonaws.com");
    format!("{ENTRY_PREFIX}s3://{access_key_id}@{endpoint}")
}

/// The stored secret of a connection, if it takes one and there is one.
pub async fn saved_password(
    credentials: &dyn CredentialsProvider,
    config: &ConnectionConfig,
    cx: &AsyncApp,
) -> Option<String> {
    if !config.accepts_password() {
        return None;
    }
    credentials
        .read_credentials(&credentials_url(config), cx)
        .await
        .log_err()
        .flatten()
        .and_then(|(_, password)| String::from_utf8(password).ok())
}

/// Stores a password that has just opened a connection. The connection works without that,
/// so a failure is only reported.
pub(crate) async fn save_password(
    credentials: &dyn CredentialsProvider,
    config: &ConnectionConfig,
    password: &str,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) {
    struct PasswordNotSaved;

    let saved = credentials
        .write_credentials(
            &credentials_url(config),
            &config.name,
            password.as_bytes(),
            cx,
        )
        .await;
    if saved.log_err().is_none() {
        workspace
            .update(cx, |workspace, cx| {
                let toast = Toast::new(
                    NotificationId::unique::<PasswordNotSaved>(),
                    "The password could not be saved in the system keychain",
                );
                workspace.show_toast(toast, cx);
            })
            .log_err();
    }
}

pub fn connection_color(color: ConnectionColor, cx: &App) -> Hsla {
    let colors = cx.theme().colors();
    match color {
        ConnectionColor::Red => colors.terminal_ansi_red,
        // Themes have no orange of their own.
        ConnectionColor::Orange => colors
            .terminal_ansi_red
            .blend(colors.terminal_ansi_yellow.opacity(0.5)),
        ConnectionColor::Yellow => colors.terminal_ansi_yellow,
        ConnectionColor::Green => colors.terminal_ansi_green,
        ConnectionColor::Blue => colors.terminal_ansi_blue,
        ConnectionColor::Purple => colors.terminal_ansi_magenta,
    }
}

pub fn open_connections_file(window: &mut Window, cx: &mut Context<Workspace>) {
    let workspace = cx.weak_entity();
    create_and_open_local_file(connections_file_path(), window, cx, || {
        INITIAL_CONNECTIONS.into()
    })
    .detach_and_notify_err(workspace, window, cx);
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionId {
    /// The expanded path of the project that the connection is listed under.
    pub project: Option<PathBuf>,
    pub name: SharedString,
}

#[derive(Clone)]
pub struct Connection {
    pub id: ConnectionId,
    pub config: ConnectionConfig,
}

/// The connections available in one project, and the clients that are currently connected.
pub struct ConnectionStore {
    project: Entity<Project>,
    file: ConnectionsFile,
    file_error: Option<SharedString>,
    connections: Vec<Connection>,
    clients: HashMap<ConnectionId, (ConnectionConfig, DatabaseClient)>,
    password_prompt_count: usize,
    _watch_file: Task<()>,
    _project_subscription: Subscription,
}

impl ConnectionStore {
    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let (mut contents, watcher) = settings::watch_config_file(
            cx.background_executor(),
            project.read(cx).fs().clone(),
            connections_file_path().clone(),
        );
        let watch_file = cx.spawn(async move |this, cx| {
            let _watcher = watcher;
            while let Some(text) = contents.next().await {
                if this
                    .update(cx, |this, cx| this.set_file_contents(&text, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let project_subscription = cx.subscribe(&project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                this.update_connections(cx);
            }
            _ => {}
        });
        Self {
            project,
            file: ConnectionsFile::default(),
            file_error: None,
            connections: Vec::new(),
            clients: HashMap::default(),
            password_prompt_count: 0,
            _watch_file: watch_file,
            _project_subscription: project_subscription,
        }
    }

    fn set_file_contents(&mut self, text: &str, cx: &mut Context<Self>) {
        match ConnectionsFile::parse(text) {
            Ok(file) => {
                self.file = file;
                self.file_error = None;
            }
            // Keep the previous connections, so a half-finished edit doesn't disconnect them.
            Err(error) => self.file_error = Some(format!("databases.json: {error}").into()),
        }
        self.update_connections(cx);
    }

    fn update_connections(&mut self, cx: &mut Context<Self>) {
        let worktree_paths = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>();
        self.connections = available_connections(&self.file, &worktree_paths);
        let connections = &self.connections;
        self.clients.retain(|id, (config, _)| {
            connections
                .iter()
                .any(|connection| connection.id == *id && connection.config == *config)
        });
        cx.notify();
    }

    pub fn connections(&self) -> &[Connection] {
        &self.connections
    }

    pub fn connection(&self, id: &ConnectionId) -> Option<&Connection> {
        self.connections
            .iter()
            .find(|connection| connection.id == *id)
    }

    pub fn file_error(&self) -> Option<&SharedString> {
        self.file_error.as_ref()
    }

    pub fn file(&self) -> &ConnectionsFile {
        &self.file
    }

    pub fn is_connected(&self, id: &ConnectionId) -> bool {
        self.clients.contains_key(id)
    }

    /// How often a password has been asked for. A prompt takes the place of any other modal.
    pub fn password_prompt_count(&self) -> usize {
        self.password_prompt_count
    }

    pub fn disconnect(&mut self, id: &ConnectionId, cx: &mut Context<Self>) {
        self.clients.remove(id);
        cx.notify();
    }

    /// Writes a change to databases.json: `replacement` takes the place of `original`, is
    /// added when there is no original, and without it the original is removed.
    ///
    /// `password` is stored in the system keychain entry of the replacement.
    pub fn change_connection(
        this: &Entity<Self>,
        original: Option<ConnectionId>,
        replacement: Option<(Option<PathBuf>, ConnectionConfig)>,
        password: Option<String>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let fs = this.read(cx).project.read(cx).fs().clone();
        let previous_config = original.as_ref().and_then(|original| {
            this.read(cx)
                .connection(original)
                .map(|connection| connection.config.clone())
        });
        let credentials = credentials(cx);
        let this = this.downgrade();

        cx.spawn(async move |cx| {
            let path = connections_file_path();
            let exists = fs.is_file(path).await;
            let text = if exists {
                fs.load(path)
                    .await
                    .context("could not read databases.json")?
            } else {
                String::new()
            };
            let new_text = connections_file::change_connection(
                &text,
                original.as_ref(),
                replacement
                    .as_ref()
                    .map(|(project, config)| (project.as_deref(), config)),
            )?;

            if let Some((_, config)) = &replacement
                && let Some(password) = &password
            {
                credentials
                    .write_credentials(
                        &credentials_url(config),
                        &config.name,
                        password.as_bytes(),
                        cx,
                    )
                    .await
                    .context("could not save the password in the system keychain")?;
            }

            // Writing to a symlink would replace the link rather than the file it points to.
            let target = if exists {
                fs.canonicalize(path).await?
            } else {
                if let Some(directory) = path.parent() {
                    fs.create_dir(directory).await?;
                }
                path.clone()
            };
            fs.atomic_write(target, new_text.clone())
                .await
                .context("could not write databases.json")?;

            this.update(cx, |this, cx| {
                if password.is_some()
                    && let Some(original) = &original
                {
                    this.clients.remove(original);
                }
                this.set_file_contents(&new_text, cx);
            })?;

            if let Some(previous) = previous_config
                && previous.accepts_password()
            {
                let file = ConnectionsFile::parse(&new_text)?;
                let entry = credentials_url(&previous);
                let is_entry_still_used = file
                    .projects
                    .values()
                    .chain([&file.connections])
                    .flatten()
                    // The Windows Credential Manager ignores case in entry names.
                    .any(|config| credentials_url(config).eq_ignore_ascii_case(&entry));
                if !is_entry_still_used {
                    credentials.delete_credentials(&entry, cx).await.log_err();
                }
            }
            Ok(())
        })
    }

    /// Returns the client for a connection, connecting first if necessary.
    ///
    /// Asks for a password if the server requires one that isn't known yet.
    pub fn client(
        this: &Entity<Self>,
        id: &ConnectionId,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<DatabaseClient>> {
        if let Some((_, client)) = this.read(cx).clients.get(id) {
            return Task::ready(Ok(client.clone()));
        }
        let Some(Connection { id, config }) = this.read(cx).connection(id).cloned() else {
            return Task::ready(Err(anyhow::anyhow!(
                "connection {:?} is no longer in databases.json",
                id.name
            )));
        };
        let base_directory = id.project.as_deref().map(Arc::<Path>::from);
        let credentials = credentials(cx);
        let this = this.downgrade();

        window.spawn(cx, async move |cx| {
            let accepts_password = config.accepts_password();
            let is_object_store = matches!(config.kind(), Ok(DatabaseKind::S3));
            let mut password = saved_password(credentials.as_ref(), &config, cx).await;
            let mut is_new_password = false;
            loop {
                let attempt = Tokio::spawn(
                    cx,
                    DatabaseClient::connect(
                        config.clone(),
                        password.clone(),
                        base_directory.clone(),
                    ),
                )
                .await?;
                match attempt {
                    Ok(client) => {
                        if is_new_password && let Some(password) = &password {
                            save_password(credentials.as_ref(), &config, password, &workspace, cx)
                                .await;
                        }
                        this.update(cx, |this, cx| {
                            // The connection may have been edited while this one was opening.
                            if this
                                .connection(&id)
                                .is_some_and(|connection| connection.config == config)
                            {
                                this.clients
                                    .insert(id.clone(), (config.clone(), client.clone()));
                                cx.notify();
                            }
                        })?;
                        return Ok(client);
                    }
                    Err(ConnectError::Authentication(error)) if accepts_password => {
                        let previous_error = password.is_some().then(|| error.to_string().into());
                        let secret_label = if is_object_store {
                            "Secret access key"
                        } else {
                            "Password"
                        };
                        this.update(cx, |this, _| this.password_prompt_count += 1)?;
                        let mut entered_password = PasswordPrompt::ask(
                            &workspace,
                            format!("{secret_label} for {}", id.name).into(),
                            previous_error,
                            cx,
                        )
                        .await?
                        .context("no password was entered")?;
                        if is_object_store {
                            entered_password = entered_password.trim().to_string();
                        }
                        password = Some(entered_password);
                        is_new_password = true;
                    }
                    Err(error) => {
                        return Err(error
                            .into_inner()
                            .context(format!("could not connect to {}", id.name)));
                    }
                }
            }
        })
    }
}

/// Lists the connections of the open projects, followed by those shown everywhere.
fn available_connections(file: &ConnectionsFile, worktree_paths: &[Arc<Path>]) -> Vec<Connection> {
    let project_connections = file.projects.iter().flat_map(|(path, configs)| {
        let project = connections_file::expand_project_key(path);
        let is_open = worktree_paths
            .iter()
            .any(|worktree_path| worktree_path.starts_with(&project));
        configs
            .iter()
            .filter(move |_| is_open)
            .map(move |config| (Some(project.clone()), config))
    });
    let global_connections = file.connections.iter().map(|config| (None, config));
    project_connections
        .chain(global_connections)
        .map(|(project, config)| Connection {
            id: ConnectionId {
                project,
                name: config.name.clone().into(),
            },
            config: config.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_connections_file_is_valid() {
        let file = ConnectionsFile::parse(INITIAL_CONNECTIONS).unwrap();
        assert!(file.connections.is_empty());
        assert!(file.projects.is_empty());
    }

    #[test]
    fn test_project_connections_are_only_listed_in_their_project() {
        let file = ConnectionsFile::parse(
            r#"{
                "connections": [{ "name": "local", "url": "postgres://localhost" }],
                "projects": {
                    "/code/shop": [
                        { "name": "local", "url": "mysql://localhost/shop" },
                        { "name": "events", "url": "mongodb://localhost/events" }
                    ],
                    "/code/blog": [{ "name": "blog", "url": "sqlite:blog.db" }]
                }
            }"#,
        )
        .unwrap();
        let names = |worktree_paths: &[&str]| {
            let worktree_paths = worktree_paths
                .iter()
                .map(|path| Arc::from(Path::new(path)))
                .collect::<Vec<_>>();
            available_connections(&file, &worktree_paths)
                .into_iter()
                .map(|connection| (connection.id.project.is_some(), connection.config.name))
                .collect::<Vec<_>>()
        };

        assert_eq!(names(&["/code/other"]), [(false, "local".to_string())]);
        assert_eq!(
            names(&["/code/shop"]),
            [
                (true, "local".to_string()),
                (true, "events".to_string()),
                (false, "local".to_string()),
            ]
        );
        assert_eq!(names(&["/code/shop-two"]), names(&["/code/other"]));
        assert_eq!(names(&["/code/shop", "/code/blog"]).len(), 4);
    }
}
