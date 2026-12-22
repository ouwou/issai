//! Small modal windows built in code.

use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};
use std::rc::Rc;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::SetWindowSubclass;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;

const CLASS: &str = "issai-dialog";

/// What a dialog does about a control's notification: (control id, notification code). Returns
/// whether to close.
type OnCommand = Rc<dyn Fn(&Dialog, i32, u32) -> bool>;

thread_local! {
    static OPEN: Cell<bool> = const { Cell::new(false) };
    static CURRENT: RefCell<Option<(Dialog, OnCommand)>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
pub struct Dialog {
    pub window: HWND,
    font: HFONT,
    /// Of headings.
    strong: HFONT,
    dpi: i32,
}

impl Dialog {
    /// Adds a control; the rectangle is left, top, width, height at 96 DPI.
    pub unsafe fn add(&self, class: &str, text: &str, style: u32, id: i32, r: [i32; 4]) -> HWND {
        let px = |n: i32| n * self.dpi / 96;
        unsafe {
            let extended = if class == "EDIT" { WS_EX_CLIENTEDGE } else { 0 };
            let control = CreateWindowExW(
                extended,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                px(r[0]),
                px(r[1]),
                px(r[2]),
                px(r[3]),
                self.window,
                id as usize as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(control, WM_SETFONT, self.font as usize, 1);
            if class == "EDIT" {
                SetWindowSubclass(control, Some(super::word_proc), 1, 0);
            }
            control
        }
    }

    /// The title of a group of controls.
    pub unsafe fn heading(&self, text: &str, r: [i32; 4]) {
        unsafe {
            let title = self.add("STATIC", text, 0, -1, r);
            SendMessageW(title, WM_SETFONT, self.strong as usize, 1);
        }
    }

    pub fn send(&self, id: i32, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe { SendDlgItemMessageW(self.window, id, message, wparam, lparam) }
    }

    pub fn text(&self, id: i32) -> String {
        unsafe { super::window_text(GetDlgItem(self.window, id)) }
    }
}

/// Shows a dialog and waits for it. Does nothing if one is open already.
pub unsafe fn show(
    owner: HWND,
    font: HFONT,
    dpi: i32,
    title: &str,
    size: (i32, i32),
    build: impl FnOnce(&Dialog) -> HWND,
    on_command: impl Fn(&Dialog, i32, u32) -> bool + 'static,
) {
    if OPEN.replace(true) {
        return;
    }
    unsafe {
        let instance = GetModuleHandleW(null());
        let class_name = wide(CLASS);
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.hbrBackground = (COLOR_BTNFACE + 1) as HBRUSH;
        class.lpszClassName = class_name.as_ptr();
        // Fails harmlessly the second time.
        RegisterClassExW(&class);

        // The size asked for is that of the contents.
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let mut frame = RECT { left: 0, top: 0, right: size.0 * dpi / 96, bottom: size.1 * dpi / 96 };
        AdjustWindowRectExForDpi(&mut frame, style, 0, WS_EX_DLGMODALFRAME, dpi as u32);
        let (w, h) = (frame.right - frame.left, frame.bottom - frame.top);
        // Minimized, it is far off the screen, and so would this be.
        if IsIconic(owner) != 0 {
            ShowWindow(owner, SW_RESTORE);
        }
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        let on = super::syntax::work_area(owner);
        // Not above or left of the screen in any case, where its title bar would be out of reach.
        let x = ((o.left + o.right - w) / 2).min(on.right - w).max(on.left);
        let y = ((o.top + o.bottom - h) / 2).min(on.bottom - h).max(on.top);
        let window = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class_name.as_ptr(),
            wide(title).as_ptr(),
            style,
            x,
            y,
            w,
            h,
            owner,
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            OPEN.set(false);
            return;
        }
        let mut face: LOGFONTW = std::mem::zeroed();
        GetObjectW(font, size_of::<LOGFONTW>() as i32, (&raw mut face).cast());
        face.lfWeight = FW_BOLD as i32;
        let dialog = Dialog { window, font, strong: CreateFontIndirectW(&face), dpi };
        let focus = build(&dialog);
        super::theme::apply(window);
        let on_command: OnCommand = Rc::new(on_command);
        CURRENT.with(|c| *c.borrow_mut() = Some((dialog, on_command)));
        EnableWindow(owner, 0);
        ShowWindow(window, SW_SHOW);
        SetFocus(focus);
        let mut message: MSG = std::mem::zeroed();
        while IsWindow(window) != 0 {
            if GetMessageW(&mut message, null_mut(), 0, 0) <= 0 {
                // Let the main loop see it too.
                PostQuitMessage(message.wParam as i32);
                break;
            }
            if IsDialogMessageW(window, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        DeleteObject(dialog.strong);
    }
    CURRENT.with(|c| c.borrow_mut().take());
    OPEN.set(false);
}

unsafe fn close(window: HWND) {
    unsafe {
        // The owner must be enabled first, or another program's window would be activated.
        EnableWindow(GetWindow(window, GW_OWNER), 1);
        DestroyWindow(window);
    }
}

unsafe extern "system" fn proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = super::theme::control_color(window, message, wparam) {
            return r;
        }
        match message {
            WM_COMMAND => {
                let (id, code) = (wparam as u16 as i32, (wparam >> 16) as u32);
                // Controls send notifications while they are still being created.
                let current = CURRENT.with(|c| c.borrow().clone());
                let done = match current {
                    Some((dialog, on_command)) => on_command(&dialog, id, code),
                    None => false,
                };
                if done || id == IDCANCEL {
                    close(window);
                }
                0
            }
            WM_CLOSE => {
                close(window);
                0
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}
