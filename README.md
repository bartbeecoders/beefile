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
| `l` `→` Enter | Open a folder, play a movie, or open a file with its linked app. Otherwise `xdg-open` |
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
| Shift-P | Play or pause the movie in the preview pane |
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
| `Shift-T` | Tasks: everything running in the background (also click "N tasks" in the status bar) |
| `u` | Disk usage: show folder sizes and tint rows green (small) to red (largest) |
| `Shift-V` | Slideshow of the photos in this folder, or of the marked ones |
| `Shift-I` | iPhone on USB: import its new photos to MEGA |
| `?` | Help inside the window |
| `q` or Ctrl-Q | Quit |

BeeFile will not trash or delete `/`, your home directory, or a top-level directory such as `/usr`. Paste does not overwrite an existing name. Trash follows the FreeDesktop trash spec: the home trash when the file is on that filesystem, otherwise the volume's `.Trash-$uid` directory.

`vendor/gpui` is GPUI 0.2.2 plus `App::start_file_drag`. Published GPUI cannot start a Wayland drag, so files could not be dragged out to other apps. The patch adds a `wl_data_device` drag source that offers `text/uri-list` and plain paths. BeeFile hands its drag to it when the pointer reaches the window edge. The upstream examples are removed.

`vendor/xattr` is xattr 0.2.3 with one Linux fix. GPUI 0.2.2 still depends on that release, and it does not compile against current libc (`ENOATTR` was removed; the missing-attribute errno on Linux is `ENODATA`).

## Layout

Places on the left include Home, the usual XDG folders that exist, `/`, and each mount under `/run/media/$USER`. Favorites are listed under Places once you add one. They are stored one path per line in `~/.config/beefile/favorites`, or under `$XDG_CONFIG_HOME` when that is set. Extension links live in `~/.config/beefile/openers`: one line is the extension, a tab, then a desktop id such as `imv.desktop` or a command. `%f` in a command is the file. The tab bar appears above the path bar once a second tab is open. Each tab keeps its own folder, history, cursor, marks, filter, and sort. Drag files over a tab to switch to it, then drop them on a folder there, or drop them on the tab itself to move them into its folder. Hold Ctrl to copy. Root and each drive under Media show how full they are: a percentage, a bar that runs from green when empty to red when full, and the free space. The path bar is clickable. A dot marks a selected file. Folder names use the accent color. Symlinks use the link color.

## Movies

Enter on a movie (`mkv`, `mp4`, `m4v`, `webm`, `avi`, `mov`, `mpg`, `ts`, `m2ts`, `wmv`, `flv`, `ogv`, `3gp`, `vob`) plays it inside BeeFile's window. Link the extension to an app from the right-click menu to open it there instead.

| Key | Action |
| --- | --- |
| Space, or click the picture | Pause or play |
| `←` `→` | Back or forward 5 s, to the nearest keyframe. With Shift, 1 minute |
| `↑` `↓`, or the scroll wheel | Volume |
| `m` | Mute |
| `s` / `a` | Next subtitle track / next audio track |
| `f`, Enter, or double-click | Fullscreen. The controls hide after 3 s without the mouse |
| `,` `.` | One frame back / forward |
| Home | Back to the start |
| Esc or `q` | Leave fullscreen, then close the player |

Click or drag on the bar to seek. The lighter part of the bar is what has been read ahead. Closing a movie more than 30 s from either end saves the place, and the next Enter continues there. A subtitle file beside the movie with a matching name is picked up.

A movie that BeeFile encrypted (`Heat.mkv.age`, see Alt-`p`) plays the same way, from disk or straight from MEGA. It is never decrypted to disk: age seals the file in 64 KiB chunks, so the player decrypts only the chunks it reads, and seeking works. BeeFile tries the password saved in your keyring first and asks for one when that does not open the file. A typed password is used for that movie only and is not saved. Opening takes about a second longer, the time to derive the key. An encrypted movie has no still in the preview pane.

The preview pane shows a still from 10% into the movie under the cursor, with its size, length and codecs. Shift-P or a click plays it there, and Enter then moves it to the whole window without starting over.

Playback is [mpv](https://mpv.io)'s, through libmpv (the `mpv` package, part of Omarchy): it decodes, on the GPU when it can, and draws the subtitles. BeeFile gets each picture as pixels and paints it, which costs about a third of a CPU core for 1080p. While a movie plays, `systemd-inhibit` keeps the screen from going idle. Saved places are in `~/.local/state/beefile/watch-later`.

## Slideshow

A folder with photos shows **▶ Slideshow** at the right of the path bar. Click it, or press `Shift-V`. It starts fullscreen at the photo under the cursor and goes through the list as it is sorted and filtered, around and around. Mark two or more photos to see only those. It works for local folders, an iPhone and MEGA, with JPEG, HEIC, AVIF, PNG, WebP, GIF (first picture), BMP and TIFF. Videos are left out.

| Key | Action |
| --- | --- |
| Space, or click | Pause or play |
| `←` `→` | Previous / next |
| `↑` `↓` | Slower / faster, from 2 s to 1 minute. It starts at 5 s |
| `s` | Shuffle, or back in order |
| Home | First photo |
| `f`, Enter | Fullscreen or in the window |
| Esc or `q` | Close, with the cursor on the photo last shown |

Photos are turned upright and scaled to the screen, one ahead of time. The screen stays on while it plays. Photos on MEGA are downloaded one at a time to the preview cache (`~/.cache/beefile/mega`), so a second round reads nothing from MEGA. After three photos in a row that cannot be read it stops.

## MEGA

**MEGA** under Cloud in the sidebar opens your MEGA Cloud Drive. The first time, BeeFile asks for your email, your password (shown as dots), and a 2FA code if the account uses one. It keeps only the session, in your desktop keyring (`secret-tool`, service `mega`), never the password. Later starts resume that session.

The first connection reads the whole file list (about 13 s for 64,000 items). BeeFile then keeps it in `~/.local/state/beefile/mega-tree.bin`, encrypted with a key kept in the keyring, so later starts show MEGA at once and catch up through MEGA's change feed. Renames and new files made elsewhere show up while BeeFile runs. Logging out deletes the cache and its key.

MEGA folders work like local ones:

- Browse, sort, filter, tabs, disk usage (`u`, instant, sizes come from the list) and the preview pane. Text and images up to 16 MB are downloaded to `~/.cache/beefile/mega` to preview.
- Enter on a file downloads it to the cache and opens it. A movie is not downloaded: it starts playing at once, and seeking reads only the part needed. That takes one request to MEGA's API for each movie opened. In the preview pane a MEGA movie over 16 MB gets no still, since nothing is read from MEGA until you press Enter or Shift-P.
- `y` / `x` then `p`, or drag and drop, copy and move between MEGA and local folders in both directions, and within MEGA. Downloads run four files at a time. Moving across ends with the originals in MEGA's Rubbish Bin or the desktop Trash, never deleted outright. Names already taken at the destination are skipped.
- Movies copied or moved into MEGA are encrypted by default, by paste or by drop: `Heat.mkv` arrives as `Heat.mkv.age`, sealed with the password saved in your keyring. With no saved password BeeFile asks for one first. Only movies are sealed. Subtitles, covers and files that are `.age` already arrive as they are, also inside a folder you copy. Enter plays the encrypted movie from MEGA (see Movies). For a plain copy, paste with Alt-`p` or hold Alt while dropping, then answer `n`. The sealed copy is made in `~/.cache/beefile/mega` before it is uploaded, so that disk needs room for it. A name already on MEGA stops the transfer before anything is uploaded.
- `n` / `N` make a file or folder, `r` renames, `d` moves to MEGA's Rubbish Bin, `D` deletes for good, `i` shows properties with the folder total.
- Names can be scrambled on MEGA and stay readable in BeeFile. Right-click MEGA, then **Scramble names of new items on MEGA**: from then on every file and folder BeeFile puts on MEGA (upload, copy, move in, new file or folder, the MCP tools) is stored as `~bf~` and a sealed string, so MEGA's site and apps show only that. BeeFile shows, sorts, filters and copies them by their real names. Right-click an item for **Scramble names on MEGA, with all inside** (or **Unscramble**) to change the ones already there, 25 per API call. A scrambled name stays scrambled when you rename it. Whatever you upload or make inside a scrambled folder, at any depth, is scrambled too, even with the option off. The names are sealed with AES-256-GCM. The key comes from the encryption password saved in your keyring through scrypt, and BeeFile asks for a password first when none is saved. After its first use the key itself is kept in the keyring (`mega-names`), so changing the saved password later does not lock the names. On another computer, save the same password and the names read again. A name that does not open with the key shows as stored. A scrambled name can hold up to 160 bytes of real name.
- Dragging MEGA files into another app hands over the cached copies. Files not cached yet are downloaded first; drag again once that is done.
- The status bar shows transfers as they run: files, bytes and speed.

Right-click a MEGA item for these actions, or MEGA in the sidebar to read the file list again, or to disconnect and log out.

**MEGA only through Mullvad VPN.** Right-click MEGA in the sidebar and turn this on to keep all traffic to MEGA inside the [Mullvad](https://mullvad.net) tunnel. That covers the window, movie streaming and the MCP server. When BeeFile connects to MEGA, it first connects Mullvad if it is not connected yet (`mullvad connect`, up to 30 s). Every MEGA connection is then bound to the tunnel's interface (`wg0-mullvad`). BeeFile also checks that the tunnel is there before each request. While it is down, nothing goes to MEGA, not even a DNS lookup: actions fail with a message, and the change feed waits and resumes once the tunnel is back. Turning the option on or off while connected switches over at once, with one request to MEGA to resume the session. Mullvad's Linux app can only exclude apps from the tunnel, not send just one app through it, so while Mullvad is connected the whole computer uses it. BeeFile never disconnects Mullvad. The setting is in `~/.config/beefile/mega-vpn`.

`vendor/mega` is the `mega` crate 0.8.0 with these changes: it answers MEGA's proof-of-work check (HTTP 402 with `X-Hashcash`, ported from the official MEGA SDK), `Node` is `Clone`, the client can wait for the change feed and end a session without exclusive access, uploads and new folders can target a parent by handle and return the new handle, `Node`/`Nodes` are serializable for the tree cache, a node can carry a display name besides the stored one (for scrambled names), many nodes can be renamed in one call, and an HTTP gate (`GatedHttp`) can refuse requests before they are sent. `tools/mega-probe` is the test tool used to choose the crate.

## iPhone photos to MEGA

Plug in an iPhone or iPad and unlock it. It shows under Phone in the sidebar. The first time, tap **Trust** on the phone.

- Click the phone to browse its photos like any folder, for instance to copy some to this computer.
- **Import to MEGA** (or `Shift-I`) counts what is new, then asks for the MEGA folder. Enter starts. It suggests the folder used last, or the one of the newest photo import plan.

Photos go to `{year}/{month}` as `2018-04-22_080152_IMG_0075.heic`, straight from the phone, so this disk needs no room for them. Nothing on the phone is changed or deleted. What is taken: the camera roll, both halves of Live Photos (under the same date), iCloud photos from other devices that are stored on the phone, and the edited version of an edited photo next to its original (`…_edited`).

A second import only takes what is new. BeeFile logs each uploaded photo in `~/.local/state/beefile/phone/`, so a photo you later delete from MEGA does not come back; delete the log to start over. A photo that is not in the log but is in the chosen MEGA folder, with the same original name and size, is not sent again. A different photo with the same name gets a number.

The import is a process of its own. It goes on when the window closes, keeps the computer awake, shows on the Tasks page (`Shift-T`), where it can be stopped, and sends a notification at the end. Keep the phone connected. If it is unplugged, or the import is stopped, import again to continue. `beefile --import-phone [MEGA_FOLDER]` does the same in a terminal.

Good to know:

- With **Optimize iPhone Storage** on (Settings, your name, iCloud, Photos), some originals are only in iCloud, and BeeFile cannot see them. Choose **Download and Keep Originals** first to import everything.
- Photos in Recently Deleted are still on the phone and are imported too.
- Videos are uploaded as they are, not encrypted like movies copied to MEGA by hand. With scrambled names on, names are scrambled as usual.

This needs `gvfs-afc` and `usbmuxd`.

## AI agents (MCP)

`beefile --mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server on stdio. It lets AI agents such as Claude Code or Grok work with your photos and your MEGA drive, for example: "copy all images from ~/Fotos to MEGA, sorted by year and month, without duplicates, with descriptions".

Register it once:

```sh
scripts/install-omarchy.sh                      # puts beefile in ~/.local/bin
claude mcp add beefile -- ~/.local/bin/beefile --mcp
```

Other clients take the usual entry: `"beefile": { "command": "/home/you/.local/bin/beefile", "args": ["--mcp"] }` under `mcpServers`.

What an agent can do:

- **Local files: read only.** List folders, scan photos and videos, look at small previews. Nothing local is changed, moved or deleted.
- **MEGA:** list, upload, make folders, move, rename, set descriptions and tags (shown in MEGA's apps), and move items to the Rubbish Bin. There is no permanent delete.
- **No logins.** The server uses the MEGA session that BeeFile's window saved in the keyring. Log in there once first.

How a photo import goes:

1. `scan_media` reads a folder: dates from EXIF, video headers, file names (`IMG_20180412_143502`) and folder names (`201804__`, `2012-06-23 Party`), cameras, and exact duplicates (same size, then same SHA-256). About 20 s for 7,600 files.
2. `plan_import` writes a plan to `~/.local/state/beefile/mcp/plans/`: each file's MEGA destination (`{year}/{month}` by default), dated names (`2018-04-12_143502_IMG_1234.jpg`), duplicates and non-media skipped.
3. The agent shows you the plan and changes it on request with `plan_update`: dates, destinations, skips, and descriptions and tags per file or per source folder. It can look at photos with `preview_image` to write them.
4. `plan_run` uploads, only after you agree. Photos without an EXIF date get one written into the uploaded copy, and descriptions and tags go into the copy too (EXIF, XMP and IPTC keywords, via `exiv2`). The originals stay as they are. When only the month is known, EXIF gets the 1st at noon and XMP keeps "2018-04". A run can be stopped and started again: uploaded files are skipped, failed ones retried. `beefile --run-plan PLAN_ID` runs a plan in a terminal with progress, without an agent.

To spare the MEGA account, uploads go one file at a time at most about three a second. Moves and metadata changes go 25 to an API call, and a run stops after five failures in a row or when MEGA reports a block.

## Preview

The pane on the right shows the row under the cursor, so a click or a move with the keys previews it. Text files show with line numbers in the desktop's monospace font (the first 2,000 lines or 256 KB). Images show scaled to fit: PNG, JPEG, GIF, WebP, BMP, ICO, TIFF, SVG, and the HEIC photos of an iPhone (also AVIF). HEIC goes through `heif-convert` from the `libheif` package; the last 200 converted photos stay in `~/.cache/beefile/heic`. Enter opens a photo in the image viewer. A folder lists what is inside it. Other files show their type, size and date. The wheel scrolls the pane.

`v` shows or hides the pane, and BeeFile remembers the choice in `~/.config/beefile/preview`. Drag the line between the panes to resize the sidebar or the preview; double-click a line to put its default width back. The Size and Modified columns resize the same way: drag the line before a column title (Name takes the rest), double-click it to reset. Widths are saved in `~/.config/beefile/layout`, and the file list always keeps at least 420 px. The pane steps aside when the window is too narrow to fit it beside the file list.

## Disk usage

`u` turns disk usage mode on or off. Each folder in the current folder is measured in the background, and its total size fills the Size column as it comes in (`…` while it is still being counted). The list switches to size, largest first. Rows are tinted from green to red by their share of the largest item shown, so the folders that hold the most data stand out in red. The status bar shows the total for the folder, hidden items included. When hidden files are not shown, it also says how much of that total is hidden (`.` shows them).

The mode stays on as you browse, in every tab. A walk counts apparent file sizes, like `du -sbx`: it stays on one filesystem, does not follow links, counts hard links once, and skips /proc, /sys and other kernel filesystems. Sizes are kept while BeeFile runs. Ctrl-R, or any copy, move or delete done in BeeFile, measures again.

## Themes

`t` cycles the color theme. **Honey** is BeeFile's own palette. **Omarchy** follows the theme selected on the desktop (`omarchy theme current`), and it updates when that theme changes while BeeFile is open.

The choice is one word in `~/.config/beefile/theme` (`honey` or `omarchy`), or under `$XDG_CONFIG_HOME` when that is set. With no file, BeeFile uses Omarchy when the desktop palette can be read from `$XDG_STATE_HOME/omarchy/current/theme/colors.toml`, which is `~/.local/state/omarchy/current/theme/colors.toml` by default.
