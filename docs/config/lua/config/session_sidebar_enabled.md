---
tags:
  - appearance
  - session_sidebar
---
# `session_sidebar_enabled = true`

{{since('nightly')}}

Draws a session sidebar down the left edge of the window, listing saved sessions
in a tree that you can organize into folders. A column of page tabs runs down
its left edge: **会话** (sessions) shows the tree, **文件** (files) browses the
server of the active ssh pane; see [The file page](#the-file-page) below.

```lua
config.session_sidebar_enabled = false
```

Set it to `false` to reclaim the space; the sidebar can also be hidden for the
current window with
[ToggleSessionSidebar](../keyassignment/ToggleSessionSidebar.md).

Each entry in the tree is bound to its own
[workspace](../../../recipes/workspaces.md), so every session gets its own set
of tabs: clicking an entry switches the tab bar to that session's tabs, leaving
whatever was running under the previous one alive in the background.

| Action | Result |
|--------|--------|
| Click a session | Select it, and switch to it if it is already running |
| Double click a session | Open it: start it if it isn't running, otherwise add a tab |
| Click a folder | Expand or collapse it |
| Click the arrow of a running session | List its tabs under it, or fold them away |
| Click a listed tab | Go to it: switch to its session if need be, and bring the tab to the front |
| Right click | 新建会话, 新建 SSH 会话, 新建 WSL 会话 (on Windows), 新建文件夹, 重命名, 编辑…, 删除 |
| Drag an entry | Move it, and a folder with everything in it: a line marks the gap it will go into, a highlight the folder it will go inside. Below the last entry is the end of the top level. Not while searching |
| Drag the right edge | Change the sidebar's width |
| Click `+` in the title row | Drop down 新建会话, 新建 SSH 会话 and, on Windows, 新建 WSL 会话; click `+` again to close it. Each adds at the top level |
| Click the new-folder button in the title row | Add a folder at the top level, as from the right click menu |
| Click the `‹` chevron in the title row | Collapse the sidebar to its tab column; a page tab opens it again |
| Click a page tab | Switch to that page; on the page already showing, collapse; while collapsed, open on that page |

A single click never starts anything. With a tree of any size, selecting an
entry to look at it would otherwise leave a shell running behind every one you
touched.

Entries that are running show how many terminals they hold, on the right of the
row. Sessions stay alive in the background once opened, so this is the only
indication of what is still running behind the tree.

In front of that count, **◑** and a number say how many of the session's tabs
are busy, and a folded-up folder shows the same for the sessions inside it.
A running session has an arrow in front of it that lists its tabs under it,
each with its title as the tab bar shows it and a mark: ◑ busy, ✳ waiting
for input, or a terminal icon when the program says neither. Which sessions
are listed stays as it is for as long as the window is open. Busy is what
the program in the tab tells the terminal:

* [Claude Code](https://docs.anthropic.com/en/docs/claude-code) puts a
  turning ◐/◑ at the front of the terminal title while it works and ✳ while
  it waits, so a tab running it shows which it is doing.
* A program that reports progress with `OSC 9;4` counts as busy while it
  does; one that only sets an error state does not.
* A tab with several panes is busy if any of them is.

A shell running a long command says nothing either way, so its tab is never
marked busy.

The *全部会话* row under the title adds up every session, whether its row is
on screen, folded away inside a folder or left out by the search: **◑** and
the number of busy tabs, then the number of tabs open, both shown even at 0.

Renaming happens in place: choosing *重命名* turns the row into an input field
that takes the keyboard until you press <kbd>Enter</kbd> or <kbd>Esc</kbd>.
Renaming never disturbs terminals that are already running under the entry,
because the workspace is keyed on the entry's identity rather than its name.

The tree is stored as `sessions.json` in wezterm's data directory
(`~/.local/share/wezterm` on unix, `%APPDATA%\wezterm` on Windows, and for a
portable install -- a `wezterm.lua` beside `wezterm.exe` -- the `data` folder
beside them) and is written out whenever you change it. If that file can't be parsed it is preserved
as `sessions.json.bad` and the sidebar starts empty rather than overwriting it.

Removing an entry from the tree does not terminate anything running under it;
the workspace survives and remains reachable from
[ShowLauncher](../keyassignment/ShowLauncher.md).

Closing the window asks first when sessions are running out of sight, naming
them and their terminal counts, and closes them all on confirmation. Without
that, closing the window would kill only the session on screen and leave the
others running with nothing to reach them.

### SSH sessions

*新建 SSH 会话*, in the right click menu or under `+` in the title row, opens
a form for the host, port, user name and either a password or a private key
file; *编辑…* on an ssh entry opens the same form, and *新建会话* or *编辑…*
on any other entry a form for its domain, directory and command. A new entry is only added once its form is
saved. Fields can be filled in any order; <kbd>Tab</kbd> moves
between them, <kbd>Enter</kbd> saves and <kbd>Esc</kbd> cancels. A blank port
means the one `~/.ssh/config` gives the host, or 22. Each entry has an icon in
front of its name: a server for an ssh entry, a penguin for one that opens in
WSL, a terminal for any other session, and a folder for a folder.

Double clicking an ssh entry connects to it. All the tabs opened from one entry
share a single connection. It stays open after the last of them closes, so
that opening the entry again is quick, and goes when wezterm exits. An OpenSSH
server allows ten sessions on a connection by default (`MaxSessions` in its
`sshd_config`), and the file page and the status bar take one each, so an
entry holds up to eight tabs unless that is raised. Changes to
`~/.ssh/config` apply from the next time the entry is opened.

While connecting, the tab says **正在连接 user@host:port …**. A host that
doesn't answer within 10 seconds, a refused connection or a failed login ends
with **连接失败：** and the reason, and the tab stays open with
**⚠️ SSH 连接失败，再次打开这个会话会重试。** at the bottom.

*测试连接* at the bottom of the form tries what the form holds before it is
saved: it connects, logs in once and hangs up, opening no terminal, and says
under the buttons how it went: **连接成功：user@host:port 登录通过**, or
**测试失败：** and why -- the host can't be reached, the password or the key
was refused, or the key has a passphrase, which only the terminal can ask for.
A password is tried once and never again, as repeating a wrong one is how
accounts get locked. A host not trusted yet is asked about first, as when
connecting, and trusting it adds it to `known_hosts`. The result goes once
the form is changed, since it was about what the form held.

The connection sends a keepalive every 30 seconds, so one that has dropped
(wifi, VPN, sleep, the server going away) is noticed even while nobody is
typing. With the default `libssh` backend on Windows or Linux, when nothing
comes back from the server for more than three of them in a row, or for two
minutes while something waits on it (a new tab, the file page, the status
bar), the connection is given up within about three minutes of going quiet,
even where the network itself never says it is gone. Its tabs then stay open
with
**⚠️ SSH 连接已断开，再次打开这个会话会重新连接。** at the bottom instead of
disappearing; double clicking the entry again connects afresh, whether or not
those tabs have been closed yet. A tab whose shell exits normally closes as
before.

`ServerAliveInterval` and `ConnectTimeout` in `~/.ssh/config` take precedence
over the 30 and 10 seconds for the hosts they are set for, and
`ServerAliveCountMax` over the three.

The first time a password is typed at the prompt and accepted, the terminal
asks whether to save it; once saved, later connections log in without asking.
If the server rejects a saved password, the terminal says so, and the next
connection asks for it by hand and then offers to update the saved one.

The connection details are kept in `ssh_hosts.json` next to `sessions.json`
(so in a portable install, in its `data` folder),
**with passwords in plain text** so that the file can be copied to another
machine as it is. Keep it private. Deleting an entry deletes its details too.

Tabs opened from an ssh entry also get the
[ssh status bar](ssh_status_bar_enabled.md).

### WSL sessions

On Windows, *新建 WSL 会话* opens a form for a session in a WSL
distribution: its name, the distribution, the user to log in as, the
directory and the command. It runs `wsl.exe` on this machine, as the WSL
domains do, so nothing needs to be installed or running in the distribution,
and a stopped one is started.

* *选择 ▾* beside 发行版 drops down the distributions installed, the default
  one first, which a new session starts on. A distribution that isn't
  installed is refused.
* A blank 用户 logs in as the distribution's default user; one named, such as
  `root`, logs in as that user.
* A blank 目录 starts in the user's home directory. *浏览…* opens the folder
  dialog inside the distribution, as for a WSL domain below.
* 命令 is as in any other session's form, templates included; blank runs the
  user's shell.
* A blank 名称 names the entry after the distribution.

The entry runs in the domain `WSL:<distribution>`, or
`WSL:<distribution>@<user>` with a user named, which the sidebar makes when
the entry opens if the config has no domain of that name. Its other settings,
such as `default_prog`, come from the config's WSL domain for the same
distribution. *编辑…* opens this form for any entry whose domain is named so,
including one made earlier as a plain session with 域 `WSL:Ubuntu`.

Its tabs get the [status bar](ssh_status_bar_enabled.md) too, with the
distribution's figures.

*在资源管理器中打开*, in the right click menu of an entry that runs in WSL,
shows in Explorer the folder its terminal is in: the directory its shell has
`cd`ed to, found as the [file page](#wsl-panes-on-the-file-page) finds it,
which may take a moment the first time; failing that, the entry's 目录;
failing that, the root of the distribution.

### Directory and command templates

In the form of a session that isn't an ssh one, *选择 ▾* beside 域 drops down
the domains there are: 默认, which leaves the field blank for the default
domain, then local and the rest by name -- WSL distributions, ssh domains and
so on, though not the ones the sidebar's own ssh entries run in. A form naming
a domain there is none of isn't saved; 域 says there is no such domain.

*浏览…* beside 目录 opens the
system's folder dialog, starting at the folder already typed there, and puts
the folder picked into the field. The button is only there on Windows.

Where the dialog looks depends on 域:

* A [WSL domain](../WslDomain.md): it opens inside the distribution, at
  `\\wsl$\<distribution>`, or at the Linux path typed, and a folder picked
  there comes back as a Linux path such as `/home/me/proj`. A folder on a
  Windows drive is kept as it is; WSL opens it as `/mnt/c/...`.
* An ssh or tls domain, or a sidebar ssh session's: its folders are on another
  machine, so no dialog opens and the field says to type the directory in.
* Anything else, including leaving 域 blank for the default domain, is taken
  to be this machine.

*模板 ▾* beside 命令 drops down the command templates: named commands, so that
a long one need not be typed again for every session. Pointing at a template,
or moving onto it with the arrow keys, shows its whole command beside the
list; choosing it copies the command into the field, where it can still be
changed. A session keeps its own copy: editing or deleting a template later
leaves the sessions made from it alone. <kbd>Alt</kbd>+<kbd>↓</kbd> or
<kbd>F4</kbd> in the field drops the list down too, and <kbd>Esc</kbd> folds
it up without closing the form. The templates are read afresh each time the
list drops down, so one added in another window shows up without reopening
the form. More than ten are shown ten at a time, with which ones under them;
the mouse wheel or the arrow keys bring the rest into view.

Below the templates, *把当前命令存为模板…* saves what is in the field as a new
template, asking only for its name, and *管理模板…* opens a list of them to add
(<kbd>Insert</kbd>), edit (<kbd>Enter</kbd> or a double click), delete
(<kbd>Delete</kbd>) and reorder (*上移* and *下移*, or
<kbd>Alt</kbd>+<kbd>↑</kbd> and <kbd>Alt</kbd>+<kbd>↓</kbd>). Names must be
unique. Either way the session form comes back as it was left.

The templates are kept in `command_templates.json` next to `sessions.json`,
in the order they are listed: the order they were added, unless moved since.
A file that can't be parsed is preserved as `command_templates.json.bad` and
the list starts empty.

### The file page

The **文件** page browses the server that the active pane is connected to, over
sftp on the same connection, or, for a pane in WSL, the distribution's files
(see [WSL panes](#wsl-panes-on-the-file-page) below); with any other local
pane active it just says so. Each connection remembers where it was, so
switching between panes on different servers switches the page too.

Along the top are the current path (click it to type another one; relative
paths are taken from the current directory and `~` from the home directory),
buttons for up, refresh, home, new folder and upload, and a **跟随终端**
(follow the terminal) checkbox, on by default. While it is ticked, the page goes
to the directory of the active pane's shell within a second or two of a `cd`.
Browsing elsewhere by hand is left alone until the shell changes directory
again. The directory is read from `/proc` on the server, which needs nothing
installed there; on servers without it, following does nothing.

| Action | Result |
|--------|--------|
| Double click a folder | Go into it |
| Double click a file | Download it |
| Right click | Download, rename, delete, copy path, new folder, refresh |
| Drop files from Explorer onto the page | Upload them to the directory shown; dropped before the page has read its first directory, they are not uploaded and the bottom line says so |

Only files and empty folders can be deleted, after a confirmation; a folder
with anything in it is refused with 目录不为空. Renaming onto a name that is
already taken is refused. Folders can't be uploaded.

#### WSL panes on the file page

For a pane in a WSL distribution -- a [WSL session](#wsl-sessions) or any
[WSL domain](../WslDomain.md) -- the page works the same way, without sftp or
sshd: it reads and writes the files from Windows through
`\\wsl$\<distribution>`, and a directory on a Windows drive, such as
`/mnt/c/Users/me`, on the drive itself. Paths are shown and typed as Linux
paths. The home directory is the session's user's. Following the terminal
works as it does over ssh: the pane's shell carries its id
(`WEZTERM_REMOTE_PANE`) and that of the wezterm process it belongs to
(`WEZTERM_PANE_OWNER_PID`), both passed in through `WSLENV`, and a small
script that `wsl.exe` runs in the distribution reports its directory. The
process id keeps two wezterm windows' panes apart when they run as separate
processes, each numbering its panes from 0.

* `\\wsl$` only ever acts as the distribution's default user. So for a
  session that names its user, such as `root`, the page instead has
  `wsl.exe` run commands in the distribution as that user -- `find` to list,
  `cat` to download and upload, `mkdir`, `mv`, `rm` and `rmdir` -- and works
  as that user would: `/root` opens for a session as root, and what it
  makes belongs to root. Listing uses `find -printf`, which GNU `find` has,
  as in Ubuntu or Debian.
  *在资源管理器中打开* still goes through `\\wsl$`, so Explorer can't open a
  folder only that user may read.
* Windows can't follow a link there; double clicking one asks the
  distribution where it leads and goes there, or downloads that file.
* Uploading over an existing file keeps its mode, and its owner where the
  user may change it, as over sftp.
* The right click menu has *在资源管理器中打开*: on a folder, it shows the
  folder in Explorer; on a file, the folder it is in, with the file selected;
  below the list, the directory shown.

Names that aren't UTF-8 are shown as GBK (bytes that aren't GBK either show as
�), and can be opened, downloaded, renamed and deleted like any other;
renaming one stores the new name in UTF-8. This needs the default libssh
[ssh_backend](ssh_backend.md); with ssh2 such names are left out of the list.
What is typed into the path bar is UTF-8, so a GBK directory is reached by
double clicking it or by following the terminal there.

Downloads ask where to save, starting in the Downloads folder. Uploads that
would replace a file on the server ask first; that question ignores
<kbd>Enter</kbd> for its first second, since it appears by itself and may
catch typing meant for the terminal. Transfers run one at a time in the
background, with a line at the bottom of the page showing progress and speed
and a ✕ to cancel.

Each transfer writes to a partial file first — `name.part` for a download,
`name.wezterm-part` beside the file on the server for an upload — and puts it
in place only once complete, so a cancelled or failed transfer leaves nothing
half-written and an existing file as it was. A file an upload replaces keeps
its permissions, and its owner where the server allows that; uploading to a
symlink replaces the file it points at. Closing the window while a transfer
is running asks first, then cancels it and cleans up the same way; if wezterm
itself exits in the middle of a transfer, the partial file stays behind.
Failures show the server's own message.

The sidebar, its menus and the forms it opens are drawn in a fixed dark
palette of their own; they do not follow the color scheme or the
[tab_bar](../../appearance.md#tab-bar-appearance-colors) color settings.

See also:

 * [session_sidebar_width](session_sidebar_width.md)
 * [ssh_status_bar_enabled](ssh_status_bar_enabled.md)
 * [ToggleSessionSidebar](../keyassignment/ToggleSessionSidebar.md)
 * [FocusSessionSidebarSearch](../keyassignment/FocusSessionSidebarSearch.md)
