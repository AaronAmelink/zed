# Fork changes

What this fork changes compared with upstream `zed-industries/zed`. Usage is described in [README.md](./README.md). Update this file in the same commit whenever fork behaviour, settings, keys or upstream hooks change.

Upstream base: `424843ec7fd80495be12ed3d7daaa4f4dbc4dacf`.

Full difference, with `origin` pointing at `zed-industries/zed`:

```sh
git diff $(git merge-base origin/main main)..main
```

Vim keys are in `assets/keymaps/vim.json`; other keys are in `assets/keymaps/default-{linux,macos,windows}.json`.

## Editing and navigation

### Flash jump

- Behaviour: type a pattern, jump by label; visible text only.
- Actions: `vim::FlashJump`, `vim::FlashJumpBackward`, `vim::FlashBackspace`. Uses `vim.use_smartcase_find`.
- Keys: none for the jump actions; `backspace` while jumping.
- Files: `crates/vim/src/flash.rs`.

### Marks in the gutter

- Behaviour: letter marks are shown beside line numbers; `m l` opens the marks list, so `l` is not a mark name.
- Settings: `vim.show_marks_in_gutter` (`true`).
- Actions: `vim::ToggleMarksView`.
- Keys: `m l`.
- Files: `crates/vim/src/mark_gutter.rs`, `crates/editor/src/element/gutter_labels.rs`, `crates/vim/src/state.rs`.

### Register list

- Behaviour: filterable register picker that pastes; keeps the last 10 yanks in memory; pasted entries can be repeated with `.`.
- Actions: `vim::ToggleRegistersView` (`:registers`, `:reg`, `:display`, `:di`).
- Keys: `shift-enter` pastes before; no key opens it.
- Files: `crates/vim/src/register_list.rs`, `crates/vim/src/register_history.rs`, `crates/vim/src/normal/paste.rs`.

### Vim `:w` in custom views

`:w` without a file name dispatches `workspace::Save`, so database results and the folder editor receive it. File: `crates/vim/src/command.rs`.

### Floating terminal

- Behaviour: tasks can open in an overlay; `"hide": "never"` becomes close on success.
- Settings: task field `"reveal_target": "floating"`.
- Files: `crates/terminal_view/src/floating_terminal.rs`, `crates/zed_actions/src/lib.rs`, `crates/terminal_view/src/terminal_panel.rs`.

### Close split

- Actions: `workspace::CloseSplit` (no default key). Moves the split's tabs to a neighbour and keeps that neighbour's active tab.
- Files: `crates/workspace/src/shared_tabs.rs`, `crates/workspace/src/pane.rs`.

### Keybinding usage

- Behaviour: counts key sequences that resolve to actions, stored in `keybinding_usage.json` in the data directory.
- Settings: `keybinding_usage_tracking` (`true`).
- Actions: `zed::OpenKeybindingUsage`, `zed::ResetKeybindingUsage`.
- Files: `crates/zed/src/zed/keybinding_usage.rs`.

## Files

### File slots

- Behaviour: nine slots per project (host and first worktree), stored in the app database, following renames.
- Actions: `file_slots::PinFile`, `file_slots::ToggleList`, `file_slots::OpenSlot`, `file_slots::RemoveSlot`, `file_slots::MoveSlotUp`, `file_slots::MoveSlotDown`.
- Keys: `alt-shift-p`, `alt-shift-s` (Windows `shift-alt-p`, `shift-alt-s`); `ctrl-1` to `ctrl-9` (macOS `ctrl-alt-1` to `ctrl-alt-9`); list keys in context `FileSlotList`.
- Files: `crates/file_slots/`.

### Folder editor

- Behaviour: a directory listing edited as text, applied after a review. Deletes go to the trash.
- Actions: `folder_editor::OpenFolder`, `folder_editor::OpenEntry`, `folder_editor::OpenParent`, `folder_editor::ChangeName`, `folder_editor::DiscardChanges`, `folder_editor::Backspace`.
- Keys: `alt-shift-n` (Windows `shift-alt-n`), vim `-`; in the editor `ctrl-enter` (macOS `cmd-enter`), `alt-up`, vim `enter`, `-`, `c c`, `shift-s`; review `j`, `k`, `y`, `n`, `q`.
- Files: `crates/folder_editor/`.

## Database

- Behaviour: side panel for PostgreSQL, MySQL, MariaDB, SQLite, MongoDB and S3; query tabs; editable results; structure, references, filter, explain, parameters, pin and compare. Connections are read-only unless configured otherwise.
- Settings: `database.results_location` (`"new_tab"`, `"split_down"`, `"split_right"`). Connections are in `databases.json` in the config directory.
- Stored data: query text in `database_queries/` in the data directory, history in the app database, secrets in the system keychain on every release channel. Entries in the old development credentials file are moved to the keychain.
- Actions (namespace `database`): `ToggleFocus`, `AddConnection`, `EditConnection`, `EditConnections`, `TestConnection`, `ExpandSelectedEntry`, `CollapseSelectedEntry`, `Refresh`, `Disconnect`, `NewQuery`, `OpenQuery`, `OpenSavedQuery`, `OpenTable`, `RunQuery`, `CancelQuery`, `ExplainQuery`, `OpenQueryHistory`, `ShowQuery`, `RefreshResults`, `LoadMoreRows`, `FilterRows`, `ViewCell`, `ExportResults`, `CopyResultsAs`, `EditCell`, `EditCellAtStart`, `EditCellAtEnd`, `EditFirstCell`, `EditLastCell`, `ReplaceCell`, `ReplaceRow`, `EditCellInWindow`, `SaveNull`, `ClearCells`, `IncrementCell`, `DecrementCell`, `PasteCells`, `CopyCells`, `CopyRows`, `CopyRowsTo`, `NewRow`, `OpenRow`, `DuplicateRow`, `DeleteRows`, `DeleteRowsTo`, `UndoChange`, `RedoChange`, `RepeatLastChange`, `DiscardChanges`, `ToggleVisualMode`, `ToggleVisualLineMode`, `SwapSelectionCorner`, `NextCell`, `PreviousCell`, `PushCount`, `ClearCount`, `SearchForCell`, `FollowForeignKey`, `ShowReferencingRows`, `ShowTableStructure`, `NextStructureSection`, `PreviousStructureSection`, `ScrollStructurePageDown`, `ScrollStructurePageUp`, `PinResults`, `CompareWithPinned`, `ToggleUnchangedRows`.
- Keys: contexts `DatabasePanel`, `DatabaseQuery`, `DatabaseResults`, `DatabaseCellInput`, `DatabaseCellEditor`, `DatabaseConnectionForm`, `DatabaseValueViewer`, `DatabaseTableStructure`, `DatabaseComparison`, `DatabaseChangeReview`, `DatabaseExportFormat`. The main ones are listed in the README. On macOS `cmd-alt-n` is `NewRow` in the results grid and `NewQuery` elsewhere in database views.
- Files: `crates/database_client/` (drivers, SQL handling), `crates/database_ui/` (panel and views), `crates/zed_credentials_provider/src/database_credentials.rs`.
- Grid support used by it: `crates/tabular_data_preview/src/table_view/`, `crates/ui/src/components/data_table/fit_handles.rs` (column resizing and cell selection, which also affect the CSV preview).

## Claude Code and AI

### Claude Code bridge

- Behaviour: terminals get `ZED_CUSTOM_CLAUDE`, `ZED_CUSTOM_CLAUDE_ADDRESS`, `ZED_CUSTOM_CLAUDE_TOKEN` and `ZED_CUSTOM_CLAUDE_PROJECT`; the CLI's `hook` and `open-locations` subcommands talk to the app over a loopback TCP listener with a per-process token. Local terminals and WSL with interop; no SSH.
- Files: `crates/cli/src/claude_bridge.rs`, `crates/cli/src/cli.rs`, `crates/zed/src/zed/claude_code_bridge.rs`, `crates/terminal/src/terminal.rs`, `crates/project/src/terminals.rs`, `crates/util/src/paths.rs` (WSL path mapping).

### Edit review

- Behaviour: edits by Claude Code and the Zed agent can be kept or rejected per hunk, across files; tabs with unreviewed edits get a marker.
- Actions: `agent::Keep`, `agent::Reject`, `agent::KeepAll`, `agent::RejectAll`, `agent::GoToNextAgentHunk`, `agent::GoToPreviousAgentHunk`.
- Keys: vim `d u`, `d p`, `d r`, `d shift-u`, `d shift-p`, `] h`, `] c`, `[ h`, `[ c`.
- Files: `crates/agent_ui/src/claude_code_review.rs`, `crates/agent_ui/src/agent_diff.rs`, `crates/agent_ui/src/pending_edit_marker.rs`, `crates/workspace/src/pending_edits.rs`, `crates/action_log/src/action_log.rs`.

### Quick prompt and task launch

- Behaviour: the quick prompt sends to a running Claude Code session, or starts one in the background with the text as its prompt. `claude_code::NewSession` (`:claude new session`) always starts another session in a new tab; the user's `Claude Code` task keeps using the first, and shows it instead of restarting it while it is running.
- Actions: `claude_code::QuickPrompt`, `claude_code::NewSession`.
- Keys: `ctrl-alt-c` (macOS `cmd-alt-c`).
- Files: `crates/terminal_view/src/claude_quick_prompt.rs`, `crates/terminal_view/src/claude_launch.rs`, `crates/terminal_view/src/claude_code.rs`, `crates/workspace/src/claude_code_target.rs`.

### Send to agent operator

- Actions: `vim::PushSendToAgent`, `vim::SendToAgent`.
- Keys: vim `g @`.
- Files: `crates/vim/src/normal/send_to_agent.rs`.

### Session board and notifications

- Behaviour: a tab listing sessions from `claude agents --json`, Zed terminals and hook events; desktop notification when a session waits for you. Sessions are polled only while the board is visible. Closing a background session runs `claude rm`, which keeps the conversation; closing one in a Zed terminal closes that terminal. Sessions in terminals outside Zed can't be closed from the board.
- Settings: `claude_code.notify_when_waiting` (`true`).
- Actions: `claude_code::ToggleBoard`, `claude_code::OpenSession`, `claude_code::CloseSession`, `claude_code::RefreshBoard`.
- Keys: `alt-shift-j` (Windows `shift-alt-j`); in the board `enter`, `up`, `down`, `f5`, `delete` (macOS also `backspace`), vim `j`, `k`, `g g`, `shift-g`, `o`, `l`, `r`, `d d`, `q`.
- Files: `crates/terminal_view/src/claude_board.rs`, `claude_close.rs`, `claude_sessions.rs`, `claude_session_store.rs`, `claude_jump.rs`, `claude_notifications.rs`.

### Finding code

- Behaviour: the `open_locations` agent tool and CLI subcommand open a set of locations in a multibuffer. Built-in skills `find-locations` and `change-type`.
- Files: `crates/agent/src/tools/open_locations_tool.rs`, `crates/agent_ui/src/open_locations.rs`, `crates/agent_skills/builtin/`.

### Floating agent panel

- Actions: `agent::ToggleFloatingAgent`.
- Keys: `ctrl-alt-q` (macOS `cmd-alt-q`).
- Files: `crates/agent_ui/src/floating_agent.rs`.

## Appearance

### Status line

- Behaviour: replaces the vim mode indicator with mode, branch, file and pending keys on the left, and diagnostics, AI segments, position and clock on the right.
- Files: `crates/vim/src/statusline.rs`, `crates/vim/src/mode_indicator.rs`, `crates/workspace/src/statusline_segments.rs`, `crates/agent_ui/src/statusline_segment.rs`, `crates/edit_prediction_ui/src/statusline_segment.rs`, `crates/terminal_view/src/claude_code.rs`.

### Shared tab bar

- Settings: `tab_bar.shared` (`false`).
- Files: `crates/workspace/src/shared_tabs.rs`.

### Project panel branch header

- Behaviour: current branch or short commit at the top; click to switch.
- Files: `crates/project_panel/src/project_panel.rs`.

### One Dark Pro

- Files: `assets/themes/one_dark_pro/one_dark_pro.json`, `assets/themes/LICENSES`.

## Updates, releases and config

- Config directory is `zed-custom`; the data directory is shared with upstream. File: `crates/paths/src/paths.rs`.
- Dev-channel builds on macOS (Apple Silicon) and Windows (x86_64) update from the `latest-macos` and `latest-windows` releases by comparing commit SHAs. Settings: `auto_update_repository` (`"AaronAmelink/zed"`). File: `crates/auto_update/src/github_releases.rs`.
- Releases are built by the manually started `.github/workflows/fork_release.yml`. macOS builds are ad-hoc signed; Windows builds are unsigned.
- Release builds bundle the Linux remote server, so remote projects work with dev builds. Files: `crates/remote/src/transport.rs` and `transport/{docker,ssh,wsl}.rs`, `script/bundle-mac`, `script/bundle-windows.ps1`, `crates/zed/resources/windows/zed.iss`.
- Repository files: `CLAUDE.md`, `INSTALL.md`, `.claude/settings.json`.

## Changed upstream files

Small hooks that can conflict in a merge.

| File | Hook |
|---|---|
| `crates/workspace/src/pane.rs`, `workspace.rs`, `workspace_settings.rs` | shared tab bar, close split, pending-edit markers, new workspace modules |
| `crates/zed/src/zed.rs`, `main.rs`, `Cargo.toml` | register status line, database panel, file slots, folder editor, bridge, keybinding usage |
| `crates/zed_actions/src/lib.rs` | new actions and the floating reveal target |
| `crates/vim/src/vim.rs`, `state.rs`, `command.rs`, `normal.rs`, `normal/paste.rs`, `helix.rs`, `mode_indicator.rs`, `test.rs` | flash jump, send to agent, marks, register list (moved out of `state.rs`), `:w`, status line |
| `crates/editor/src/editor.rs`, `element.rs`, `display_map.rs`, `navigation.rs` | gutter labels for addons, flash highlight |
| `crates/terminal/src/terminal.rs`, `crates/project/src/terminals.rs` | bridge environment and session detection |
| `crates/terminal_view/src/terminal_view.rs`, `terminal_panel.rs`, `Cargo.toml` | Claude Code features, floating terminal |
| `crates/agent_ui/src/agent_ui.rs`, `agent_panel.rs`, `agent_diff.rs` (large changes), `conversation_view.rs`, `conversation_view/thread_view.rs` | review, markers, floating agent, status segment, open locations |
| `crates/agent/src/thread.rs`, `tools.rs`, `crates/agent_skills/agent_skills.rs`, `crates/action_log/src/action_log.rs` | `open_locations` tool, built-in skills, tracking edits made on disk |
| `crates/edit_prediction_ui/src/edit_prediction_ui.rs` | status segment |
| `crates/project_panel/src/project_panel.rs` | branch header |
| `crates/auto_update/src/auto_update.rs` | GitHub release source |
| `crates/cli/src/cli.rs`, `main.rs`, `Cargo.toml` | bridge subcommands and protocol |
| `crates/remote/src/transport.rs`, `transport/docker.rs`, `ssh.rs`, `wsl.rs` | bundled remote server, WSL bridge |
| `crates/tabular_data_preview/`, `crates/ui/src/components/data_table.rs` | column resizing, cell selection, events used by database results |
| `crates/zed_credentials_provider/src/zed_credentials_provider.rs`, `Cargo.toml` | keychain for database secrets |
| `crates/settings_content/src/`, `crates/settings/src/vscode_import.rs`, `crates/settings_ui/src/page_data.rs`, `pages/tool_permissions_setup.rs` | new settings and their UI |
| `crates/paths/src/paths.rs`, `crates/util/src/paths.rs` | config directory, WSL paths |
| `assets/keymaps/*.json`, `assets/settings/default.json`, `assets/themes/LICENSES` | keys, defaults, theme license |
| `Cargo.toml`, `Cargo.lock`, `script/bundle-mac`, `script/bundle-windows.ps1`, `crates/zed/resources/windows/zed.iss` | new crates and dependencies, packaging |
| `README.md` | replaced with the fork's |

## Changed defaults

- Config directory: `zed-custom` instead of `zed`.
- Vim mode indicator: replaced by the status line.
- Agent profiles: `open_locations` is enabled.
- New settings and their defaults: `keybinding_usage_tracking` `true`, `tab_bar.shared` `false`, `database.results_location` `"new_tab"`, `auto_update_repository` `"AaronAmelink/zed"`, `claude_code.notify_when_waiting` `true`, `vim.show_marks_in_gutter` `true`.
- New default vim keys that take over key sequences: `g @`, `-` (normal mode), `m l`; in agent diffs `d u`, `d p`, `d r`, `d shift-u`, `d shift-p`.
- `:w` without a file name runs `workspace::Save`.
- Database secrets use the system keychain, also in development builds.
