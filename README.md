> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.
# Zed (personal fork)

This is an unofficial personal fork of [Zed](https://github.com/zed-industries/zed). It is not made, supported or endorsed by Zed Industries. Everything upstream Zed does still works; this page describes what the fork adds.

For the technical list of differences, see [FORK_CHANGES.md](./FORK_CHANGES.md).

## Contents

- [Install](#install)
- [Where configuration lives](#where-configuration-lives)
- Editing and navigation
  - [Flash jump](#flash-jump)
  - [Marks](#marks)
  - [Register list](#register-list)
  - [Floating terminal](#floating-terminal)
  - [Close a split](#close-a-split)
  - [Keybinding usage](#keybinding-usage)
- Files
  - [File slots](#file-slots)
  - [Folder editor](#folder-editor)
- Database
  - [Database connections](#database-connections)
  - [Queries](#queries)
  - [Query results](#query-results)
  - [Editing data](#editing-data)
  - [Exploring data](#exploring-data)
- Claude Code and AI
  - [Claude Code setup](#claude-code-setup)
  - [Quick prompt](#quick-prompt)
  - [Send code to Claude](#send-code-to-claude)
  - [Review edits](#review-edits)
  - [Find results in a multibuffer](#find-results-in-a-multibuffer)
  - [Claude session board](#claude-session-board)
  - [Floating agent panel](#floating-agent-panel)
- Appearance
  - [Status line](#status-line)
  - [Shared tab bar](#shared-tab-bar)
  - [Project panel branch header](#project-panel-branch-header)
  - [One Dark Pro theme](#one-dark-pro-theme)
- [Updates](#updates)
- [Licensing](#licensing)

Keys are the fork's defaults. "Vim" means the key needs vim mode (`"vim_mode": true`). Where macOS differs, both are given. Commands written like `file slots: pin file` are run from the command palette.

## Install

See [INSTALL.md](./INSTALL.md) for downloads, building on Linux and WSL. The app installs as **Zed Dev**, next to upstream Zed.

The config and plugin steps in that file use a private repository. You can skip them: the fork works without it, and [Claude Code setup](#claude-code-setup) shows how to set up the hooks yourself. The keys listed in INSTALL.md under "Using it" come from that private config, not from the fork's defaults.

## Where configuration lives

The fork reads `settings.json`, `keymap.json`, `tasks.json` and `databases.json` from its own directory, so upstream Zed's configuration is left alone.

| OS | Directory |
|---|---|
| macOS | `~/.config/zed-custom` |
| Linux | `$XDG_CONFIG_HOME/zed-custom`, usually `~/.config/zed-custom` |
| Windows | `%APPDATA%\zed-custom` |

The data directory (local history, the app's own database) is shared with upstream Zed.

## Editing and navigation

### Flash jump

Jump to any visible text by typing part of it and then a label, as in the Neovim plugin flash.nvim. Vim mode.

**Open:** there is no default key. Bind one in `keymap.json`. This example replaces vim's `s` and `shift-s`:

```json
[
  {
    "context": "vim_mode == normal || vim_mode == visual",
    "bindings": {
      "s": "vim::FlashJump",
      "shift-s": "vim::FlashJumpBackward"
    }
  }
]
```

| Key | What it does |
|---|---|
| typed characters | narrow the matches; labels appear after them |
| a label | jump to that match |
| `enter` | jump to the nearest match |
| `backspace` | remove a character; on an empty search, cancel |

`vim::FlashJumpBackward` only labels matches before the cursor.

**Setting:** the search is case sensitive unless `vim.use_smartcase_find` is on (default `false`) and you type no capitals.

```json
{ "vim": { "use_smartcase_find": true } }
```

**Limits:** only text on screen is searched.

### Marks

Letters of marks set with `m` are shown next to the line numbers, and a list of all marks is one key away. Vim mode.

| Key | What it does |
|---|---|
| `m` then a letter | set a mark; its letter appears in the gutter |
| `m l` | open the marks list |

**Command:** `:marks`.

When a line has several marks, the gutter shows one letter and a `+`; hover it to see all.

**Setting:** default `true`.

```json
{ "vim": { "show_marks_in_gutter": false } }
```

**Limits:** `l` can't be used as a mark name. A bookmark on the same line takes the gutter spot.

### Register list

A searchable list of vim registers and recent yanks, for when you want to paste something you copied a while ago. Vim mode.

**Open:** `:registers`, `:reg`, `:display` or `:di`. There is no default key; to add one:

```json
[
  {
    "context": "VimControl && vim_mode == normal && !menu",
    "bindings": { "space r": "vim::ToggleRegistersView" }
  }
]
```

| Key | What it does |
|---|---|
| typed text | filter by contents or by register name |
| `enter` | paste after the cursor |
| `shift-enter` | paste before the cursor |
| `escape` | close |

"Recent yanks" holds the last 10 different yanks. Pasting from insert mode inserts at the cursor, pasting over a visual selection replaces it, and `.` repeats the paste.

**Limits:** recent yanks are kept in memory only and are gone after a restart. Yanks larger than 1 MiB are not kept there.

### Floating terminal

Run a task in a terminal that floats over the editor, for short tools such as a Git interface.

**Open:** give a task `"reveal_target": "floating"` in `tasks.json`, then run it with `task: spawn`.

```json
[
  {
    "label": "lazygit",
    "command": "lazygit",
    "reveal_target": "floating",
    "hide": "never"
  }
]
```

With `"hide": "never"`, the floating terminal closes when the command succeeds and stays open when it fails.

**Limits:** each run opens a new terminal. It does not work in remote projects where the terminal panel is unavailable.

### Close a split

Close the current split and move its tabs to the neighbouring one, without closing files.

**Command:** `workspace: close split`. There is no default key; to add one:

```json
[
  {
    "context": "Workspace",
    "bindings": { "ctrl-alt-w": "workspace::CloseSplit" }
  }
]
```

### Keybinding usage

Counts which keybindings you use, and lists custom bindings you never use.

**Commands:** `zed: open keybinding usage`, `zed: reset keybinding usage`.

**Setting:** default `true`.

```json
{ "keybinding_usage_tracking": false }
```

Counts are stored in `keybinding_usage.json` in the data directory. Only key sequences that run a command are counted, never typed text.

## Files

### File slots

Pin up to nine files per project to number keys and switch between them directly.

| Do | Linux | Windows | macOS |
|---|---|---|---|
| Pin the current file | `alt-shift-p` | `shift-alt-p` | `alt-shift-p` |
| Open the slot list | `alt-shift-s` | `shift-alt-s` | `alt-shift-s` |
| Open slot 1 to 9 | `ctrl-1` to `ctrl-9` | `ctrl-1` to `ctrl-9` | `ctrl-alt-1` to `ctrl-alt-9` |

In the list:

| Key | With vim mode | What it does |
|---|---|---|
| `1` to `9` | | open that slot |
| `enter` | `l`, `o` | open the selected file |
| `delete`, `backspace` | `d d`, `x` | remove it; later files move up |
| `alt-up`, `alt-down` | `shift-k`, `shift-j` | reorder |
| `escape` | `q` | close |

**Commands:** `file slots: pin file`, `file slots: toggle list`.

Slots survive restarts and follow files that are renamed or moved in Zed. Files outside the project can be pinned too.

**Limits:** a folder must be open. Tabs without a file can't be pinned. No settings.

### Folder editor

Edit a directory listing as text to create, rename, move, copy and delete files, then review the changes before they happen.

**Open:** `alt-shift-n` (Windows `shift-alt-n`), or `-` in vim normal mode. **Command:** `folder editor: open folder`. It shows the current file's folder.

| Key | What it does |
|---|---|
| `ctrl-enter` (macOS `cmd-enter`); vim `enter` | open the entry under the cursor |
| `alt-up`; vim `-` | go to the parent folder |
| vim `c c`, `shift-s` | change a name |
| `ctrl-s` (macOS `cmd-s`); vim `:w` | review the changes |

In the review, `enter` applies and `escape` goes back; with vim mode also `y` applies and `n` or `q` goes back.

| To | Edit the listing like this |
|---|---|
| Rename | change the name |
| Move | change the name to a path such as `sub/name` or `../name`, or cut the line and paste it in another folder's listing in the same tab |
| Copy | duplicate the line |
| New file | add a line with its name |
| New folder | add a line ending in `/` |
| Delete | delete the line; the item goes to the trash |

`folder editor: discard changes` throws away pending edits.

**Limits:** nothing is applied by autosave. Deleting is always a move to the trash. Read-only and collaboration projects are not supported. Names containing line breaks are not listed. If an operation fails partway, the message says how many changes were applied and the rest stay in the editor. No settings.

## Database

### Database connections

Browse and query PostgreSQL, MySQL (and MariaDB), SQLite, MongoDB and S3 from a side panel.

**Open:** the database icon in the side dock, or `database: toggle focus`.

**Add a connection:**

1. Run `database: add connection`, or press the add button in the panel.
2. Pick the kind, then enter a name and URL. Leave the password out of the URL and type it in the password field.
3. For S3, the URL is `s3://bucket/prefix`, or `s3://` to list all buckets. Then either enter an access key ID and secret access key, or name an AWS profile. Leave both empty to use the default AWS credentials.
4. Choose whether the connection is available in this project or every project. Optionally pick a color.
5. Keep **Read-only** on unless you need to write. Use **Test Connection** (`ctrl-t`, macOS `cmd-t`), then **Save**.

Secrets are stored in the system keychain.

You can also edit `databases.json` directly (`database: edit connections`):

```json
{
  "connections": [
    { "name": "local", "url": "postgres://app@localhost:5432/shop" },
    {
      "name": "production",
      "url": "postgres://app@db.example.com/shop",
      "read_only": false,
      "confirm_writes": true,
      "color": "red"
    },
    {
      "name": "reports",
      "url": "s3://example-bucket/reports",
      "region": "eu-west-1",
      "profile": "work"
    }
  ],
  "projects": {
    "~/code/shop": [{ "name": "app data", "url": "sqlite:data/app.db" }]
  }
}
```

| Field | Default | Meaning |
|---|---|---|
| `name`, `url` | | required |
| `read_only` | `true` | the database session refuses writes |
| `confirm_writes` | `false` | ask before every write |
| `color` | | `red`, `orange`, `yellow`, `green`, `blue` or `purple` |
| `access_key_id`, `region`, `endpoint`, `profile` | | S3 only |

For a production database, keep `read_only` on. If you must write, set a `color` and `confirm_writes`. On a writable connection Zed always asks before `DELETE` or `UPDATE` without `WHERE`, `TRUNCATE` and `DROP`.

Panel keys (vim mode):

| Key | What it does |
|---|---|
| `j`, `k`, `g g`, `shift-g` | move |
| `h`, `l` | collapse, expand (also `left`, `right`) |
| `n` | new query |
| `o` | open query |
| `/` | open a table |
| `g s` | table structure |
| `a`, `e`, `shift-e` | add connection, edit connection, edit `databases.json` |
| `r`, `x` | refresh, disconnect |

Right-click a connection, table or object for the same actions.

**Limits:** temporary AWS keys (starting with `ASIA`) are not accepted as access keys; use an AWS profile. S3 can only be browsed, and only text objects open, read-only, up to the first 1 MiB. Windows limits a stored secret to 2560 bytes. Special characters in URLs must be percent-encoded.

### Queries

Each connection has its own query tabs. Their text is saved automatically.

**Open:** `database: new query`, or `ctrl-alt-n` (macOS `cmd-alt-n`) in the database panel, a query or results. On macOS in the results grid, that key adds a row instead.

| Key | With vim mode | What it does |
|---|---|---|
| `ctrl-enter` (macOS `cmd-enter`) | `enter` in normal or visual mode | run the selection, or the statement at the cursor |
| `ctrl-.` (macOS `cmd-.`) | `ctrl-c` | cancel a running query |
| `alt-shift-h` (macOS `cmd-alt-shift-h`) | `g shift-h` | query history |

**Commands:** `database: new query`, `database: open query`, `database: open saved query`, `database: open table`, `database: run query`, `database: cancel query`, `database: open query history`, `database: disconnect`.

Table and column names autocomplete. History keeps the last 1,000 statements per connection; picking one inserts it without running it. MongoDB queries are JSON commands:

```json
{ "find": "orders", "filter": { "status": "open" } }
```

**Parameters:** write `:name` in SQL and Zed asks for each value (text, number, boolean or NULL) before running. Values are remembered until you quit.

**Limits:** parameters are not available for MongoDB.

### Query results

Results are a grid that you can read with the mouse or, in vim mode, move around like a text buffer.

**Setting:** where results open. `"new_tab"` (default), `"split_down"` or `"split_right"`.

```json
{ "database": { "results_location": "split_down" } }
```

Up to 1,000 rows are loaded; **Load more** fetches the next 1,000.

With the mouse: drag to select cells, click a row number to select the row (`shift`-click extends), drag a column divider to resize it, double-click a divider to fit it, and right-click a header to sort. Selecting numbers shows their count, sum and average in the status bar.

| Do | Linux, Windows | macOS | Vim mode |
|---|---|---|---|
| Move | arrows | arrows | `h` `j` `k` `l`, `w`, `b`, `0`, `$`, `g g`, `shift-g`, `ctrl-u`, `ctrl-d` |
| Select | `shift`-arrows | `shift`-arrows | `v`, `shift-v` |
| Copy cells | `ctrl-c` | `cmd-c` | `y w`, or `y` on a selection |
| Copy rows | `ctrl-shift-c` | `cmd-shift-c` | `y y`, `shift-y` |
| Search | `ctrl-f` | `cmd-f` | `/`, then `n`, `shift-n`; `*` searches for the cell's value |
| Refresh | `f5`, `ctrl-shift-r` | `f5`, `cmd-shift-r` | `shift-r` |
| Load more | `ctrl-alt-m` | `cmd-alt-m` | `g m` |
| Export to a file | `ctrl-alt-e` | `cmd-alt-e` | `g e` |
| Copy as | `ctrl-alt-y` | `cmd-alt-y` | `g y` |
| View a long value | | | `shift-k` |
| Widen, narrow, fit, fit all | | | `>`, `<`, `=`, `g =` |
| Show the query | | | `g q` |

Copied cells are CSV without a header. NULL is an empty field and an empty string is `""`. A single cell is copied as plain text. Export and copy as offer CSV, JSON and, for SQL databases, INSERT statements.

**Limits:** search, sort and "Filter by This Value" work on the loaded rows only. To filter on the server, see [Exploring data](#exploring-data).

### Editing data

Change cells, add and delete rows, then review the SQL before anything is written. The connection needs `"read_only": false`.

1. Edit: double-click a cell, or use the keys below. Changes are only staged.
2. Save with `ctrl-s` (macOS `cmd-s`), vim `: w enter`, or the **Save** button.
3. Read the statements and press **Apply**, or **Back**.

| Do | Linux, Windows | macOS | Vim mode |
|---|---|---|---|
| Edit a cell | `enter`, `f2` | `enter`, `f2` | `i`, `a` |
| Replace a cell | | | `r`, `c w` |
| Replace a row | | | `c c` |
| Edit in a window | `shift-enter` | `shift-enter` | `g i` |
| Clear cells | | | `x`, `shift-d` |
| Set NULL while editing | `ctrl-shift-delete` | `cmd-shift-delete` | |
| Add or subtract 1 | | | `ctrl-a`, `ctrl-x` |
| Paste | `ctrl-v` | `cmd-v` | `p` |
| New row | `insert` | `cmd-alt-n` | `o` |
| Duplicate row | `ctrl-d` | `cmd-d` | `y p` |
| Delete rows | `delete` | `delete`, `backspace` | `d d`, `d j`, `d k` |
| Undo | `ctrl-z` | `cmd-z` | `u` |
| Redo | `ctrl-shift-z`, `ctrl-y` | `cmd-shift-z` | `ctrl-r` |
| Discard all changes | `ctrl-shift-delete` | `cmd-shift-backspace` | `g shift-u` |
| Repeat the last change | | | `.` |

In vim mode, `ctrl-d` pages down and `ctrl-v` starts a selection, so use `y p` and `p`. While typing in a cell, `enter` keeps the value, `tab` and `shift-tab` move to the next or previous cell, and `escape` cancels (in vim mode `escape` keeps the value and `ctrl-c` cancels).

There is also a toolbar, a right-click menu and a **+ New row** line under the grid. PostgreSQL enums and booleans and MySQL enums are picked from a list.

**Limits:** only results from a single table or collection can be edited, and rows are matched by primary key (MongoDB: `_id`).

### Exploring data

| Do | Key (vim mode) | Command |
|---|---|---|
| Filter rows on the server with a WHERE condition or a MongoDB filter document | `f` | `database: filter rows` |
| Show the query plan | | `database: explain query` |
| Follow a foreign key | `g d` (also `f12`) | `database: follow foreign key` |
| List rows that reference this row | `g r` | `database: show referencing rows` |
| Show a table's structure and definition | `g s` | `database: show table structure` |
| Pin results to compare against | | `database: pin results` |
| Compare with the pinned results | | `database: compare with pinned` |
| Hide or show unchanged rows | | `database: toggle unchanged rows` |

In the structure view, `tab` and `shift-tab` change section.

**Limits:**

- Filtering works on a `SELECT` from one table without `GROUP BY`, `DISTINCT`, `UNION` or aggregates, and on a MongoDB `find`.
- Explain takes a single statement. It does not work for MongoDB or for statements with parameters.
- Following and listing references uses foreign keys, so it needs a SQL database.
- Comparison covers loaded rows only, between results of the same connection.
- S3 has none of these.

## Claude Code and AI

### Claude Code setup

The features below work with [Claude Code](https://docs.claude.com/en/docs/claude-code) running in a Zed terminal. Zed recognizes a terminal that runs `claude`.

**The "Claude Code" task.** The quick prompt and session board can start Claude for you. They use your task labelled `Claude Code`, or else a task whose command is `claude`, or else plain `claude`. To define it and give it a key:

1. Add to `tasks.json`:

   ```json
   [{ "label": "Claude Code", "command": "claude", "reveal_target": "center" }]
   ```

2. Add to `keymap.json`:

   ```json
   [
     {
       "context": "VimControl && vim_mode == normal",
       "bindings": { "space a c": ["task::Spawn", { "task_name": "Claude Code" }] }
     }
   ]
   ```

**Hooks (optional).** Hooks let Zed show Claude's edits for review and what each session is doing.

1. For edit review, add this to `~/.claude/settings.json`. Skip this step if you installed the plugin from INSTALL.md.

   ```json
   {
     "hooks": {
       "PreToolUse": [
         {
           "matcher": "Edit|Write|MultiEdit",
           "hooks": [
             {
               "type": "command",
               "command": "if [ -n \"$ZED_CUSTOM_CLAUDE\" ]; then \"$ZED_CUSTOM_CLAUDE\" hook; fi; exit 0",
               "timeout": 5
             }
           ]
         }
       ],
       "PostToolUse": [
         {
           "matcher": "Edit|Write|MultiEdit",
           "hooks": [
             {
               "type": "command",
               "command": "if [ -n \"$ZED_CUSTOM_CLAUDE\" ]; then \"$ZED_CUSTOM_CLAUDE\" hook; fi; exit 0",
               "timeout": 5
             }
           ]
         }
       ]
     }
   }
   ```

2. For session activity, open the [session board](#claude-session-board), press **Copy hook settings** and merge the result into the same file. Keep the entries from step 1.

The hooks do nothing outside Zed. They work in local projects and in WSL projects with interop enabled, not over SSH.

### Quick prompt

Send Claude a request without leaving the file you are in.

**Open:** `ctrl-alt-c` (macOS `cmd-alt-c`). **Command:** `claude code: quick prompt`.

| Key | What it does |
|---|---|
| `enter` | send |
| `escape` | cancel |

The selection, or the whole file if nothing is selected, is attached. If a Claude Code session is running, the text is sent there and you stay where you are. If none is running, one starts in the background, and a message with a **Show** button appears. If Zed can't tell whether the session is still running, it puts the text in the terminal and asks you to press `enter` there.

**Limits:** starting Claude with a prompt does not work when the task's shell is nushell, rc, xonsh or elvish. Some panels already use these keys for something else, such as copying a path.

### Send code to Claude

Put a reference to some lines into Claude's prompt, to ask about them. Vim mode.

| Key | What it does |
|---|---|
| `g @` then a motion or text object | send those lines |
| `g @ g @` | send the current line |
| `g @` on a visual selection | send the selection |

With a Claude Code terminal open, `@path (lines A-B)` is typed into it, not submitted, and the terminal gets focus. Without one, the selection is added to the agent panel.

### Review edits

Edits by Claude Code (with the hooks above) or Zed's agent can be kept or rejected hunk by hunk. Tabs with unreviewed edits get a marker, and the status line shows how many files are waiting.

| Key (vim mode) | What it does |
|---|---|
| `] h`, `] c` | next change, across files |
| `[ h`, `[ c` | previous change |
| `d u` | keep the hunk |
| `d p`, `d r` | reject the hunk |
| `d shift-u` | keep all |
| `d shift-p` | reject all |

**Limits:** edits Claude makes through shell commands are not tracked. In a WSL project, a second edit to a file you have not reviewed yet may not show as reviewable.

### Find results in a multibuffer

Ask "find X" and the matching places open in Zed as one multibuffer. Zed's agent does this with its `open_locations` tool, which is on by default in the built-in profiles; two built-in skills, `find-locations` and `change-type`, are included.

Claude Code can do the same from a Zed terminal by running:

```sh
"$ZED_CUSTOM_CLAUDE" open-locations --title "Usages" src/main.rs:10-20 src/lib.rs:5
```

### Claude session board

One tab listing your Claude Code sessions, grouped into "Waiting for you", "Working" and "Idle".

**Open:** `alt-shift-j` (Windows `shift-alt-j`). **Command:** `claude code: toggle board`. Press it again to go back.

| Key | With vim mode | What it does |
|---|---|---|
| `up`, `down` | `j`, `k`, `g g`, `shift-g` | move |
| `enter` | `o`, `l` | go to the session |
| `f5` | `r` | refresh |
| | `q` | close |

It lists sessions in Zed terminals, background sessions (opened with `claude attach`) and sessions on the hosts of your open projects. With no sessions, it offers a **Start Claude Code** button.

When a session starts waiting for you and you are not looking at it, a desktop notification appears; clicking it opens the session.

**Setting:** default `true`.

```json
{ "claude_code": { "notify_when_waiting": false } }
```

**Limits:** sessions running outside Zed are listed but can't be jumped to, and are only noticed while the board is visible. Tool activity needs the hooks.

### Floating agent panel

Show Zed's agent conversation in an overlay, with the current selection inserted.

**Open:** `ctrl-alt-q` (macOS `cmd-alt-q`). **Command:** `agent: toggle floating agent`. The same key closes it; `escape` also does when the message box is empty and nothing is generating.

## Appearance

### Status line

A lualine-style status line replaces the vim mode indicator.

- Left: mode, Git branch, file name, pending keys.
- Right: errors and warnings in this file, AI status, position in the file and line and column, time.

Click the AI parts: "Agent" toggles the agent panel, "Predict" opens the edit prediction menu, and "Claude working" or "Claude needs you" shows the Claude terminal.

It uses Powerline and Nerd Font symbols, so set a [Nerd Font](https://www.nerdfonts.com) if you see empty boxes. No settings.

### Shared tab bar

One tab bar above all splits, listing every open file once, like Neovim's bufferline. Picking a tab shows it in the focused split; closing it closes it in every split.

**Setting:** default `false`. Needs the tab bar to be shown.

```json
{ "tab_bar": { "shared": true } }
```

### Project panel branch header

The top of the project panel shows the current Git branch, or the short commit hash when detached. Click it to switch branches.

### One Dark Pro theme

A port of the onedarkpro.nvim theme. It is not the default.

```json
{ "theme": "One Dark Pro" }
```

## Updates

The macOS (Apple Silicon) and Windows (x86_64) release builds check this fork's GitHub releases every hour and update when a release was built from a different commit. You can also run **Check for Updates**. Linux builds are updated by pulling and building again.

Those release builds include the Linux remote server, so SSH and WSL projects work with them.

| Setting | Default | Meaning |
|---|---|---|
| `auto_update` | `true` | check automatically |
| `auto_update_repository` | `"AaronAmelink/zed"` | where to look; must be a public repository |

```json
{ "auto_update": false }
```

## Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).
