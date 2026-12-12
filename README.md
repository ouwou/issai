<p align="center"><img src="assets/icon.svg" width="112" alt=""></p>
<h1 align="center">issai</h1>
<p align="center">Instant file name search for Windows, with a small footprint.</p>

![The issai window: a search box above a list of files, with matching text in bold](assets/screenshot.png)

issai lists every file on your NTFS drives as you type. It reads the file table of each drive
directly instead of walking folders, then follows Windows' change journal to stay up to date.

- **Fast.** Most searches of 15.5 million files take under 10 ms.
- **Small.** One dependency, and 2 MB to download. Saved indexes are mapped from
  disk, so they only take up memory while you search.
- **Familiar.** The window and the search syntax follow those of
  [Everything](https://www.voidtools.com/), which inspired it.
- **Private.** No telemetry, and no network access except to look for updates, when you ask or if
  you turn that on. A drive's file names are never written to another drive.
- **Browses folders too.** A File Browser that works like Explorer's, with folder sizes from the
  index, in light or dark.
- **Shows what takes up space.** Disk Usage opens instantly from the same index: folders, file
  types and a map of every drive, without scanning anything.
- **Knows what is running.** A Task Manager you can search, with graphs of the processor, memory,
  disks, network and graphics card, which also tells what is using a file that cannot be deleted,
  and turns off what starts by itself. It opens at once even when the computer is at its limit.
- **Useful to Claude.** Claude Code and Claude Desktop can search with it too, and ask what takes
  up space, if you let them.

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

Press <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>F</kbd> to show or hide the window; the hotkey can be
changed in Tools > Options. Closing the window keeps it in the notification area. Files can be
dragged out of the list, and renamed with <kbd>F2</kbd>.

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
`issai find --help`), `issai space [FOLDER]` (also `--json`; see `issai space --help`), `issai status`, and `issai help` for everything else.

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

## Claude

If Claude Code or Claude Desktop is installed, setup adds issai to them as an MCP server, so that
Claude can find files anywhere on your computer in milliseconds instead of walking folders. Claude
Code picks it up in new conversations, Claude Desktop once it is restarted.

The paths that Claude finds go into your conversations, and so to Anthropic. issai itself still
sends nothing anywhere. Tools > Options turns this off, or leaves out drives that may be encrypted
or removed (USB, VeraCrypt, virtual disks; BitLocker on an internal disk is not recognised there).
Turning it off takes issai out of Claude's settings again, and later updates leave it out.

Besides searching, Claude can ask what takes up space (`disk_usage`, `space_by_type`,
`space_of_matches`) and for places that commonly waste it, such as caches, build folders, old
Windows updates and the recycle bin, with how to clean each (`cleanup_candidates`). So "how can I
free up space on C:?" gets an answer in about a second, without Claude writing scripts. issai never
deletes anything itself.

By hand: `claude mcp add --scope user issai -- "C:\Program Files\issai\issai.exe" mcp`.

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

From one computer with three NVMe drives and two encrypted hard disks, 15.5 million entries:

| | |
|---|---|
| First scan | 3 to 7 s per NVMe drive, 3 to 9 s per hard disk |
| Start with a saved index | 0.05 to 0.2 s |
| Index | 30 bytes per entry |
| Service memory | 58 MB private, with the NVMe drives' indexes saved and the hard disks' in RAM |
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
cargo test
target\release\issai.exe install
```

`cargo build --release --features setup --bin issai-setup` then puts both programs into
`issai-setup.exe`.

`issai selftest` checks live updates, crashes and restarts against the real file system, in a
folder of its own. It needs an administrator terminal. To work on the window without the service:

```
issai serve \\.\pipe\issai-dev C:\some\folder
issai-gui --pipe \\.\pipe\issai-dev
```

## License

[MIT](LICENSE). issai is not affiliated with voidtools.
