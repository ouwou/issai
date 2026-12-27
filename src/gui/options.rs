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
const ID_GUARD: i32 = 26;

#[derive(Clone, Copy)]
pub struct Choices {
    pub hotkey: u16,
    pub background: bool,
    pub startup: bool,
    pub claude: bool,
    pub claude_everywhere: bool,
    pub claude_guard: bool,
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
            (772, 368),
            |d| {
                const LEFT: i32 = 16;
                const RIGHT: i32 = 400;
                const WIDTH: i32 = 356;
                const ROW: i32 = 24;
                let check = |text: &str, id: i32, on: bool, [x, y]: [i32; 2]| {
                    let style = WS_TABSTOP | BS_AUTOCHECKBOX as u32;
                    let control = d.add("BUTTON", text, style, id, [x, y, WIDTH - (x - LEFT) % (RIGHT - LEFT), 22]);
                    d.send(id, BM_SETCHECK, on as usize, 0);
                    control
                };
                let checks = |x: i32, y: i32, rows: &[(&str, i32, bool)]| {
                    for (i, &(text, id, on)) in rows.iter().enumerate() {
                        check(text, id, on, [x, y + i as i32 * ROW]);
                    }
                };

                d.heading("General", [LEFT, 14, WIDTH, 20]);
                d.add("STATIC", "&Theme:", 0, -1, [LEFT, 41, 150, 20]);
                let list = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32;
                d.add("COMBOBOX", "", list, ID_THEME, [172, 38, 200, 200]);
                for c in super::theme::Choice::ALL {
                    d.send(ID_THEME, CB_ADDSTRING, 0, super::wide(c.title()).as_ptr() as isize);
                }
                let at = super::theme::Choice::ALL.iter().position(|&c| c == now.theme).unwrap_or(0);
                d.send(ID_THEME, CB_SETCURSEL, at, 0);
                checks(
                    LEFT,
                    69,
                    &[
                        ("&Keep running in the notification area when closed", ID_BACKGROUND, now.background),
                        ("&Start with Windows, in the background", ID_STARTUP, now.startup),
                        ("Check for &updates every day, on GitHub", ID_UPDATES, now.updates),
                    ],
                );

                d.heading("Keys", [LEFT, 154, WIDTH, 20]);
                d.add("STATIC", "Show or hide &hotkey:", 0, -1, [LEFT, 181, 150, 20]);
                let hotkey = d.add("msctls_hotkey32", "", WS_TABSTOP | WS_BORDER, ID_HOTKEY, [172, 178, 200, 24]);
                // A plain letter would make it impossible to type that letter anywhere.
                const NONE_OR_SHIFT: usize = 1 | 2;
                const CONTROL_ALT: isize = 6;
                d.send(ID_HOTKEY, HKM_SETRULES, NONE_OR_SHIFT, CONTROL_ALT);
                d.send(ID_HOTKEY, HKM_SETHOTKEY, now.hotkey as usize, 0);
                checks(
                    LEFT,
                    209,
                    &[
                        (
                            "Alt+Space opens the &Quick Launcher, for apps, files and settings",
                            ID_LAUNCHER,
                            now.launcher,
                        ),
                        ("&Windows+S opens issai instead of Windows search", ID_WIN_S, now.win_s),
                        ("Windows+&E opens issai's File Browser instead of File Explorer", ID_WIN_E, now.win_e),
                    ],
                );

                d.heading("Task Manager", [RIGHT, 14, WIDTH, 20]);
                checks(
                    RIGHT,
                    36,
                    &[
                        ("Ctrl+Shift+Esc o&pens issai's instead of Windows'", ID_CTRL_SHIFT_ESC, now.ctrl_shift_esc),
                        ("&Replace Windows' on the taskbar and elsewhere", ID_REPLACE, now.replace),
                    ],
                );

                d.heading("In Windows' Own File Explorer", [RIGHT, 97, WIDTH, 20]);
                checks(
                    RIGHT,
                    119,
                    &[
                        ("Add issai to the right-click menu of &folders and files", ID_MENU, now.menu),
                        ("Ctrl+F &opens issai's search, in the folder shown", ID_CTRL_F, now.ctrl_f),
                        ("Show the si&zes of folders, and sort by them", ID_SIZES, now.folder_sizes),
                        ("Add issai to the list on the &left", ID_SIDE, now.side),
                    ],
                );

                d.heading("Claude", [RIGHT, 228, WIDTH, 20]);
                let text = "Let &Claude use issai (Claude Code, Claude Desktop)";
                check(text, ID_CLAUDE, now.claude, [RIGHT, 250]);
                let text = "&Including drives that may be encrypted or removed";
                let everywhere = check(text, ID_EVERYWHERE, now.claude_everywhere, [RIGHT + 20, 274]);
                EnableWindow(everywhere, now.claude as i32);
                let text = "Stop Claude Code's slo&w searches, and answer instead";
                let guard = check(text, ID_GUARD, now.claude_guard, [RIGHT + 20, 298]);
                EnableWindow(guard, now.claude as i32);

                d.add("BUTTON", "OK", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, IDOK, [588, 330, 80, 26]);
                d.add("BUTTON", "Cancel", WS_TABSTOP, IDCANCEL, [676, 330, 80, 26]);
                hotkey
            },
            move |d, id, _| {
                if id == ID_CLAUDE {
                    let on = d.send(ID_CLAUDE, BM_GETCHECK, 0, 0) != 0;
                    EnableWindow(GetDlgItem(d.window, ID_EVERYWHERE), on as i32);
                    EnableWindow(GetDlgItem(d.window, ID_GUARD), on as i32);
                }
                if id == IDOK {
                    chosen.set(Some(Choices {
                        hotkey: d.send(ID_HOTKEY, HKM_GETHOTKEY, 0, 0) as u16,
                        background: d.send(ID_BACKGROUND, BM_GETCHECK, 0, 0) != 0,
                        startup: d.send(ID_STARTUP, BM_GETCHECK, 0, 0) != 0,
                        claude: d.send(ID_CLAUDE, BM_GETCHECK, 0, 0) != 0,
                        claude_everywhere: d.send(ID_EVERYWHERE, BM_GETCHECK, 0, 0) != 0,
                        claude_guard: d.send(ID_GUARD, BM_GETCHECK, 0, 0) != 0,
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
