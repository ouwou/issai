# Changelog

## 0.3.0

- A File Browser (View > File Browser, Ctrl+E, or "Show in File Browser" on a result): folders
  as in Explorer, with a folder tree, address bar, toolbar, search box, sizes of folders from the
  index, and the usual copy, paste, rename, delete and right-click menus.
- The file browser's Quick access shows the folders pinned there, as Explorer does, and changes
  as soon as a folder is pinned or unpinned, in issai or in Explorer.
- Dark mode: issai follows Windows' light or dark setting for apps, and switches when it does.
  Options has a Theme choice: Same as Windows, Light or Dark. High contrast always wins.
- Right-click a column header in the file browser to choose columns, as in Explorer: Date
  created, Date accessed, Attributes, and values read from inside files: Length, Dimensions, Date
  taken, Title, Artists, Album, Bit rate, Camera model, File version and more. They are read on
  several threads, the rows on screen first, and kept while issai runs, so sorting by them does
  not stall the window. Files only in the cloud are not downloaded to read them.
- Optionally, Win+S opens the search and Win+E the file browser (Options).
- Ctrl+L, F4 or a click on the address bar shows the full path, all selected, as in Explorer.
  It understands %VARIABLES%, shell: folders, relative paths and program names.
- `issai find` has options: `--limit N`, `--all`, `--sort name|size|modified|path`, `--desc`
  and `--json`, and `issai find --help`. Each line now has the date modified, folders end in \,
  and it says when more results are left out. Fixed "1 results".
- `issai space` has options too: `--limit N`, `--all`, `--types N` (`--no-types` to skip, which is
  much faster), `--data`, `--json` and `--help`. Every other command answers `--help` instead of taking it as input.
- Updating restarts issai's tray icon and hotkeys if they were running, as you rather than with
  administrator rights.
- Fixed a crash when a second file browser window opened.
- Updating issai no longer fails when a program it replaces is in use.

## 0.2.0

- Disk Usage (View > Disk Usage, Ctrl+U) shows what takes up space: folders biggest first, space
  by file type, and a map of every file on the drive. It opens at once from the index instead of
  scanning, and follows changes as they happen.
- "Show in Disk Usage" on a search result, and `issai space [FOLDER]` on the command line.
- Claude can ask what takes up space, and where space is commonly wasted, with new MCP tools:
  `disk_usage`, `space_by_type`, `space_of_matches` and `cleanup_candidates`.
- The index now knows what each file takes on disk, including compressed and sparse files. After
  updating, each drive is scanned once more to learn this.
- A new icon: a cat face.

## 0.1.3

- Claude can search with issai: setup adds it to Claude Code and Claude Desktop as an MCP server
  (`issai mcp`). Tools > Options turns this off, or leaves out drives that may be encrypted or
  removed.
- Searches also understand `regex:`, `parent:` and `in:`, `{a,b}` choices, `src\**\*.rs`, the words
  OR, AND and NOT, and names from other tools such as `dir:`, `type:` and `modified:`.
- Patterns with a folder in them, such as `C:\Users\*.pdf`, are much faster.

## 0.1.2

- New files show up within about a second, also while something is selected. The selection stays
  on its file, and a scrolled list stays in place.
- The search is only repeated when a file that changed could match it.
- Files can be dragged out of the list, and renamed with F2.
- Files opened from issai start in their own folder.
- While drives are indexed for the first time, the status bar says so.
- Ctrl+Backspace deletes a word, and Tab moves between the search box and the list. Coming back to
  the window leaves the focus where it was.
- Drives no longer show up as files named ".", and right-clicking a column header no longer opens
  the menu of a file.
- Pressing Enter after typing a new name for a bookmark keeps that name.
- Fixed a crash of the service when thousands of files that match an open search were created and
  deleted again.

## 0.1.1

- The download is now a single program, `issai-setup.exe`, which installs or updates issai.

## 0.1.0

First release.
