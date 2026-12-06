# Changelog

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
