# Installing this Zed fork

This fork installs as **Zed Dev** next to upstream Zed. It reads its config from its own `zed-custom` directory, so upstream Zed's settings are untouched. Most of the AI tooling targets Claude Code running in a Zed terminal tab.

Setup has three parts:

1. Install the editor.
2. Clone your config.
3. Install the Claude Code plugin wherever you run `claude`.

## 1. Install the editor

### macOS (Apple Silicon)

1. Download `Zed-aarch64.dmg` from the [`latest-macos` release](https://github.com/AaronAmelink/zed/releases/tag/latest-macos).
2. Open it and drag **Zed Dev** into Applications.
3. The build is ad-hoc signed. Clear the quarantine flag once:

   ```sh
   xattr -dr com.apple.quarantine "/Applications/Zed Dev.app"
   ```

4. Optional: to get the `zed` command, run **cli: Install CLI Binary** from the command palette.

The app updates itself from the `latest-macos` release (see [Updates](#updates)).

### Windows (needed for WSL)

1. Download `Zed-x86_64.exe` from the [`latest-windows` release](https://github.com/AaronAmelink/zed/releases/tag/latest-windows) and run it.
2. The installer is unsigned, so SmartScreen warns on first run. Choose **More info → Run anyway**.

The app updates itself from the `latest-windows` release.

### Linux

There is no Linux release build, so build from source:

```sh
git clone https://github.com/AaronAmelink/zed.git
cd zed
./script/linux          # installs build dependencies
./script/install-linux  # builds and installs into ~/.local (zed at ~/.local/bin/zed)
```

Linux builds don't auto-update. To update, `git pull` and run `./script/install-linux` again.

## 2. Clone your config

The fork reads settings, keymap, tasks and agent rules from the `custom` branch of `zed-config`, cloned into its config directory:

| OS | Config directory |
|---|---|
| macOS | `~/.config/zed-custom` |
| Linux | `$XDG_CONFIG_HOME/zed-custom` (usually `~/.config/zed-custom`) |
| Windows | `%APPDATA%\zed-custom` |

macOS and Linux:

```sh
git clone --branch custom git@github.com:AaronAmelink/zed-config.git ~/.config/zed-custom
```

Windows (PowerShell):

```powershell
git clone --branch custom git@github.com:AaronAmelink/zed-config.git "$env:APPDATA\zed-custom"
```

Restart Zed Dev after cloning. To update the config later, run `git pull` in that directory.

## 3. Install the Claude Code plugin

The plugin provides three things:

- the read-only `find` subagent;
- the `change-type` and `find-locations` skills;
- the hooks that send Claude's edits to Zed for review.

Claude Code keeps a separate plugin list per environment. Run these commands in each place you run `claude`: macOS, Linux, Windows, and **inside WSL**.

```sh
claude plugin marketplace add git@github.com:AaronAmelink/zed-config.git#custom
claude plugin install zed-custom@zed-config
```

Then, in Claude Code, open `/plugin`, go to the **Marketplaces** tab, and turn on auto-update for `zed-config`. New commits on `custom` then reach every machine at the next Claude session.

`zed-config` is private, so the machine needs an SSH key with access to it. That includes WSL, which has its own `~/.ssh`.

## WSL

Zed Dev runs on Windows. Claude Code can run inside WSL in either of two setups:

- **A WSL project.** Open the folder through Zed's WSL connection (**Open Remote → WSL**). Run Claude Code from that project's terminal.
- **A Windows project with a WSL shell.** Your terminal shell is `wsl.exe`, and Claude Code runs inside it.

In both cases, Zed gives the terminal the bridge variables, so the plugin's hooks reach Zed:

- `ZED_CUSTOM_CLAUDE` points at the Windows `zed.exe` through `/mnt/c/...`.
- Linux paths that Claude reports are mapped back to the files Zed has open.

Requirements:

- WSL interop must be enabled. It is on by default.
- The Claude Code plugin must be installed inside WSL (step 3).
- Start Claude from the **Claude Code** task (`space a c`), so Zed recognizes the terminal.

Two limits apply:

- SSH remote projects get no bridge.
- In a WSL remote project, a second Claude edit to a file whose first edit you haven't reviewed yet can merge into the starting point and not show as reviewable.

## Using it

These keys assume the keymap from `zed-config`.

| Do | How |
|---|---|
| Start Claude Code | `space a c`, which opens a terminal tab |
| Send code to Claude | `g @` plus a motion or text object (`g @ i f`, `g @ g @`), or `g @` on a visual selection. It pastes `@path (lines A-B) ` into the Claude tab and focuses that tab. Without a Claude tab, it sends to the agent panel instead |
| Quick prompt | `space a e` (`cmd-alt-c` / `ctrl-alt-c`): type a request; the current selection is attached and sent to Claude, and you stay in the editor |
| See Claude's state | Status line: "Claude working", "Claude needs you" or "Claude". Click it to jump to the tab |
| Review Claude's edits | Tabs with unreviewed edits get a marker, and the status line shows "Claude N to review". `] h` / `[ h` move between changes across files. `d u` keeps a hunk, `d p` / `d r` rejects it, `d U` / `d P` keep or reject all |
| Find code | Ask Claude to "find X". The results open in Zed as a multibuffer |
| Floating agent panel | `cmd-alt-q` / `ctrl-alt-q`, for Zed's own agent panel |
| Prune keybindings | **Open Keybinding Usage** in the command palette shows how often each binding is used and which custom bindings are never used |

Edits Claude makes through shell commands, such as `sed` or code generators, aren't tracked for review. They still show up as git changes (`] h`, `space g h r`).

## Updates

The macOS and Windows builds check this repo's rolling releases hourly. They update when the release was built from a different commit than the running build. You can also run **Check for Updates** from the command palette.

- The repository is set by the `auto_update_repository` setting (default `AaronAmelink/zed`). It must be public, because the check uses GitHub's API without logging in.
- New builds come from the **Fork release** workflow (Actions tab, or `gh workflow run fork_release.yml`). Each run replaces `latest-macos` and/or `latest-windows`.
- Builds from before auto-update existed can't update themselves. Install the first release after it by hand.
