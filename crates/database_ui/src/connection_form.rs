use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use database_client::{
    ConnectionColor, ConnectionConfig, DatabaseClient, DatabaseKind, take_url_password,
    validate_url,
};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, PromptLevel, Render,
    SharedString, Subscription, Task, Window,
};
use gpui_tokio::Tokio;
use ui::{
    Switch, SwitchLabelPosition, ToggleButtonGroup, ToggleButtonGroupStyle, ToggleButtonSimple,
    ToggleState, Tooltip, prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Workspace};

use crate::{
    TestConnection,
    connection_store::{
        Connection, ConnectionId, ConnectionStore, connection_color, credentials_url,
        saved_password,
    },
    connections_file::is_name_taken,
    credentials::credentials,
    error_message,
};

const KINDS: [DatabaseKind; 5] = [
    DatabaseKind::Postgres,
    DatabaseKind::MySql,
    DatabaseKind::Mongo,
    DatabaseKind::Sqlite,
    DatabaseKind::S3,
];

// The order in which the tab key visits the form.
const KIND_TAB_INDEX: isize = 1;
const NAME_TAB_INDEX: isize = 10;
const URL_TAB_INDEX: isize = 11;
const ACCESS_KEY_ID_TAB_INDEX: isize = 12;
// Only one of the two secret fields is shown at a time.
const PASSWORD_TAB_INDEX: isize = 13;
const REGION_TAB_INDEX: isize = 14;
const ENDPOINT_TAB_INDEX: isize = 15;
const PROFILE_TAB_INDEX: isize = 16;
const SCOPE_TAB_INDEX: isize = 20;
const COLOR_TAB_INDEX: isize = 30;
const READ_ONLY_TAB_INDEX: isize = 40;
const CONFIRM_WRITES_TAB_INDEX: isize = 41;
const REMOVE_TAB_INDEX: isize = 50;
const TEST_TAB_INDEX: isize = 51;
const CANCEL_TAB_INDEX: isize = 52;
const SAVE_TAB_INDEX: isize = 53;

const KEEP_PASSWORD_PLACEHOLDER: &str = "Leave empty to keep the saved password";
const KEEP_SECRET_PLACEHOLDER: &str = "Leave empty to keep the saved secret";
const NEW_PASSWORD_PLACEHOLDER: &str = "Stored in the system keychain";

fn example_url(kind: DatabaseKind) -> &'static str {
    match kind {
        DatabaseKind::Postgres => "postgres://user@localhost:5432/database",
        DatabaseKind::MySql => "mysql://user@localhost:3306/database",
        DatabaseKind::Mongo => "mongodb://user@localhost:27017/database",
        DatabaseKind::Sqlite => "sqlite:path/to/file.db",
        DatabaseKind::S3 => "s3://bucket/optional/prefix",
    }
}

fn uses_password(kind: DatabaseKind) -> bool {
    match kind {
        DatabaseKind::Postgres | DatabaseKind::MySql | DatabaseKind::Mongo => true,
        DatabaseKind::Sqlite | DatabaseKind::S3 => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Name,
    Url,
    AccessKeyId,
    Password,
}

struct FormError {
    /// `None` for errors that are shown at the bottom of the form.
    field: Option<Field>,
    message: SharedString,
}

enum TestState {
    Running(#[expect(dead_code, reason = "dropping the task cancels it")] Task<()>),
    Succeeded(Duration),
    Failed(SharedString),
}

/// What the form describes: a connection, and the password to store or try with it.
struct Settings {
    config: ConnectionConfig,
    password: Option<String>,
}

/// Asks whether the connection called `name` should be removed from databases.json.
pub(crate) fn confirm_removal(
    name: &str,
    window: &mut Window,
    cx: &mut App,
) -> impl Future<Output = bool> + use<> {
    let answer = window.prompt(
        PromptLevel::Warning,
        &format!("Remove the connection {name:?}?"),
        None,
        &["Remove", "Cancel"],
        cx,
    );
    async move { answer.await == Ok(0) }
}

pub struct ConnectionForm {
    store: Entity<ConnectionStore>,
    original: Option<ConnectionId>,
    /// The directory that "this project" stands for.
    project: Option<PathBuf>,
    is_in_project: bool,
    kind: DatabaseKind,
    name: Entity<InputField>,
    url: Entity<InputField>,
    password: Entity<InputField>,
    access_key_id: Entity<InputField>,
    secret_access_key: Entity<InputField>,
    region: Entity<InputField>,
    endpoint: Entity<InputField>,
    profile: Entity<InputField>,
    color: Option<ConnectionColor>,
    read_only: bool,
    confirm_writes: bool,
    /// The url of the edited connection, without its password.
    original_url: Option<String>,
    /// A password that the url of the edited connection contains in the file.
    original_url_password: Option<String>,
    /// The keychain entry of the edited connection, if it has an S3 access key.
    original_secret_entry: Option<String>,
    error: Option<FormError>,
    test: Option<TestState>,
    save_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ConnectionForm {
    /// Opens the form for `original`, or for a new connection.
    pub fn open(
        store: Entity<ConnectionStore>,
        original: Option<Connection>,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(store, original, project, window, cx)
        });
    }

    fn new(
        store: Entity<ConnectionStore>,
        original: Option<Connection>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |label: &'static str, placeholder: &'static str, tab_index: isize| {
            cx.new(|cx| {
                InputField::new(window, cx, placeholder)
                    .label(label)
                    .tab_index(tab_index)
            })
        };
        let name = input("Name", "local", NAME_TAB_INDEX);
        let url = input("URL", example_url(DatabaseKind::Postgres), URL_TAB_INDEX);
        let region = input("Region", "us-east-1", REGION_TAB_INDEX);
        let endpoint = input("Endpoint", "http://localhost:9000", ENDPOINT_TAB_INDEX);
        let profile = input("Profile", "default", PROFILE_TAB_INDEX);
        let access_key_id = input("Access key ID", "AKIA…", ACCESS_KEY_ID_TAB_INDEX);
        let mut secret_input = |label: &'static str| {
            cx.new(|cx| {
                InputField::new(window, cx, NEW_PASSWORD_PLACEHOLDER)
                    .label(label)
                    .tab_index(PASSWORD_TAB_INDEX)
                    .masked(true)
            })
        };
        let password = secret_input("Password");
        let secret_access_key = secret_input("Secret access key");

        let mut form = Self {
            store,
            original: None,
            is_in_project: project.is_some(),
            project,
            kind: DatabaseKind::Postgres,
            name,
            url,
            password,
            access_key_id,
            secret_access_key,
            region,
            endpoint,
            profile,
            color: None,
            read_only: true,
            confirm_writes: false,
            original_url: None,
            original_url_password: None,
            original_secret_entry: None,
            error: None,
            test: None,
            save_task: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: Vec::new(),
        };
        if let Some(connection) = original {
            form.fill(connection, window, cx);
        }
        form._subscriptions = form
            .inputs()
            .map(|input| {
                let this = cx.weak_entity();
                input.read(cx).editor().clone().subscribe(
                    Box::new(move |event, window, cx| {
                        if event == ErasedEditorEvent::BufferEdited {
                            this.update(cx, |this, cx| this.fields_changed(window, cx))
                                .log_err();
                        }
                    }),
                    window,
                    cx,
                )
            })
            .collect();
        form.update_secret_placeholders(window, cx);
        form
    }

    fn fill(&mut self, connection: Connection, window: &mut Window, cx: &mut Context<Self>) {
        let Connection { id, config } = connection;
        if id.project.is_some() {
            self.project = id.project.clone();
        }
        self.is_in_project = id.project.is_some();
        self.kind = config.kind().log_err().unwrap_or(self.kind);
        self.color = config.color;
        self.read_only = config.read_only;
        self.confirm_writes = config.confirm_writes;
        self.original_secret_entry = (self.kind == DatabaseKind::S3 && config.accepts_password())
            .then(|| credentials_url(&config));

        // A url that can't be taken apart is not shown, since it may contain a password.
        let url = match take_url_password(&config.url) {
            Ok((url, password)) => {
                self.original_url_password = password;
                self.original_url = Some(url.clone());
                url
            }
            Err(error) => {
                self.error = Some(FormError {
                    field: None,
                    message: format!("Enter the url again: {}", error_message(&error)).into(),
                });
                String::new()
            }
        };
        for (input, text) in [
            (&self.name, config.name),
            (&self.url, url),
            (
                &self.access_key_id,
                config.access_key_id.unwrap_or_default(),
            ),
            (&self.region, config.region.unwrap_or_default()),
            (&self.endpoint, config.endpoint.unwrap_or_default()),
            (&self.profile, config.profile.unwrap_or_default()),
        ] {
            Self::set_text(input, &text, window, cx);
        }
        self.original = Some(id);
    }

    fn inputs(&self) -> impl Iterator<Item = &Entity<InputField>> {
        [
            &self.name,
            &self.url,
            &self.access_key_id,
            &self.password,
            &self.secret_access_key,
            &self.region,
            &self.endpoint,
            &self.profile,
        ]
        .into_iter()
    }

    fn input(&self, field: Field) -> &Entity<InputField> {
        match field {
            Field::Name => &self.name,
            Field::Url => &self.url,
            Field::AccessKeyId => &self.access_key_id,
            Field::Password => &self.password,
        }
    }

    fn text(input: &Entity<InputField>, cx: &App) -> String {
        input.read(cx).text(cx)
    }

    fn set_text(input: &Entity<InputField>, text: &str, window: &mut Window, cx: &mut App) {
        let editor = input.read(cx).editor().clone();
        editor.set_text(text, window, cx);
    }

    fn fields_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(kind) = DatabaseKind::from_url(Self::text(&self.url, cx).trim()) {
            self.kind = kind;
        }
        self.update_secret_placeholders(window, cx);
        self.settings_changed(cx);
    }

    /// Discards what was found out about the previous contents of the form.
    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        self.test = None;
        self.error = None;
        for input in [&self.name, &self.url, &self.access_key_id, &self.password] {
            input.update(cx, |input, cx| input.set_error(None::<SharedString>, cx));
        }
        cx.notify();
    }

    /// Whether the fields still lead to the keychain entry that holds the saved secret.
    fn keeps_saved_secret(&self, cx: &App) -> bool {
        self.original_secret_entry.as_ref().is_some_and(|entry| {
            self.settings(cx)
                .is_ok_and(|settings| credentials_url(&settings.config) == *entry)
        })
    }

    fn update_secret_placeholders(&self, window: &mut Window, cx: &mut Context<Self>) {
        let keeps_password = self
            .original_url
            .as_ref()
            .is_some_and(|url| *url == Self::text(&self.url, cx));
        let placeholder = if keeps_password {
            KEEP_PASSWORD_PLACEHOLDER
        } else {
            NEW_PASSWORD_PLACEHOLDER
        };
        let secret_placeholder = if self.keeps_saved_secret(cx) {
            KEEP_SECRET_PLACEHOLDER
        } else {
            NEW_PASSWORD_PLACEHOLDER
        };
        for (input, placeholder) in [
            (&self.password, placeholder),
            (&self.secret_access_key, secret_placeholder),
        ] {
            input
                .read(cx)
                .editor()
                .clone()
                .set_placeholder_text(placeholder, window, cx);
        }
    }

    fn choose_kind(&mut self, kind: DatabaseKind, window: &mut Window, cx: &mut Context<Self>) {
        self.kind = kind;
        if DatabaseKind::from_url(Self::text(&self.url, cx).trim()) != Some(kind) {
            Self::set_text(&self.url, example_url(kind), window, cx);
        }
        self.settings_changed(cx);
    }

    fn show_error(&mut self, field: Option<Field>, message: SharedString, cx: &mut Context<Self>) {
        if let Some(field) = field {
            self.input(field)
                .update(cx, |input, cx| input.set_error(Some(message.clone()), cx));
        }
        self.error = Some(FormError { field, message });
        cx.notify();
    }

    fn target_project(&self) -> Option<PathBuf> {
        self.project.clone().filter(|_| self.is_in_project)
    }

    /// Reads the connection from the fields, apart from its name.
    fn settings(&self, cx: &App) -> Result<Settings, (Field, SharedString)> {
        let invalid_url = |error: anyhow::Error| (Field::Url, error_message(&error).into());
        let (url, url_password) =
            take_url_password(Self::text(&self.url, cx).trim()).map_err(invalid_url)?;
        validate_url(&url).map_err(invalid_url)?;

        let optional = |input: &Entity<InputField>| {
            let text = Self::text(input, cx).trim().to_string();
            (self.kind == DatabaseKind::S3 && !text.is_empty()).then_some(text)
        };
        let config = ConnectionConfig {
            name: Self::text(&self.name, cx).trim().to_string(),
            read_only: self.read_only,
            access_key_id: optional(&self.access_key_id),
            region: optional(&self.region),
            endpoint: optional(&self.endpoint),
            profile: optional(&self.profile),
            color: self.color,
            confirm_writes: self.confirm_writes,
            url,
        };

        let mut password = None;
        if self.kind == DatabaseKind::S3 {
            password = Some(Self::text(&self.secret_access_key, cx).trim().to_string())
                .filter(|secret| !secret.is_empty());
            if password.is_some() && config.access_key_id.is_none() {
                return Err((
                    Field::AccessKeyId,
                    "Enter the access key ID that belongs to this secret".into(),
                ));
            }
            if let Some(problem) = config.access_key_problem() {
                return Err((Field::AccessKeyId, problem.into()));
            }
        } else if uses_password(self.kind) {
            let typed = Some(Self::text(&self.password, cx)).filter(|text| !text.is_empty());
            let is_original_url = self.original_url.as_ref() == Some(&config.url);
            password = typed.or(url_password).or_else(|| {
                self.original_url_password
                    .clone()
                    .filter(|_| is_original_url)
            });
        }
        if password.is_some() && !config.accepts_password() {
            return Err((
                Field::Password,
                "Add a user name to the url to use a password".into(),
            ));
        }
        Ok(Settings { config, password })
    }

    fn test_connection(&mut self, _: &TestConnection, _: &mut Window, cx: &mut Context<Self>) {
        self.settings_changed(cx);
        let Settings { config, password } = match self.settings(cx) {
            Ok(settings) => settings,
            Err((field, message)) => return self.show_error(Some(field), message, cx),
        };
        let base_directory = self.target_project().map(Arc::<Path>::from);
        let credentials = credentials(cx);
        let task = cx.spawn(async move |this, cx| {
            let mut password = password;
            if password.is_none() {
                password = saved_password(credentials.as_ref(), &config, cx).await;
            }
            let started_at = Instant::now();
            // The client is dropped on Tokio, where its connections were opened.
            let attempt = Tokio::spawn(cx, async move {
                DatabaseClient::connect(config, password, base_directory)
                    .await
                    .map(drop)
            })
            .await;
            let outcome = match attempt {
                Ok(Ok(())) => TestState::Succeeded(started_at.elapsed()),
                Ok(Err(error)) => TestState::Failed(error_message(&error.into_inner()).into()),
                Err(error) => TestState::Failed(error.to_string().into()),
            };
            this.update(cx, |this, cx| {
                this.test = Some(outcome);
                cx.notify();
            })
            .log_err();
        });
        self.test = Some(TestState::Running(task));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.save_task.is_some() {
            return;
        }
        self.settings_changed(cx);
        let name = Self::text(&self.name, cx).trim().to_string();
        let project = self.target_project();
        if name.is_empty() {
            return self.show_error(Some(Field::Name), "Enter a name".into(), cx);
        }
        if is_name_taken(
            self.store.read(cx).file(),
            project.as_deref(),
            &name,
            self.original.as_ref(),
        ) {
            return self.show_error(
                Some(Field::Name),
                "Another connection in this list has this name".into(),
                cx,
            );
        }
        match self.settings(cx) {
            Ok(Settings { config, password }) => {
                self.write(Some((project, config)), password, cx);
            }
            Err((field, message)) => self.show_error(Some(field), message, cx),
        }
    }

    fn write(
        &mut self,
        replacement: Option<(Option<PathBuf>, ConnectionConfig)>,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let change = ConnectionStore::change_connection(
            &self.store,
            self.original.clone(),
            replacement,
            password,
            cx,
        );
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let written = change.await;
            this.update(cx, |this, cx| {
                this.save_task = None;
                match written {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => this.show_error(None, error_message(&error).into(), cx),
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(original) = &self.original else {
            return;
        };
        let is_confirmed = confirm_removal(&original.name, window, cx);
        cx.spawn(async move |this, cx| {
            if is_confirmed.await {
                this.update(cx, |this, cx| this.write(None, None, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let is_on_field = self.focus_handle.is_focused(window)
            || self
                .inputs()
                .any(|input| input.focus_handle(cx).is_focused(window));
        if is_on_field {
            self.save(cx);
        } else {
            // Lets enter activate the focused button or toggle instead.
            cx.propagate();
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn focus_next_field(
        &mut self,
        _: &menu::SelectNext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_focus(Window::focus_next, window, cx);
    }

    fn focus_previous_field(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_focus(Window::focus_prev, window, cx);
    }

    fn move_focus(
        &self,
        step: fn(&mut Window, &mut App),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The window's tab stops include those behind the modal, which are stepped over.
        const MOST_TAB_STOPS: usize = 1000;
        for _ in 0..MOST_TAB_STOPS {
            step(window, cx);
            if self.focus_handle.contains_focused(window, cx) {
                return;
            }
        }
    }

    fn render_scope(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_1()
            .child(Label::new("Available in").size(LabelSize::Small))
            .map(|this| {
                if self.project.is_none() {
                    return this.child(Label::new("Every project"));
                }
                let mut tab_index = SCOPE_TAB_INDEX;
                let choice = |label: &'static str, is_in_project: bool| {
                    ToggleButtonSimple::new(
                        label,
                        cx.listener(move |this, _, _, cx| {
                            this.is_in_project = is_in_project;
                            this.settings_changed(cx);
                        }),
                    )
                };
                this.child(
                    ToggleButtonGroup::single_row(
                        "connection-scope",
                        [choice("This project", true), choice("Every project", false)],
                    )
                    .style(ToggleButtonGroupStyle::Outlined)
                    .selected_index(if self.is_in_project { 0 } else { 1 })
                    .tab_index(&mut tab_index),
                )
            })
    }

    fn render_colors(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = [None]
            .into_iter()
            .chain(ConnectionColor::ALL.map(Some))
            .zip(COLOR_TAB_INDEX..)
            .map(|(color, tab_index)| {
                let label = color.map_or("No color", ConnectionColor::label);
                let border_focused = cx.theme().colors().border_focused;
                let border = if color == self.color {
                    cx.theme().colors().text
                } else {
                    cx.theme().colors().border_transparent
                };
                let dot = div().size_3().rounded_full().map(|this| match color {
                    Some(color) => this.bg(connection_color(color, cx)),
                    None => this.border_1().border_color(cx.theme().colors().text_muted),
                });
                div()
                    .id(label)
                    .tab_index(tab_index)
                    .p_0p5()
                    .rounded_full()
                    .border_1()
                    .border_color(border)
                    .focus_visible(|style| style.border_color(border_focused))
                    .cursor_pointer()
                    .tooltip(Tooltip::text(label))
                    .child(dot)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.color = color;
                        this.settings_changed(cx);
                    }))
            })
            .collect::<Vec<_>>();
        v_flex()
            .gap_1()
            .child(Label::new("Color").size(LabelSize::Small))
            .child(h_flex().gap_1().children(choices))
    }

    fn render_status(&self) -> Option<Label> {
        if let Some(error) = self.error.as_ref().filter(|error| error.field.is_none()) {
            return Some(Label::new(error.message.clone()).color(Color::Error));
        }
        Some(match self.test.as_ref()? {
            TestState::Running(_) => Label::new("Connecting…").color(Color::Muted),
            TestState::Succeeded(elapsed) => {
                Label::new(format!("Connected in {} ms", elapsed.as_millis())).color(Color::Success)
            }
            TestState::Failed(message) => Label::new(message.clone()).color(Color::Error),
        })
    }

    fn render_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_saving = self.save_task.is_some();
        h_flex()
            .gap_2()
            .when(self.original.is_some(), |this| {
                this.child(
                    Button::new("remove-connection", "Remove")
                        .style(ButtonStyle::Outlined)
                        .color(Color::Error)
                        .tab_index(REMOVE_TAB_INDEX)
                        .disabled(is_saving)
                        .on_click(cx.listener(|this, _, window, cx| this.remove(window, cx))),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("test-connection", "Test Connection")
                    .style(ButtonStyle::Outlined)
                    .tab_index(TEST_TAB_INDEX)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.test_connection(&TestConnection, window, cx);
                    })),
            )
            .child(
                Button::new("cancel-connection", "Cancel")
                    .style(ButtonStyle::Outlined)
                    .tab_index(CANCEL_TAB_INDEX)
                    .disabled(is_saving)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            )
            .child(
                Button::new("save-connection", "Save")
                    .style(ButtonStyle::Filled)
                    .tab_index(SAVE_TAB_INDEX)
                    .disabled(is_saving)
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
    }
}

impl EventEmitter<DismissEvent> for ConnectionForm {}

impl Focusable for ConnectionForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl ModalView for ConnectionForm {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        // Closing the form would drop a write that is under way.
        DismissDecision::Dismiss(self.save_task.is_none())
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut kind_tab_index = KIND_TAB_INDEX;
        let kinds = KINDS.map(|kind| {
            ToggleButtonSimple::new(
                kind.label(),
                cx.listener(move |this, _, window, cx| this.choose_kind(kind, window, cx)),
            )
        });
        let selected_kind = KINDS.iter().position(|kind| *kind == self.kind);
        let title = if self.original.is_some() {
            "Edit Connection"
        } else {
            "Add Connection"
        };

        v_flex()
            .key_context("DatabaseConnectionForm")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(34.))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::focus_next_field))
            .on_action(cx.listener(Self::focus_previous_field))
            .on_action(cx.listener(Self::test_connection))
            .child(
                v_flex()
                    .id("connection-form-fields")
                    .tab_index(0)
                    .tab_group()
                    .tab_stop(false)
                    .p_3()
                    .gap_3()
                    .child(Headline::new(title).size(HeadlineSize::XSmall))
                    .child(
                        ToggleButtonGroup::single_row("database-kind", kinds)
                            .style(ToggleButtonGroupStyle::Outlined)
                            .selected_index(selected_kind.unwrap_or_default())
                            .tab_index(&mut kind_tab_index),
                    )
                    .child(self.name.clone())
                    .child(self.url.clone())
                    .when(self.kind == DatabaseKind::S3, |this| {
                        this.child(self.access_key_id.clone())
                            .child(self.secret_access_key.clone())
                    })
                    .when(uses_password(self.kind), |this| {
                        this.child(self.password.clone())
                    })
                    .when(self.kind == DatabaseKind::S3, |this| {
                        this.child(self.region.clone())
                            .child(self.endpoint.clone())
                            .child(self.profile.clone())
                            .child(
                                Label::new(
                                    "Leave the keys empty to use an AWS profile or the default \
                                     AWS credentials.",
                                )
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                    })
                    .child(self.render_scope(cx))
                    .child(self.render_colors(cx))
                    .child(
                        Switch::new("read-only", ToggleState::from(self.read_only))
                            .label("Read-only")
                            .label_position(SwitchLabelPosition::End)
                            .tab_index(READ_ONLY_TAB_INDEX)
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                this.read_only = state.selected();
                                this.settings_changed(cx);
                            })),
                    )
                    .child(
                        Switch::new("confirm-writes", ToggleState::from(self.confirm_writes))
                            .label("Ask before running writes")
                            .label_position(SwitchLabelPosition::End)
                            .tab_index(CONFIRM_WRITES_TAB_INDEX)
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                this.confirm_writes = state.selected();
                                this.settings_changed(cx);
                            })),
                    )
                    .children(self.render_status())
                    .child(self.render_buttons(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AddConnection, database_panel::DatabasePanel};
    use credentials_provider::{CredentialsProvider, test_support::FakeCredentialsProvider};
    use database_client::ConnectionsFile;
    use fs::Fs as _;
    use gpui::{
        AsyncApp, KeyUpEvent, Keystroke, TestAppContext, UpdateGlobal as _, VisualTestContext,
    };
    use project::{FakeFs, Project};
    use serde_json::json;
    use std::{future::Future, pin::Pin};
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    use crate::{
        DatabaseCredentialsProvider, connection_store::save_password,
        password_prompt::PasswordPrompt,
    };

    /// A keychain that can't be written to.
    struct UnavailableKeychain;

    impl CredentialsProvider for UnavailableKeychain {
        fn read_credentials<'a>(
            &'a self,
            _: &'a str,
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async { Ok(None) })
        }

        fn write_credentials<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a [u8],
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
            Box::pin(async { Err(anyhow::anyhow!("keyring unavailable")) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _: &'a str,
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct FormTest<'a> {
        workspace: Entity<Workspace>,
        panel: Entity<DatabasePanel>,
        fs: Arc<FakeFs>,
        credentials: Arc<FakeCredentialsProvider>,
        cx: &'a mut VisualTestContext,
    }

    impl FormTest<'_> {
        fn focus_panel(&mut self) {
            self.workspace.update_in(self.cx, |workspace, window, cx| {
                workspace.focus_panel::<DatabasePanel>(window, cx);
            });
            self.cx.run_until_parked();
        }

        fn form(&mut self) -> Option<Entity<ConnectionForm>> {
            self.cx.run_until_parked();
            self.workspace.read_with(self.cx, |workspace, cx| {
                workspace.active_modal::<ConnectionForm>(cx)
            })
        }

        fn open_form(&mut self) -> Entity<ConnectionForm> {
            self.form().expect("the connection form should be open")
        }

        fn add(&mut self) -> Entity<ConnectionForm> {
            self.cx.dispatch_action(AddConnection);
            self.open_form()
        }

        fn type_into(
            &mut self,
            field: impl Fn(&ConnectionForm) -> &Entity<InputField>,
            text: &str,
        ) {
            let form = self.open_form();
            form.update_in(self.cx, |form, window, cx| {
                ConnectionForm::set_text(field(form), text, window, cx);
            });
            self.cx.run_until_parked();
        }

        fn edit(&mut self, name: &str) -> Entity<ConnectionForm> {
            let id = ConnectionId {
                project: Some(PathBuf::from(path!("/code/shop"))),
                name: name.to_string().into(),
            };
            let store = self
                .panel
                .read_with(self.cx, |panel, _| panel.store().clone());
            let connection = store.read_with(self.cx, |store, _| store.connection(&id).cloned());
            assert!(connection.is_some(), "there is no connection {name:?}");
            self.workspace.update_in(self.cx, |workspace, window, cx| {
                ConnectionForm::open(store, connection, workspace, window, cx);
            });
            self.open_form()
        }

        fn save(&mut self) {
            let form = self.open_form();
            form.update(self.cx, |form, cx| form.save(cx));
            self.cx.run_until_parked();
        }

        fn error(&mut self) -> (Option<Field>, SharedString) {
            let form = self.open_form();
            form.read_with(self.cx, |form, _| {
                let error = form.error.as_ref().expect("there should be an error");
                (error.field, error.message.clone())
            })
        }

        async fn file_text(&mut self) -> String {
            self.fs
                .load(&paths::config_dir().join("databases.json"))
                .await
                .unwrap()
        }

        fn password(&self, url: &str) -> Option<String> {
            self.secret(&format!("zed-database:{url}"))
        }

        fn secret(&self, entry: &str) -> Option<String> {
            let state = self.credentials.state.lock();
            let password = state.keys.get(entry)?;
            String::from_utf8(password.clone()).ok()
        }

        async fn test_connection(&mut self) -> Result<(), SharedString> {
            let form = self.open_form();
            self.cx.dispatch_action(TestConnection);
            form.condition(self.cx, |form, _| {
                !matches!(form.test, Some(TestState::Running(_)))
            })
            .await;
            form.read_with(self.cx, |form, _| match &form.test {
                Some(TestState::Succeeded(_)) => Ok(()),
                Some(TestState::Failed(message)) => Err(message.clone()),
                _ => panic!("the connection was not tested"),
            })
        }
    }

    async fn setup(cx: &mut TestAppContext) -> FormTest<'_> {
        cx.executor().allow_parking();
        let credentials = Arc::new(FakeCredentialsProvider::default());
        cx.update(|cx| {
            AppState::test(cx);
            editor::init(cx);
            gpui_tokio::init(cx);
            cx.set_global(DatabaseCredentialsProvider(credentials.clone()));
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/code/shop"), json!({})).await;
        let project = Project::test(fs.clone(), [Path::new(path!("/code/shop"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let weak_workspace = workspace.downgrade();
        let panel = cx
            .update(|window, cx| {
                let window_cx = window.to_async(cx);
                cx.spawn(async move |_| DatabasePanel::load(weak_workspace, window_cx).await)
            })
            .await
            .unwrap();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });
        cx.run_until_parked();
        FormTest {
            workspace,
            panel,
            fs,
            credentials,
            cx,
        }
    }

    fn bind_vim_keys(cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            vim::init(cx);
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| settings.vim_mode = Some(true));
            });
            for keymap in ["keymaps/default-linux.json", "keymaps/vim.json"] {
                cx.bind_keys(
                    settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx).unwrap(),
                );
            }
        });
    }

    #[gpui::test]
    async fn test_adds_edits_and_removes_a_connection(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;

        test.add();
        test.type_into(|form| &form.name, "shop");
        test.type_into(|form| &form.url, "postgres://me:s%40cret@localhost/shop");
        test.save();
        assert!(test.form().is_none());

        let text = test.file_text().await;
        assert!(
            !text.contains("s%40cret") && !text.contains("s@cret"),
            "{text}"
        );
        assert!(text.starts_with("// Database connections."));
        let file = ConnectionsFile::parse(&text).unwrap();
        let connections = &file.projects[path!("/code/shop")];
        assert_eq!(connections[0].url, "postgres://me@localhost/shop");
        assert!(connections[0].read_only);
        assert_eq!(
            test.password("postgres://me@localhost/shop").as_deref(),
            Some("s@cret")
        );

        let id = ConnectionId {
            project: Some(PathBuf::from(path!("/code/shop"))),
            name: "shop".into(),
        };
        let connection = test.panel.read_with(test.cx, |panel, cx| {
            panel.store().read(cx).connection(&id).cloned()
        });
        let store = test
            .panel
            .read_with(test.cx, |panel, _| panel.store().clone());
        test.workspace.update_in(test.cx, |workspace, window, cx| {
            ConnectionForm::open(store, connection, workspace, window, cx);
        });
        test.type_into(|form| &form.name, "store");
        test.type_into(|form| &form.url, "postgres://me@elsewhere/shop");
        test.open_form().update(test.cx, |form, cx| {
            form.is_in_project = false;
            form.color = Some(ConnectionColor::Red);
            form.confirm_writes = true;
            form.settings_changed(cx);
        });
        test.save();
        assert!(test.form().is_none());

        let file = ConnectionsFile::parse(&test.file_text().await).unwrap();
        assert!(file.projects[path!("/code/shop")].is_empty());
        assert_eq!(file.connections[0].name, "store");
        assert_eq!(file.connections[0].color, Some(ConnectionColor::Red));
        assert!(file.connections[0].confirm_writes);
        // The password may belong to another server, so it doesn't follow the url, and the
        // old url that nothing uses any more loses it.
        assert_eq!(test.password("postgres://me@elsewhere/shop"), None);
        assert_eq!(test.password("postgres://me@localhost/shop"), None);

        // Removing needs a confirmation, and also forgets the password.
        test.credentials.state.lock().keys.insert(
            "zed-database:postgres://me@elsewhere/shop".into(),
            b"other".to_vec(),
        );
        test.cx.simulate_keystrokes("escape");
        test.focus_panel();
        bind_vim_keys(test.cx);
        test.cx.simulate_keystrokes("e");
        let form = test.open_form();
        form.update_in(test.cx, |form, window, cx| form.remove(window, cx));
        test.cx.run_until_parked();
        test.cx.simulate_prompt_answer("Cancel");
        assert!(test.form().is_some());
        form.update_in(test.cx, |form, window, cx| form.remove(window, cx));
        test.cx.run_until_parked();
        test.cx.simulate_prompt_answer("Remove");
        assert!(test.form().is_none());

        let file = ConnectionsFile::parse(&test.file_text().await).unwrap();
        assert!(file.connections.is_empty());
        assert_eq!(test.password("postgres://me@elsewhere/shop"), None);
    }

    #[gpui::test]
    async fn test_validates_the_form(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;

        test.add();
        test.save();
        assert_eq!(test.error().0, Some(Field::Name));

        test.type_into(|form| &form.name, "local");
        for url in ["redis://localhost", "postgres://me:pa/ss@localhost"] {
            test.type_into(|form| &form.url, url);
            test.save();
            let (field, message) = test.error();
            assert_eq!(field, Some(Field::Url));
            assert!(!message.contains("pa/ss"), "{message}");
        }

        test.type_into(|form| &form.url, "mongodb://localhost/app");
        test.type_into(|form| &form.password, "secret");
        test.save();
        assert_eq!(test.error().0, Some(Field::Password));

        test.type_into(|form| &form.url, "sqlite:app.db");
        test.save();
        assert!(test.form().is_none());
        assert!(test.credentials.state.lock().keys.is_empty());

        test.add();
        test.type_into(|form| &form.name, "local");
        test.type_into(|form| &form.url, "sqlite:other.db");
        test.save();
        assert_eq!(test.error().0, Some(Field::Name));

        // A file with an error is left alone, and the form stays open.
        let path = paths::config_dir().join("databases.json");
        test.fs
            .insert_file(&path, b"{ \"connections\": [".to_vec())
            .await;
        test.type_into(|form| &form.name, "other");
        test.save();
        let (field, message) = test.error();
        assert_eq!(field, None);
        assert!(message.contains("has an error"), "{message}");
        assert_eq!(test.file_text().await, "{ \"connections\": [");
    }

    #[gpui::test]
    async fn test_tests_connections(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        let database = tempfile::NamedTempFile::new().unwrap();

        test.add();
        test.type_into(
            |form| &form.url,
            &format!("sqlite:{}", database.path().display()),
        );
        assert_eq!(test.test_connection().await, Ok(()));
        let form = test.open_form();
        test.type_into(|form| &form.url, "sqlite:/nonexistent/directory/app.db");
        form.read_with(test.cx, |form, _| assert!(form.test.is_none()));
        assert!(test.test_connection().await.is_err());
        assert!(
            !test
                .fs
                .is_file(&paths::config_dir().join("databases.json"))
                .await
        );
    }

    const SECRET: &str = "very/Secret+key";
    const ENTRY: &str = "zed-database:s3://AKIAFIRST@http://localhost:9000";

    fn placeholder_is_keep(test: &mut FormTest) -> bool {
        let form = test.open_form();
        form.read_with(test.cx, |form, cx| form.keeps_saved_secret(cx))
    }

    #[gpui::test]
    async fn test_stores_s3_access_keys(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;

        for name in ["one", "two"] {
            test.add();
            test.type_into(|form| &form.name, name);
            test.type_into(|form| &form.url, "s3://bucket");
            test.type_into(|form| &form.access_key_id, " AKIAFIRST ");
            test.type_into(|form| &form.secret_access_key, &format!("  {SECRET} "));
            test.type_into(|form| &form.endpoint, "http://localhost:9000/");
            assert!(!placeholder_is_keep(&mut test));
            test.save();
            assert!(test.form().is_none());
        }
        let text = test.file_text().await;
        assert!(!text.contains(SECRET), "{text}");
        let file = ConnectionsFile::parse(&text).unwrap();
        let connection = &file.projects[path!("/code/shop")][0];
        assert_eq!(connection.access_key_id.as_deref(), Some("AKIAFIRST"));
        assert_eq!(credentials_url(connection), ENTRY);
        assert_eq!(test.secret(ENTRY).as_deref(), Some(SECRET));
        assert_eq!(test.credentials.state.lock().keys.len(), 1);

        // The stored secret is never shown, and belongs to one key id and endpoint.
        let form = test.edit("one");
        form.read_with(test.cx, |form, cx| {
            assert_eq!(ConnectionForm::text(&form.secret_access_key, cx), "");
            assert_eq!(ConnectionForm::text(&form.access_key_id, cx), "AKIAFIRST");
        });
        assert!(placeholder_is_keep(&mut test));
        test.type_into(|form| &form.url, "s3://other-bucket");
        assert!(placeholder_is_keep(&mut test));
        test.type_into(|form| &form.endpoint, "http://elsewhere:9000");
        assert!(!placeholder_is_keep(&mut test));
        test.type_into(|form| &form.endpoint, "http://localhost:9000");
        test.type_into(|form| &form.access_key_id, "AKIASECOND");
        assert!(!placeholder_is_keep(&mut test));
        test.type_into(|form| &form.secret_access_key, "second-secret");
        test.save();
        assert!(test.form().is_none());
        // The other connection still uses the first entry.
        assert_eq!(test.secret(ENTRY).as_deref(), Some(SECRET));

        test.edit("two");
        test.type_into(|form| &form.access_key_id, "AKIASECOND");
        test.save();
        assert!(test.form().is_none());
        assert_eq!(test.secret(ENTRY), None);
        assert_eq!(
            test.secret("zed-database:s3://AKIASECOND@http://localhost:9000")
                .as_deref(),
            Some("second-secret")
        );
        assert!(!test.file_text().await.contains("second-secret"));
    }

    #[gpui::test]
    async fn test_validates_s3_access_keys(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        test.add();
        test.type_into(|form| &form.name, "files");
        test.type_into(|form| &form.url, "s3://bucket");

        test.type_into(|form| &form.secret_access_key, SECRET);
        test.save();
        assert_eq!(
            test.error(),
            (
                Some(Field::AccessKeyId),
                "Enter the access key ID that belongs to this secret".into()
            )
        );

        test.type_into(|form| &form.access_key_id, "AKIAFIRST");
        test.type_into(|form| &form.profile, "work");
        test.save();
        assert_eq!(
            test.error(),
            (
                Some(Field::AccessKeyId),
                "Use either an access key or a profile".into()
            )
        );

        test.type_into(|form| &form.profile, "");
        test.type_into(|form| &form.access_key_id, " ASIAFIRST");
        test.save();
        let (field, message) = test.error();
        assert_eq!(field, Some(Field::AccessKeyId));
        assert!(message.starts_with("Temporary keys also need a session token."));

        test.type_into(|form| &form.url, "s3://AKIAFIRST:secret@bucket");
        test.save();
        assert_eq!(
            test.error(),
            (
                Some(Field::Url),
                "S3 urls can't contain credentials; use the access key fields".into()
            )
        );
        assert!(test.credentials.state.lock().keys.is_empty());
    }

    #[gpui::test]
    async fn test_s3_secrets_when_testing_and_connecting(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        test.add();
        test.type_into(|form| &form.name, "files");
        test.type_into(|form| &form.url, "s3://bucket");
        test.type_into(|form| &form.access_key_id, "AKIAFIRST");

        assert_eq!(
            test.test_connection().await,
            Err("this connection needs its secret access key".into())
        );
        test.credentials
            .assert_reads(&["zed-database:s3://AKIAFIRST@amazonaws.com"]);

        test.save();
        assert!(test.form().is_none());
        let store = test
            .panel
            .read_with(test.cx, |panel, _| panel.store().clone());
        let id = ConnectionId {
            project: Some(PathBuf::from(path!("/code/shop"))),
            name: "files".into(),
        };
        let weak_workspace = test.workspace.downgrade();
        let connecting = test
            .cx
            .update(|window, cx| ConnectionStore::client(&store, &id, weak_workspace, window, cx));
        let deadline = Instant::now() + Duration::from_secs(30);
        let title = loop {
            assert!(Instant::now() < deadline, "no secret was asked for");
            test.cx.run_until_parked();
            let title = test.workspace.read_with(test.cx, |workspace, cx| {
                workspace
                    .active_modal::<PasswordPrompt>(cx)
                    .map(|prompt| prompt.read(cx).title.clone())
            });
            if let Some(title) = title {
                break title;
            }
        };
        assert_eq!(title, "Secret access key for files");
        test.workspace.update_in(test.cx, |workspace, window, cx| {
            workspace.hide_modal(window, cx);
        });
        assert!(connecting.await.is_err());
    }

    #[gpui::test]
    async fn test_switching_kinds_drops_s3_fields(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        test.add();
        test.type_into(|form| &form.name, "shop");
        test.type_into(|form| &form.url, "s3://bucket");
        test.type_into(|form| &form.access_key_id, "AKIAFIRST");
        test.type_into(|form| &form.secret_access_key, SECRET);
        test.type_into(|form| &form.url, "postgres://me@localhost/shop");
        test.save();
        assert!(test.form().is_none());

        let text = test.file_text().await;
        assert!(
            !text.contains("AKIAFIRST") && !text.contains(SECRET),
            "{text}"
        );
        assert!(test.credentials.state.lock().keys.is_empty());
    }

    #[gpui::test]
    async fn test_unavailable_keychain(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        test.cx.update(|_, cx| {
            cx.set_global(DatabaseCredentialsProvider(Arc::new(UnavailableKeychain)));
        });
        test.add();
        test.type_into(|form| &form.name, "files");
        test.type_into(|form| &form.url, "s3://bucket");
        test.type_into(|form| &form.access_key_id, "AKIAFIRST");
        test.type_into(|form| &form.secret_access_key, SECRET);
        test.save();
        let (field, message) = test.error();
        assert_eq!(field, None);
        assert!(message.contains("system keychain"), "{message}");
        assert!(!message.contains(SECRET), "{message}");
        assert!(
            !test
                .fs
                .is_file(&paths::config_dir().join("databases.json"))
                .await
        );

        let config = ConnectionsFile::parse(
            r#"{ "connections": [{ "name": "a", "url": "postgres://me@localhost" }] }"#,
        )
        .unwrap()
        .connections
        .remove(0);
        let weak_workspace = test.workspace.downgrade();
        test.cx
            .spawn(|mut cx| async move {
                save_password(
                    &UnavailableKeychain,
                    &config,
                    SECRET,
                    &weak_workspace,
                    &mut cx,
                )
                .await;
            })
            .await;
        test.workspace.read_with(test.cx, |workspace, _| {
            assert_eq!(workspace.notification_ids().len(), 1);
        });
    }

    #[gpui::test]
    async fn test_vim_keys(cx: &mut TestAppContext) {
        let mut test = setup(cx).await;
        bind_vim_keys(test.cx);
        test.focus_panel();

        test.cx.simulate_keystrokes("a");
        let form = test.open_form();
        test.cx.simulate_keystrokes("j k tab");
        let is_focused = |input: fn(&ConnectionForm) -> &Entity<InputField>,
                          cx: &mut VisualTestContext| {
            form.update_in(cx, |form, window, cx| {
                input(form).focus_handle(cx).is_focused(window)
            })
        };
        assert!(is_focused(|form| &form.url, test.cx));
        test.cx.simulate_keystrokes("shift-tab");
        assert!(is_focused(|form| &form.name, test.cx));

        // Enter on a focused button presses it rather than saving.
        test.cx.simulate_keystrokes("shift-tab enter");
        test.cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        assert!(test.form().is_some());
        form.read_with(test.cx, |form, _| {
            assert_eq!(form.kind, DatabaseKind::S3);
            assert!(form.error.is_none());
        });
        test.cx.simulate_keystrokes("tab");
        assert!(is_focused(|form| &form.name, test.cx));

        form.read_with(test.cx, |form, cx| {
            assert_eq!(ConnectionForm::text(&form.name, cx), "jk");
        });

        test.type_into(|form| &form.url, "sqlite:/nonexistent/directory/app.db");
        test.cx.simulate_keystrokes("ctrl-t");
        form.read_with(test.cx, |form, _| assert!(form.test.is_some()));

        test.cx.simulate_keystrokes("enter");
        assert!(test.form().is_none());
        assert!(test.file_text().await.contains("\"jk\""));

        test.focus_panel();
        test.cx.simulate_keystrokes("e");
        assert!(test.form().is_some());
        test.cx.simulate_keystrokes("escape");
        assert!(test.form().is_none());
    }
}
