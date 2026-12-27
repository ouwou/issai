<p align="center"><img src="assets/icon.svg" width="112" alt=""></p>
<h1 align="center">issai</h1>
<p align="center">Instant file search for Windows, with a file browser, disk usage and a task manager.<br>Small, fast and private. Claude, Codex and other AI assistants can use it too.</p>

<table>
<tr>
<td width="50%" valign="top"><b><a href="#use">Search</a></b>: any file on your drives, as you type<br><a href="#use"><img src="assets/search.png" alt="Search: any file on your drives, as you type"></a></td>
<td width="50%" valign="top"><b><a href="#file-browser">File Browser</a></b>: like Explorer, with the size of every folder<br><a href="#file-browser"><img src="assets/file-browser.png" alt="File Browser: like Explorer, with the size of every folder"></a></td>
</tr>
<tr>
<td width="50%" valign="top"><b><a href="#what-changed">What Changed</a></b>: what filled your drives lately, and what was freed<br><a href="#what-changed"><img src="assets/what-changed.png" alt="What Changed: what filled your drives lately, and what was freed"></a></td>
<td width="50%" valign="top"><b><a href="#disk-usage">Disk Usage</a></b>: what takes up space, without a scan<br><a href="#disk-usage"><img src="assets/disk-usage.png" alt="Disk Usage: what takes up space, without a scan"></a></td>
</tr>
<tr>
<td width="50%" valign="top"><b><a href="#task-manager">Task Manager</a></b>: what is slowing the computer down, and what started it<br><a href="#task-manager"><img src="assets/task-manager.png" alt="Task Manager: what is slowing the computer down, and what started it"></a></td>
<td width="50%" valign="top"><b><a href="#task-manager">Performance</a></b>: every core, disk, network and graphics card<br><a href="#task-manager"><img src="assets/performance.png" alt="Performance: every core, disk, network and graphics card"></a></td>
</tr>
<tr>
<td width="50%" valign="top"><b><a href="#quick-launcher">Quick Launcher</a></b>: apps, windows, files and settings from one box<br><a href="#quick-launcher"><img src="assets/quick-launcher.png" alt="Quick Launcher: apps, windows, files and settings from one box"></a></td>
<td width="50%" valign="top"><b><a href="#in-windows-explorer">In Windows Explorer</a></b>: folder sizes and more in the Explorer you have<br><a href="#in-windows-explorer"><img src="assets/explorer.png" alt="In Windows Explorer: folder sizes and more in the Explorer you have"></a></td>
</tr>
</table>

issai lists every file on your NTFS drives as you type. It reads the file table of each drive
directly instead of walking folders, then follows Windows' change journal to stay up to date.

- **Fast.** Most searches of 15.5 million files take under 10 ms.
- **Small.** One dependency, and 4 MB to download. Saved indexes are mapped from
  disk, so they only take up memory while you search.
- **Familiar.** The window and the search syntax follow those of
  [Everything](https://www.voidtools.com/), which inspired it.
- **Private.** No telemetry, and no network access except to look for updates, when you ask or if
  you turn that on. A drive's file names are never written to another drive.
- **[File Browser](#file-browser).** Works like Explorer, with the size of every folder.
- **[Disk Usage](#disk-usage).** What takes up space, at once instead of after a scan.
- **[What Changed](#what-changed).** What filled your drives lately, and what was freed.
- **[Quick Launcher](#quick-launcher).** Apps, windows, files and settings from one box, which learns
  what you pick.
- **[Task Manager](#task-manager).** Searchable, with graphs, startup programs and what is using a
  file. It opens at once even when the computer is at its limit.
- **[In Windows Explorer](#in-windows-explorer).** Real folder sizes, instant search and more in the
  Explorer you have, if you turn that on.
- **Light and dark**, as Windows is set or as you choose.
- **[Useful to AI assistants](#ai-assistants).** Claude, Codex and anything else that speaks MCP can
  search with it too, and ask what takes up space or what is running, if you let them.

## Install

You need 64-bit Windows 10 (1703 or later) or Windows 11, and an administrator account.

Download
**[issai-setup.exe](https://github.com/ouwou/issai/releases/latest/download/issai-setup.exe)** and run
it. Windows asks for permission, and issai opens when it is installed.

It is not signed, so SmartScreen may warn about an unknown publisher. Releases are built by GitHub
Actions; `gh attestation verify issai-setup.exe --repo ouwou/issai` checks that yours was.

- **Update:** Tools > Check for Updates, or run the new `issai-setup.exe`.
- **Uninstall:** Settings > Apps. This also deletes the saved indexes.
- **From a script:** `issai-setup.exe /quiet` shows nothing and does not open issai.

## Use

![Searching for "report": a list of files with the matching text in bold](assets/search.png)

Press <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>F</kbd> to show or hide the window; the hotkey can be
changed in the options. Closing the window keeps it in the notification area. Files can be dragged
out of the list, and renamed with <kbd>F2</kbd>.

The cat at the top left of every window leads to the others, as do <kbd>Ctrl</kbd>+<kbd>1</kbd> to
<kbd>Ctrl</kbd>+<kbd>5</kbd>, and to the options. All menus are behind the `···` button;
<kbd>Alt</kbd> shows them as a bar, which View > Menu Bar keeps there.

| Search | Finds |
|---|---|
| `abc def` | both |
| `abc\|def`, `abc OR def` | either |
| `!abc`, `NOT abc` | not |
| `"a b"` | an exact phrase |
| `<a\|b> c` | grouping |
| `*.txt`, `a?c` | wildcards, for the whole name |
| `*.{jpg,png}` | choices |
| `C:\Users\`, `src\**\*.rs` | text with `\` searches the full path |
| `path:abc` | anywhere in the full path |
| `parent:C:\dir`, `in:C:\dir` | directly in a folder, anywhere under it |
| `regex:^a.*z$` | regular expression on the name; `path:regex:` for the full path |
| `ext:jpg;png` | extensions |
| `audio:` `video:` `pic:` `doc:` `exe:` `zip:` | kinds of files |
| `file:` `folder:` | only files, only folders |
| `size:>1mb`, `size:10kb..2mb` | sizes, also `empty`, `tiny` … `gigantic` |
| `dm:today`, `dm:last7days`, `dm:2024-05` | date modified |
| `case:Abc` | match case |
| `exact:` `startwith:` `endwith:` `noext:` | whole or part of the name |

<kbd>F1</kbd> shows this in the window. For the command line there is `issai.exe` in
`C:\Program Files\issai`: `issai find TEXT` (with `--sort size --desc`, `--limit N`, `--json`; see
`issai find --help`), `issai space [FOLDER]` (also `--json`; see `issai space --help`),
`issai changes [FOLDER]` (with `--since 7d` or `--until yesterday`; see `issai changes --help`),
`issai status`, and `issai help` for everything else.

## Quick Launcher

![The Quick Launcher with "vi" typed: an app, an open window and a page of Windows' settings](assets/quick-launcher.png)

Turn it on in the options, and <kbd>Alt</kbd>+<kbd>Space</kbd> opens a box over whatever you are
doing.

- **Finds** apps, open windows, files, folders and pages of Windows' settings, by part of their name
  or its initials. It also calculates, opens web addresses, and can lock, restart or shut down the
  computer.
- **Learns.** What you pick after typing something comes first the next time. This stays on your
  computer, and neither names nor what you typed are written down.
- <kbd>Enter</kbd> opens, <kbd>Ctrl</kbd>+<kbd>Enter</kbd> shows it in its folder, and
  <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Enter</kbd> runs it as administrator.

## File Browser

![The File Browser: a folder tree, an address bar, and folders with their sizes](assets/file-browser.png)

View > File Browser (<kbd>Ctrl</kbd>+<kbd>E</kbd>), or "Show in File Browser" on a result.

- **Works like Explorer:** folder tree, Quick access, address bar, the same right-click menus, and
  copy, paste, rename, delete and drag and drop.
- **Knows the size of every folder,** from the index, so they can be sorted by it.
- **More columns** with a right-click on a header, also from inside files: length, dimensions, date
  taken, artist, version and others.
- The options can open it with <kbd>Win</kbd>+<kbd>E</kbd>, and the search with
  <kbd>Win</kbd>+<kbd>S</kbd>.

## In Windows Explorer

![Windows Explorer with folders sorted by their size, and issai in the list on the left](assets/explorer.png)

For those who would rather stay in Windows' own Explorer, the options can add four things to it.
All are off until you turn them on, and gone again when you turn them off or uninstall issai.

- **Folder sizes** in the Size column, where Windows leaves it empty, and sorting by them.
- **<kbd>Ctrl</kbd>+<kbd>F</kbd>** searches everything below the folder you are looking at, as you
  type. <kbd>Enter</kbd> takes that Explorer window to what you picked, and
  <kbd>Ctrl</kbd>+<kbd>Enter</kbd> opens it.
- **The right-click menu** of folders and drives gets "issai", with Search Here, Disk Usage, What
  Changed and What's Using This? Files get the last one. On Windows 11 this is under "Show more
  options".
- **The list on the left** gets "issai", which shows Disk Usage and What Changed right in the window.

Two of these need code inside Explorer: a library of 0.3 MB. For the folder sizes it is there while they
are on. For the entry on the left, Explorer loads it with the first window that shows the entry, and
decides itself when to let go of it. It asks the service for the sizes on a thread of
its own and shows what has arrived, so a slow answer does not hold Explorer up. Windows has no official
way to fill in the Size column, so a future version of Windows can break that one; then folders are
shown without a size as before. Should Explorer ever crash while it is on, issai turns it off and tells
you.

## Disk Usage

![Disk Usage: folders by size with bars, file types with their colours, and a map of the whole drive](assets/disk-usage.png)

View > Disk Usage (<kbd>Ctrl</kbd>+<kbd>U</kbd>), or the notification area icon, shows what takes up
space on each drive. Since issai already knows every file, it opens at once instead of scanning,
and keeps up as files change.

- **The tree** lists folders biggest first, with their share of the folder they are in. Arrow keys
  open and close folders, <kbd>Backspace</kbd> goes up, and "Show Only This Folder" zooms in.
- **The types** add up space by extension. Selecting one lights up its files in the map.
- **The map** draws every file as a rectangle the size of the room it takes. Clicking one finds it
  in the tree; double-clicking zooms into its folder.
- Right-click anything for Explorer's menu, to open, delete or look at its properties. "Show in
  Disk Usage" on a search result opens it there.

Sizes are what files take on disk, counting compression and each hard link once; clicking the Size
column shows the size of their data instead.

## What Changed

![What Changed: a chart of what was added and freed on each of the last 30 days, and the folders and files behind it](assets/what-changed.png)

View > What Changed (<kbd>Ctrl</kbd>+<kbd>H</kbd>), or the notification area icon, shows what grew
and what was freed, from the last 24 hours up to everything recorded. It answers "where did my space
go?" when a drive is suddenly full.

- **The chart** has what was added above the line and what was freed below it, by hour for a few days
  and by day for longer. Clicking a bar lists only what happened then.
- **The list** names the folders and big files that account for most of it, also those deleted since.
  Double-clicking a folder looks inside it, and a right-click shows it in Disk Usage.

There is nothing to turn on or set up. issai follows every change anyway, so recording them adds next
to nothing: less than 0.1 s of processor time for an hour with 56,000 changed files. Files of 16 MB
and more are kept by name, and smaller ones are added up for their folder. Hours are kept for three
days and days after that, in at most 2 MB for each drive, next to its index. For drives whose index
is only in RAM this is too, and starts over when they are mounted.

It begins when issai is installed and cannot tell which program wrote a file. A file counts once the
program writing it closes it. Moving a file to another folder frees space in one and takes it in the
other; moving a whole folder is not recorded.

## Task Manager

![The Task Manager: apps with their processor, memory, disk and graphics card use, and what started each](assets/task-manager.png)

View > Task Manager (<kbd>Ctrl</kbd>+<kbd>T</kbd>), or the notification area icon.

- **Processes** are grouped by app, the heaviest first, with the total of each column above it.
  Rows hold still while you point at them. Scripts, such as those of Python and Node.js, are listed
  one by one. **Details** lists every process by itself.
- **Memory** is what ending an app gives back, wherever Windows has put it. Windows' own Task Manager
  only counts what is in RAM, and when that runs out, the biggest apps look small because they were
  moved to the page file. **In RAM** shows that part. What belongs to no app has a row too, so both
  columns add up.
- **Started By** tells which app, script or AI assistant is behind a process, and for assistants
  such as Claude Code the folder they work in.
- **Search** by name, path, service or command line, and with `cpu:>5`, `mem:>1gb`, `ram:>1gb`,
  `disk:>1mb`, `gpu:>10`, `pid:4242`, `port:3000`, `by:claude` for what Claude started, or
  `using:C:\path`, which finds what keeps a file from being deleted. "What's Using This?" on any file
  or folder does the same.
- **In place of Windows' own,** if you turn that on in the options: with
  <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Esc</kbd>, or everywhere, such as in the taskbar's menu and
  after <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Del</kbd>. Uninstalling issai brings the other one back.
- **For emergencies.** It is then kept ready in memory, and opens within milliseconds even when
  every processor is busy or no memory is left. While closed it uses no processor time.

![Performance: the last minute of every core of the processor](assets/performance.png)

**Performance** shows the last minute of the processor and each of its cores, the memory, and every
disk, network and graphics card, with their temperature, speed and model.

![Startup: programs, services and tasks that start by themselves, each with a box to turn it off](assets/startup.png)

**Startup** lists everything that starts by itself: the registry's Run keys, startup folders, Store
apps, scheduled tasks, services and drivers. Each can be turned off and on again. Nothing is
deleted, and what Windows cannot start without stays on. Parts of Windows are hidden unless you
want to see them.

## AI assistants

issai is also an [MCP](https://modelcontextprotocol.io) server, so Claude, Codex, Cursor, Gemini CLI
and any other assistant that can start one can find files anywhere on your computer in milliseconds
instead of walking folders. They can also ask what takes up space (`disk_usage`, `space_by_type`,
`space_of_matches`) and for places that commonly waste it, such as caches, build folders, old
Windows updates and the recycle bin, with how to clean each (`cleanup_candidates`), and what filled or
freed a drive lately (`disk_changes`). So "how can I free up space on C:?" or "what filled C: since
yesterday?" gets an answer in about a second, without any scripts.

They can ask what is running as well (`processes`): what keeps a file or folder from being deleted, what
is on a port, what slows the computer down, and which of five `node.exe` belongs to which project. And
what starts with Windows (`startup_programs`). They never see what a program was started with, which
can hold passwords, only the name of a script.

issai only tells: none of this deletes, ends or changes anything.

**Claude Code and Claude Desktop** are set up for you if they are installed. Claude Code picks it up
in new conversations, Claude Desktop once it is restarted. The options turn this off, which takes
issai out of Claude's settings again, and later updates leave it out. By hand:

```
claude mcp add --scope user issai -- "C:\Program Files\issai\issai.exe" mcp
```

**Slow searches:** Claude Code likes to walk whole drives with `find`, `grep -r` or `Get-ChildItem -Recurse`,
even where issai would know. *Stop Claude Code's slow searches* in the options has it ask issai first
(as a [hook](https://code.claude.com/docs/en/hooks)). issai knows how many files are in each folder, so it only
stops what would really take long, and answers from its index where it can. Off unless you turn it on.

**Codex:**

```
codex mcp add issai -- "C:\Program Files\issai\issai.exe" mcp
```

**Others** start the same command, `issai.exe mcp`, over standard input and output. Many, such as
Cursor and Gemini CLI, take this in their settings:

```json
{ "mcpServers": { "issai": { "command": "C:\\Program Files\\issai\\issai.exe", "args": ["mcp"] } } }
```

The paths that an assistant finds go into your conversation with it, and so to the company behind it.
issai itself still sends nothing anywhere. The options can leave out drives that may be encrypted
or removed (USB, VeraCrypt, virtual disks; BitLocker on an internal disk is not recognised there).

## Which drives are indexed, and where the index is kept

All mounted NTFS drives with a drive letter. Network drives, FAT, exFAT and ReFS are not.

Encryption cannot be detected reliably, so issai never saves a drive's names on another drive:

| Drive | Index |
|---|---|
| The Windows drive | saved on itself, in `%ProgramData%\issai` |
| Internal and not encrypted | saved on itself, in `X:\$issai` |
| Anything else: USB, BitLocker, VeraCrypt, virtual | in RAM only, rebuilt when mounted |

Saved indexes can only be read by administrators. `issai volumes` shows what would happen on your
computer, and `issai drive X: auto|save|ram|skip` changes it for one drive.

## Who can search

File names can be sensitive, and the index contains those of all users. The service only answers
accounts that belong to the Administrators group. Programs running under such an account can
search too, whether elevated or not.

## Measurements

From one computer with NVMe drives and hard disks, 15.5 million entries:

| | |
|---|---|
| First scan | 3 to 7 s per NVMe drive, 3 to 9 s per hard disk |
| Start with a saved index | 0.05 to 0.2 s |
| Index | 30 bytes per entry |
| Service memory | 60 to 80 MB private, with the NVMe drives' indexes saved and the hard disks' in RAM |
| Typical search | 6 to 13 ms; 54 ms for a single letter with 10.8 million results |

`issai bench` in an administrator terminal measures yours.

## Known limits

- Not yet tested on BitLocker and USB drives, or with a VeraCrypt volume dismounted while issai
  runs. They should work; please report it if they do not.
- Case is only ignored between letters of the same length in UTF-8. This covers nearly all Latin,
  Cyrillic and Greek.
- The modified date shown for a folder can be out of date after files in it were deleted.
- File contents are not searched.

## Build

With [Rust](https://rustup.rs/) and the Visual Studio C++ build tools:

```
cargo build --release
cargo build --profile explorer -p issai-explorer --lib
copy target\explorer\issai_explorer.dll target\release\issai-explorer.dll
cargo test --workspace
target\release\issai.exe install
```

`cargo build --release --features setup --bin issai-setup` then puts all three into
`issai-setup.exe`. The second and third line are the part for Windows Explorer.

`issai selftest` checks live updates, crashes and restarts against the real file system, in a
folder of its own. It needs an administrator terminal. To work on the window without the service:

```
issai serve \\.\pipe\issai-dev C:\some\folder
issai-gui --pipe \\.\pipe\issai-dev
```

The computer in the pictures is made up.

## License

[MIT](LICENSE). issai is not affiliated with voidtools.
