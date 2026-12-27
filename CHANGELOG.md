# Changelog

## Unreleased

- Claude Code can be kept from slow searches: with "Stop Claude Code's slow searches" in the options, it
  asks issai before it runs a command. One that would walk hundreds of thousands of files, or tens of
  thousands on a hard disk, is stopped, and gets issai's answer instead where there is one. Everything
  else runs as before.

## 0.9.2

- Ctrl+X in Search cuts the selected files, which then look faded, to move them where they are pasted.
  Only copying worked there. Cut is also in the Edit menu, and Ctrl+X and Ctrl+C work from the search
  box while no text is selected in it.
- Cutting files from several folders in the File Browser, as among search results, moves them when
  they are pasted. They looked cut, but were only copied.
- Ctrl+X and Ctrl+C work in the File Browser's folder tree.
- Cutting and copying in the File Browser takes far less work.

## 0.9.1

- Folder sizes in Explorer work beside programs that show a taskbar of their own. issai could take
  such a program for Explorer, and load its part for Explorer into it.
- The launcher also lists windows on other virtual desktops, and goes there with them.
- `issai-gui.exe --find TEXT` shows Search with a text, and `--tasks TEXT` the Task Manager, also when
  issai is open already. It used to forget the text then.
- `issai find --serve` answers one search after another, for other programs that search with issai
  while someone types. See `issai find --help`.
- `issai find --json` tells of each result whether it is `private`: on an encrypted, removable or
  network drive, so that its name should not be written down on another one.
- Right-clicking a file or folder offers to pin it, if a program that takes pins says so in the
  registry, under `HKCU\Software\issai\Pin`. Private files are left out.

## 0.9.0

- Claude and other assistants can ask issai what is running: what keeps a file or folder from being
  deleted, what is on a port, what slows the computer down, and which script and folder a process
  belongs to.
- They can also ask what starts with Windows, in one list with what is turned off or left behind.
- Neither changes anything or tells what programs were started with, as that can hold passwords. If
  the options keep some drives from Claude, programs that run from those stay unnamed.

## 0.8.3

A round of looking for mistakes in every part of issai, and for work it can do without.

- issai's service needs far less memory for open searches, finds faster, and sorts by path almost
  four times as fast. It saves what changed about half as often.
- The windows do less while they are minimized or behind others, and draw only what changed.
- In the File Browser, the selection stays on the same file when what is found or in the folder
  changes, also where several have the same name. Before, it could
  move to another one, which Delete would then take.
- The File Browser goes back to where it was when a folder cannot be opened, does not stand still
  for computers on the network that do not answer, updates what it found below a folder, and shows
  why something cannot be deleted. In its list of folders, one click opens a folder instead of
  two, and what is open stays so when a drive comes or goes.
- Closing issai no longer stops files that are still being copied or deleted.
- Alt+F4 closes the File Browser, and AltGr types letters in it.
- Search understands `ext:{jpg,png}`, `ext:tar.gz` and `<…>` around functions, and explains what it
  cannot do with others. Very long patterns can no longer keep it busy.
- The Task Manager no longer loses icons for a moment, and lists what starts with Windows anew each
  time you open that page.
- Disk Usage always shows the drive or folder it is at, and recovers by itself when issai's service
  was restarted.
- The calculator of the launcher knows `log2` and `log10`, and shows very small results in full.
  Holding Enter opens something only once.
- issai uses the colors of Windows' high contrast themes.
- Claude's searches keep to the drives they may show whatever the search says, work in folders with
  spaces, and no longer fail for some names with accents.

## 0.8.2

- F1 in Search shows the search syntax in a window of its own, set out in two columns, which can
  stay open beside the search while you type.
- Disk Usage takes far less from the computer while it is open: it looks for changes less often,
  more so behind other windows, and issai's service counts the kinds of files more than twice as
  fast.
- An open search takes half as much memory in issai's service, and sorting by size, path or date is
  faster.

## 0.8.1

- In Search, the kinds of files to look for (Everything) are on the left now, next to the cat, and
  the search field takes the rest of the bar, as in Disk Usage.

## 0.8.0

- Every window has the same look now: one row of things to click at the top, the same lists, bars,
  tabs and colors, and more room for what it shows. Nothing was taken away.
- The cat at the top left of every window leads to the others, as do Ctrl+1 to Ctrl+5, and to the
  options. The menus of Search are behind the ··· button on the right, and Alt shows them as a bar,
  which View > Menu Bar keeps there.
- Disk Usage writes names and sizes on its map, with softer colors.
- Columns share out the width of the window until you change one.
- Where issai's service is not running, the windows say so, with a button to start it.
- The options are in groups.

## 0.7.0

- issai can add to Windows' own Explorer, if you turn it on in Tools > Options: the size of every
  folder in the Size column, Ctrl+F to search the folder shown, an "issai" entry in the right-click
  menu, and one in the list on the left with Disk Usage and What Changed. Each can be turned on by
  itself, and all are gone when you turn them off or uninstall issai.
- The sizes and the entry on the left need a small part of issai inside Explorer. Should Explorer
  crash while the sizes are on, issai turns them off and tells you.
- The File Browser opens folders faster, most of all on slow drives, with a fraction of the processor
  time and memory. Columns such as Length only open files that can have such a value, and only once
  you stay in a folder. It rests while minimized.
- Pasting into a folder in the File Browser works, and a right-click on empty space offers what
  Windows has for the folder. Both failed without a word before.

## 0.6.1

- The Task Manager's Memory column now shows what ending an app gives back, wherever Windows has put
  it. Before, it only counted what was in RAM, so the biggest apps looked small when RAM ran out.
- A new In RAM column shows that part, and memory that belongs to no app has a row of its own, so
  both columns add up to the total above them. `ram:>1gb` searches by it.
- Selecting an app says how much memory ending it frees.

## 0.6.0

- What Changed (View > What Changed, Ctrl+H, or the tray icon) shows what filled your drives lately
  and what was freed: a chart by hour or day, and the folders and big files that account for it, also
  those deleted since. Click a bar to see only what happened then. A right-click on a folder in Disk
  Usage shows it for that folder.
- There is nothing to turn on. It is recorded from when this version is installed, with next to no
  processor time and at most 2 MB for each drive. What is known of a VeraCrypt volume stays in memory.
- AI assistants can ask for it too, with the new `disk_changes` tool: "what filled C: since
  yesterday?". `issai changes` shows the same in a terminal.

## 0.5.0

- A Quick Launcher, if you turn it on in Tools > Options. Alt+Space opens a box to start apps,
  switch to open windows, open files, folders and pages of Windows' settings, calculate, and lock,
  restart or shut down the computer. Typing part of a name or its initials is enough.
- It learns: what you pick after typing something comes first the next time, and fades when you
  stop using it. This stays on your computer, and neither names nor what you typed are written down.
- The Task Manager lists each Python, Node.js, PowerShell or other script by itself, instead of all
  of them as one app. Ending several that were started separately asks first.
- Its new "Started By" column tells which app, script or AI assistant is behind a process, and for
  assistants such as Claude Code the folder they work in. `by:claude` finds all that Claude started.

## 0.4.2

- A Task Manager (View > Task Manager, Ctrl+T, or the tray icon): processes by app with their
  processor, memory, disk and graphics card use, the heaviest first, and the total of each above
  its column. Rows stay in place while you point at them.
- Its Details tab lists every process by itself, under the name of its .exe.
- Its Performance tab shows the last minute of the processor and each of its cores, the memory,
  and every disk, network and graphics card, with their temperature, speed and model. Point at a
  graph to see what it was at that moment.
- Its Startup tab lists everything that starts by itself, with a box to turn it off and on: the
  registry's Run keys, startup folders, Store apps, scheduled tasks, services, drivers and what
  signs you in. What belongs to Windows is hidden unless you want to see it, and what Windows
  cannot start without stays on. Nothing is deleted: things are turned off where Windows, or else
  Autoruns, does it, so those agree, and what they or NirSoft's tools turned off can be turned on.
- It is made for when the computer is in trouble. With Ctrl+Shift+Esc or in place of Windows' own,
  it is ready before you need it, kept in memory, goes before other programs, and opens even when
  there is no memory left or the rest of issai is stuck. While closed it uses no processor time.
- It is searched as files are, by name, path, services or command line, and with `cpu:>5`,
  `mem:>1gb`, `disk:>1mb`, `gpu:>10`, `pid:`, `port:3000` and `!` for not.
- "What's Using This?" on a file or folder lists the programs that have it open, also anything
  inside a folder, so that they can be ended. The same as searching for `using:C:\path`.
- Tools > Check for Updates shows what is new in the latest version and installs it. Options can
  do that check every day and tell you; it is off unless you turn it on, and never installs
  anything by itself.
- Optionally, Ctrl+Shift+Esc opens it instead of the Task Manager of Windows (Options). Another
  option replaces that one everywhere, such as in the taskbar's menu and after Ctrl+Alt+Del. It
  still opens from Tools > Windows' Own Task Manager, and uninstalling issai brings it back.
- Fixed: the File Browser showed no files the first time it was used, and the wrong columns when
  the first folder took a while to read.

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
