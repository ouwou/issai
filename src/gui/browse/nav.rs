//! The folder tree on the left: Quick access, This PC with its drives, and below them every
//! folder, read when first opened.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::null;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::super::explorer;
use super::listing::{self, Entry, join, text, wide, z};
use super::{Browser, C_OPEN, C_OPEN_NEW_WINDOW, Event, How, Location, MAIN, open, places, poster, service};

struct Node {
    item: HTREEITEM,
    location: Option<Location>,
    /// Its folders were asked for.
    filled: bool,
}

#[derive(Default)]
pub struct Tree {
    nodes: RefCell<Vec<Node>>,
    /// By lowercase path, for showing where the window is.
    by_path: RefCell<HashMap<Vec<u16>, usize>>,
    computer: Cell<usize>,
    quick: Cell<usize>,
    quick_nodes: RefCell<Vec<usize>>,
    /// What they show, to leave them alone if nothing changed.
    quick_shown: RefCell<Vec<places::Pinned>>,
    drive_nodes: RefCell<Vec<usize>>,
    /// The nodes made for each node's folders: the first, and how many.
    children_of: RefCell<HashMap<usize, (usize, usize)>>,
}

fn key(path: &[u16]) -> Vec<u16> {
    text(path).to_lowercase().encode_utf16().collect()
}

impl Tree {
    unsafe fn insert(
        &self,
        b: &Browser,
        parent: HTREEITEM,
        label: &[u16],
        icon: i32,
        location: Option<Location>,
        children: bool,
    ) -> usize {
        unsafe {
            let index = self.nodes.borrow().len();
            let mut label = z(label);
            let mut insert: TVINSERTSTRUCTW = std::mem::zeroed();
            insert.hParent = parent;
            insert.hInsertAfter = TVI_LAST;
            insert.Anonymous.item = TVITEMW {
                mask: TVIF_TEXT | TVIF_IMAGE | TVIF_SELECTEDIMAGE | TVIF_PARAM | TVIF_CHILDREN,
                hItem: 0,
                state: 0,
                stateMask: 0,
                pszText: label.as_mut_ptr(),
                cchTextMax: 0,
                iImage: icon,
                iSelectedImage: icon,
                cChildren: children as i32,
                lParam: index as LPARAM,
            };
            let item = SendMessageW(b.tree, TVM_INSERTITEMW, 0, &insert as *const _ as LPARAM) as HTREEITEM;
            if let Some(Location::Folder(p)) = &location {
                self.by_path.borrow_mut().entry(key(p)).or_insert(index);
            }
            if location == Some(Location::Computer) {
                self.computer.set(index);
            }
            self.nodes.borrow_mut().push(Node { item, location, filled: false });
            index
        }
    }

    pub fn fill(&self, b: &Browser) {
        unsafe {
            let quick_icon = places::shell_icon(places::QUICK_ACCESS);
            let quick = self.insert(b, TVI_ROOT, &wide("Quick access"), quick_icon, None, true);
            let quick_item = self.nodes.borrow()[quick].item;
            self.quick.set(quick);
            // As last read; read again at once, and whenever it changes.
            let known = places::quick_access_known().unwrap_or_else(|| {
                places::known_folders()
                    .into_iter()
                    .map(|k| places::Pinned { name: wide(k.name), icon: places::own_icon(&k.path), path: k.path })
                    .collect()
            });
            self.set_quick_access(b, &known);
            let computer = self.insert(b, TVI_ROOT, &wide("This PC"), b.computer_icon, Some(Location::Computer), true);
            let computer_item = self.nodes.borrow()[computer].item;
            for root in places::drive_letters() {
                let label = root[..2].to_vec();
                let n =
                    self.insert(b, computer_item, &label, places::folder_icon(), Some(Location::Folder(root)), true);
                self.drive_nodes.borrow_mut().push(n);
            }
            self.nodes.borrow_mut()[computer].filled = true;
            self.nodes.borrow_mut()[quick].filled = true;
            for item in [quick_item, computer_item] {
                SendMessageW(b.tree, TVM_EXPAND, TVE_EXPAND as usize, item as LPARAM);
            }
        }
    }

    /// The folders under Quick access, as Explorer has them now.
    pub fn quick_access(&self, b: &Browser, folders: &[places::Pinned]) {
        if *self.quick_shown.borrow() == folders {
            return;
        }
        self.set_quick_access(b, folders);
        let location = b.location.borrow().clone();
        self.select(b, &location);
    }

    fn set_quick_access(&self, b: &Browser, folders: &[places::Pinned]) {
        unsafe {
            for n in self.quick_nodes.borrow_mut().drain(..) {
                let item = self.nodes.borrow()[n].item;
                SendMessageW(b.tree, TVM_DELETEITEM, 0, item as LPARAM);
                self.nodes.borrow_mut()[n].location = None;
            }
            let quick_item = self.nodes.borrow()[self.quick.get()].item;
            for f in folders {
                let location = Some(Location::Folder(f.path.clone()));
                let n = self.insert(b, quick_item, &f.name, f.icon, location, true);
                // These are shortcuts: the same folders show elsewhere in the tree with their place.
                let path = key(&f.path);
                if self.by_path.borrow().get(&path) == Some(&n) {
                    self.by_path.borrow_mut().remove(&path);
                }
                self.quick_nodes.borrow_mut().push(n);
            }
            *self.quick_shown.borrow_mut() = folders.to_vec();
            SendMessageW(b.tree, TVM_EXPAND, TVE_EXPAND as usize, quick_item as LPARAM);
        }
    }

    /// The drives with their names, once known; also when one came or went.
    pub fn drives(&self, b: &Browser, drives: &[places::Drive]) {
        unsafe {
            let computer_item = self.nodes.borrow()[self.computer.get()].item;
            let existing: Vec<(usize, Vec<u16>)> = self
                .drive_nodes
                .borrow()
                .iter()
                .filter_map(|&n| match &self.nodes.borrow()[n].location {
                    Some(Location::Folder(p)) => Some((n, p.clone())),
                    _ => None,
                })
                .collect();
            let same = existing.len() == drives.len() && existing.iter().zip(drives).all(|((_, p), d)| *p == d.root);
            if !same {
                for (n, p) in &existing {
                    let item = self.nodes.borrow()[*n].item;
                    SendMessageW(b.tree, TVM_DELETEITEM, 0, item as LPARAM);
                    self.nodes.borrow_mut()[*n].location = None;
                    self.by_path.borrow_mut().remove(&key(p));
                }
                self.drive_nodes.borrow_mut().clear();
                for d in drives {
                    let location = Some(Location::Folder(d.root.clone()));
                    let n = self.insert(b, computer_item, &d.label, d.icon, location, true);
                    self.drive_nodes.borrow_mut().push(n);
                }
                return;
            }
            for ((n, _), d) in existing.iter().zip(drives) {
                let item = self.nodes.borrow()[*n].item;
                let mut label = z(&d.label);
                let mut t: TVITEMW = std::mem::zeroed();
                t.mask = TVIF_TEXT | TVIF_IMAGE | TVIF_SELECTEDIMAGE;
                t.hItem = item;
                t.pszText = label.as_mut_ptr();
                t.iImage = d.icon;
                t.iSelectedImage = d.icon;
                SendMessageW(b.tree, TVM_SETITEMW, 0, &t as *const _ as LPARAM);
            }
        }
    }

    /// Marks where the window is, if that is in the tree.
    pub fn select(&self, b: &Browser, location: &Location) {
        unsafe {
            let node = match location {
                Location::Computer => Some(self.computer.get()),
                Location::Folder(p) => self.by_path.borrow().get(&key(p)).copied(),
            };
            let item = node.map_or(0, |n| self.nodes.borrow()[n].item);
            SendMessageW(b.tree, TVM_SELECTITEM, TVGN_CARET as usize, item as LPARAM);
            if item != 0 {
                SendMessageW(b.tree, TVM_ENSUREVISIBLE, 0, item as LPARAM);
            }
        }
    }

    pub unsafe fn notify(&self, b: &Browser, header: *const NMHDR) -> Option<LRESULT> {
        unsafe {
            match (*header).code {
                TVN_ITEMEXPANDINGW => {
                    let info = &*(header as *const NMTREEVIEWW);
                    if info.action == TVE_EXPAND {
                        self.expand(b, info.itemNew.lParam as usize);
                    }
                    Some(0)
                }
                TVN_SELCHANGEDW => {
                    let info = &*(header as *const NMTREEVIEWW);
                    if info.action == TVC_BYMOUSE || info.action == TVC_BYKEYBOARD {
                        let location =
                            self.nodes.borrow().get(info.itemNew.lParam as usize).and_then(|n| n.location.clone());
                        if let Some(l) = location
                            && *b.location.borrow() != l
                        {
                            b.go(l, How::Push, None);
                        }
                    }
                    Some(0)
                }
                _ => None,
            }
        }
    }

    /// Reads the folders in a node's folder, on another thread.
    fn expand(&self, b: &Browser, node: usize) {
        let path = {
            let mut nodes = self.nodes.borrow_mut();
            let Some(n) = nodes.get_mut(node) else { return };
            if n.filled {
                return;
            }
            n.filled = true;
            match &n.location {
                Some(Location::Folder(p)) => p.clone(),
                _ => return,
            }
        };
        let settings = b.settings.get();
        let post = poster(b.window);
        let pipe = b.pipe.clone();
        std::thread::spawn(move || {
            unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
            let mut folders: Vec<Entry> = listing::read(&path, settings, &mut |_| {})
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.is_dir())
                .collect();
            listing::sort(&mut folders, listing::Column::Name, false);
            let names: Vec<Box<[u16]>> = folders.iter().map(|e| e.name.clone()).collect();
            // Links to other folders are empty as far as the index knows.
            let links: Vec<bool> = folders.iter().map(|e| e.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).collect();
            post(Event::Children { node, folders });
            // Then which of them hold folders, to leave the expand button off those that do not.
            let known = match names.is_empty() {
                true => Vec::new(),
                false => service::have_folders(&pipe, &path, &names),
            };
            let on_disk = |i: usize| listing::has_folders(&join(&path, &names[i]), settings);
            let has = (0..names.len()).map(|i| known[i].filter(|_| !links[i]).unwrap_or_else(|| on_disk(i))).collect();
            post(Event::HasFolders { node, has });
        });
    }

    pub fn children(&self, b: &Browser, node: usize, folders: Vec<Entry>) {
        unsafe {
            let Some((item, path)) = self.nodes.borrow().get(node).and_then(|n| match &n.location {
                Some(Location::Folder(p)) => Some((n.item, p.clone())),
                _ => None,
            }) else {
                return;
            };
            if folders.is_empty() {
                let mut t: TVITEMW = std::mem::zeroed();
                t.mask = TVIF_CHILDREN;
                t.hItem = item;
                SendMessageW(b.tree, TVM_SETITEMW, 0, &t as *const _ as LPARAM);
                return;
            }
            let icon = places::folder_icon();
            let first = self.nodes.borrow().len();
            for f in &folders {
                self.insert(b, item, &f.name, icon, Some(Location::Folder(join(&path, &f.name))), true);
            }
            self.children_of.borrow_mut().insert(node, (first, folders.len()));
        }
    }

    pub fn has_folders(&self, b: &Browser, node: usize, has: Vec<bool>) {
        unsafe {
            let Some((first, count)) = self.children_of.borrow_mut().remove(&node) else { return };
            for (i, has) in has.into_iter().enumerate() {
                if has || i >= count {
                    continue;
                }
                let item = self.nodes.borrow().get(first + i).map(|n| n.item);
                if let Some(item) = item {
                    let mut t: TVITEMW = std::mem::zeroed();
                    t.mask = TVIF_CHILDREN;
                    t.hItem = item;
                    SendMessageW(b.tree, TVM_SETITEMW, 0, &t as *const _ as LPARAM);
                }
            }
        }
    }

    pub fn context_menu(&self, b: &Browser, mut x: i32, mut y: i32) {
        unsafe {
            let item = if (x, y) == (-1, -1) {
                let item = SendMessageW(b.tree, TVM_GETNEXTITEM, TVGN_CARET as usize, 0) as HTREEITEM;
                let mut r: RECT = std::mem::zeroed();
                // The item goes in where the rectangle comes out.
                std::ptr::write_unaligned(&mut r as *mut RECT as *mut HTREEITEM, item);
                SendMessageW(b.tree, TVM_GETITEMRECT, 1, &mut r as *mut _ as LPARAM);
                let mut p = POINT { x: r.left, y: r.bottom };
                ClientToScreen(b.tree, &mut p);
                (x, y) = (p.x, p.y);
                item
            } else {
                let mut hit: TVHITTESTINFO = std::mem::zeroed();
                hit.pt = POINT { x, y };
                ScreenToClient(b.tree, &mut hit.pt);
                SendMessageW(b.tree, TVM_HITTEST, 0, &mut hit as *mut _ as LPARAM) as HTREEITEM
            };
            if item == 0 {
                return;
            }
            let location = {
                let nodes = self.nodes.borrow();
                nodes.iter().find(|n| n.item == item).and_then(|n| n.location.clone())
            };
            let Some(Location::Folder(path)) = location else { return };
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, C_OPEN as usize, z(&wide("&Open")).as_ptr());
            SetMenuDefaultItem(menu, C_OPEN as u32, 0);
            AppendMenuW(menu, MF_STRING, C_OPEN_NEW_WINDOW as usize, z(&wide("Open in New &Window")).as_ptr());
            let shell = explorer::Files::new(&[z(&path)]).and_then(|f| f.menu());
            let id = match &shell {
                Ok(m) => {
                    let _ = m.fill(menu, 2, false);
                    super::list::remove_verbs(menu, m, &["open", "explore", "opennewwindow"]);
                    m.track(menu, x, y, b.window)
                }
                Err(_) => TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, b.window, null()) as u32,
            };
            DestroyMenu(menu);
            match id as u16 {
                0 => {}
                C_OPEN => b.go(Location::Folder(path), How::Push, None),
                C_OPEN_NEW_WINDOW => open(&b.pipe, b.dev, MAIN.with(|m| m.get()), Some(&text(&path)), false),
                _ if id >= explorer::FIRST => {
                    if let Ok(m) = &shell {
                        let _ = m.run(b.window, id);
                    }
                }
                _ => {}
            }
        }
    }
}
