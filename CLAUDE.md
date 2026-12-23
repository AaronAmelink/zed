@AGENTS.md

# This fork

This is a personal fork of Zed (`AaronAmelink/zed`), periodically rebased on upstream `zed-industries/zed`. The rules in `AGENTS.md` are upstream's and still apply; the notes below are fork-specific.

## Fork features and where they live

`FORK_CHANGES.md` has the full list with settings, actions, keys and upstream hooks.

- Shared tab bar (`tab_bar.shared`, `workspace::CloseSplit`): `crates/workspace/src/shared_tabs.rs`, hooks in `pane.rs` / `workspace.rs`
- Lualine-style status line: `crates/vim/src/statusline.rs`, `crates/vim/src/mode_indicator.rs`
- Floating terminal reveal target: `crates/terminal_view/src/floating_terminal.rs`
- Separate config dir (`~/.config/zed-custom`): `CONFIG_DIR_NAME` in `crates/paths/src/paths.rs`
- AI status line segments: registry `crates/workspace/src/statusline_segments.rs`; segments in `crates/agent_ui/src/statusline_segment.rs`, `crates/edit_prediction_ui/src/statusline_segment.rs`, `crates/terminal_view/src/claude_code.rs`
- Floating agent overlay (`agent::ToggleFloatingAgent`): `crates/agent_ui/src/floating_agent.rs`
- `g @` operator (Claude Code terminal, else agent panel): `crates/vim/src/normal/send_to_agent.rs`, `crates/terminal_view/src/claude_code.rs`
- Agent review keys and cross-file hunk navigation: `crates/agent_ui/src/agent_diff.rs`, `assets/keymaps/vim.json`
- Tab markers for unreviewed edits: `crates/workspace/src/pending_edits.rs`, `crates/agent_ui/src/pending_edit_marker.rs`
- Flash jump: `crates/vim/src/flash.rs`
- Marks in the gutter (`vim.show_marks_in_gutter`, `m l`): `crates/vim/src/mark_gutter.rs`, `crates/editor/src/element/gutter_labels.rs`
- Register list and recent yanks: `crates/vim/src/register_list.rs`, `crates/vim/src/register_history.rs`
- File slots: `crates/file_slots/`
- Folder editor: `crates/folder_editor/`
- Database client: `crates/database_client/`, `crates/database_ui/`, keychain storage in `crates/zed_credentials_provider/src/database_credentials.rs`
- Claude Code session board, notifications and background start: `crates/terminal_view/src/claude_board.rs`, `claude_close.rs`, `claude_sessions.rs`, `claude_session_store.rs`, `claude_launch.rs`, `claude_notifications.rs`
- One Dark Pro theme: `assets/themes/one_dark_pro/`
- Project panel branch header: `crates/project_panel/src/project_panel.rs`
- Bundled Linux remote server: `crates/remote/src/transport.rs`, `script/bundle-mac`, `script/bundle-windows.ps1`
- Keybinding usage tracking (`zed::OpenKeybindingUsage`): `crates/zed/src/zed/keybinding_usage.rs`
- `open_locations` agent tool: `crates/agent/src/tools/open_locations_tool.rs`, `crates/agent_ui/src/open_locations.rs`
- Claude Code bridge (loopback TCP listener with a per-process token on all platforms; terminal env `ZED_CUSTOM_CLAUDE`, `ZED_CUSTOM_CLAUDE_ADDRESS`, `ZED_CUSTOM_CLAUDE_TOKEN`, `ZED_CUSTOM_CLAUDE_PROJECT`; `hook`/`open-locations` CLI subcommands, edit review, `claude_code::QuickPrompt`): `crates/cli/src/claude_bridge.rs`, `crates/zed/src/zed/claude_code_bridge.rs`, `crates/agent_ui/src/claude_code_review.rs`, `crates/terminal_view/src/claude_quick_prompt.rs` Env vars reach local terminals and WSL remote terminals with interop (explicit `/mnt/<drive>` CLI path); a Windows `wsl.exe` shell gets them through `WSLENV`. SSH/other remotes get none. The app maps `/mnt/<drive>/...` to `<DRIVE>:/...` for local projects (`terminal_path_to_project_path`); remote buffers are reloaded through `Project::reload_buffers`.
- Fork release builds: `.github/workflows/fork_release.yml`
- Auto-update from the fork's GitHub releases (`auto_update_repository`, dev channel, compares commit SHAs): `crates/auto_update/src/github_releases.rs`

## Keep upstream rebases cheap

- Put new fork behavior in new files; keep edits to upstream files (`pane.rs`, `workspace.rs`, `zed.rs`, settings content) as small hook points.
- Update `FORK_CHANGES.md` in the same commit whenever fork behaviour, settings, keys or upstream hooks change.
- One commit per feature or fix. Don't bundle unrelated changes (UI, CI, themes, remote) into one commit.

## Verifying changes

- Don't run tests or full builds locally; release builds happen in CI via `.github/workflows/fork_release.yml`. Compile-check only when asked: `cargo check --all-targets --features gpui_platform/runtime_shaders -p <crate>...` (the Command Line Tools have no Metal shader compiler, so `runtime_shaders` is required; cmake must be on PATH).
- Still write a `#[gpui::test]` for every behavior change or bug fix (see the existing tests in `shared_tabs.rs`), so CI or a later local run covers it.
- When not compiling, check signatures and imports by reading the source.
- For changes spanning several crates, plan first: list the upstream touch points before editing.

## Fork config

- The fork reads config from `~/.config/zed-custom` (`CONFIG_DIR_NAME` in `crates/paths/src/paths.rs`). Data dir is still shared with upstream Zed.
- Built-in agent skills live in `crates/agent_skills/builtin/` and are embedded at compile time; don't put fork skills in `~/.agents/skills`.
