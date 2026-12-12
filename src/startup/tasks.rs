//! Scheduled tasks that run when Windows starts or someone signs in.

use std::ffi::c_void;
use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{SysAllocString, SysFreeString, VARIANT_BOOL};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::Variant::{VARIANT, VT_I4};
use windows_sys::core::{BSTR, GUID, HRESULT};

use super::command::{Files, Found};
use super::{Entry, Kind, Switch};
use crate::com::Object;
use crate::registry::{Key, Root, expand};

const TASK_SCHEDULER: GUID = GUID::from_u128(0x0f87369f_a4e5_4cfc_bd3e_73e6154572dd);
const ITASK_SERVICE: GUID = GUID::from_u128(0x2faba4c7_4da9_4013_9697_20cc3fd40f85);

// Positions of the methods used in each interface's table.
const SERVICE_GET_FOLDER: usize = 7;
const SERVICE_CONNECT: usize = 10;
const FOLDER_GET_FOLDERS: usize = 10;
const FOLDER_GET_TASK: usize = 13;
const FOLDER_GET_TASKS: usize = 14;
const COLLECTION_COUNT: usize = 7;
const COLLECTION_ITEM: usize = 8;
const TASK_PATH: usize = 8;
const TASK_GET_ENABLED: usize = 10;
const TASK_SET_ENABLED: usize = 11;
const TASK_XML: usize = 20;

const HIDDEN_TOO: i32 = 1;

/// Keeps the error codes of Windows, such as that of a missing right.
fn check(result: HRESULT) -> io::Result<()> {
    const WINDOWS: u32 = 0x8007_0000;
    let code = result as u32;
    if result >= 0 {
        Ok(())
    } else if code & 0xFFFF_0000 == WINDOWS {
        Err(io::Error::from_raw_os_error((code & 0xFFFF) as i32))
    } else {
        Err(io::Error::other(format!("error {code:#x}")))
    }
}

struct Text(BSTR);

impl Text {
    fn new(text: &str) -> Self {
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        Self(unsafe { SysAllocString(wide.as_ptr()) })
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        unsafe { SysFreeString(self.0) };
    }
}

unsafe fn text(object: &Object, method: usize) -> io::Result<String> {
    type Get = unsafe extern "system" fn(*mut c_void, *mut BSTR) -> HRESULT;
    unsafe {
        let f: Get = std::mem::transmute(object.method(method));
        let mut out = Text(std::ptr::null());
        check(f(object.0, &mut out.0))?;
        if out.0.is_null() {
            return Ok(String::new());
        }
        let len = (0..).take_while(|&i| *out.0.add(i) != 0).count();
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(out.0, len)))
    }
}

unsafe fn by_name(object: &Object, method: usize, name: &str) -> io::Result<Object> {
    type Get = unsafe extern "system" fn(*mut c_void, BSTR, *mut *mut c_void) -> HRESULT;
    unsafe {
        let f: Get = std::mem::transmute(object.method(method));
        let name = Text::new(name);
        let mut out = null_mut();
        check(f(object.0, name.0, &mut out))?;
        Ok(Object(out))
    }
}

/// What is in a folder, as far as this user may see it.
unsafe fn all(folder: &Object, method: usize, flags: i32) -> Vec<Object> {
    type Get = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT;
    type Count = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
    type Item = unsafe extern "system" fn(*mut c_void, VARIANT, *mut *mut c_void) -> HRESULT;
    unsafe {
        let get: Get = std::mem::transmute(folder.method(method));
        let Ok(list) = Object::from_call(|out| get(folder.0, flags, out)) else { return Vec::new() };
        let count: Count = std::mem::transmute(list.method(COLLECTION_COUNT));
        let item: Item = std::mem::transmute(list.method(COLLECTION_ITEM));
        let mut n = 0;
        if count(list.0, &mut n) < 0 {
            return Vec::new();
        }
        let at = |i: i32| {
            let mut index: VARIANT = std::mem::zeroed();
            index.Anonymous.Anonymous.vt = VT_I4;
            index.Anonymous.Anonymous.Anonymous.lVal = i;
            Object::from_call(|out| item(list.0, index, out)).ok()
        };
        (1..=n).filter_map(at).collect()
    }
}

/// The folder that all others are in.
fn root() -> io::Result<Object> {
    type Connect = unsafe extern "system" fn(*mut c_void, VARIANT, VARIANT, VARIANT, VARIANT) -> HRESULT;
    unsafe {
        let service = Object::from_call(|raw| {
            CoCreateInstance(&TASK_SCHEDULER, null_mut(), CLSCTX_INPROC_SERVER, &ITASK_SERVICE, raw)
        })?;
        let connect: Connect = std::mem::transmute(service.method(SERVICE_CONNECT));
        let empty = || std::mem::zeroed::<VARIANT>();
        check(connect(service.0, empty(), empty(), empty(), empty()))?;
        by_name(&service, SERVICE_GET_FOLDER, r"\")
    }
}

pub fn list(out: &mut Vec<Entry>, files: &mut Files) -> io::Result<()> {
    unsafe {
        let mut folders = vec![root()?];
        while let Some(folder) = folders.pop() {
            folders.extend(all(&folder, FOLDER_GET_FOLDERS, 0));
            for task in all(&folder, FOLDER_GET_TASKS, HIDDEN_TOO) {
                let (Ok(path), Ok(xml)) = (text(&task, TASK_PATH), text(&task, TASK_XML)) else { continue };
                if let Some(what) = read(&xml) {
                    out.push(entry(path, what, is_on(&task), files));
                }
            }
        }
    }
    Ok(())
}

unsafe fn is_on(task: &Object) -> bool {
    type Get = unsafe extern "system" fn(*mut c_void, *mut VARIANT_BOOL) -> HRESULT;
    unsafe {
        let f: Get = std::mem::transmute(task.method(TASK_GET_ENABLED));
        let mut on = 0;
        f(task.0, &mut on) >= 0 && on != 0
    }
}

pub fn set(path: &str, on: bool) -> io::Result<()> {
    type Set = unsafe extern "system" fn(*mut c_void, VARIANT_BOOL) -> HRESULT;
    unsafe {
        let task = by_name(&root()?, FOLDER_GET_TASK, path)?;
        let f: Set = std::mem::transmute(task.method(TASK_SET_ENABLED));
        check(f(task.0, if on { -1 } else { 0 }))
    }
}

fn entry(path: String, what: Task, on: bool, files: &mut Files) -> Entry {
    let mut program = String::new();
    let (mut part_of_windows, mut missing) = (!what.actions.is_empty(), false);
    for action in &what.actions {
        let found: Found = match action {
            Action::Run(command) => files.find(command),
            // A library, found by its number.
            Action::Class(id) => {
                let library = Key::open(Root::Classes, &format!(r"CLSID\{id}\InprocServer32")).ok();
                let library = library.and_then(|k| k.text("")).map(|l| format!("\"{}\"", expand(&l)));
                files.find(&library.unwrap_or_default())
            }
        };
        // What is not from Windows is what one wants to know about.
        if program.is_empty() || (part_of_windows && !found.part_of_windows) {
            program = found.program;
        }
        part_of_windows &= found.part_of_windows;
        missing |= found.missing;
    }
    let command = |a| match a {
        &Action::Run(ref text) | &Action::Class(ref text) => text.as_str(),
    };
    let commands: Vec<&str> = what.actions.iter().map(command).collect();
    Entry {
        id: format!("task|{path}"),
        name: path.rsplit('\\').next().unwrap_or(&path).to_string(),
        kind: Kind::Task,
        command: commands.join("; "),
        program,
        everyone: what.everyone,
        on: on && what.on,
        part_of_windows,
        missing,
        switch: if what.on { Switch::Task { path: path.clone() } } else { Switch::Locked(NOT_THEN) },
        place: path,
    }
}

const NOT_THEN: &str = "This task is set not to run at sign-in. The Task Scheduler of Windows changes that";

#[derive(Debug, PartialEq)]
enum Action {
    Run(String),
    Class(String),
}

#[derive(Debug, PartialEq)]
struct Task {
    actions: Vec<Action>,
    everyone: bool,
    /// Whether any of the times that matter here counts.
    on: bool,
}

/// What is between the tags of each element of a name. Empty for those that are only one tag.
fn elements<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (start, end) = (format!("<{name}"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&start) {
        rest = &rest[i + start.len()..];
        // Not one whose name only begins like that.
        if !rest.starts_with(['>', ' ', '/', '\t', '\r', '\n']) {
            continue;
        }
        let Some(close) = rest.find('>') else { break };
        let empty = rest[..close].ends_with('/');
        rest = &rest[close + 1..];
        if empty {
            out.push("");
            continue;
        }
        let Some(stop) = rest.find(&end) else { break };
        out.push(&rest[..stop]);
        rest = &rest[stop + end.len()..];
    }
    out
}

fn plain(text: &str) -> String {
    let text = text.trim().replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'");
    text.replace("&amp;", "&")
}

/// What a task does, if it does so when Windows starts or someone signs in.
fn read(xml: &str) -> Option<Task> {
    let one = |xml: &str, name: &str| elements(xml, name).first().map(|t| plain(t)).filter(|t| !t.is_empty());
    let (boot, logon) = (elements(xml, "BootTrigger"), elements(xml, "LogonTrigger"));
    if boot.is_empty() && logon.is_empty() {
        return None;
    }
    let counts = |trigger: &&str| one(trigger, "Enabled").as_deref() != Some("false");
    let mut actions = Vec::new();
    for all in elements(xml, "Actions") {
        for run in elements(all, "Exec") {
            let command = one(run, "Command").unwrap_or_default();
            let command = if command.starts_with('"') { command } else { format!("\"{command}\"") };
            let arguments = one(run, "Arguments").unwrap_or_default();
            actions.push(Action::Run(format!("{command} {arguments}").trim().into()));
        }
        actions.extend(elements(all, "ComHandler").into_iter().filter_map(|c| one(c, "ClassId")).map(Action::Class));
    }
    Some(Task {
        actions,
        everyone: !boot.is_empty() || logon.iter().any(|t| one(t, "UserId").is_none()),
        on: boot.iter().chain(&logon).any(counts),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tasks() {
        let of = |triggers: &str, actions: &str| {
            let xml = format!(
                "<Task><Triggers>{triggers}</Triggers><Settings><Enabled>true</Enabled></Settings>\
                 <Actions Context=\"Author\">{actions}</Actions></Task>"
            );
            read(&xml)
        };
        let run = "<Exec><Command>C:\\a b\\c.exe</Command><Arguments>-x &quot;1 &amp; 2&quot;</Arguments></Exec>";
        assert_eq!(of("<CalendarTrigger><Enabled>true</Enabled></CalendarTrigger>", run), None);
        let want = Task { actions: vec![Action::Run(r#""C:\a b\c.exe" -x "1 & 2""#.into())], everyone: true, on: true };
        assert_eq!(of("<LogonTrigger />", run).as_ref(), Some(&want));
        assert_eq!(of("<BootTrigger><Enabled>true</Enabled></BootTrigger>", run).as_ref(), Some(&want));
        let one = "<LogonTrigger id=\"x\"><Enabled>false</Enabled><UserId>PC\\me</UserId></LogonTrigger>";
        let task = of(one, "<ComHandler><ClassId>{12}</ClassId><Data>x</Data></ComHandler>").unwrap();
        assert_eq!(task, Task { actions: vec![Action::Class("{12}".into())], everyone: false, on: false });
        // Cut off.
        assert_eq!(read("<LogonTrigger><Enabled>"), None);
        assert!(elements("<a><ab>1</ab><a>2</a>", "ab") == ["1"] && elements("<abc>1</abc>", "ab").is_empty());
    }

    /// Makes a task that would run years from now, and takes it away again.
    #[test]
    #[ignore]
    fn switches_a_task() {
        use std::process::Command;
        let name = format!("issai-test-{}", std::process::id());
        let tasks = |args: &[&str]| Command::new("schtasks.exe").args(args).output().unwrap().status.success();
        unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2) };
        assert!(tasks(&["/create", "/tn", &name, "/tr", "cmd.exe /c exit", "/sc", "once", "/st", "00:00", "/f"]));
        let path = format!(r"\{name}");
        let now = || unsafe { is_on(&by_name(&root().unwrap(), FOLDER_GET_TASK, &path).unwrap()) };
        let mut seen = vec![now()];
        for on in [false, true] {
            set(&path, on).unwrap();
            seen.push(now());
        }
        assert!(tasks(&["/delete", "/tn", &name, "/f"]));
        assert_eq!(seen, [true, false, true]);
        assert_eq!(set(&path, true).unwrap_err().kind(), io::ErrorKind::NotFound);
    }
}
