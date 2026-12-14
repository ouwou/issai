//! The options window.

use std::cell::Cell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::HFONT;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::modal;

const ID_HOTKEY: i32 = 10;
const ID_BACKGROUND: i32 = 11;
const ID_STARTUP: i32 = 12;
const ID_CLAUDE: i32 = 13;
const ID_EVERYWHERE: i32 = 14;
const ID_WIN_S: i32 = 15;
const ID_WIN_E: i32 = 16;
const ID_THEME: i32 = 17;
const ID_CTRL_SHIFT_ESC: i32 = 18;
const ID_UPDATES: i32 = 19;
const ID_REPLACE: i32 = 20;
const ID_LAUNCHER: i32 = 21;
const ID_MENU: i32 = 22;
const ID_CTRL_F: i32 = 23;
const ID_SIZES: i32 = 24;
const ID_SIDE: i32 = 25;

#[derive(Clone, Copy)]
pub struct Choices {
    pub hotkey: u16,
    pub background: bool,
    pub startup: bool,
    pub claude: bool,
    pub claude_everywhere: bool,
    pub win_s: bool,
    pub win_e: bool,
    pub ctrl_shift_esc: bool,
    pub launcher: bool,
    /// Wherever else Windows would open its Task Manager. Changing it takes administrator rights.
    pub replace: bool,
    /// The rest is about Windows Explorer: its right-click menu, searching, sizes of folders, and
    /// the list on its left side.
    pub menu: bool,
    pub ctrl_f: bool,
    pub folder_sizes: bool,
    pub side: bool,
    pub updates: bool,
    pub theme: super::theme::Choice,
}

/// Shows the window and waits. `None` if cancelled.
pub unsafe fn ask(owner: HWND, font: HFONT, dpi: i32, now: Choices) -> Option<Choices> {
    let result = Rc::new(Cell::new(None));
    let chosen = result.clone();
    unsafe {
        modal::show(
            owner,
            font,
            dpi,
            "Options - issai",
            (388, 534),
            |d| {
                let check = WS_TABSTOP | BS_AUTOCHECKBOX as u32;
                d.add("STATIC", "Show or hide &hotkey:", 0, -1, [16, 19, 150, 20]);
                let hotkey = d.add("msctls_hotkey32", "", WS_TABSTOP | WS_BORDER, ID_HOTKEY, [172, 16, 200, 24]);
                // A plain letter would make it impossible to type that letter anywhere.
                const NONE_OR_SHIFT: usize = 1 | 2;
                const CONTROL_ALT: isize = 6;
                d.send(ID_HOTKEY, HKM_SETRULES, NONE_OR_SHIFT, CONTROL_ALT);
                d.send(ID_HOTKEY, HKM_SETHOTKEY, now.hotkey as usize, 0);
                let text = "&Keep running in the notification area when closed";
                d.add("BUTTON", text, check, ID_BACKGROUND, [16, 52, 360, 22]);
                d.send(ID_BACKGROUND, BM_SETCHECK, now.background as usize, 0);
                let text = "&Start with Windows, in the background";
                d.add("BUTTON", text, check, ID_STARTUP, [16, 78, 360, 22]);
                d.send(ID_STARTUP, BM_SETCHECK, now.startup as usize, 0);
                let text = "Let &Claude search with issai (Claude Code, Claude Desktop)";
                d.add("BUTTON", text, check, ID_CLAUDE, [16, 104, 360, 22]);
                d.send(ID_CLAUDE, BM_SETCHECK, now.claude as usize, 0);
                let text = "&Including drives that may be encrypted or removed";
                let everywhere = d.add("BUTTON", text, check, ID_EVERYWHERE, [36, 130, 340, 22]);
                d.send(ID_EVERYWHERE, BM_SETCHECK, now.claude_everywhere as usize, 0);
                EnableWindow(everywhere, now.claude as i32);
                let text = "Alt+Space opens the &Quick Launcher, for apps, files and settings";
                d.add("BUTTON", text, check, ID_LAUNCHER, [16, 156, 360, 22]);
                d.send(ID_LAUNCHER, BM_SETCHECK, now.launcher as usize, 0);
                let text = "Windows+&S opens issai instead of Windows search";
                d.add("BUTTON", text, check, ID_WIN_S, [16, 182, 360, 22]);
                d.send(ID_WIN_S, BM_SETCHECK, now.win_s as usize, 0);
                let text = "Windows+&E opens issai's File Browser instead of File Explorer";
                d.add("BUTTON", text, check, ID_WIN_E, [16, 208, 360, 22]);
                d.send(ID_WIN_E, BM_SETCHECK, now.win_e as usize, 0);
                let text = "Ctrl+Shift+Esc opens issai's Task &Manager instead of Windows'";
                d.add("BUTTON", text, check, ID_CTRL_SHIFT_ESC, [16, 234, 360, 22]);
                d.send(ID_CTRL_SHIFT_ESC, BM_SETCHECK, now.ctrl_shift_esc as usize, 0);
                let text = "&Replace Windows' Task Manager on the taskbar and elsewhere";
                d.add("BUTTON", text, check, ID_REPLACE, [16, 260, 360, 22]);
                d.send(ID_REPLACE, BM_SETCHECK, now.replace as usize, 0);
                d.add("STATIC", "In Windows' own File Explorer:", 0, -1, [16, 294, 360, 18]);
                for (title, id, on) in [
                    ("Add issai to the right-click menu of &folders and files", ID_MENU, now.menu),
                    ("Ctrl+F &opens issai's search, in the folder shown", ID_CTRL_F, now.ctrl_f),
                    ("Show the si&zes of folders, and sort by them", ID_SIZES, now.folder_sizes),
                    ("Add issai to the list on the &left", ID_SIDE, now.side),
                ] {
                    let y = 314 + (id - ID_MENU) * 26;
                    d.add("BUTTON", title, check, id, [36, y, 340, 22]);
                    d.send(id, BM_SETCHECK, on as usize, 0);
                }
                let text = "Check for &updates every day, on GitHub";
                d.add("BUTTON", text, check, ID_UPDATES, [16, 422, 360, 22]);
                d.send(ID_UPDATES, BM_SETCHECK, now.updates as usize, 0);
                d.add("STATIC", "&Theme:", 0, -1, [16, 459, 150, 20]);
                let list = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32;
                d.add("COMBOBOX", "", list, ID_THEME, [172, 455, 200, 200]);
                for c in super::theme::Choice::ALL {
                    d.send(ID_THEME, CB_ADDSTRING, 0, super::wide(c.title()).as_ptr() as isize);
                }
                let at = super::theme::Choice::ALL.iter().position(|&c| c == now.theme).unwrap_or(0);
                d.send(ID_THEME, CB_SETCURSEL, at, 0);
                d.add("BUTTON", "OK", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, IDOK, [204, 496, 80, 26]);
                d.add("BUTTON", "Cancel", WS_TABSTOP, IDCANCEL, [292, 496, 80, 26]);
                hotkey
            },
            move |d, id, _| {
                if id == ID_CLAUDE {
                    let on = d.send(ID_CLAUDE, BM_GETCHECK, 0, 0) != 0;
                    EnableWindow(GetDlgItem(d.window, ID_EVERYWHERE), on as i32);
                }
                if id == IDOK {
                    chosen.set(Some(Choices {
                        hotkey: d.send(ID_HOTKEY, HKM_GETHOTKEY, 0, 0) as u16,
                        background: d.send(ID_BACKGROUND, BM_GETCHECK, 0, 0) != 0,
                        startup: d.send(ID_STARTUP, BM_GETCHECK, 0, 0) != 0,
                        claude: d.send(ID_CLAUDE, BM_GETCHECK, 0, 0) != 0,
                        claude_everywhere: d.send(ID_EVERYWHERE, BM_GETCHECK, 0, 0) != 0,
                        win_s: d.send(ID_WIN_S, BM_GETCHECK, 0, 0) != 0,
                        win_e: d.send(ID_WIN_E, BM_GETCHECK, 0, 0) != 0,
                        launcher: d.send(ID_LAUNCHER, BM_GETCHECK, 0, 0) != 0,
                        menu: d.send(ID_MENU, BM_GETCHECK, 0, 0) != 0,
                        ctrl_f: d.send(ID_CTRL_F, BM_GETCHECK, 0, 0) != 0,
                        folder_sizes: d.send(ID_SIZES, BM_GETCHECK, 0, 0) != 0,
                        side: d.send(ID_SIDE, BM_GETCHECK, 0, 0) != 0,
                        updates: d.send(ID_UPDATES, BM_GETCHECK, 0, 0) != 0,
                        replace: d.send(ID_REPLACE, BM_GETCHECK, 0, 0) != 0,
                        ctrl_shift_esc: d.send(ID_CTRL_SHIFT_ESC, BM_GETCHECK, 0, 0) != 0,
                        theme: {
                            let at = d.send(ID_THEME, CB_GETCURSEL, 0, 0).max(0) as usize;
                            super::theme::Choice::ALL.get(at).copied().unwrap_or_default()
                        },
                    }));
                }
                id == IDOK
            },
        );
    }
    result.get()
}
