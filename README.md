# BeeFile

A keyboard-first file manager for [Omarchy](https://omarchy.org/). The window is drawn with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) 0.2.2 on Wayland, which is the compositor Hyprland uses. Directory reads, copies, and deletes run off the UI thread. The file list only builds the rows that are on screen.

`gpui_platform` from current Zed `main` is not published yet. BeeFile depends on the published `gpui` crate with the `wayland` feature and no X11.

## Scripts

```bash
scripts/dev.sh [PATH]       # debug build, then open PATH or the current directory
scripts/run.sh [PATH]       # release build, then open. Use this day to day.
scripts/test.sh             # unit tests, no window
scripts/smoke.sh            # build, open a temp folder on Wayland, expect it to stay up
scripts/install-omarchy.sh  # release build, install ~/.local/bin/beefile, enable the bar plugin
```

The first build compiles GPUI and takes a while. Later builds are incremental.

```bash
beefile                  # current directory
beefile ~/Downloads      # a directory
beefile ./notes.txt      # parent directory, with notes.txt selected
beefile --help
```

The Wayland app id is `BeeFile`, so a Hyprland rule can match it by that name.

`beefile --version` prints the version, such as `0.2.0+42`. That same string is at the right of the status bar and in the window title. The number after `+` goes up when you compile a change. It is stored in `target/beefile-build-number`.

## Keys

| Key | Action |
| --- | --- |
| `j` `k` or arrows | Move |
| `h` `←` Backspace | Parent |
| `l` `→` Enter | Open a folder, or open a file with its linked app. Otherwise `xdg-open` |
| `g g` / `G` | Top / bottom |
| `[` `]` | Back / forward |
| `~` | Home |
| Ctrl-T | New tab on the current folder |
| Ctrl-Enter or middle-click a folder | Open the folder in a new tab (middle-click opens it in the background) |
| Ctrl-W or middle-click a tab | Close the tab |
| Ctrl-Tab / Ctrl-Shift-Tab | Next / previous tab. Ctrl-PgDn and Ctrl-PgUp also work |
| Space | Mark, then move down |
| `y` `x` `p` | Copy, cut, paste |
| Drag | Move onto a folder, a place, or the path bar. Hold Ctrl to copy (shows +). Ctrl-drop onto a name that is already taken, in the same folder or another tab's folder, makes `name (copy)`, then `name (copy 2)`. Drag past the window edge to drop into another app, such as Cursor or a terminal. A drop from another app copies |
| Right-click a folder | Add or remove a favorite, open foot or Cursor there, or copy its path |
| Right-click a file | Open a text file in BeeNote, link its extension to an app, or copy its path. Enter uses the link |
| `Y` or Ctrl-C | Copy the path of the file under the cursor. Also in the right-click menu |
| `v` | Show or hide the preview pane |
| `i` or Alt-Enter | Properties: kind, size (a folder is counted in the background), permissions, owner, times. Also in the right-click menu |
| `d` or Delete | Trash |
| Shift-D or Shift-Delete | Delete permanently, after confirm |
| `r` or F2 | Rename |
| `n` / Shift-N | New file / new folder (also on the right-click menu of the list) |
| `/` | Filter |
| Ctrl-L | Go to a path |
| `.` or Ctrl-H | Show or hide hidden files |
| `s` / `S` | Change sort column / reverse |
| `t` | Cycle color theme |
| `u` | Disk usage: show folder sizes and tint rows green (small) to red (largest) |
| `?` | Help inside the window |
| `q` or Ctrl-Q | Quit |

BeeFile will not trash or delete `/`, your home directory, or a top-level directory such as `/usr`. Paste does not overwrite an existing name. Trash follows the FreeDesktop trash spec: the home trash when the file is on that filesystem, otherwise the volume's `.Trash-$uid` directory.

`vendor/gpui` is GPUI 0.2.2 plus `App::start_file_drag`. Published GPUI cannot start a Wayland drag, so files could not be dragged out to other apps. The patch adds a `wl_data_device` drag source that offers `text/uri-list` and plain paths. BeeFile hands its drag to it when the pointer reaches the window edge. The upstream examples are removed.

`vendor/xattr` is xattr 0.2.3 with one Linux fix. GPUI 0.2.2 still depends on that release, and it does not compile against current libc (`ENOATTR` was removed; the missing-attribute errno on Linux is `ENODATA`).

## Layout

Places on the left include Home, the usual XDG folders that exist, `/`, and each mount under `/run/media/$USER`. Favorites are listed under Places once you add one. They are stored one path per line in `~/.config/beefile/favorites`, or under `$XDG_CONFIG_HOME` when that is set. Extension links live in `~/.config/beefile/openers`: one line is the extension, a tab, then a desktop id such as `imv.desktop` or a command. `%f` in a command is the file. The tab bar appears above the path bar once a second tab is open. Each tab keeps its own folder, history, cursor, marks, filter, and sort. Drag files over a tab to switch to it, then drop them on a folder there, or drop them on the tab itself to move them into its folder. Hold Ctrl to copy. Root and each drive under Media show how full they are: a percentage, a bar that runs from green when empty to red when full, and the free space. The path bar is clickable. A dot marks a selected file. Folder names use the accent color. Symlinks use the link color.

## MEGA

**MEGA** under Cloud in the sidebar opens your MEGA Cloud Drive. The first time, BeeFile asks for your email, your password (shown as dots), and a 2FA code if the account uses one. It keeps only the session, in your desktop keyring (`secret-tool`, service `mega`), never the password. Later starts resume that session.

The first connection reads the whole file list (about 13 s for 64,000 items). BeeFile then keeps it in `~/.local/state/beefile/mega-tree.bin`, encrypted with a key kept in the keyring, so later starts show MEGA at once and catch up through MEGA's change feed. Renames and new files made elsewhere show up while BeeFile runs. Logging out deletes the cache and its key.

MEGA folders work like local ones:

- Browse, sort, filter, tabs, disk usage (`u`, instant, sizes come from the list) and the preview pane. Text and images up to 16 MB are downloaded to `~/.cache/beefile/mega` to preview.
- Enter on a file downloads it to the cache and opens it.
- `y` / `x` then `p`, or drag and drop, copy and move between MEGA and local folders in both directions, and within MEGA. Downloads run four files at a time. Moving across ends with the originals in MEGA's Rubbish Bin or the desktop Trash, never deleted outright. Names already taken at the destination are skipped.
- `n` / `N` make a file or folder, `r` renames, `d` moves to MEGA's Rubbish Bin, `D` deletes for good, `i` shows properties with the folder total.
- Dragging MEGA files into another app hands over the cached copies. Files not cached yet are downloaded first; drag again once that is done.
- The status bar shows transfers as they run: files, bytes and speed.

Right-click a MEGA item for these actions, or MEGA in the sidebar to read the file list again, or to disconnect and log out.

`vendor/mega` is the `mega` crate 0.8.0 with three changes: it answers MEGA's proof-of-work check (HTTP 402 with `X-Hashcash`, ported from the official MEGA SDK), `Node` is `Clone`, the client can wait for the change feed and end a session without exclusive access, uploads and new folders can target a parent by handle and return the new handle, and `Node`/`Nodes` are serializable for the tree cache. `tools/mega-probe` is the test tool used to choose the crate.

## Preview

The pane on the right shows the row under the cursor, so a click or a move with the keys previews it. Text files show with line numbers in the desktop's monospace font (the first 2,000 lines or 256 KB). Images show scaled to fit: PNG, JPEG, GIF, WebP, BMP, ICO, TIFF and SVG. A folder lists what is inside it. Other files show their type, size and date. The wheel scrolls the pane.

`v` shows or hides the pane, and BeeFile remembers the choice in `~/.config/beefile/preview`. Drag the line between the panes to resize the sidebar or the preview; double-click a line to put its default width back. Widths are saved in `~/.config/beefile/layout`, and the file list always keeps at least 420 px. The pane steps aside when the window is too narrow to fit it beside the file list.

## Disk usage

`u` turns disk usage mode on or off. Each folder in the current folder is measured in the background, and its total size fills the Size column as it comes in (`…` while it is still being counted). The list switches to size, largest first. Rows are tinted from green to red by their share of the largest item shown, so the folders that hold the most data stand out in red. The status bar shows the total for the folder, hidden items included. When hidden files are not shown, it also says how much of that total is hidden (`.` shows them).

The mode stays on as you browse, in every tab. A walk counts apparent file sizes, like `du -sbx`: it stays on one filesystem, does not follow links, counts hard links once, and skips /proc, /sys and other kernel filesystems. Sizes are kept while BeeFile runs. Ctrl-R, or any copy, move or delete done in BeeFile, measures again.

## Themes

`t` cycles the color theme. **Honey** is BeeFile's own palette. **Omarchy** follows the theme selected on the desktop (`omarchy theme current`), and it updates when that theme changes while BeeFile is open.

The choice is one word in `~/.config/beefile/theme` (`honey` or `omarchy`), or under `$XDG_CONFIG_HOME` when that is set. With no file, BeeFile uses Omarchy when the desktop palette can be read from `$XDG_STATE_HOME/omarchy/current/theme/colors.toml`, which is `~/.local/state/omarchy/current/theme/colors.toml` by default.
