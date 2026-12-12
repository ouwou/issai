//! Everything that starts by itself with Windows or when someone signs in, and turning it off
//! and on again.
//!
//! Nothing is ever deleted. What Windows has a switch for is switched there, so that its own Task
//! Manager and Settings agree. The rest is put aside next to where it was, the way Autoruns does
//! it: either program brings back what the other has turned off, and so can anyone by hand.

mod apps;
mod command;
mod services;
mod tasks;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::UI::Shell::{FOLDERID_CommonStartup, FOLDERID_Startup};

use crate::admin;
use crate::registry::{Key, Root, Value};
use command::Found;

pub use command::Files;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Registry,
    Folder,
    App,
    Task,
    Service,
    Driver,
    /// Where Windows itself looks for what signs people in and shows the desktop.
    SignIn,
}

impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Kind::Registry => "Registry",
            Kind::Folder => "Startup folder",
            Kind::App => "Store app",
            Kind::Task => "Scheduled task",
            Kind::Service => "Service",
            Kind::Driver => "Driver",
            Kind::SignIn => "Windows sign-in",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// The same one each time it is listed, as long as it stays where it is.
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// What is run, as it is written there.
    pub command: String,
    /// The file that is run, or empty if unknown.
    pub program: String,
    /// Where it is set.
    pub place: String,
    /// For whoever signs in, or else only for this user.
    pub everyone: bool,
    pub on: bool,
    /// Runs nothing but what came with Windows.
    pub part_of_windows: bool,
    /// The file is not there.
    pub missing: bool,
    switch: Switch,
}

/// How something is turned off and on.
#[derive(Clone, Debug)]
enum Switch {
    /// Not from here, and why.
    Locked(&'static str),
    Value {
        root: Root,
        key: String,
        name: String,
        aside: bool,
        /// The key with Windows' own switches for these, if it has them.
        approved: Option<String>,
    },
    File {
        path: PathBuf,
        root: Root,
        approved: String,
    },
    App {
        key: String,
    },
    Task {
        path: String,
    },
    Service {
        name: String,
    },
}

const CURRENT: &str = r"Software\Microsoft\Windows\CurrentVersion";
const CURRENT_32: &str = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";
/// The key, folder and value in which Autoruns keeps what is turned off.
const ASIDE: &str = "AutorunsDisabled";
/// Put before a command by NirSoft's programs, so that Windows cannot run it.
const MARK: char = ':';
/// The folders in which programs like this one put shortcuts aside.
const ASIDE_FOLDERS: [&str; 2] = [ASIDE, "~Disabled"];

/// Everything there is. Takes most of a second, less with what is known about files already.
pub fn list(files: &mut Files) -> Vec<Entry> {
    // For shortcuts and tasks. Already initialised differently is fine too.
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let mut out = Vec::new();
    for (root, current, switches) in
        [(Root::User, CURRENT, "Run"), (Root::Machine, CURRENT, "Run"), (Root::Machine, CURRENT_32, "Run32")]
    {
        let approved = format!(r"{APPROVED}\{switches}");
        values(&mut out, files, root, &format!(r"{current}\Run"), Some(&approved));
        values(&mut out, files, root, &format!(r"{current}\RunOnce"), None);
        if current == CURRENT {
            values(&mut out, files, root, &format!(r"{current}\Policies\Explorer\Run"), None);
        }
    }
    let approved = format!(r"{APPROVED}\StartupFolder");
    for (root, id) in [(Root::User, &FOLDERID_Startup), (Root::Machine, &FOLDERID_CommonStartup)] {
        if let Ok(folder) = admin::known_folder(id) {
            folder_entries(&mut out, files, root, &folder, &approved);
        }
    }
    sign_in(&mut out, files);
    apps::list(&mut out);
    // Without them, everything else is still worth showing.
    let _ = tasks::list(&mut out, files);
    services::list(&mut out, files);
    out
}

/// Turns one that is listed on or off, wherever it is by now.
pub fn set(id: &str, on: bool) -> io::Result<()> {
    let entry = list(&mut Files::default()).into_iter().find(|e| e.id == id).ok_or(io::ErrorKind::NotFound)?;
    entry.turn(on)
}

impl Entry {
    /// Why it cannot be turned off here, if so.
    pub fn locked(&self) -> Option<&'static str> {
        match self.switch {
            Switch::Locked(why) => Some(why),
            _ => None,
        }
    }

    /// Whether changing it may be tried as an administrator: never what belongs to one user, as
    /// the administrator may be someone else.
    pub fn can_be_for_administrators(&self) -> bool {
        match &self.switch {
            Switch::Value { root, .. } | Switch::File { root, .. } => *root == Root::Machine,
            Switch::Task { .. } | Switch::Service { .. } => true,
            Switch::App { .. } | Switch::Locked(_) => false,
        }
    }

    /// From the next time that Windows starts or someone signs in. What runs is left alone.
    pub fn turn(&self, on: bool) -> io::Result<()> {
        match &self.switch {
            Switch::Locked(why) => Err(io::Error::other(*why)),
            Switch::Value { root, key, name, aside, approved } => {
                let beside = format!(r"{key}\{ASIDE}");
                if on && *aside {
                    move_value(*root, &beside, key, name)?;
                }
                if on {
                    unmark(*root, key, name)?;
                }
                match approved {
                    Some(approved) => approve(*root, approved, name, on),
                    None if !on && !*aside => move_value(*root, key, &beside, name),
                    None => Ok(()),
                }
            }
            Switch::File { path, root, approved } => {
                let name = path.file_name().unwrap_or_default();
                if on && is_aside(path) {
                    let back = path.parent().and_then(Path::parent).ok_or(io::ErrorKind::NotFound)?;
                    move_file(path, &back.join(name))?;
                }
                approve(*root, approved, &name.to_string_lossy(), on)
            }
            Switch::App { key } => apps::set(key, on),
            Switch::Task { path } => tasks::set(path, on),
            Switch::Service { name } => services::set(name, on),
        }
    }
}

fn is_aside(path: &Path) -> bool {
    let folder = path.parent().and_then(Path::file_name).unwrap_or_default();
    ASIDE_FOLDERS.iter().any(|a| folder.eq_ignore_ascii_case(a))
}

// ---- Windows' own switches

/// What is switched off, by name in lowercase. Whatever is not there is on.
fn switched_off(root: Root, approved: &str) -> HashMap<String, bool> {
    let Ok(key) = Key::open(root, approved) else { return HashMap::new() };
    let off = |name: &str| key.get(name).and_then(|v| v.as_bytes().first().copied()).is_some_and(|b| b & 1 != 0);
    key.names().into_iter().map(|n| (n.to_lowercase(), off(&n))).collect()
}

/// As Windows' Task Manager does it: an odd number is off, followed by since when.
fn approve(root: Root, approved: &str, name: &str, on: bool) -> io::Result<()> {
    let key = Key::create(root, approved)?;
    let before = key.get(name).and_then(|v| v.as_bytes().first().copied()).unwrap_or(2);
    let mut data = vec![if on { before & !1 } else { before | 1 }, 0, 0, 0];
    data.extend(if on { 0 } else { filetime() }.to_le_bytes());
    key.set(name, &Value::bytes(data))
}

fn filetime() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (since.as_secs() + 11_644_473_600) * 10_000_000
}

/// Whether Windows starts something that is set to, such as issai.
pub fn is_approved(name: &str) -> bool {
    !switched_off(Root::User, &format!(r"{APPROVED}\Run")).get(&name.to_lowercase()).copied().unwrap_or(false)
}

pub fn approve_for_user(name: &str) -> io::Result<()> {
    approve(Root::User, &format!(r"{APPROVED}\Run"), name, true)
}

// ---- putting things aside

/// Moves a value as it is. One that is there already is never overwritten, and the old one goes
/// only once the new one is known to be there.
fn move_value(root: Root, from: &str, to: &str, name: &str) -> io::Result<()> {
    let old = Key::create(root, from)?;
    let value = old.get(name).ok_or(io::ErrorKind::NotFound)?;
    let new = Key::create(root, to)?;
    if new.get(name).is_some() {
        return Err(taken());
    }
    new.set(name, &value)?;
    if new.get(name).as_ref() != Some(&value) {
        let _ = new.delete(name);
        return Err(io::Error::other("the registry did not keep it"));
    }
    if let Err(e) = old.delete(name) {
        let _ = new.delete(name);
        return Err(e);
    }
    drop(old);
    if from.ends_with(ASIDE) {
        crate::registry::delete_if_empty(root, from);
    }
    Ok(())
}

fn unmark(root: Root, key: &str, name: &str) -> io::Result<()> {
    let marked = Key::open(root, key)?.get(name).filter(|v| v.as_text().is_some_and(|t| t.starts_with(MARK)));
    marked.map_or(Ok(()), |value| Key::create(root, key)?.set(name, &value.without_first()))
}

fn taken() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "there is another one of the same name already")
}

fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    // Without any flags, it overwrites nothing.
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    let exists = [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS].iter().any(|&c| e.raw_os_error() == Some(c as i32));
    Err(if exists { taken() } else { e })
}

// ---- the registry

fn id(place: &str, name: &str, aside: bool) -> String {
    format!("{place}|{name}{}", if aside { "|aside" } else { "" })
}

/// Every value of a key is something to run. `approved` is the key with Windows' switches.
fn values(out: &mut Vec<Entry>, files: &mut Files, root: Root, key: &str, approved: Option<&str>) {
    let off = approved.map(|a| switched_off(root, a)).unwrap_or_default();
    let mut used: HashMap<String, String> = HashMap::new();
    for aside in [false, true] {
        let Ok(opened) = Key::open(root, &if aside { format!(r"{key}\{ASIDE}") } else { key.to_string() }) else {
            continue;
        };
        for name in opened.names() {
            let Some(command) = opened.text(&name).filter(|_| !name.is_empty()) else { continue };
            let marked = command.starts_with(MARK);
            let command = command.trim_start_matches(MARK).to_string();
            let lower = name.to_lowercase();
            // Programs write themselves back, and then what was put aside is only a copy.
            if aside && used.get(&lower) == Some(&command) {
                continue;
            }
            let place = format!(r"{}\{key}", root.short());
            let Found { program, part_of_windows, missing } = files.find(&command);
            out.push(Entry {
                id: id(&place, &name, aside),
                on: !aside && !marked && !off.get(&lower).copied().unwrap_or(false),
                kind: Kind::Registry,
                program,
                place,
                everyone: root == Root::Machine,
                part_of_windows,
                missing,
                switch: Switch::Value {
                    root,
                    key: key.into(),
                    name: name.clone(),
                    aside,
                    approved: approved.map(str::to_string),
                },
                command: command.clone(),
                name,
            });
            used.insert(lower, command);
        }
    }
}

// ---- the startup folders

fn folder_entries(out: &mut Vec<Entry>, files: &mut Files, root: Root, folder: &Path, approved: &str) {
    let off = switched_off(root, approved);
    let place = folder.display().to_string();
    for part in std::iter::once("").chain(ASIDE_FOLDERS) {
        let aside = !part.is_empty();
        let Ok(found) = std::fs::read_dir(if aside { folder.join(part) } else { folder.to_path_buf() }) else {
            continue;
        };
        for file in found.flatten() {
            let path = file.path();
            let name = file.file_name().to_string_lossy().into_owned();
            if file.file_type().is_ok_and(|t| t.is_dir()) || name.eq_ignore_ascii_case("desktop.ini") {
                continue;
            }
            let command = match crate::shortcut::read(&path) {
                Ok((target, arguments)) if !target.is_empty() => format!("\"{target}\" {arguments}").trim().into(),
                _ => format!("\"{}\"", path.display()),
            };
            let Found { program, part_of_windows, missing } = files.find(&command);
            out.push(Entry {
                id: id(&place, &name, aside),
                name: path.file_stem().and_then(OsStr::to_str).unwrap_or(&name).to_string(),
                kind: Kind::Folder,
                command,
                program,
                place: place.clone(),
                everyone: root == Root::Machine,
                on: !aside && !off.get(&name.to_lowercase()).copied().unwrap_or(false),
                part_of_windows,
                missing,
                switch: Switch::File { path, root, approved: approved.into() },
            });
        }
    }
}

// ---- what Windows itself runs to sign people in

const NEEDED: &str = "Windows needs this to start and to sign you in, so it is not turned off here";
const SCRIPT: &str = "This is set by a policy of this computer, and is changed there";

fn sign_in(out: &mut Vec<Entry>, files: &mut Files) {
    const NT: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    const NT_32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion";
    let winlogon = format!(r"{NT}\Winlogon");
    let windows = format!(r"{NT}\Windows");
    let windows_32 = format!(r"{NT_32}\Windows");
    let mut add = |root: Root, key: &str, name: &str, command: String, switch: Switch| {
        let place = format!(r"{}\{key}", root.short());
        let Found { program, part_of_windows, missing } = files.find(command.trim_end_matches([',', ' ']));
        let aside = matches!(switch, Switch::Value { aside: true, .. });
        out.push(Entry {
            id: id(&place, name, aside),
            name: name.into(),
            kind: Kind::SignIn,
            command,
            program,
            place,
            everyone: root == Root::Machine,
            on: !aside,
            part_of_windows,
            missing,
            switch,
        });
    };
    // Those that Windows has something in by itself.
    for (root, key, name) in [
        (Root::Machine, winlogon.as_str(), "Shell"),
        (Root::Machine, &winlogon, "Userinit"),
        (Root::User, &winlogon, "Shell"),
        (Root::Machine, r"SYSTEM\CurrentControlSet\Control\Session Manager", "BootExecute"),
    ] {
        let Some(value) = Key::open(root, key).ok().and_then(|k| k.get(name)) else { continue };
        for text in value.as_texts() {
            // The first word only says that it may be done without asking.
            let command = text.strip_prefix("autocheck ").map(str::to_string).unwrap_or(text);
            add(root, key, name, command, Switch::Locked(NEEDED));
        }
    }
    // Those that are normally empty.
    for (root, key, name) in [
        (Root::User, windows.as_str(), "Load"),
        (Root::User, &windows, "Run"),
        (Root::Machine, &windows, "AppInit_DLLs"),
        (Root::Machine, &windows_32, "AppInit_DLLs"),
        (Root::User, "Environment", "UserInitMprLogonScript"),
    ] {
        for aside in [false, true] {
            let Ok(opened) = Key::open(root, &if aside { format!(r"{key}\{ASIDE}") } else { key.into() }) else {
                continue;
            };
            if let Some(command) = opened.text(name).filter(|t| !t.trim().is_empty()) {
                let switch = Switch::Value { root, key: key.into(), name: name.into(), aside, approved: None };
                add(root, key, name, command, switch);
            }
        }
    }
    for root in [Root::User, Root::Machine] {
        for when in ["Startup", "Logon"] {
            let top = format!(r"{CURRENT}\Group Policy\Scripts\{when}");
            let below = |path: &str| Key::open(root, path).map(|k| k.keys()).unwrap_or_default();
            for policy in below(&top) {
                for number in below(&format!(r"{top}\{policy}")) {
                    let key = format!(r"{top}\{policy}\{number}");
                    let Ok(opened) = Key::open(root, &key) else { continue };
                    if let Some(script) = opened.text("Script") {
                        let command = format!("\"{script}\" {}", opened.text("Parameters").unwrap_or_default());
                        add(root, &key, &script, command.trim().into(), Switch::Locked(SCRIPT));
                    }
                }
            }
        }
    }
}

/// Reads a name that Windows keeps in a file for every language, such as `@x.dll,-100`.
fn localized(text: &str) -> String {
    use windows_sys::Win32::UI::Shell::SHLoadIndirectString;
    if !text.starts_with('@') {
        return text.to_string();
    }
    let from: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let mut out = [0u16; 512];
    let result = unsafe { SHLoadIndirectString(from.as_ptr(), out.as_mut_ptr(), out.len() as u32, std::ptr::null()) };
    let len = out.iter().position(|&c| c == 0).unwrap_or(0);
    match text.rsplit_once(';') {
        _ if result >= 0 && len > 0 => String::from_utf16_lossy(&out[..len]),
        // Drivers have the name itself at the end.
        Some((_, name)) => name.to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Scratch;

    fn listed(key: &str, approved: Option<&str>) -> Vec<Entry> {
        let mut out = Vec::new();
        values(&mut out, &mut Files::default(), Root::User, key, approved);
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    fn states(entries: &[Entry]) -> Vec<(&str, bool)> {
        entries.iter().map(|e| (e.name.as_str(), e.on)).collect()
    }

    /// Adds things that start for everyone, turns them off and on, and takes them away again.
    #[test]
    #[ignore = "changes the whole computer, so only for one that is thrown away"]
    fn switches_what_is_for_everyone() {
        use std::process::Command;
        use windows_sys::Win32::UI::Shell::FOLDERID_CommonStartup;
        let name = format!("issai-test-{}", std::process::id());
        let sc = |args: &[&str]| Command::new("sc.exe").args(args).output().unwrap();
        let program = crate::admin::windows_dir().join(r"System32\cmd.exe");
        let command = format!("{} /c rem {name}", program.display());
        let run = Key::create(Root::Machine, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run").unwrap();
        let once = Key::create(Root::Machine, r"SOFTWARE\Microsoft\Windows\CurrentVersion\RunOnce").unwrap();
        run.set(&format!("{name}-run"), &Value::text(&command)).unwrap();
        once.set(&format!("{name}-once"), &Value::text(&command)).unwrap();
        let link = crate::admin::known_folder(&FOLDERID_CommonStartup).unwrap().join(format!("{name}-link.lnk"));
        crate::shortcut::create_with(&link, &program, &format!("/c rem {name}"), "").unwrap();
        for (kind, start) in [("auto", "auto"), ("late", "delayed-auto")] {
            let made = sc(&["create", &format!("{name}-{kind}"), "binPath=", &command, "start=", start]);
            assert!(made.status.success());
        }
        let services = || ["auto", "late"].map(|kind| sc(&["qc", &format!("{name}-{kind}")]).stdout);
        let ours = || {
            let mut found = list(&mut Files::default());
            found.retain(|e| e.command.contains(&name) || e.place.contains(&name) || e.name.contains(&name));
            found
        };
        let before = services();
        let mut seen = Vec::new();
        let mut failed = Vec::new();
        for on in [false, true] {
            for entry in ours() {
                // As the copy with administrator rights does it.
                if let Err(e) = set(&entry.id, on) {
                    failed.push(format!("{}: {e}", entry.name));
                }
            }
            seen.push(ours().iter().map(|e| e.on).collect::<Vec<_>>());
            seen.last_mut().unwrap().push(services() == before);
        }
        for kind in ["auto", "late"] {
            sc(&["delete", &format!("{name}-{kind}")]);
        }
        run.delete(&format!("{name}-run")).unwrap();
        once.delete(&format!("{name}-once")).unwrap();
        std::fs::remove_file(&link).unwrap();
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(seen, [[false; 6], [true; 6]]);
        assert!(ours().is_empty());
    }

    #[test]
    fn uses_the_switches_of_windows() {
        let scratch = Scratch::new("approved");
        let (run, approved) = (format!(r"{}\Run", scratch.0), format!(r"{}\Approved", scratch.0));
        let key = Key::create(Root::User, &run).unwrap();
        key.set("Steam", &Value::text(r#""C:\no such\steam.exe" -silent"#)).unwrap();
        key.set("number", &Value::number(1)).unwrap();
        let entries = listed(&run, Some(&approved));
        assert_eq!(states(&entries), [("Steam", true)]);
        assert_eq!((entries[0].program.as_str(), entries[0].missing), (r"C:\no such\steam.exe", true));

        entries[0].turn(false).unwrap();
        let data = |name| Key::open(Root::User, &approved).unwrap().get(name).unwrap().as_bytes().to_vec();
        assert_eq!((data("Steam").len(), data("Steam")[0]), (12, 3));
        assert!(data("Steam")[4..] != [0; 8]);
        // It stays where it was.
        assert!(key.get("Steam").is_some());
        let entries = listed(&run, Some(&approved));
        assert_eq!(states(&entries), [("Steam", false)]);

        // Others use other numbers for the same.
        Key::create(Root::User, &approved).unwrap().set("steam", &Value::bytes(vec![7; 12])).unwrap();
        entries[0].turn(true).unwrap();
        assert_eq!(data("Steam"), [6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(states(&listed(&run, Some(&approved))), [("Steam", true)]);
    }

    #[test]
    fn brings_back_what_autoruns_turned_off() {
        let scratch = Scratch::new("aside");
        let (run, approved) = (format!(r"{}\Run", scratch.0), format!(r"{}\Approved", scratch.0));
        let aside = Key::create(Root::User, &format!(r"{run}\{ASIDE}")).unwrap();
        aside.set("Discord", &Value::text(r"C:\discord.exe")).unwrap();
        aside.set("Twice", &Value::text(r"C:\old.exe")).unwrap();
        aside.set("Copy", &Value::text(r"C:\copy.exe")).unwrap();
        let key = Key::create(Root::User, &run).unwrap();
        key.set("Twice", &Value::text(r"C:\new.exe")).unwrap();
        key.set("copy", &Value::text(r"C:\copy.exe")).unwrap();
        // Off in both ways at once.
        approve(Root::User, &approved, "Discord", false).unwrap();

        let entries = listed(&run, Some(&approved));
        assert_eq!(states(&entries), [("Discord", false), ("Twice", true), ("Twice", false), ("copy", true)]);
        entries[0].turn(true).unwrap();
        assert_eq!(key.text("Discord").as_deref(), Some(r"C:\discord.exe"));
        assert!(aside.get("Discord").is_none());
        assert_eq!(states(&listed(&run, Some(&approved)))[0], ("Discord", true));

        // Nothing is overwritten.
        assert_eq!(entries[2].turn(true).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(key.text("Twice").as_deref(), Some(r"C:\new.exe"));
        assert_eq!(aside.text("Twice").as_deref(), Some(r"C:\old.exe"));
    }

    #[test]
    fn brings_back_what_nirsoft_turned_off() {
        let scratch = Scratch::new("marked");
        let (run, approved) = (format!(r"{}\Run", scratch.0), format!(r"{}\Approved", scratch.0));
        let aside = Key::create(Root::User, &format!(r"{run}\{ASIDE}")).unwrap();
        aside.set("Both", &Value::text(r#":"C:\both.exe" -x"#)).unwrap();
        let key = Key::create(Root::User, &run).unwrap();
        key.set("Marked", &Value::text(r":C:\marked.exe")).unwrap();
        let entries = listed(&run, Some(&approved));
        assert_eq!(states(&entries), [("Both", false), ("Marked", false)]);
        assert_eq!((entries[0].program.as_str(), entries[1].command.as_str()), (r"C:\both.exe", r"C:\marked.exe"));
        for entry in &entries {
            entry.turn(true).unwrap();
        }
        assert_eq!(states(&listed(&run, Some(&approved))), [("Both", true), ("Marked", true)]);
        assert_eq!(key.text("Both").as_deref(), Some(r#""C:\both.exe" -x"#));
        assert_eq!(key.text("Marked").as_deref(), Some(r"C:\marked.exe"));
    }

    #[test]
    fn puts_aside_what_windows_has_no_switch_for() {
        let scratch = Scratch::new("once");
        let once = format!(r"{}\RunOnce", scratch.0);
        Key::create(Root::User, &once).unwrap().set("setup", &Value::text("setup.exe /x")).unwrap();
        listed(&once, None)[0].turn(false).unwrap();
        let entries = listed(&once, None);
        assert_eq!(states(&entries), [("setup", false)]);
        assert!(Key::open(Root::User, &once).unwrap().names().is_empty());
        // Once more changes nothing.
        entries[0].turn(false).unwrap();
        entries[0].turn(true).unwrap();
        assert_eq!(states(&listed(&once, None)), [("setup", true)]);
        // And leaves nothing behind.
        assert!(Key::open(Root::User, &once).unwrap().keys().is_empty());
    }

    #[test]
    fn switches_shortcuts() {
        let scratch = Scratch::new("folder");
        let folder = std::env::temp_dir().join(format!("issai-startup-{}", std::process::id()));
        let aside = folder.join("~Disabled");
        std::fs::create_dir_all(&aside).unwrap();
        let notepad = admin::windows_dir().join("notepad.exe");
        crate::shortcut::create_with(&folder.join("on.lnk"), &notepad, "--x", "").unwrap();
        std::fs::write(aside.join("off.txt"), "x").unwrap();
        std::fs::write(folder.join("desktop.ini"), "x").unwrap();
        let listed = || {
            let mut out = Vec::new();
            folder_entries(&mut out, &mut Files::default(), Root::User, &folder, &scratch.0);
            out.sort_by(|a, b| a.name.cmp(&b.name));
            out
        };
        let entries = listed();
        assert_eq!(states(&entries), [("off", false), ("on", true)]);
        assert!(entries[1].command.to_lowercase().ends_with("notepad.exe\" --x"), "{}", entries[1].command);
        entries[0].turn(true).unwrap();
        entries[1].turn(false).unwrap();
        assert_eq!(states(&listed()), [("off", true), ("on", false)]);
        assert!(folder.join("off.txt").exists() && folder.join("on.lnk").exists());

        // Nothing is overwritten here either.
        std::fs::write(aside.join("off.txt"), "other").unwrap();
        assert_eq!(entries[0].turn(true).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(folder.join("off.txt")).unwrap(), "x");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// Only reads.
    #[test]
    fn lists_this_computer() {
        let start = std::time::Instant::now();
        let entries = list(&mut Files::default());
        println!("{} in {:?}", entries.len(), start.elapsed());
        for e in &entries {
            if !e.part_of_windows {
                let missing = if e.missing { " MISSING" } else { "" };
                let locked = if e.locked().is_some() { " locked" } else { "" };
                println!("{:?} {} {:?}{missing}{locked} [{}] <- {}", e.kind, e.on, e.name, e.program, e.command);
            }
        }
        let of = |kind| entries.iter().filter(|e| e.kind == kind).count();
        assert!(of(Kind::Service) > 10 && of(Kind::Driver) > 10 && of(Kind::SignIn) >= 2 && of(Kind::Task) > 0);
        let ids: std::collections::HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids.len(), entries.len());
        for e in entries.iter().filter(|e| e.kind == Kind::Driver && e.part_of_windows) {
            assert!(e.locked().is_some());
        }
        // Found by what it does, not by who it says it is.
        assert!(entries.iter().filter(|e| e.kind == Kind::SignIn && e.name == "Userinit").all(|e| e.part_of_windows));
        assert_eq!(set("nothing like this", true).unwrap_err().kind(), io::ErrorKind::NotFound);
    }
}
