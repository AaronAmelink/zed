use crate::{
    TerminalView,
    claude_code::{CLAUDE_CODE_COMMAND, CLAUDE_CODE_LABEL, is_claude_code_command_word},
    terminal_panel::{TerminalPanel, prepare_task_for_spawn},
};
use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext as _, AsyncWindowContext, Bounds, Context, Entity, Task, WeakEntity, Window,
    font, px, size,
};
use project::{Project, TaskSourceKind};
use settings::Settings as _;
use task::{
    RevealStrategy, RevealTarget, Shell, ShellBuilder, ShellKind, SpawnInTerminal, TaskContext,
    TaskTemplate,
};
use terminal::{MouseInputMode, TaskStatus, TerminalBounds, terminal_settings::TerminalSettings};
use theme_settings::ThemeSettings;
use ui::rems;
use util::ResultExt as _;
use workspace::{Pane, Workspace};
use zed_actions::claude_code::NewSession;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(start_new_session);
    })
    .detach();
}

fn start_new_session(
    _: &mut Workspace,
    _: &NewSession,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let start = start_claude_code(cx.weak_entity(), None, RevealStrategy::Always, window, cx);
    cx.spawn(async move |workspace, cx| {
        if let Err(error) = start.await {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_error(format!("Could not start Claude Code: {error:#}"), cx)
                })
                .log_err();
        }
    })
    .detach();
}

/// Starts a new Claude Code session in a center terminal, optionally with a
/// first prompt. `RevealStrategy::Always` shows the terminal, unless a modal
/// is open, which keeps the focus; anything else leaves the user where they are.
pub(crate) fn start_claude_code(
    workspace: WeakEntity<Workspace>,
    prompt: Option<String>,
    reveal: RevealStrategy,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<Entity<TerminalView>>> {
    window.spawn(cx, async move |cx| {
        let mut spawn = claude_code_spawn(&workspace, prompt.as_deref(), cx).await?;
        let panel = workspace.update(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))?;
        if let Some(panel) = &panel {
            spawn.full_label = panel.update(cx, |panel, cx| {
                unused_task_label(panel, &spawn.full_label, cx)
            });
        }
        if reveal != RevealStrategy::Always {
            return spawn_in_background(&workspace, spawn, cx).await;
        }
        let panel = panel.context("the terminal panel is not available")?;
        let terminal = panel
            .update_in(cx, |panel, window, cx| panel.spawn_task(&spawn, window, cx))?
            .await?;
        workspace
            .update(cx, |workspace, cx| {
                workspace
                    .items_of_type::<TerminalView>(cx)
                    .find(|view| view.read(cx).terminal.entity_id() == terminal.entity_id())
            })?
            .context("the new terminal was closed")
    })
}

/// Spawning the user's own Claude Code task reuses the newest terminal with
/// the task's full label. A session next to a running one gets a label of its
/// own, so that the task keeps going to the first.
fn unused_task_label(panel: &TerminalPanel, label: &str, cx: &mut App) -> String {
    let mut candidate = label.to_string();
    let mut number = 1;
    while is_task_running(panel, &candidate, cx) {
        number += 1;
        candidate = format!("{label} {number}");
    }
    candidate
}

fn is_task_running(panel: &TerminalPanel, label: &str, cx: &mut App) -> bool {
    panel
        .terminals_for_task(label, cx)
        .iter()
        .any(|(_, _, view)| {
            view.read(cx)
                .terminal
                .read(cx)
                .task()
                .is_some_and(|task| task.status == TaskStatus::Running)
        })
}

/// The terminal panel activates the terminals it spawns, so this adds the tab
/// itself.
async fn spawn_in_background(
    workspace: &WeakEntity<Workspace>,
    spawn: SpawnInTerminal,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<TerminalView>> {
    let creating = workspace.update(cx, |workspace, cx| {
        let project = workspace.project().read(cx);
        anyhow::ensure!(!project.is_via_collab(), "cannot spawn tasks as a guest");
        anyhow::ensure!(
            project.supports_terminal(cx),
            "terminal not yet supported for remote projects"
        );
        let shell = shell_for_spawn(&spawn, project, cx);
        let spawn = prepare_task_for_spawn(&spawn, &shell, project.path_style(cx).is_windows());
        Ok(workspace
            .project()
            .update(cx, |project, cx| project.create_terminal_task(spawn, cx)))
    })??;
    let terminal = creating.await?;
    workspace.update_in(cx, |workspace, window, cx| {
        let pane = workspace.active_pane().clone();
        // A terminal gets its size when it is first drawn, which this one
        // may not be for a long time.
        let bounds = terminal_bounds_in(workspace, &pane, window, cx);
        terminal.update(cx, |terminal, cx| {
            terminal.set_size(bounds);
            terminal.sync(MouseInputMode::LocalSelection, window, cx);
        });
        let view = cx.new(|cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.weak_handle(),
                workspace.database_id(),
                workspace.project().downgrade(),
                window,
                cx,
            )
        });
        pane.update(cx, |pane, cx| {
            pane.add_item_inner(
                Box::new(view.clone()),
                false,
                false,
                false,
                None,
                window,
                cx,
            )
        });
        view
    })
}

/// What a terminal shown in this pane would measure, roughly.
fn terminal_bounds_in(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    window: &Window,
    cx: &App,
) -> TerminalBounds {
    let terminal_settings = TerminalSettings::get_global(cx);
    let theme_settings = ThemeSettings::get_global(cx);
    let font_family = terminal_settings.font_family.as_ref().map_or_else(
        || theme_settings.buffer_font.family.clone(),
        |font_family| font_family.0.clone().into(),
    );
    let font_size = terminal_settings.font_size.map_or_else(
        || theme_settings.buffer_font_size(cx),
        |font_size| theme_settings::adjusted_font_size(font_size, cx),
    );
    let text_system = window.text_system();
    let font_id = text_system.resolve_font(&font(font_family));
    let cell_width = text_system
        .em_advance(font_id, font_size)
        .unwrap_or_else(|_| text_system.em_layout_width(font_id, font_size))
        .max(px(1.));
    let line_height = font_size * terminal_settings.line_height.value();
    let pane_size = workspace
        .bounding_box_for_pane(pane)
        .map_or_else(|| window.viewport_size(), |bounds| bounds.size);
    let tab_bar_height = rems(2.).to_pixels(window.rem_size());
    TerminalBounds::new(
        line_height,
        cell_width,
        Bounds {
            origin: Default::default(),
            size: size(
                pane_size.width - cell_width,
                (pane_size.height - tab_bar_height).max(line_height),
            ),
        },
    )
}

/// The same choice of shell as `TerminalPanel::spawn_task`.
fn shell_for_spawn(spawn: &SpawnInTerminal, project: &Project, cx: &App) -> Shell {
    let remote_shell = project
        .remote_client()
        .and_then(|remote_client| remote_client.read(cx).shell());
    match remote_shell {
        Some(remote_shell) if spawn.shell == Shell::System => Shell::Program(remote_shell),
        _ => spawn.shell.clone(),
    }
}

/// The user's Claude Code task, or a built-in one, with the prompt as its last
/// argument. It is never recorded in the task history, so that rerunning the
/// user's task doesn't send the prompt again.
async fn claude_code_spawn(
    workspace: &WeakEntity<Workspace>,
    prompt: Option<&str>,
    cx: &mut AsyncWindowContext,
) -> Result<SpawnInTerminal> {
    let contexts = workspace
        .update_in(cx, |workspace, window, cx| {
            anyhow::ensure!(
                workspace.can_schedule_tasks(cx),
                "the remote project is not connected"
            );
            Ok(tasks_ui::task_contexts(workspace, window, cx))
        })??
        .await;
    let listed_tasks = workspace.update(cx, |workspace, cx| {
        let task_store = workspace.project().read(cx).task_store().read(cx);
        task_store.task_inventory().map(|inventory| {
            inventory
                .read(cx)
                .list_tasks(None, None, contexts.worktree(), cx)
        })
    })?;
    let tasks = match listed_tasks {
        Some(listed_tasks) => listed_tasks.await,
        None => Vec::new(),
    };

    let default_context = TaskContext::default();
    let (source, template, context) = match pick_claude_code_task(tasks) {
        Some((source, template)) => {
            let context = contexts.context_for_task(&source, &template);
            (source, template, context)
        }
        None => {
            let project_context = contexts
                .worktree()
                .and_then(|worktree_id| contexts.task_context_for_worktree_id(worktree_id));
            (TaskSourceKind::UserInput, built_in_task(), project_context)
        }
    };
    let mut spawn = template
        .resolve_task(&source.to_id_base(), context.unwrap_or(&default_context))
        .with_context(|| format!("the task \"{}\" could not be resolved", template.label))?
        .resolved;

    spawn.reveal = RevealStrategy::Always;
    spawn.reveal_target = RevealTarget::Center;
    spawn.use_new_terminal = true;
    spawn.allow_concurrent_runs = true;
    // The button reruns from the task history, which this run is not part of.
    spawn.show_rerun = false;

    if let Some(prompt) = prompt {
        let shell_kind = workspace.update(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            let shell = shell_for_spawn(&spawn, project, cx);
            ShellBuilder::new(&shell, project.path_style(cx).is_windows()).kind()
        })?;
        let quoted_prompt = quote_prompt(prompt, shell_kind)?;
        spawn.args.extend(["--".to_string(), quoted_prompt]);
    }
    Ok(spawn)
}

fn pick_claude_code_task(
    mut tasks: Vec<(TaskSourceKind, TaskTemplate)>,
) -> Option<(TaskSourceKind, TaskTemplate)> {
    let index = tasks
        .iter()
        .position(|(_, template)| template.label.eq_ignore_ascii_case(CLAUDE_CODE_LABEL))
        .or_else(|| {
            tasks
                .iter()
                .position(|(_, template)| is_claude_code_command_word(&template.command))
        })?;
    Some(tasks.swap_remove(index))
}

fn built_in_task() -> TaskTemplate {
    TaskTemplate {
        label: CLAUDE_CODE_LABEL.to_string(),
        command: CLAUDE_CODE_COMMAND.to_string(),
        ..TaskTemplate::default()
    }
}

/// Spawning a task joins its arguments into the shell's command line as they
/// are, so the prompt has to arrive here already quoted for that shell.
fn quote_prompt(prompt: &str, shell_kind: ShellKind) -> Result<String> {
    match shell_kind {
        ShellKind::Posix | ShellKind::Fish | ShellKind::Csh | ShellKind::Tcsh => shell_kind
            .try_quote(prompt)
            .map(|quoted| quoted.into_owned())
            .context("the prompt contains a NUL byte"),
        ShellKind::PowerShell | ShellKind::Pwsh => quote_for_powershell(prompt, shell_kind),
        ShellKind::Cmd => Ok(quote_for_cmd(prompt)),
        ShellKind::Nushell | ShellKind::Rc | ShellKind::Xonsh | ShellKind::Elvish => {
            anyhow::bail!("a prompt can't be passed safely to the {shell_kind} shell")
        }
    }
}

fn quote_for_powershell(prompt: &str, shell_kind: ShellKind) -> Result<String> {
    let quoted = shell_kind
        .try_quote(prompt)
        .context("the prompt could not be quoted")?;
    let mut literal = if quoted.starts_with('\'') {
        quoted.into_owned()
    } else {
        format!("'{quoted}'")
    };
    // PowerShell also ends a literal at typographic single quotes. Spelling them
    // as character codes survives a second round of quoting, which venv
    // activation adds.
    let typographic_quotes = ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];
    if literal.contains(typographic_quotes) {
        for quote in typographic_quotes {
            literal = literal.replace(quote, &format!("' + [char]{} + '", u32::from(quote)));
        }
        literal = format!("({literal})");
    }
    Ok(literal)
}

/// Unlike `ShellKind::quote_cmd`, writes a double quote as `""`: `claude` may be
/// a batch file, whose second parse would see the text after `\"` as unquoted.
fn quote_for_cmd(prompt: &str) -> String {
    let mut argument = String::from("\"");
    let mut backslashes = 0;
    for character in prompt.chars() {
        if character == '\\' {
            backslashes += 1;
        } else {
            if character == '"' {
                argument.extend(std::iter::repeat_n('\\', backslashes));
                argument.push('"');
            }
            backslashes = 0;
        }
        argument.push(character);
    }
    argument.extend(std::iter::repeat_n('\\', backslashes));
    argument.push('"');

    let mut escaped = String::new();
    for character in argument.chars() {
        match character {
            '^' | '"' | '<' | '>' | '&' | '|' | '(' | ')' => {
                escaped.push('^');
                escaped.push(character);
            }
            // Expands to a single `%` without letting `%NAME%` form.
            '%' => escaped.push_str("%%cd:~,%"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::init_test_with_window;
    use gpui::TestAppContext;
    use pretty_assertions::assert_eq;
    use project::{Project, WorktreeId, task_store::TaskSettingsLocation};
    use serde_json::json;
    use settings::SettingsLocation;
    use std::path::{Path, PathBuf};
    use util::{path, rel_path::RelPath};
    use workspace::MultiWorkspace;

    const AWKWARD_PROMPTS: &[&str] = &[
        "fix the tests",
        "say \"hi\" and 'bye'",
        "$HOME ${HOME} $(id) `id`; echo pwned && exit",
        "%PATH% & echo ^ | more > out",
        "--dangerously-skip-permissions",
        "-p",
        "Grüße, äöü ß",
        "a\\' b\\\\ c\\",
        "it’s ‘quoted’; id",
        "=ls ~ * ? # ! {a,b}",
    ];

    pub(crate) async fn init_claude_workspace(
        cx: &mut TestAppContext,
        with_terminal_panel: bool,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::claude_code::init);
        let (project, workspace, window_handle) = init_test_with_window(cx).await;
        if with_terminal_panel {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                        workspace.add_panel(panel, window, cx);
                    })
                })
                .unwrap();
        }
        (project, workspace, window_handle)
    }

    pub(crate) fn set_tasks(
        project: &Entity<Project>,
        location: TaskSettingsLocation<'_>,
        tasks: serde_json::Value,
        cx: &mut TestAppContext,
    ) {
        let inventory = project.read_with(cx, |project, cx| {
            project
                .task_store()
                .read(cx)
                .task_inventory()
                .cloned()
                .unwrap()
        });
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(location, Some(&tasks.to_string()))
                .unwrap();
        });
    }

    pub(crate) fn set_global_tasks(
        project: &Entity<Project>,
        tasks: serde_json::Value,
        cx: &mut TestAppContext,
    ) {
        let location = TaskSettingsLocation::Global(Path::new(path!("/zed-config/tasks.json")));
        set_tasks(project, location, tasks, cx);
    }

    pub(crate) async fn resolve_spawn(
        workspace: &Entity<Workspace>,
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        prompt: Option<&'static str>,
        cx: &mut TestAppContext,
    ) -> SpawnInTerminal {
        let workspace = workspace.downgrade();
        window_handle
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    claude_code_spawn(&workspace, prompt, cx).await
                })
            })
            .unwrap()
            .await
            .unwrap()
    }

    fn system_quoted(prompt: &str) -> String {
        quote_prompt(prompt, ShellKind::system()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn test_prompt_reaches_posix_shells_as_one_argument() {
        for shell in ["/bin/sh", "bash"] {
            for prompt in AWKWARD_PROMPTS {
                let task = SpawnInTerminal {
                    command: Some("printf".into()),
                    args: vec![
                        "'<%s>'".into(),
                        "--".into(),
                        quote_prompt(prompt, ShellKind::Posix).unwrap(),
                    ],
                    ..SpawnInTerminal::default()
                };
                let prepared = prepare_task_for_spawn(&task, &Shell::Program(shell.into()), false);
                let mut command = util::command::new_command(prepared.command.unwrap());
                command
                    .args(prepared.args)
                    .env("HOME", "/nonexistent")
                    .env_remove("ENV")
                    .stdin(util::command::Stdio::null());
                let output = futures::executor::block_on(command.output()).unwrap();
                // An interactive shell may print a greeting of its own first.
                let printed = String::from_utf8_lossy(&output.stdout);
                assert!(
                    printed.ends_with(&format!("<--><{prompt}>")),
                    "{shell}: {printed}"
                );
            }
        }
    }

    #[test]
    fn test_prompt_quoting_for_windows_shells() {
        let cases = [
            (ShellKind::PowerShell, "-p", "'-p'"),
            (ShellKind::PowerShell, "$HOME `id`;", "'$HOME `id`;'"),
            (ShellKind::PowerShell, "say \"hi\"", r#"'say \"hi\"'"#),
            (ShellKind::PowerShell, "it's", "'it''s'"),
            (ShellKind::PowerShell, "it’s", "('it' + [char]8217 + 's')"),
            (ShellKind::Pwsh, "say \"hi\"", r#"'say "hi"'"#),
            (ShellKind::Pwsh, "%PATH% Grüße", "'%PATH% Grüße'"),
            (ShellKind::Pwsh, "‘a", "('' + [char]8216 + 'a')"),
            (ShellKind::Cmd, "-p Grüße", r#"^"-p Grüße^""#),
            (ShellKind::Cmd, "%PATH%", r#"^"%%cd:~,%PATH%%cd:~,%^""#),
            (ShellKind::Cmd, r#"a "b" & c"#, r#"^"a ^"^"b^"^" ^& c^""#),
            (ShellKind::Cmd, r#"x\" y\"#, r#"^"x\\^"^" y\\^""#),
            (ShellKind::Cmd, "$HOME", r#"^"$HOME^""#),
        ];
        for (shell_kind, prompt, expected) in cases {
            assert_eq!(
                quote_prompt(prompt, shell_kind).unwrap(),
                expected,
                "{shell_kind}: {prompt}"
            );
        }
        assert!(quote_prompt("$x", ShellKind::Nushell).is_err());
    }

    #[test]
    fn test_spawning_leaves_the_quoted_prompt_alone() {
        for program in ["powershell.exe", "pwsh.exe", "cmd.exe"] {
            let shell = Shell::Program(program.into());
            let shell_kind = ShellKind::new(program, true);
            for prompt in AWKWARD_PROMPTS {
                let quoted = quote_prompt(prompt, shell_kind).unwrap();
                let task = SpawnInTerminal {
                    command: Some("claude".into()),
                    args: vec!["--".into(), quoted.clone()],
                    ..SpawnInTerminal::default()
                };
                let prepared = prepare_task_for_spawn(&task, &shell, true);
                let command_line = format!("claude -- {quoted}");
                assert_eq!(prepared.args, shell_kind.args_for_shell(true, command_line));
            }
        }
    }

    pub(crate) async fn add_project_worktree(
        project: &Entity<Project>,
        tree: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> WorktreeId {
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.as_fake().insert_tree(path!("/project"), tree).await;
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/project"), true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        worktree.read_with(cx, |worktree, _| worktree.id())
    }

    #[gpui::test]
    async fn test_built_in_task(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        add_project_worktree(&project, json!({}), cx).await;

        let spawn = resolve_spawn(&workspace, window_handle, Some("fix it"), cx).await;
        assert_eq!(spawn.label, "Claude Code");
        assert_eq!(spawn.command.as_deref(), Some("claude"));
        assert_eq!(spawn.args, ["--".to_string(), system_quoted("fix it")]);
        assert_eq!(spawn.cwd, Some(PathBuf::from(path!("/project"))));
        assert_eq!(spawn.reveal_target, RevealTarget::Center);
        assert!(spawn.allow_concurrent_runs && spawn.use_new_terminal);

        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.args, Vec::<String>::new());
    }

    #[gpui::test]
    async fn test_new_sessions_leave_the_first_to_the_task(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, true).await;
        // `cat` waits for input, so the tasks keep running.
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "cat" }]),
            cx,
        );
        for _ in 0..3 {
            let start = window_handle
                .update(cx, |_, window, cx| {
                    start_claude_code(
                        workspace.downgrade(),
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
                .unwrap();
            start.await.unwrap();
        }

        let labels = cx.read(|cx| {
            workspace
                .read(cx)
                .items_of_type::<TerminalView>(cx)
                .map(|view| {
                    let terminal = view.read(cx).terminal.read(cx);
                    terminal.task().unwrap().spawned_task.full_label.clone()
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(labels, ["Claude Code", "Claude Code 2", "Claude Code 3"]);
    }

    #[gpui::test]
    async fn test_the_task_shows_its_running_session(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, true).await;
        // `cat` waits for input, so the task keeps running.
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "cat" }]),
            cx,
        );
        let mut task = resolve_spawn(&workspace, window_handle, None, cx).await;
        task.use_new_terminal = false;
        task.allow_concurrent_runs = false;

        let mut terminals = Vec::new();
        for _ in 0..2 {
            let spawn = window_handle
                .update(cx, |_, window, cx| {
                    let panel = workspace.read(cx).panel::<TerminalPanel>(cx).unwrap();
                    panel.update(cx, |panel, cx| panel.spawn_task(&task, window, cx))
                })
                .unwrap();
            terminals.push(spawn.await.unwrap().entity_id());
        }

        assert_eq!(terminals[0], terminals[1]);
        let shown = cx.read(|cx| {
            workspace
                .read(cx)
                .items_of_type::<TerminalView>(cx)
                .map(|view| view.read(cx).terminal.entity_id())
                .collect::<Vec<_>>()
        });
        assert_eq!(shown, [terminals[0]]);
    }

    #[gpui::test]
    async fn test_task_from_tasks_json(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        let worktree_id = add_project_worktree(&project, json!({}), cx).await;
        set_global_tasks(
            &project,
            json!([
                { "label": "build", "command": "make" },
                {
                    "label": "Claude Code",
                    "command": "my-claude",
                    "args": ["--model", "opus"],
                    "env": { "CLAUDE_TEST": "1" },
                    "cwd": "$ZED_WORKTREE_ROOT/sub",
                    "shell": { "program": "bash" },
                    "reveal_target": "dock",
                },
            ]),
            cx,
        );

        let spawn = resolve_spawn(&workspace, window_handle, Some("fix $HOME"), cx).await;
        assert_eq!(spawn.command.as_deref(), Some("my-claude"));
        assert_eq!(spawn.args, ["--model", "opus", "--", "'fix $HOME'"]);
        assert_eq!(spawn.env.get("CLAUDE_TEST").map(String::as_str), Some("1"));
        assert_eq!(spawn.cwd, Some(PathBuf::from(path!("/project/sub"))));
        assert_eq!(spawn.shell, Shell::Program("bash".into()));
        assert_eq!(spawn.reveal_target, RevealTarget::Center);

        // A project task with the command `claude` counts too, but the label wins.
        let project_tasks = TaskSettingsLocation::Worktree(SettingsLocation {
            worktree_id,
            path: RelPath::empty(),
        });
        set_tasks(
            &project,
            project_tasks,
            json!([{ "label": "assistant", "command": "claude", "args": ["--verbose"] }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("my-claude"));

        set_global_tasks(&project, json!([]), cx);
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("claude"));
        assert_eq!(spawn.args, ["--verbose"]);
    }
}
