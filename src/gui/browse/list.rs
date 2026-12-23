//! The list of files: what it shows, how it is drawn, and what can be done with what is selected.

use std::collections::{HashMap, HashSet};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::DataExchange::{
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, RegisterClipboardFormatW,
};
use windows_sys::Win32::System::Ole::CF_HDROP;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::super::explorer;
use super::listing::{self, Column, Entry, extension, join, text, wide, z};
use super::pictures::{Job, Key, Kind};
use super::*;

/// On the icon, the name or the check box of a row.
const LVHT_ONITEM: u32 = LVHT_ONITEMICON | LVHT_ONITEMLABEL | LVHT_ONITEMSTATEICON;
/// Opening more than this many at once asks first, as Explorer does.
const MANY: usize = 15;
/// Most rows whose size is added up for the status bar.
const MAX_ADDED: usize = 200_000;

fn default_width(c: Column) -> i32 {
    match c {
        Column::Name => 280,
        Column::Modified => 150,
        Column::Type => 150,
        Column::Size => 90,
        Column::Folder => 320,
        Column::Free => 100,
        Column::Created | Column::Accessed | Column::Taken | Column::MediaCreated => 150,
        Column::Attributes => 70,
        Column::Length | Column::Bitrate | Column::Year => 80,
        Column::Dimensions => 100,
        Column::FrameRate => 120,
        Column::Title | Column::Album | Column::Artists => 180,
        _ => 130,
    }
}

/// Whether a column's value is read from inside it: not from folders, not from files whose type
/// has none, and not from files only in the cloud, which reading would download.
fn has_detail(e: &Entry, column: Column) -> bool {
    const RECALL: u32 = FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    !e.is_dir() && e.attributes & RECALL == 0 && e.reader.gives(column)
}

impl Browser {
    pub(super) fn column_title(&self, c: Column) -> String {
        let computer = *self.listed.borrow() == Location::Computer;
        match c {
            Column::Size if computer => "Total Size".into(),
            Column::Free => "Free Space".into(),
            c => c.title().into(),
        }
    }

    /// The columns for what is shown, if they changed.
    pub(super) unsafe fn set_columns(&self) {
        unsafe {
            let chosen = with_store(|s| s.columns.clone());
            let wanted: Vec<Column> = if *self.listed.borrow() == Location::Computer {
                vec![Column::Name, Column::Type, Column::Size, Column::Free]
            } else if self.searching.get() {
                // Where each was found, after its name.
                let mut all = vec![Column::Name, Column::Folder];
                all.extend(chosen.into_iter().skip(1));
                all
            } else {
                chosen
            };
            let same = *self.columns.borrow() == wanted;
            if !same {
                let old = self.columns.borrow().len();
                for _ in 0..old {
                    SendMessageW(self.list, LVM_DELETECOLUMN, 0, 0);
                }
                for (i, &c) in wanted.iter().enumerate() {
                    let mut title = z(&wide(&self.column_title(c)));
                    let mut column: LVCOLUMNW = std::mem::zeroed();
                    column.mask = LVCF_TEXT | LVCF_FMT | LVCF_WIDTH;
                    column.fmt = if matches!(c, Column::Size | Column::Free) { LVCFMT_RIGHT } else { LVCFMT_LEFT };
                    column.cx = self.scaled(with_store(|s| s.widths.get(&c).copied()).unwrap_or(default_width(c)));
                    column.pszText = title.as_mut_ptr();
                    SendMessageW(self.list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
                }
                *self.columns.borrow_mut() = wanted;
                self.ask_all_details();
            }
            self.show_sort();
        }
    }

    unsafe fn show_sort(&self) {
        unsafe {
            let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
            let (column, descending) = self.sort.get();
            let columns = self.columns.borrow().clone();
            for (i, c) in columns.iter().enumerate() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if *c == column {
                    item.fmt |= if descending { HDF_SORTDOWN } else { HDF_SORTUP };
                }
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    pub(super) unsafe fn set_mode(&self, mode: Mode, remember: bool) {
        unsafe {
            let old = self.mode.replace(mode);
            let style = GetWindowLongPtrW(self.list, GWL_STYLE) as u32;
            let wanted = (style & !LVS_TYPEMASK) | mode.style();
            if wanted != style {
                SetWindowLongPtrW(self.list, GWL_STYLE, wanted as isize);
            }
            if mode.is_big() {
                let px = self.scaled(mode.size());
                let blank = ImageList_Create(px, px, ILC_COLOR32, 0, 1);
                SendMessageW(self.list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, blank as LPARAM);
                let old_blank = self.blank.replace(blank);
                if old_blank != 0 {
                    ImageList_Destroy(old_blank);
                }
                SendMessageW(self.list, LVM_SETICONSPACING, 0, -1);
            }
            if old != mode {
                self.pictures.restart(self.generation.get());
                self.cache.borrow_mut().pending.clear();
                self.ahead.set(0);
                if !mode.is_big() {
                    self.forget_pictures();
                }
                if let Some(f) = self.focused() {
                    SendMessageW(self.list, LVM_ENSUREVISIBLE, f, 0);
                }
            }
            if remember {
                self.remember_view();
                self.prefetch(0);
            }
            InvalidateRect(self.list, null(), 1);
        }
    }

    /// Calls `f` with what is in a row.
    pub(super) fn entry<T>(&self, row: usize, f: impl FnOnce(&Entry) -> T) -> Option<T> {
        let index = *self.rows.borrow().get(row)? as usize;
        if self.searching.get() {
            self.found.borrow().get(index).map(f)
        } else {
            self.entries.borrow().get(index).map(f)
        }
    }

    pub(super) fn row_path(&self, row: usize) -> Option<Vec<u16>> {
        let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
        self.entry(row, |e| e.path(&listed))
    }

    pub(super) fn top_index(&self) -> Option<usize> {
        let top = unsafe { SendMessageW(self.list, LVM_GETTOPINDEX, 0, 0) };
        usize::try_from(top).ok()
    }

    fn next_item(&self, after: isize, flags: u32) -> Option<usize> {
        let found = unsafe { SendMessageW(self.list, LVM_GETNEXTITEM, after as usize, flags as LPARAM) };
        usize::try_from(found).ok()
    }

    pub(super) fn focused(&self) -> Option<usize> {
        self.next_item(-1, LVNI_FOCUSED)
    }

    pub(super) fn selected_count(&self) -> usize {
        unsafe { SendMessageW(self.list, LVM_GETSELECTEDCOUNT, 0, 0) as usize }
    }

    fn selected_rows(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = -1isize;
        while let Some(i) = self.next_item(at, LVNI_SELECTED) {
            out.push(i);
            at = i as isize;
        }
        out
    }

    pub(super) fn focused_name(&self) -> Option<Box<[u16]>> {
        self.focused().and_then(|r| self.entry(r, |e| e.name.clone()))
    }

    pub(super) fn selected_paths(&self) -> Vec<Vec<u16>> {
        self.selected_rows().into_iter().filter_map(|r| self.row_path(r)).collect()
    }

    unsafe fn set_state(&self, row: isize, state: u32, on: bool) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = state;
            item.state = if on { state } else { 0 };
            SendMessageW(self.list, LVM_SETITEMSTATE, row as usize, &item as *const _ as LPARAM);
        }
    }

    pub(super) unsafe fn select_only(&self, row: usize) {
        unsafe {
            self.set_state(-1, LVIS_SELECTED, false);
            self.set_state(row as isize, LVIS_SELECTED | LVIS_FOCUSED, true);
            SendMessageW(self.list, LVM_SETSELECTIONMARK, 0, row as LPARAM);
            SendMessageW(self.list, LVM_ENSUREVISIBLE, row, 0);
        }
    }

    /// Shows the entries, filtered by what is typed, keeping what was selected.
    pub(super) unsafe fn show_rows(&self, keep: bool) {
        unsafe {
            let restore = self.restore.borrow_mut().take().unwrap_or_else(|| self.selection());
            let rows: Vec<u32> = {
                let filter = self.filter.borrow();
                let searching = self.searching.get();
                let source = if searching { self.found.borrow() } else { self.entries.borrow() };
                (0..source.len() as u32)
                    .filter(|&i| {
                        searching
                            || filter.is_empty()
                            || text(source[i as usize].display()).to_lowercase().contains(&*filter)
                    })
                    .collect()
            };
            let count = rows.len();
            *self.rows.borrow_mut() = rows;
            let flags = if keep { LVSICF_NOSCROLL } else { 0 };
            SendMessageW(self.list, LVM_SETITEMCOUNT, count, flags as LPARAM);
            self.set_state(-1, LVIS_SELECTED | LVIS_FOCUSED, false);
            // The index and the folder may not agree on capitals.
            let key = |p: &[u16]| text(p).to_lowercase();
            let by_path: HashMap<String, usize> = {
                let wanted: HashSet<String> =
                    restore.selected.iter().chain(restore.focused.iter()).map(|p| key(p)).collect();
                // Most rows can be told apart by the name alone. Drives have none.
                let names: HashSet<&str> = wanted.iter().map(|p| p.rsplit('\\').next().unwrap_or(p)).collect();
                let rows = if wanted.is_empty() { 0 } else { count };
                (0..rows)
                    .filter(|&r| self.entry(r, |e| names.contains(&*key(&e.name)) || names.contains("")) == Some(true))
                    .filter_map(|r| self.row_path(r).map(|p| (key(&p), r)).filter(|(p, _)| wanted.contains(p)))
                    .collect()
            };
            for path in &restore.selected {
                if let Some(&r) = by_path.get(&key(path)) {
                    self.set_state(r as isize, LVIS_SELECTED, true);
                }
            }
            let focus = restore.focused.as_ref().and_then(|p| by_path.get(&key(p)).copied());
            match focus {
                Some(r) => {
                    self.set_state(r as isize, LVIS_FOCUSED, true);
                    SendMessageW(self.list, LVM_SETSELECTIONMARK, 0, r as LPARAM);
                    if !keep {
                        SendMessageW(self.list, LVM_ENSUREVISIBLE, r, 0);
                    }
                }
                None if count > 0 => {
                    self.set_state(0, LVIS_FOCUSED, true);
                    if !keep {
                        SendMessageW(self.list, LVM_ENSUREVISIBLE, 0, 0);
                    }
                }
                None => {}
            }
            if let Some(top) = restore.top.filter(|_| keep && self.mode.get() == Mode::Details)
                && let Some(now) = self.top_index()
                && now != top
            {
                let mut r = RECT { left: LVIR_BOUNDS as i32, top: 0, right: 0, bottom: 0 };
                SendMessageW(self.list, LVM_GETITEMRECT, 0, &mut r as *mut _ as LPARAM);
                let dy = (top as i32 - now as i32) * (r.bottom - r.top);
                SendMessageW(self.list, LVM_SCROLL, 0, dy as LPARAM);
            }
            // A folder just made gets its name typed now.
            let new = self.name_new.borrow().clone();
            if let Some(name) = new {
                let row = (0..count).find(|&r| self.entry(r, |e| e.name == name).unwrap_or(false));
                if let Some(row) = row {
                    self.name_new.borrow_mut().take();
                    self.select_only(row);
                    SetFocus(self.list);
                    SendMessageW(self.list, LVM_EDITLABELW, row, 0);
                }
            }
            InvalidateRect(self.list, null(), 0);
            self.selection_changed();
        }
    }

    pub(super) unsafe fn resort(&self) {
        unsafe {
            *self.restore.borrow_mut() = Some(self.selection());
            let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
            self.sort_entries(&mut self.entries.borrow_mut(), &listed);
            self.sort_entries(&mut self.found.borrow_mut(), &listed);
            self.show_sort();
            self.show_rows(true);
            if let Some(f) = self.focused() {
                SendMessageW(self.list, LVM_ENSUREVISIBLE, f, 0);
            }
        }
    }

    /// For values that arrived: in order again, staying where the list is scrolled to, rather
    /// than following a row that moves.
    pub(super) unsafe fn resort_in_place(&self) {
        unsafe {
            *self.restore.borrow_mut() = Some(Restore { top: self.top_index(), ..self.selection() });
            let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
            self.sort_entries(&mut self.entries.borrow_mut(), &listed);
            self.sort_entries(&mut self.found.borrow_mut(), &listed);
            self.show_rows(true);
        }
    }

    /// Sorts by a column; the same one again turns the order around.
    pub(super) fn sort_by(&self, column: Column, descending: Option<bool>) {
        let (now, was) = self.sort.get();
        let descending = descending.unwrap_or(if column == now { !was } else { column.starts_descending() });
        self.sort.set((column, descending));
        self.details.hurry(column.is_detail());
        unsafe { self.resort() };
        self.remember_view();
    }

    /// The status bar and which commands can be used.
    pub(super) fn selection_changed(&self) {
        unsafe {
            let count = self.rows.borrow().len();
            let items = |n: usize| format!("{} item{}", self.formats.number(n as u64), if n == 1 { "" } else { "s" });
            let mut first = items(count);
            // Room of its own for what may not fit beside the count.
            let mut third = String::new();
            if self.searching.get() {
                first += " found";
                third = self.search_note.borrow().clone();
            }
            let reading = self.details.waiting();
            if reading > 0 && third.is_empty() && !self.detail_columns().is_empty() {
                third = format!("Reading details of {} files...", self.formats.number(reading as u64));
            }
            let selected = self.selected_count();
            let mut second = String::new();
            if selected > 0 {
                second = format!("{} selected", items(selected));
                if selected <= MAX_ADDED {
                    let rows = self.selected_rows();
                    let mut total = 0u64;
                    let mut all_files = true;
                    for r in rows {
                        self.entry(r, |e| {
                            if e.is_dir() {
                                match e.sum {
                                    Some(s) => total += s.size,
                                    None => all_files = false,
                                }
                            } else {
                                total += e.size;
                            }
                        });
                    }
                    if all_files {
                        second += &format!("  {}", human(total));
                        if total >= 1024 && selected == 1 {
                            second += &format!(" ({} bytes)", self.formats.number(total));
                        }
                    }
                }
            }
            SendMessageW(self.status, SB_SETTEXTW, 0, z(&wide(&first)).as_ptr() as LPARAM);
            SendMessageW(self.status, SB_SETTEXTW, 1, z(&wide(&second)).as_ptr() as LPARAM);
            SendMessageW(self.status, SB_SETTEXTW, 2, z(&wide(&third)).as_ptr() as LPARAM);

            let folder = self.current_folder().is_some();
            let computer = *self.listed.borrow() == Location::Computer;
            let in_folder_items = selected > 0 && !computer;
            let shell_ids = RegisterClipboardFormatW(z(&wide("Shell IDList Array")).as_ptr());
            let can_paste = folder
                && (IsClipboardFormatAvailable(CF_HDROP as u32) != 0 || IsClipboardFormatAvailable(shell_ids) != 0);
            for (id, on) in [
                (C_NEW_FOLDER, folder),
                (C_CUT, in_folder_items),
                (C_COPY, selected > 0),
                (C_PASTE, can_paste),
                (C_RENAME, selected == 1 && !computer),
                (C_DELETE, in_folder_items),
                (C_TERMINAL, folder),
                (C_USAGE, folder),
            ] {
                toolbar::enable(self.tools, id, on);
            }
        }
    }

    pub(super) unsafe fn notify(&self, header: *const NMHDR) -> Option<LRESULT> {
        unsafe {
            let from = (*header).hwndFrom;
            let code = (*header).code;
            if from == self.tree {
                if code == NM_CUSTOMDRAW {
                    return Some(look::behind_branch(&mut *(header as *mut NMTVCUSTOMDRAW)) as LRESULT);
                }
                return self.folders.notify(self, header);
            }
            if code == TTN_GETDISPINFOW {
                let info = &mut *(header as *mut NMTTDISPINFOW);
                let id = (*header).idFrom as u16;
                if let Some(b) = NAV.iter().chain(REFRESH.iter()).chain(TOOLS.iter()).find(|b| b.id == id) {
                    let t = wide(b.text);
                    let n = t.len().min(info.szText.len() - 1);
                    info.szText[..n].copy_from_slice(&t[..n]);
                    info.szText[n] = 0;
                    info.lpszText = info.szText.as_mut_ptr();
                }
                return Some(0);
            }
            if code == TBN_DROPDOWN {
                let info = &*(header as *const NMTOOLBARW);
                self.command(info.iItem as u16);
                return Some(TBDDRET_DEFAULT as LRESULT);
            }
            if from != self.list {
                return None;
            }
            match code {
                LVN_GETDISPINFOW => {
                    self.display(&mut (*(header as *mut NMLVDISPINFOW)).item);
                    Some(0)
                }
                LVN_ODCACHEHINT => {
                    self.prefetch((*(header as *const NMLVCACHEHINT)).iTo.max(0) as usize);
                    Some(0)
                }
                LVN_ODFINDITEMW => Some(self.find(&*(header as *const NMLVFINDITEMW))),
                LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
                    if !self.selection_posted.replace(true) {
                        PostMessageW(self.window, WM_SELECTION, 0, 0);
                    }
                    Some(0)
                }
                LVN_ITEMACTIVATE => {
                    let ctrl = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0;
                    self.command(if ctrl { C_OPEN_NEW_WINDOW } else { C_OPEN });
                    Some(0)
                }
                LVN_COLUMNCLICK => {
                    let info = &*(header as *const NMLISTVIEW);
                    let column = self.columns.borrow().get(info.iSubItem as usize).copied();
                    if let Some(c) = column {
                        self.sort_by(c, None);
                    }
                    Some(0)
                }
                LVN_BEGINDRAG | LVN_BEGINRDRAG => {
                    let paths: Vec<Vec<u16>> = self.selected_paths().iter().map(|p| z(p)).collect();
                    if !paths.is_empty()
                        && let Ok(files) = explorer::Files::new(&paths)
                    {
                        let _ = files.drag(self.window);
                    }
                    Some(0)
                }
                LVN_BEGINLABELEDITW => Some(self.begin_rename(&(*(header as *const NMLVDISPINFOW)).item)),
                LVN_ENDLABELEDITW => {
                    let item = &(*(header as *const NMLVDISPINFOW)).item;
                    let renaming = self.renaming.borrow_mut().take();
                    if let Some((path, hidden_extension)) = renaming
                        && !item.pszText.is_null()
                    {
                        let len = (0..).take_while(|&i| *item.pszText.add(i) != 0).count();
                        let mut typed = text(std::slice::from_raw_parts(item.pszText, len));
                        if let Some(ext) = hidden_extension {
                            typed = format!("{}.{}", typed.trim_end(), text(&ext));
                        }
                        let boxed = Box::into_raw(Box::new((path, typed)));
                        PostMessageW(self.window, WM_RENAMED, 0, boxed as LPARAM);
                    }
                    Some(0)
                }
                LVN_GETEMPTYMARKUP => {
                    let info = &mut *(header as *mut NMLVEMPTYMARKUP);
                    let message = if let Some(p) = self.problem.borrow().clone() {
                        p
                    } else if self.loading.get() {
                        "Working on it...".into()
                    } else if self.searching.get() || !self.filter.borrow().is_empty() {
                        "No items match your search.".into()
                    } else {
                        "This folder is empty.".into()
                    };
                    let t = wide(&message);
                    let n = t.len().min(info.szMarkup.len() - 1);
                    info.szMarkup[..n].copy_from_slice(&t[..n]);
                    info.szMarkup[n] = 0;
                    info.dwFlags = EMF_CENTERED;
                    Some(1)
                }
                NM_CUSTOMDRAW => Some(self.custom_draw(&mut *(header as *mut NMLVCUSTOMDRAW))),
                _ => None,
            }
        }
    }

    unsafe fn display(&self, item: &mut LVITEMW) {
        unsafe {
            let row = item.iItem as usize;
            let big = self.mode.get().is_big();
            let column = self.columns.borrow().get(item.iSubItem as usize).copied().unwrap_or(Column::Name);
            let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
            let drop_row = self.drop_row.get();
            let date = |t: u64| {
                if t > 0 { wide(&super::super::text::date(filetime_to_unix(t))) } else { Vec::new() }
            };
            self.entry(row, |e| {
                if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
                    let cell: Vec<u16> = match column {
                        Column::Name => e.display().to_vec(),
                        Column::Modified if e.modified > 0 => {
                            wide(&super::super::text::date(filetime_to_unix(e.modified)))
                        }
                        Column::Modified => Vec::new(),
                        Column::Type => e.kind.to_vec(),
                        Column::Size => match (e.space, e.is_dir(), e.sum) {
                            (Some((total, _)), _, _) => wide(&human(total)),
                            (None, true, Some(s)) => wide(&human(s.size)),
                            (None, true, None) => Vec::new(),
                            (None, false, _) => wide(&human(e.size)),
                        },
                        Column::Folder => e.folder.as_deref().unwrap_or_default().to_vec(),
                        Column::Free => e.space.map(|(_, free)| wide(&human(free))).unwrap_or_default(),
                        Column::Created => date(e.created),
                        Column::Accessed => date(e.accessed),
                        Column::Attributes => wide(&listing::attribute_letters(e.attributes)),
                        c => self.detail_text(e, &listed, c),
                    };
                    let n = cell.len().min(item.cchTextMax as usize - 1);
                    std::ptr::copy_nonoverlapping(cell.as_ptr(), item.pszText, n);
                    *item.pszText.add(n) = 0;
                }
                let path: Option<Arc<[u16]>> = e.own_icon.then(|| z(&e.path(&listed)).into());
                let (icon, overlay) = match &path {
                    Some(p) => match self.own.borrow().get(p) {
                        Some(&(i, o)) if i >= 0 => (i, o),
                        Some(_) => (e.icon, 0),
                        None => {
                            self.ask_own(p.clone(), row);
                            (e.icon, 0)
                        }
                    },
                    None => (e.icon, e.overlay),
                };
                if item.mask & LVIF_IMAGE != 0 {
                    item.iImage = if big { I_IMAGENONE } else { icon };
                }
                if item.mask & LVIF_STATE != 0 {
                    let mut state = (overlay as u32) << 8 & LVIS_OVERLAYMASK;
                    let cut = !self.cut.borrow().is_empty() && self.cut.borrow().contains(&e.path(&listed));
                    if e.is_hidden() || cut {
                        state |= LVIS_CUT;
                    }
                    if drop_row == Some(row) {
                        state |= LVIS_DROPHILITED;
                    }
                    item.state |= state;
                }
            });
        }
    }

    fn ask_own(&self, path: Arc<[u16]>, row: usize) {
        if self.own_pending.borrow_mut().insert(path.clone(), row).is_none() {
            let key = Key::Icon(-1, 0);
            self.pictures.ask(Job { generation: self.generation.get(), kind: Kind::Own, path, size: 16, key });
        }
    }

    /// Typing the start of a name goes to it.
    unsafe fn find(&self, info: &NMLVFINDITEMW) -> LRESULT {
        unsafe {
            if info.lvfi.flags & (LVFI_STRING | LVFI_PARTIAL) == 0 || info.lvfi.psz.is_null() {
                return -1;
            }
            let len = (0..).take_while(|&i| *info.lvfi.psz.add(i) != 0).count();
            let wanted = text(std::slice::from_raw_parts(info.lvfi.psz, len)).to_lowercase();
            let count = self.rows.borrow().len();
            if count == 0 {
                return -1;
            }
            let start = (info.iStart.max(0) as usize).min(count);
            for k in 0..count {
                let row = (start + k) % count;
                if self.entry(row, |e| text(e.display()).to_lowercase().starts_with(&wanted)).unwrap_or(false) {
                    return row as LRESULT;
                }
            }
            -1
        }
    }

    unsafe fn custom_draw(&self, draw: &mut NMLVCUSTOMDRAW) -> LRESULT {
        unsafe {
            let is_big = self.mode.get().is_big();
            match draw.nmcd.dwDrawStage {
                CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as LRESULT,
                CDDS_ITEMPREPAINT => {
                    (look::behind_row(draw) | if is_big { CDRF_NOTIFYPOSTPAINT } else { 0 }) as LRESULT
                }
                CDDS_ITEMPOSTPAINT => {
                    self.draw_picture(draw.nmcd.hdc, draw.nmcd.dwItemSpec);
                    CDRF_DODEFAULT as LRESULT
                }
                _ => CDRF_DODEFAULT as LRESULT,
            }
        }
    }

    /// The thumbnail or icon of a row in the big views, or for now a smaller icon until it is made.
    unsafe fn draw_picture(&self, dc: HDC, row: usize) {
        unsafe {
            let mut r = RECT { left: LVIR_ICON as i32, top: 0, right: 0, bottom: 0 };
            if SendMessageW(self.list, LVM_GETITEMRECT, row, &mut r as *mut _ as LPARAM) == 0 {
                return;
            }
            let px = self.scaled(self.mode.get().size());
            let area = RECT {
                left: r.left + (r.right - r.left - px) / 2,
                top: r.top + (r.bottom - r.top - px) / 2,
                right: r.left + (r.right - r.left - px) / 2 + px,
                bottom: r.top + (r.bottom - r.top - px) / 2 + px,
            };
            let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
            let Some((path, dir, modified, own, icon, hidden)) = self.entry(row, |e| {
                let path: Arc<[u16]> = z(&e.path(&listed)).into();
                (path, e.is_dir(), e.modified, e.own_icon, e.icon, e.is_hidden())
            }) else {
                return;
            };
            let faded = hidden || self.cut.borrow().contains(&path[..path.len() - 1]);
            let memory = CreateCompatibleDC(dc);
            let generation = self.generation.get();
            let drawn = 'drawn: {
                if !dir && !own {
                    let key = Key::Path(path.clone(), modified, px);
                    let cache = self.cache.borrow();
                    match cache.map.get(&key) {
                        Some(Some(p)) => {
                            pictures::draw(dc, memory, p, area, faded);
                            break 'drawn true;
                        }
                        Some(None) => {}
                        None => {
                            drop(cache);
                            if self.cache.borrow_mut().pending.insert(key.clone(), row).is_none() {
                                let job = Job { generation, kind: Kind::Thumbnail, path: path.clone(), size: px, key };
                                self.pictures.ask(job);
                            }
                        }
                    }
                }
                let index = if own {
                    match self.own.borrow().get(&path) {
                        Some(&(i, _)) if i >= 0 => i,
                        Some(_) => icon,
                        None => {
                            self.ask_own(path.clone(), row);
                            icon
                        }
                    }
                } else {
                    icon
                };
                let key = Key::Icon(index, px);
                let cache = self.cache.borrow();
                match cache.map.get(&key) {
                    Some(Some(p)) => {
                        pictures::draw(dc, memory, p, area, faded);
                        true
                    }
                    found => {
                        if found.is_none() && !cache.pending.contains_key(&key) {
                            drop(cache);
                            self.cache.borrow_mut().pending.insert(key.clone(), row);
                            self.pictures.ask(Job { generation, kind: Kind::Icon, path: path.clone(), size: px, key });
                        }
                        false
                    }
                }
            };
            DeleteDC(memory);
            if !drawn {
                let small = self.scaled(32).min(px);
                let x = area.left + (px - small) / 2;
                let y = area.top + (px - small) / 2;
                let style = ILD_TRANSPARENT | if faded { ILD_BLEND50 } else { 0 };
                let index = if own { self.own.borrow().get(&path).map_or(icon, |o| o.0.max(0)) } else { icon };
                ImageList_Draw(self.large_icons, index, dc, x, y, style);
            }
        }
    }

    /// Asks for the pictures of what is not on screen yet, for scrolling without waiting.
    /// Asks for the pictures that follow the last row on screen.
    pub(super) fn prefetch(&self, shown: usize) {
        let mode = self.mode.get();
        if !mode.is_big() {
            return;
        }
        let px = self.scaled(mode.size());
        let room = (PICTURE_BUDGET / (px * px * 4) as usize / 2).min(PICTURES_AHEAD);
        // Not a few for every step of scrolling.
        let (from, to) = (self.ahead.get().max(shown), shown + room);
        if to < from + room / 2 {
            return;
        }
        self.ahead.set(to);
        let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
        let generation = self.generation.get();
        let count = self.rows.borrow().len().min(to);
        let mut jobs = Vec::new();
        {
            let cache = self.cache.borrow();
            for row in from..count {
                self.entry(row, |e| {
                    if e.is_dir() || e.own_icon {
                        return;
                    }
                    let path: Arc<[u16]> = z(&e.path(&listed)).into();
                    let key = Key::Path(path.clone(), e.modified, px);
                    if !cache.map.contains_key(&key) {
                        jobs.push(Job { generation, kind: Kind::Thumbnail, path, size: px, key });
                    }
                });
            }
        }
        self.pictures.ask_later(jobs);
    }

    // ---- doing things with the selection

    /// Puts files on the clipboard, and shows the ones to be moved as such.
    pub(super) fn to_clipboard(&self, paths: Vec<Vec<u16>>, cut: bool) {
        if paths.is_empty() {
            return;
        }
        unsafe {
            let terminated: Vec<Vec<u16>> = paths.iter().map(|p| z(p)).collect();
            let outcome = explorer::Files::new(&terminated).and_then(|f| if cut { f.cut() } else { f.copy() });
            if outcome.is_ok() {
                self.cut.borrow_mut().clear();
                if cut {
                    self.cut.borrow_mut().extend(paths);
                }
                self.cut_sequence.set(GetClipboardSequenceNumber());
                InvalidateRect(self.list, null(), 0);
            }
            self.selection_changed();
            if let Err(e) = outcome {
                SendMessageW(self.status, SB_SETTEXTW, 1, z(&wide(&e.to_string())).as_ptr() as LPARAM);
            }
        }
    }

    pub(super) fn item_command(&self, id: u16) {
        unsafe {
            let window = self.window;
            match id {
                C_OPEN => self.open_selected(false),
                C_OPEN_NEW_WINDOW => self.open_selected(true),
                C_SELECT_ALL => self.set_state(-1, LVIS_SELECTED, true),
                C_SELECT_NONE => self.set_state(-1, LVIS_SELECTED, false),
                C_INVERT => {
                    let count = self.rows.borrow().len();
                    let selected: std::collections::HashSet<usize> = self.selected_rows().into_iter().collect();
                    for r in 0..count {
                        self.set_state(r as isize, LVIS_SELECTED, !selected.contains(&r));
                    }
                }
                C_COPY_PATH => {
                    let quoted: Vec<Vec<u16>> = self
                        .selected_paths()
                        .into_iter()
                        .map(|p| [&[b'"' as u16][..], &p, &[b'"' as u16]].concat())
                        .collect();
                    if !quoted.is_empty() {
                        super::super::copy(window, quoted.join(&[b'\r' as u16, b'\n' as u16][..]));
                    }
                }
                C_CUT | C_COPY => {
                    // A drive can be copied, but not moved.
                    if id == C_COPY || *self.listed.borrow() != Location::Computer {
                        self.to_clipboard(self.selected_paths(), id == C_CUT);
                    }
                }
                C_PASTE => {
                    let Some(folder) = self.current_folder() else { return };
                    let folder = z(&folder);
                    self.ops.run(move |owner| {
                        if let Ok(m) = explorer::background(&folder) {
                            let _ = m.run_verb(owner, "paste");
                        }
                    });
                }
                C_DELETE | C_DELETE_FOR_GOOD => {
                    if *self.listed.borrow() == Location::Computer {
                        return;
                    }
                    let paths: Vec<Vec<u16>> = self.selected_paths().iter().map(|p| z(p)).collect();
                    if paths.is_empty() {
                        return;
                    }
                    // What comes after takes the place of what is deleted, as in Explorer.
                    let rows = self.selected_rows();
                    let after = rows.last().map(|&r| r + 1).filter(|&r| r < self.rows.borrow().len());
                    let next = after.or_else(|| rows.first().and_then(|&r| r.checked_sub(1)));
                    let focus = next.and_then(|r| self.row_path(r));
                    let restore =
                        Restore { selected: focus.iter().cloned().collect(), focused: focus, top: self.top_index() };
                    *self.after_delete.borrow_mut() = Some((self.selected_paths(), restore));
                    let for_good = id == C_DELETE_FOR_GOOD;
                    let (post, generation) = (poster(self.window), self.generation.get());
                    self.ops.run(move |owner| {
                        match explorer::Files::new(&paths) {
                            Ok(f) => _ = if for_good { f.delete_for_good(owner) } else { f.delete(owner) },
                            Err(e) => {
                                let what = text(paths[0].strip_suffix(&[0]).unwrap_or(&paths[0]));
                                let message = z(&wide(&format!("{what}\n\nThis cannot be deleted: {e}")));
                                let title = z(&wide("Delete"));
                                MessageBoxW(owner, message.as_ptr(), title.as_ptr(), MB_ICONERROR);
                            }
                        }
                        // Only the folder itself is watched, and not what is below it.
                        post(Event::Changed { generation });
                    });
                }
                C_RENAME => {
                    if let Some(row) = self.focused().filter(|&r| self.selected_rows().contains(&r)) {
                        SetFocus(self.list);
                        SendMessageW(self.list, LVM_EDITLABELW, row, 0);
                    }
                }
                C_PROPERTIES => {
                    let paths: Vec<Vec<u16>> = self.selected_paths().iter().map(|p| z(p)).collect();
                    if !paths.is_empty() {
                        if let Ok(f) = explorer::Files::new(&paths) {
                            let _ = f.properties();
                        }
                    } else if let Some(folder) = self.current_folder() {
                        SHObjectProperties(window, SHOP_FILEPATH as u32, z(&folder).as_ptr(), null());
                    }
                }
                C_NEW_FOLDER => self.new_folder(),
                _ => {}
            }
        }
    }

    unsafe fn new_folder(&self) {
        unsafe {
            let Some(folder) = self.current_folder() else { return };
            let mut name = wide("New folder");
            let mut n = 2;
            while GetFileAttributesW(listing::for_windows(&join(&folder, &name)).as_ptr()) != INVALID_FILE_ATTRIBUTES {
                name = wide(&format!("New folder ({n})"));
                n += 1;
            }
            if CreateDirectoryW(listing::for_windows(&join(&folder, &name)).as_ptr(), null()) == 0 {
                let e = std::io::Error::last_os_error().to_string();
                let message = z(&wide(e.split(" (os error").next().unwrap_or(&e)));
                MessageBoxW(self.window, message.as_ptr(), z(&wide("New Folder")).as_ptr(), MB_ICONERROR);
                return;
            }
            self.clear_search();
            *self.name_new.borrow_mut() = Some(name.into());
            self.reload();
        }
    }

    unsafe fn open_selected(&self, new_window: bool) {
        unsafe {
            let picks: Vec<(Vec<u16>, bool)> = self
                .selected_rows()
                .into_iter()
                .filter_map(|r| {
                    let path = self.row_path(r)?;
                    self.entry(r, |e| (path, e.is_dir()))
                })
                .collect();
            if picks.is_empty() {
                return;
            }
            if picks.len() > MANY {
                let question = z(&wide(&format!("Are you sure you want to open {} items?", picks.len())));
                let answer =
                    MessageBoxW(self.window, question.as_ptr(), z(&wide("Open")).as_ptr(), MB_YESNO | MB_ICONQUESTION);
                if answer != IDYES {
                    return;
                }
            }
            let single = picks.len() == 1;
            let main = MAIN.with(|m| m.get());
            for (path, dir) in picks {
                let target = if dir {
                    Some(path.clone())
                } else if text(&extension(&path)) == "lnk" {
                    shortcut_folder(&path)
                } else {
                    None
                };
                match target {
                    Some(folder) if single && !new_window => {
                        self.go(Location::Folder(folder), How::Push, None);
                        return;
                    }
                    Some(folder) => open(&self.pipe, self.dev, main, Some(&text(&folder)), false),
                    None => shell_open(path.clone(), listing::parent(&path), None),
                }
            }
        }
    }

    pub(super) unsafe fn finish_rename(&self, path: Vec<u16>, typed: &str) {
        unsafe {
            let name = match super::super::text::file_name(typed) {
                Ok(n) => n,
                Err(why) => {
                    let message = z(&wide(&format!("The name cannot be used: {why}.")));
                    MessageBoxW(self.window, message.as_ptr(), z(&wide("Rename")).as_ptr(), MB_ICONWARNING);
                    return;
                }
            };
            if wide(name) == listing::last_name(&path) {
                return;
            }
            match explorer::rename(self.window, &z(&path), &z(&wide(name))) {
                Ok(true) => {
                    let new = join(&listing::parent(&path).unwrap_or_default(), &wide(name));
                    *self.restore.borrow_mut() =
                        Some(Restore { selected: vec![new.clone()], focused: Some(new), top: self.top_index() });
                    self.reload();
                }
                Ok(false) => {}
                Err(e) => {
                    let message = z(&wide(&e.to_string()));
                    MessageBoxW(self.window, message.as_ptr(), z(&wide("Rename")).as_ptr(), MB_ICONERROR);
                }
            }
        }
    }

    unsafe fn begin_rename(&self, item: &LVITEMW) -> LRESULT {
        unsafe {
            let row = item.iItem as usize;
            if *self.listed.borrow() == Location::Computer {
                return 1;
            }
            let Some(path) = self.row_path(row) else { return 1 };
            let Some((name, shown, dir)) = self.entry(row, |e| (e.name.to_vec(), e.shown as usize, e.is_dir())) else {
                return 1;
            };
            let edit = SendMessageW(self.list, LVM_GETEDITCONTROL, 0, 0) as HWND;
            let (typed, hidden, stem) = if shown < name.len() {
                (name[..shown].to_vec(), Some(name[shown + 1..].to_vec()), shown)
            } else {
                let dot = name.iter().rposition(|&c| c == b'.' as u16).filter(|&d| d > 0 && !dir);
                (name.clone(), None, dot.unwrap_or(name.len()))
            };
            SetWindowTextW(edit, z(&typed).as_ptr());
            // After the list has selected everything, the name without its type.
            PostMessageW(edit, EM_SETSEL, 0, stem as LPARAM);
            *self.renaming.borrow_mut() = Some((path, hidden));
            0
        }
    }

    /// Which columns are shown, as on a right click on Explorer's column headers.
    unsafe fn column_menu(&self, x: i32, y: i32) {
        unsafe {
            if *self.listed.borrow() == Location::Computer {
                return;
            }
            let chosen = with_store(|s| s.columns.clone());
            let menu = CreatePopupMenu();
            for (i, &c) in Column::CHOICES.iter().enumerate() {
                if c == Column::Length {
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                }
                let mut flags = MF_STRING;
                if chosen.contains(&c) {
                    flags |= MF_CHECKED;
                }
                if c == Column::Name {
                    flags |= MF_GRAYED;
                }
                AppendMenuW(menu, flags, (C_COLUMN + i as u16) as usize, z(&wide(c.title())).as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, C_FIT_COLUMNS as usize, z(&wide("Size All Columns to &Fit")).as_ptr());
            let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null()) as u16;
            DestroyMenu(menu);
            if id == C_FIT_COLUMNS {
                for i in 0..self.columns.borrow().len() {
                    SendMessageW(self.list, LVM_SETCOLUMNWIDTH, i, LVSCW_AUTOSIZE_USEHEADER as LPARAM);
                }
            } else if let Some(&c) = id.checked_sub(C_COLUMN).and_then(|i| Column::CHOICES.get(i as usize)) {
                self.toggle_column(c);
            }
        }
    }

    unsafe fn toggle_column(&self, c: Column) {
        unsafe {
            let shown = with_store(|s| {
                let shown = match s.columns.iter().position(|&x| x == c) {
                    Some(i) => {
                        s.columns.remove(i);
                        false
                    }
                    None => {
                        s.columns.push(c);
                        // In the order of the menu.
                        s.columns.sort_by_key(|c| Column::CHOICES.iter().position(|x| x == c));
                        true
                    }
                };
                s.save();
                shown
            });
            if !shown && self.sort.get().0 == c {
                self.sort.set((Column::Name, false));
            }
            self.set_columns();
            self.resort();
        }
    }

    // ---- values from inside files

    /// The columns of them shown.
    /// Draws one row again.
    pub(super) fn redraw(&self, row: usize) {
        unsafe { SendMessageW(self.list, LVM_REDRAWITEMS, row, row as LPARAM) };
    }

    /// Draws only some columns again, where the list has them.
    pub(super) fn redraw_columns(&self, which: impl Fn(Column) -> bool) {
        unsafe {
            if self.mode.get() != Mode::Details {
                InvalidateRect(self.list, null(), 0);
                return;
            }
            let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
            let mut all: RECT = std::mem::zeroed();
            GetClientRect(self.list, &mut all);
            let scrolled = GetScrollPos(self.list, SB_HORZ);
            for (i, _) in self.columns.borrow().iter().enumerate().filter(|(_, c)| which(**c)) {
                let mut r: RECT = std::mem::zeroed();
                SendMessageW(header, HDM_GETITEMRECT, i, &mut r as *mut _ as LPARAM);
                let r = RECT { left: r.left - scrolled, top: r.bottom, right: r.right - scrolled, bottom: all.bottom };
                InvalidateRect(self.list, &r, 0);
            }
        }
    }

    /// The mouse went down on the list. On a folder that may be the first half of a double click,
    /// and the disk gets a head start.
    pub(super) fn pressed(&self, x: i32, y: i32) {
        unsafe {
            let mut hit: LVHITTESTINFO = std::mem::zeroed();
            hit.pt = POINT { x, y };
            let row = SendMessageW(self.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
            let Ok(row) = usize::try_from(row) else { return };
            if self.entry(row, Entry::is_dir) != Some(true) {
                return;
            }
            let Some(path) = self.row_path(row).filter(|p| *p != *self.read_ahead.borrow()) else { return };
            *self.read_ahead.borrow_mut() = path.clone();
            std::thread::spawn(move || listing::read_ahead(&path));
        }
    }

    fn detail_columns(&self) -> Vec<Column> {
        self.columns.borrow().iter().copied().filter(|c| c.is_detail()).collect()
    }

    /// Of those, the ones neither known nor asked for yet.
    fn missing_details(&self, path: &[u16], modified: u64, columns: &[Column]) -> Vec<Column> {
        let done = KNOWN.with(|k| k.borrow().get(path).filter(|k| k.modified == modified).map_or(0, |k| k.done));
        let pending = self.details_pending.borrow().get(path).copied().unwrap_or(0);
        columns.iter().copied().filter(|c| (done | pending) & c.bit() == 0).collect()
    }

    fn detail_job(&self, path: &[u16], modified: u64, columns: Vec<Column>) -> details::Job {
        let bits = columns.iter().fold(0, |b, c| b | c.bit());
        *self.details_pending.borrow_mut().entry(path.into()).or_default() |= bits;
        details::Job { generation: self.generation.get(), path: z(path).into(), modified, columns }
    }

    /// What a cell shows, asking for it if it is not known yet.
    fn detail_text(&self, e: &Entry, listed: &[u16], c: Column) -> Vec<u16> {
        if !has_detail(e, c) {
            return Vec::new();
        }
        let path = e.path(listed);
        let known = KNOWN.with(|k| {
            let k = k.borrow();
            let known = k.get(&*path).filter(|k| k.modified == e.modified && k.done & c.bit() != 0)?;
            Some(known.value(c).map(|v| v.text.to_vec()).unwrap_or_default())
        });
        if let Some(text) = known {
            return text;
        }
        // On screen: ahead of the rest of the folder, even if that already asked for it.
        if self.details_urgent.borrow_mut().insert(path.clone().into()) {
            let columns: Vec<Column> = self.detail_columns().into_iter().filter(|&c| has_detail(e, c)).collect();
            let missing = self.missing_details(&path, e.modified, &columns);
            let wanted = if missing.is_empty() { columns } else { missing };
            let job = self.detail_job(&path, e.modified, wanted);
            self.details.ask(job);
        }
        Vec::new()
    }

    /// Everything shown that is not known yet, from the top down, after what is on screen.
    pub(super) fn ask_all_details(&self) {
        let columns = self.detail_columns();
        if columns.is_empty() {
            return;
        }
        let listed = self.listed.borrow().folder().map(<[u16]>::to_vec).unwrap_or_default();
        let paths: Vec<(Vec<u16>, u64, Vec<Column>)> = {
            let rows = self.rows.borrow();
            let all = if self.searching.get() { self.found.borrow() } else { self.entries.borrow() };
            rows.iter()
                .filter_map(|&i| all.get(i as usize))
                .filter_map(|e| {
                    let wanted: Vec<Column> = columns.iter().copied().filter(|&c| has_detail(e, c)).collect();
                    (!wanted.is_empty()).then(|| (e.path(&listed), e.modified, wanted))
                })
                .collect()
        };
        let jobs: Vec<details::Job> = paths
            .into_iter()
            .filter_map(|(path, modified, columns)| {
                let missing = self.missing_details(&path, modified, &columns);
                (!missing.is_empty()).then(|| self.detail_job(&path, modified, missing))
            })
            .collect();
        if !jobs.is_empty() {
            self.details.ask_later(jobs);
            self.selection_changed();
        }
    }

    pub(super) fn restart_details(&self) {
        self.details.restart(self.generation.get());
        self.details_pending.borrow_mut().clear();
        self.details_urgent.borrow_mut().clear();
    }

    pub(super) fn details_done(&self, done: details::Done) {
        if done.generation != self.generation.get() {
            return;
        }
        let path: Box<[u16]> = done.path[..done.path.len().saturating_sub(1)].into();
        let bits = done.values.iter().fold(0, |b, (c, _)| b | c.bit());
        // What is out of sight changes nothing that is shown, unless the order.
        if self.sort.get().0.is_detail() || self.details_urgent.borrow().contains(&path) {
            self.details_new.set(true);
        }
        if let Some(pending) = self.details_pending.borrow_mut().get_mut(&path) {
            *pending &= !bits;
        }
        KNOWN.with(|k| {
            let mut k = k.borrow_mut();
            if k.len() > MAX_KNOWN {
                k.clear();
                // Those on screen are asked for again.
                self.details_urgent.borrow_mut().clear();
            }
            let known = k.entry(path).or_default();
            if known.modified != done.modified {
                *known = Known { modified: done.modified, ..Default::default() };
            }
            known.done |= bits;
            for (c, value) in done.values {
                known.values.retain(|(x, _)| *x != c);
                if let Some(v) = value {
                    known.values.push((c, v));
                }
            }
        });
        if done.last {
            self.show_details();
        } else if self.details_new.get() && !self.details_timer.replace(true) {
            // Sorting again is more than painting, and moves rows: not as often.
            let ms = if self.sort.get().0.is_detail() { 400 } else { 100 };
            unsafe { SetTimer(self.window, TIMER_DETAILS, ms, None) };
        }
    }

    pub(super) fn show_details(&self) {
        unsafe {
            KillTimer(self.window, TIMER_DETAILS);
            self.details_timer.set(false);
            if !self.details_new.replace(false) {
                return;
            }
            if self.sort.get().0.is_detail() {
                self.resort_in_place();
            } else {
                self.redraw_columns(Column::is_detail);
            }
            self.selection_changed();
        }
    }

    /// In the order chosen, with what is known of the files for values from inside them.
    pub(super) fn sort_entries(&self, entries: &mut [Entry], listed: &[u16]) {
        let (column, descending) = self.sort.get();
        if !column.is_detail() {
            listing::sort(entries, column, descending);
            return;
        }
        KNOWN.with(|k| {
            let k = k.borrow();
            listing::sort_by_detail(entries, descending, &|e| {
                if !has_detail(e, column) {
                    return None;
                }
                let known = k.get(&*e.path(listed)).filter(|k| k.modified == e.modified)?;
                known.value(column).map(|v| v.order.clone())
            });
        });
    }

    pub(super) unsafe fn context_menu(&self, mut x: i32, mut y: i32) {
        unsafe {
            if (x, y) == (-1, -1) {
                let row = self.focused().filter(|&r| self.selected_rows().contains(&r));
                let mut p = POINT { x: self.scaled(20), y: self.scaled(20) };
                if let Some(row) = row {
                    let mut r = RECT { left: LVIR_LABEL as i32, top: 0, right: 0, bottom: 0 };
                    SendMessageW(self.list, LVM_GETITEMRECT, row, &mut r as *mut _ as LPARAM);
                    p = POINT { x: r.left, y: r.bottom };
                }
                ClientToScreen(self.list, &mut p);
                (x, y) = (p.x, p.y);
            } else {
                let mut p = POINT { x, y };
                ScreenToClient(self.list, &mut p);
                let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
                let mut hr: RECT = std::mem::zeroed();
                if IsWindowVisible(header) != 0 {
                    GetClientRect(header, &mut hr);
                    if p.y < hr.bottom {
                        self.column_menu(x, y);
                        return;
                    }
                }
                let mut hit: LVHITTESTINFO = std::mem::zeroed();
                hit.pt = p;
                let row = SendMessageW(self.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
                match usize::try_from(row) {
                    Ok(row) if hit.flags & LVHT_ONITEM != 0 => {
                        if !self.selected_rows().contains(&row) {
                            self.select_only(row);
                        }
                    }
                    _ => self.set_state(-1, LVIS_SELECTED, false),
                }
            }
            if self.selected_count() > 0 {
                self.item_menu(x, y);
            } else {
                self.background_menu(x, y);
            }
        }
    }

    unsafe fn item_menu(&self, x: i32, y: i32) {
        unsafe {
            let paths: Vec<Vec<u16>> = self.selected_paths().iter().map(|p| z(p)).collect();
            let all_folders = self.selected_rows().iter().all(|&r| self.entry(r, |e| e.is_dir()).unwrap_or(false));
            let pinner = match &self.selected_paths()[..] {
                [path] => super::super::pin::offered(&text(path)).map(|p| (p, text(path))),
                _ => None,
            };
            let menu = CreatePopupMenu();
            if all_folders && paths.len() == 1 {
                AppendMenuW(menu, MF_STRING, C_OPEN as usize, z(&wide("&Open")).as_ptr());
                SetMenuDefaultItem(menu, C_OPEN as u32, 0);
                AppendMenuW(menu, MF_STRING, C_OPEN_NEW_WINDOW as usize, z(&wide("Open in New &Window")).as_ptr());
            }
            let shell = explorer::Files::new(&paths).and_then(|f| f.menu());
            let id = match &shell {
                Ok(m) => {
                    let position = GetMenuItemCount(menu) as u32;
                    let _ = m.fill(menu, position, paths.len() == 1);
                    if all_folders && paths.len() == 1 {
                        // Explorer's own Open would open Explorer.
                        remove_verbs(menu, m, &["open", "explore", "opennewwindow"]);
                    }
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                    AppendMenuW(menu, MF_STRING, C_COPY_PATH as usize, z(&wide("Copy Full &Path")).as_ptr());
                    if paths.len() == 1 {
                        AppendMenuW(menu, MF_STRING, C_USERS as usize, z(&wide("What's Using This?")).as_ptr());
                    }
                    if let Some((p, _)) = &pinner {
                        AppendMenuW(menu, MF_STRING, C_PIN as usize, z(&wide(&p.title())).as_ptr());
                    }
                    m.track(menu, x, y, self.window)
                }
                Err(_) => {
                    for (cid, title) in [
                        (C_OPEN, "&Open"),
                        (C_COPY, "&Copy"),
                        (C_COPY_PATH, "Copy Full &Path"),
                        (C_DELETE, "&Delete"),
                        (C_PROPERTIES, "P&roperties"),
                    ] {
                        AppendMenuW(menu, MF_STRING, cid as usize, z(&wide(title)).as_ptr());
                    }
                    TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null()) as u32
                }
            };
            DestroyMenu(menu);
            if let Some((pinner, path)) = pinner.filter(|_| id == C_PIN as u32) {
                pinner.pin(path);
            } else if (1..explorer::FIRST).contains(&id) {
                self.command(id as u16);
            } else if id >= explorer::FIRST
                && let Ok(m) = &shell
            {
                if m.is_rename(id) {
                    self.command(C_RENAME);
                } else {
                    let verb = m.verb(id);
                    if verb == "cut" {
                        self.command(C_CUT);
                    } else if let Err(e) = m.run(self.window, id) {
                        SendMessageW(self.status, SB_SETTEXTW, 1, z(&wide(&e.to_string())).as_ptr() as LPARAM);
                    }
                }
            }
        }
    }

    unsafe fn background_menu(&self, x: i32, y: i32) {
        unsafe {
            let menu = CreatePopupMenu();
            let folder = self.current_folder();
            let shell = folder.as_ref().and_then(|f| explorer::background(&z(f)).ok());
            if let Some(m) = &shell {
                let _ = m.fill(menu, 0, false);
                remove_unfilled(menu);
            }
            let sort = CreatePopupMenu();
            let (now, descending) = self.sort.get();
            let columns = self.columns.borrow().clone();
            for c in &columns {
                let id = C_SORT_BY + Column::ALL.iter().position(|x| x == c).unwrap_or(0) as u16;
                AppendMenuW(sort, MF_STRING, id as usize, z(&wide(&self.column_title(*c))).as_ptr());
                if *c == now {
                    CheckMenuRadioItem(sort, id as u32, id as u32, id as u32, MF_BYCOMMAND);
                }
            }
            AppendMenuW(sort, MF_SEPARATOR, 0, null());
            AppendMenuW(sort, MF_STRING, C_ASCENDING as usize, z(&wide("&Ascending")).as_ptr());
            AppendMenuW(sort, MF_STRING, C_DESCENDING as usize, z(&wide("D&escending")).as_ptr());
            let chosen = if descending { C_DESCENDING } else { C_ASCENDING } as u32;
            CheckMenuRadioItem(sort, chosen, chosen, chosen, MF_BYCOMMAND);
            // Added last, because other programs put theirs wherever they like.
            for (i, (kind, what, title)) in [
                (MF_POPUP, self.view_items() as usize, "&View"),
                (MF_POPUP, sort as usize, "S&ort by"),
                (MF_STRING, C_REFRESH as usize, "R&efresh"),
                (MF_SEPARATOR, 0, ""),
            ]
            .into_iter()
            .enumerate()
            {
                InsertMenuW(menu, i as u32, MF_BYPOSITION | kind, what, z(&wide(title)).as_ptr());
            }
            let id = match &shell {
                Some(m) => m.track(menu, x, y, self.window),
                None => TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null()) as u32,
            };
            DestroyMenu(menu);
            if (1..explorer::FIRST).contains(&id) {
                self.command(id as u16);
            } else if id >= explorer::FIRST
                && let Some(m) = &shell
            {
                let verb = m.verb(id);
                if verb.is_empty() || verb.starts_with("new") {
                    let names = self.entries.borrow().iter().map(|e| e.name.clone()).collect();
                    *self.before.borrow_mut() = Some((Instant::now(), names));
                }
                if verb == "paste" {
                    self.command(C_PASTE);
                } else if let Err(e) = m.run(self.window, id) {
                    SendMessageW(self.status, SB_SETTEXTW, 1, z(&wide(&e.to_string())).as_ptr() as LPARAM);
                }
            }
        }
    }
}

/// Takes out the entries that do these.
pub(super) unsafe fn remove_verbs(menu: HMENU, m: &explorer::Menu, verbs: &[&str]) {
    unsafe {
        let mut i = GetMenuItemCount(menu) - 1;
        while i >= 0 {
            let id = GetMenuItemID(menu, i);
            if id != u32::MAX && id >= explorer::FIRST && verbs.contains(&m.verb(id).as_str()) {
                DeleteMenu(menu, i as u32, MF_BYPOSITION);
            }
            i -= 1;
        }
    }
}

/// Takes out the submenus in a menu for empty space that Windows only fills in for Explorer itself.
/// Those have a single entry without a title until then. Also separators that separate nothing.
unsafe fn remove_unfilled(menu: HMENU) {
    unsafe {
        for i in (0..GetMenuItemCount(menu)).rev() {
            let sub = GetSubMenu(menu, i);
            if !sub.is_null() && GetMenuItemCount(sub) == 1 && GetMenuStringW(sub, 0, null_mut(), 0, MF_BYPOSITION) == 0
            {
                DeleteMenu(menu, i as u32, MF_BYPOSITION);
            }
        }
        // For a submenu, the same part of the state is how many entries it has.
        let is_separator =
            |i: i32| GetSubMenu(menu, i).is_null() && GetMenuState(menu, i as u32, MF_BYPOSITION) & MF_SEPARATOR != 0;
        for i in (0..GetMenuItemCount(menu)).rev() {
            if is_separator(i) && (i == 0 || is_separator(i - 1)) {
                DeleteMenu(menu, i as u32, MF_BYPOSITION);
            }
        }
    }
}

/// Where a shortcut goes, if that is a folder.
unsafe fn shortcut_folder(path: &[u16]) -> Option<Vec<u16>> {
    use crate::com::Object;
    use std::ffi::c_void;
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows_sys::core::{GUID, HRESULT};
    const SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    const FILE_LOAD: usize = 5;
    const LINK_GET_PATH: usize = 3;
    unsafe {
        let link = Object::from_call(|out| {
            CoCreateInstance(&SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &ISHELL_LINK_W, out)
        })
        .ok()?;
        let file = link.query(&IPERSIST_FILE).ok()?;
        type Load = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT;
        let load: Load = std::mem::transmute(file.method(FILE_LOAD));
        if load(file.0, z(path).as_ptr(), 0) < 0 {
            return None;
        }
        type GetPath = unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut WIN32_FIND_DATAW, u32) -> HRESULT;
        let get: GetPath = std::mem::transmute(link.method(LINK_GET_PATH));
        let mut buf = vec![0u16; 1024];
        if get(link.0, buf.as_mut_ptr(), buf.len() as i32, null_mut(), 0) != 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0)?;
        let target = buf[..end].to_vec();
        let path = z(&target);
        let attributes = super::in_time(&target, move || GetFileAttributesW(path.as_ptr()))?;
        (attributes != INVALID_FILE_ATTRIBUTES && attributes & FILE_ATTRIBUTE_DIRECTORY != 0)
            .then(|| listing::normalize(&text(&target)))
            .flatten()
    }
}

/// Where in the list things are dropped.
pub struct DropPlace {
    pub window: HWND,
}

impl ops::Place for DropPlace {
    fn folder_at(&self, point: Option<POINT>) -> Option<Vec<u16>> {
        with(self.window, |b| unsafe {
            let before = b.drop_row.get();
            let mut target = None;
            let mut row_hit = None;
            if let Some(point) = point {
                let mut p = point;
                ScreenToClient(b.list, &mut p);
                let mut hit: LVHITTESTINFO = std::mem::zeroed();
                hit.pt = p;
                let row = SendMessageW(b.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
                if let Ok(row) = usize::try_from(row)
                    && hit.flags & LVHT_ONITEM != 0
                    && b.entry(row, |e| e.is_dir()).unwrap_or(false)
                {
                    row_hit = Some(row);
                    target = b.row_path(row);
                }
                if target.is_none() {
                    target = b.current_folder();
                }
            }
            b.drop_row.set(row_hit);
            if before != row_hit {
                for row in [before, row_hit].into_iter().flatten() {
                    SendMessageW(b.list, LVM_REDRAWITEMS, row, row as LPARAM);
                }
                UpdateWindow(b.list);
            }
            target.map(|t| z(&t))
        })
        .flatten()
    }
}
