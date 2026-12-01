//! Saved searches.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::rc::Rc;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::HFONT;
use windows_sys::Win32::UI::Controls::{EM_LIMITTEXT, EM_SETSEL};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::config::folder;
use super::{modal, wide};
use crate::results::Sort;

pub const MAX: usize = 200;
const FILE: &str = "bookmarks.txt";

/// Named filters and what they put in front of a search.
pub const FILTERS: [(&str, &str); 8] = [
    ("Everything", ""),
    ("Audio", "audio:"),
    ("Archive", "zip:"),
    ("Document", "doc:"),
    ("Executable", "exe:"),
    ("Folder", "folder:"),
    ("Picture", "pic:"),
    ("Video", "video:"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub name: String,
    pub text: String,
    /// Index into `FILTERS`.
    pub filter: usize,
    pub sort: Sort,
    pub descending: bool,
}

const SORTS: [(&str, Sort); 4] =
    [("name", Sort::Name), ("size", Sort::Size), ("modified", Sort::Modified), ("path", Sort::Path)];

/// One per line; fields are separated by tabs, which neither names nor searches contain.
pub fn parse(text: &str) -> Vec<Bookmark> {
    let line = |l: &str| {
        let f: Vec<&str> = l.split('\t').collect();
        let [name, filter, sort, descending, text] = f[..] else { return None };
        Some(Bookmark {
            name: name.to_string(),
            text: text.to_string(),
            filter: FILTERS.iter().position(|x| x.0 == filter)?,
            sort: SORTS.iter().find(|x| x.0 == sort)?.1,
            descending: descending == "1",
        })
    };
    text.lines().filter_map(line).filter(|b| !b.name.is_empty()).take(MAX).collect()
}

pub fn format(all: &[Bookmark]) -> String {
    let clean = |s: &str| s.replace(['\t', '\r', '\n'], " ");
    all.iter()
        .map(|b| {
            let sort = SORTS.iter().find(|x| x.1 == b.sort).expect("all sorts are listed").0;
            let (name, text) = (clean(&b.name), clean(&b.text));
            format!("{name}\t{}\t{sort}\t{}\t{text}\n", FILTERS[b.filter].0, b.descending as u8)
        })
        .collect()
}

pub fn load() -> Vec<Bookmark> {
    folder().and_then(|d| fs::read_to_string(d.join(FILE)).ok()).map_or(Vec::new(), |t| parse(&t))
}

pub fn save(all: &[Bookmark]) -> io::Result<()> {
    let dir = folder().ok_or_else(|| io::Error::other("no local application data folder"))?;
    fs::create_dir_all(&dir)?;
    let temp = dir.join("bookmarks.tmp");
    fs::write(&temp, format(all))?;
    fs::rename(temp, dir.join(FILE))
}

const ID_NAME: i32 = 10;
const ID_LIST: i32 = 11;
const ID_RENAME: i32 = 12;
const ID_DELETE: i32 = 13;
const ID_UP: i32 = 14;
const ID_DOWN: i32 = 15;

/// Asks for a name. `None` if cancelled or left empty.
pub unsafe fn ask_name(owner: HWND, font: HFONT, dpi: i32, suggestion: &str) -> Option<String> {
    let result = Rc::new(RefCell::new(None));
    let chosen = result.clone();
    unsafe {
        modal::show(
            owner,
            font,
            dpi,
            "Add bookmark - issai",
            (388, 92),
            |d| {
                d.add("STATIC", "&Name:", 0, -1, [16, 19, 60, 20]);
                let style = WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32;
                let edit = d.add("EDIT", suggestion, style, ID_NAME, [80, 16, 292, 24]);
                d.send(ID_NAME, EM_LIMITTEXT, 200, 0);
                d.send(ID_NAME, EM_SETSEL, 0, -1);
                d.add("BUTTON", "OK", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, IDOK, [204, 54, 80, 26]);
                d.add("BUTTON", "Cancel", WS_TABSTOP, IDCANCEL, [292, 54, 80, 26]);
                edit
            },
            move |d, id, _| {
                if id == IDOK {
                    *chosen.borrow_mut() = Some(d.text(ID_NAME).trim().to_string());
                }
                id == IDOK
            },
        );
    }
    let name = result.borrow_mut().take();
    name.filter(|n| !n.is_empty())
}

/// Lets the user rename, reorder and delete. `None` if cancelled.
pub unsafe fn organize(owner: HWND, font: HFONT, dpi: i32, now: Vec<Bookmark>) -> Option<Vec<Bookmark>> {
    let all = Rc::new(RefCell::new(now));
    let accepted = Rc::new(RefCell::new(false));
    let (edited, ok) = (all.clone(), accepted.clone());
    unsafe {
        modal::show(
            owner,
            font,
            dpi,
            "Organize bookmarks - issai",
            (420, 330),
            |d| {
                let style = WS_TABSTOP | WS_BORDER | WS_VSCROLL | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32;
                let list = d.add("LISTBOX", "", style, ID_LIST, [16, 16, 290, 222]);
                let style = WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32;
                d.add("EDIT", "", style, ID_NAME, [16, 248, 290, 24]);
                d.send(ID_NAME, EM_LIMITTEXT, 200, 0);
                for (text, id, y) in [
                    ("Move &up", ID_UP, 16),
                    ("Move &down", ID_DOWN, 48),
                    ("De&lete", ID_DELETE, 80),
                    ("&Rename", ID_RENAME, 247),
                ] {
                    d.add("BUTTON", text, WS_TABSTOP, id, [316, y, 88, 26]);
                }
                d.add("BUTTON", "OK", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, IDOK, [228, 290, 84, 26]);
                d.add("BUTTON", "Cancel", WS_TABSTOP, IDCANCEL, [320, 290, 84, 26]);
                fill(d, &all.borrow(), 0);
                list
            },
            move |d, id, code| {
                let at = usize::try_from(d.send(ID_LIST, LB_GETCURSEL, 0, 0)).ok();
                // A copy, because changing the controls calls back in here.
                let mut all = edited.borrow().clone();
                let at = at.filter(|&i| i < all.len());
                let select = match (id, at) {
                    (IDOK, _) => {
                        // A name that was typed, but not confirmed with the button.
                        let name = d.text(ID_NAME).trim().to_string();
                        if let Some(b) = at.and_then(|i| all.get_mut(i)).filter(|_| !name.is_empty()) {
                            b.name = name;
                            *edited.borrow_mut() = all;
                        }
                        *ok.borrow_mut() = true;
                        return true;
                    }
                    (ID_LIST, Some(i)) if code == LBN_SELCHANGE => {
                        show_name(d, &all[i].name);
                        return false;
                    }
                    (ID_UP, Some(i)) if i > 0 => {
                        all.swap(i, i - 1);
                        i - 1
                    }
                    (ID_DOWN, Some(i)) if i + 1 < all.len() => {
                        all.swap(i, i + 1);
                        i + 1
                    }
                    (ID_DELETE, Some(i)) => {
                        all.remove(i);
                        i.min(all.len().saturating_sub(1))
                    }
                    (ID_RENAME, Some(i)) => {
                        let name = d.text(ID_NAME).trim().to_string();
                        if name.is_empty() {
                            return false;
                        }
                        all[i].name = name;
                        i
                    }
                    _ => return false,
                };
                *edited.borrow_mut() = all.clone();
                fill(d, &all, select);
                SetFocus(GetDlgItem(d.window, ID_LIST));
                false
            },
        );
    }
    let accepted = *accepted.borrow();
    accepted.then(|| all.borrow().clone())
}

fn fill(d: &modal::Dialog, all: &[Bookmark], select: usize) {
    d.send(ID_LIST, LB_RESETCONTENT, 0, 0);
    for b in all {
        d.send(ID_LIST, LB_ADDSTRING, 0, wide(&b.name).as_ptr() as isize);
    }
    d.send(ID_LIST, LB_SETCURSEL, select, 0);
    show_name(d, all.get(select).map_or("", |b| &b.name));
}

fn show_name(d: &modal::Dialog, name: &str) {
    unsafe { SetDlgItemTextW(d.window, ID_NAME, wide(name).as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let b = |name: &str, text: &str, filter, sort| Bookmark {
            name: name.into(),
            text: text.into(),
            filter,
            sort,
            descending: filter == 2,
        };
        let all = [
            b("Видео", "size:>1gb | \"a b\"", 7, Sort::Size),
            b("all & more", "", 0, Sort::Path),
            b("x", "y", 2, Sort::Modified),
        ];
        assert_eq!(parse(&format(&all)), all);
        let odd = b("tab\tand\nline", "a\tb", 0, Sort::Name);
        assert_eq!(parse(&format(&[odd]))[0].name, "tab and line");
        assert!(parse("nonsense\n\na\tb\tc\td\te\n\tAudio\tname\t0\tx\n").is_empty());
    }
}
