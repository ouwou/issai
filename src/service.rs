//! The Windows service, and installing it.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles;

use crate::cli::{mb, usage};
use crate::engine::{self, Engine};
use crate::gui;
use crate::pipe::{Catalog, Client, PIPE, Server};
use crate::shortcut;
use crate::state::Shared;
use crate::volume::{self, Kind};
use crate::{admin, appdata};

const NAME: &str = "issai";
const DISPLAY: &str = "issai file search";
const DESCRIPTION: &str = "Keeps an index of file names so that searches are instant.";
const LOG_LIMIT: u64 = 256 << 10;
/// Memory used for searching is handed back after this long without any.
const IDLE: Duration = Duration::from_secs(60);
/// How long a window that asks for changes may be kept waiting.
const CATCH_UP: Duration = Duration::from_millis(100);
const STATE_TIMEOUT: Duration = Duration::from_secs(60);
const DELETE: u32 = 0x0001_0000;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

// ---- running

/// Weak, so that connected clients do not keep a stopping engine alive.
struct EngineCatalog(Weak<Engine>);

impl Catalog for EngineCatalog {
    fn volumes(&self) -> Vec<Arc<Shared>> {
        self.0.upgrade().map_or(Vec::new(), |e| e.volumes().iter().map(|v| v.shared.clone()).collect())
    }

    fn indexing(&self) -> String {
        self.0.upgrade().map_or(String::new(), |e| e.indexing())
    }

    fn catch_up(&self) {
        if let Some(engine) = self.0.upgrade() {
            engine.poll_now(CATCH_UP);
        }
    }

    fn status(&self) -> String {
        let Some(engine) = self.0.upgrade() else { return "stopping\n".into() };
        let u = usage();
        engine.status()
            + &format!(
                "service: {:.2} s of CPU so far; private memory {:.1} MB, working set {:.1} MB\n",
                u.cpu,
                mb(u.private),
                mb(u.working_set),
            )
    }
}

impl Engine {
    pub fn catalog(self: &Arc<Self>) -> impl Catalog + use<> {
        EngineCatalog(Arc::downgrade(self))
    }
}

static STATUS: AtomicIsize = AtomicIsize::new(0);
static STOP: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

/// Entry point when started by Windows.
pub fn run() -> ExitCode {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        eprintln!("this command is for Windows to start; use \"issai install\"");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, error: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: error,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_STOP_PENDING { STATE_TIMEOUT.as_millis() as u32 } else { 0 },
    };
    unsafe { SetServiceStatus(STATUS.load(Relaxed) as SERVICE_STATUS_HANDLE, &status) };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            if let Some(stop) = &*STOP.lock().unwrap() {
                let _ = stop.send(());
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut windows_sys::core::PWSTR) {
    let (tx, rx) = mpsc::channel();
    *STOP.lock().unwrap() = Some(tx);
    let handle = unsafe { RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(control), null()) };
    if handle.is_null() {
        return;
    }
    STATUS.store(handle as isize, Relaxed);
    report(SERVICE_START_PENDING, 0);
    let error = match serve(&rx) {
        Ok(()) => 0,
        Err(e) => {
            log(&format!("stopped: {e}"));
            e.raw_os_error().map_or(ERROR_GEN_FAILURE, |c| c as u32)
        }
    };
    report(SERVICE_STOPPED, error);
}

/// Runs until told to stop.
fn serve(stop: &mpsc::Receiver<()>) -> io::Result<()> {
    let dir = appdata::secure_dir("")?;
    log(&format!("started, version {}", env!("CARGO_PKG_VERSION")));
    let running = Engine::start(Some(&dir), None, log)?;
    let server = Server::start(PIPE, running.engine.catalog())?;
    report(SERVICE_RUNNING, 0);

    let mut seen = 0;
    let mut last_request = Instant::now();
    let mut trimmed = true;
    while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(IDLE / 4) {
        let requests = server.requests();
        if requests != seen {
            (seen, last_request, trimmed) = (requests, Instant::now(), false);
        } else if !trimmed && last_request.elapsed() >= IDLE {
            engine::trim_working_set();
            trimmed = true;
        }
    }
    drop(server);
    running.stop(true);
    log("stopped");
    Ok(())
}

/// Drive letters and errors only, never file names.
fn log(line: &str) {
    let Ok(dir) = appdata::secure_dir("") else { return };
    let path = dir.join("log.txt");
    let too_big = fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT);
    let file = OpenOptions::new().create(true).write(true).append(!too_big).truncate(too_big).open(path);
    if let Ok(mut f) = file {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let _ = writeln!(f, "{secs} {line}");
    }
}

// ---- installing

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn opened(handle: SC_HANDLE) -> io::Result<ScHandle> {
    if handle.is_null() { Err(explain(io::Error::last_os_error())) } else { Ok(ScHandle(handle)) }
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(explain(io::Error::last_os_error())) } else { Ok(()) }
}

fn explain(e: io::Error) -> io::Error {
    if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
        return io::Error::new(e.kind(), "this needs administrator rights");
    }
    e
}

fn manager() -> io::Result<ScHandle> {
    let access = SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE;
    opened(unsafe { OpenSCManagerW(null(), null(), access) })
}

fn existing(manager: &ScHandle) -> io::Result<Option<ScHandle>> {
    find(manager, SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | SERVICE_CHANGE_CONFIG | DELETE)
}

fn find(manager: &ScHandle, access: u32) -> io::Result<Option<ScHandle>> {
    match opened(unsafe { OpenServiceW(manager.0, wide(NAME).as_ptr(), access) }) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => Ok(None),
        Err(e) => Err(e),
    }
}

fn state(service: &ScHandle) -> io::Result<SERVICE_STATUS> {
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    checked(unsafe { QueryServiceStatus(service.0, &mut status) })?;
    Ok(status)
}

fn stop(service: &ScHandle) -> io::Result<()> {
    let deadline = Instant::now() + STATE_TIMEOUT;
    while state(service)?.dwCurrentState != SERVICE_STOPPED {
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // Fails harmlessly while it is already stopping.
        unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
        if Instant::now() > deadline {
            return Err(io::Error::other("the service did not stop"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn start(service: &ScHandle) -> io::Result<()> {
    checked(unsafe { StartServiceW(service.0, 0, null()) })?;
    let deadline = Instant::now() + STATE_TIMEOUT;
    loop {
        let status = state(service)?;
        match status.dwCurrentState {
            SERVICE_RUNNING => return Ok(()),
            SERVICE_STOPPED => {
                let code = io::Error::from_raw_os_error(status.dwWin32ExitCode as i32);
                return Err(io::Error::other(format!(
                    "the service stopped right away: {code}; see log.txt in ProgramData\\issai"
                )));
            }
            _ if Instant::now() > deadline => return Err(io::Error::other("the service did not start")),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Program Files, because the service runs as System: its program must sit where only
/// administrators can replace it.
pub fn program_dir() -> io::Result<PathBuf> {
    Ok(admin::known_folder(&FOLDERID_ProgramFiles)?.join(NAME))
}

/// A program to install.
pub enum Program {
    File(PathBuf),
    Bytes(&'static [u8]),
}

impl Program {
    fn write(&self, target: &Path) -> io::Result<()> {
        match self {
            // Installed already, and this is the installed one, however its path was typed.
            Program::File(source)
                if fs::canonicalize(target).is_ok_and(|t| fs::canonicalize(source).is_ok_and(|s| s == t)) =>
            {
                Ok(())
            }
            Program::File(source) => fs::copy(source, target).map(|_| ()),
            Program::Bytes(bytes) => fs::write(target, bytes),
        }
    }

    /// The old program can stay locked for a moment after it was stopped, or for good while
    /// something else runs it, such as Claude's search helper. A running program can still be
    /// renamed, so it is moved aside and goes once nothing uses it.
    fn write_when_free(&self, target: &Path) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.write(target) {
                Ok(()) => return Ok(()),
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(250)),
                Err(e) => {
                    let Some(aside) = move_aside(target) else { return Err(explain(e)) };
                    return match self.write(target) {
                        Ok(()) => {
                            remove_later(&aside);
                            Ok(())
                        }
                        Err(e) => {
                            let _ = fs::rename(&aside, target);
                            Err(explain(e))
                        }
                    };
                }
            }
        }
    }
}

/// Explorer may keep using the ones before, which go when it is done with them.
fn install_library(library: &Program, dir: &Path) -> io::Result<()> {
    use crate::gui::integrate::arrive::{installed_name, is_library};
    let content = match library {
        Program::File(source) => fs::read(source)?,
        Program::Bytes(bytes) => bytes.to_vec(),
    };
    let name = installed_name(&content);
    let target = dir.join(&name);
    if !fs::read(&target).is_ok_and(|there| there == content) {
        fs::write(&target, &content).map_err(explain)?;
    }
    for entry in fs::read_dir(dir)?.flatten() {
        let other = entry.file_name().to_string_lossy().into_owned();
        if is_library(&other)
            && other != name
            && fs::remove_file(entry.path()).is_err()
            && let Some(aside) = move_aside(&entry.path())
        {
            remove_later(&aside);
        }
    }
    Ok(())
}

/// Follows the name of a program that was moved aside, with a number.
const ASIDE: &str = ".old";

/// Renames a program in use, to a name not taken yet. Where it went, if it could.
fn move_aside(target: &Path) -> Option<PathBuf> {
    (1..100).find_map(|n| {
        let mut name = target.file_name()?.to_owned();
        name.push(format!("{ASIDE}{n}"));
        let aside = target.with_file_name(name);
        (!aside.exists() && fs::rename(target, &aside).is_ok()).then_some(aside)
    })
}

/// Deletes it at once if it is free by now, otherwise when Windows next starts.
fn remove_later(path: &Path) {
    if fs::remove_file(path).is_err() {
        let path = wide(path.as_os_str());
        unsafe { MoveFileExW(path.as_ptr(), null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
    }
}

/// Programs moved aside by an earlier update, which may be free by now.
fn remove_moved_aside(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if [".exe", ".dll"].iter().any(|kind| name.contains(&format!("{kind}{ASIDE}"))) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Installs or updates, and starts the service. Returns what did not work although the service
/// does.
pub fn install(console: &Program, window: Option<&Program>, library: Option<&Program>) -> io::Result<Vec<String>> {
    let mut problems = Vec::new();
    let manager = manager()?;
    let service = existing(&manager)?;
    if let Some(s) = &service {
        stop(s)?;
    }
    let dir = program_dir()?;
    let target = dir.join("issai.exe");
    fs::create_dir_all(&dir).map_err(explain)?;
    remove_moved_aside(&dir);
    if let Err(e) = console.write_when_free(&target) {
        // The old one keeps working rather than nothing at all.
        if let Some(s) = &service {
            let _ = start(s);
        }
        return Err(e);
    }

    let installed = dir.join("issai-gui.exe");
    if let Some(window) = window {
        close_window();
        if let Err(e) = window.write_when_free(&installed) {
            problems.push(format!("The window was not updated. Close it and install again: {e}"));
        }
    }
    // After the window, which has it leave Explorer.
    if let Some(Err(e)) = library.map(|l| install_library(l, &dir)) {
        problems.push(format!("What issai adds to Windows Explorer was not updated: {e}"));
    }
    if installed.exists() {
        let made = shortcut::start_menu_path().and_then(|l| shortcut::create(&l, &installed, DISPLAY));
        if let Err(e) = made {
            problems.push(format!("It could not be added to the Start menu: {e}"));
        }
    }

    let command = wide(format!("\"{}\" service", target.display()));
    let service = match service {
        Some(s) => {
            checked(unsafe {
                ChangeServiceConfigW(
                    s.0,
                    SERVICE_NO_CHANGE,
                    SERVICE_AUTO_START,
                    SERVICE_NO_CHANGE,
                    command.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    null(),
                )
            })?;
            s
        }
        None => opened(unsafe {
            CreateServiceW(
                manager.0,
                wide(NAME).as_ptr(),
                wide(DISPLAY).as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | SERVICE_CHANGE_CONFIG | DELETE,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            )
        })?,
    };
    configure(&service)?;
    if let Err(e) = list_in_settings(&dir) {
        problems.push(format!("It could not be added to the list of installed apps: {e}"));
    }
    start(&service)?;
    Ok(problems)
}

const APPS: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\issai";

/// Lets the user uninstall from Settings, under Apps.
fn list_in_settings(dir: &Path) -> io::Result<()> {
    let set = |name: &str, kind, data: &[u8]| {
        let (key, name) = (wide(APPS), wide(name));
        let status = unsafe {
            let (data, len) = (data.as_ptr().cast(), data.len() as u32);
            RegSetKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), kind, data, len)
        };
        if status == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(status as i32)) }
    };
    let text = |name, value: &str| {
        let bytes: Vec<u8> = wide(value).into_iter().flat_map(u16::to_le_bytes).collect();
        set(name, REG_SZ, &bytes)
    };
    let program = dir.join("issai.exe");
    text("DisplayName", NAME)?;
    text("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    text("Publisher", "issai contributors")?;
    text("URLInfoAbout", env!("CARGO_PKG_REPOSITORY"))?;
    text("InstallLocation", &dir.display().to_string())?;
    text("DisplayIcon", &program.display().to_string())?;
    text("UninstallString", &format!("\"{}\" uninstall", program.display()))?;
    set("NoModify", REG_DWORD, &1u32.to_le_bytes())?;
    set("NoRepair", REG_DWORD, &1u32.to_le_bytes())
}

/// Whether issai's window program runs, with its tray icon and hotkeys.
pub fn window_running() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    !unsafe { FindWindowW(wide(gui::TITLE).as_ptr(), null()) }.is_null()
}

/// Starts the installed window program as the user, never with administrator rights: in the
/// background, as at sign-in, or showing its window.
pub fn start_window(background: bool) -> io::Result<()> {
    let window = program_dir()?.join("issai-gui.exe");
    let argument = if background { "--background" } else { "" };
    if !crate::admin::is_elevated() {
        let mut command = std::process::Command::new(&window);
        if background {
            command.arg(argument);
        }
        return command.spawn().map(|_| ());
    }
    // Explorer opens things with its own rights, normally not those of an administrator. It takes
    // no arguments for a program, but a shortcut has them.
    let explorer = crate::admin::windows_dir().join("explorer.exe");
    if !background {
        return std::process::Command::new(explorer).arg(&window).spawn().map(|_| ());
    }
    let link = program_dir()?.join("issai-start.lnk");
    shortcut::create_with(&link, &window, argument, DISPLAY)?;
    std::process::Command::new(explorer).arg(&link).spawn()?;
    // Read by then.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !window_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = fs::remove_file(&link);
    Ok(())
}

/// Asks a running window to exit.
fn close_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
    let find = || unsafe { FindWindowW(wide(gui::TITLE).as_ptr(), null()) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !find().is_null() && Instant::now() < deadline {
        unsafe {
            PostMessageW(find(), gui::WM_EXIT, 0, 0);
            // For versions that do not know the other message.
            PostMessageW(find(), WM_CLOSE, 0, 0);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn configure(service: &ScHandle) -> io::Result<()> {
    let set = |kind, info: *const core::ffi::c_void| checked(unsafe { ChangeServiceConfig2W(service.0, kind, info) });
    let mut description = wide(DESCRIPTION);
    let info = SERVICE_DESCRIPTIONW { lpDescription: description.as_mut_ptr() };
    set(SERVICE_CONFIG_DESCRIPTION, (&raw const info).cast())?;

    // Restart after a crash, but give up if it keeps happening.
    let restart = |delay| SC_ACTION { Type: SC_ACTION_RESTART, Delay: delay };
    let give_up = SC_ACTION { Type: SC_ACTION_NONE, Delay: 0 };
    let mut actions = [restart(5_000), restart(60_000), give_up];
    let info = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 3600,
        lpRebootMsg: null_mut(),
        lpCommand: null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    set(SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const info).cast())?;

    // Everything else that System could do is dropped.
    let privileges = "SeChangeNotifyPrivilege\0SeImpersonatePrivilege\0SeManageVolumePrivilege\0\0";
    let mut privileges: Vec<u16> = privileges.encode_utf16().collect();
    let info = SERVICE_REQUIRED_PRIVILEGES_INFOW { pmszRequiredPrivileges: privileges.as_mut_ptr() };
    set(SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, (&raw const info).cast())
}

pub fn wait_until_indexed() -> io::Result<()> {
    let mut client = Client::connect(PIPE)?;
    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let status = client.status()?;
        // Listing the drives can itself take a while when disks have to spin up.
        let busy = status.contains("being indexed") || !status.contains(" entries, ");
        if !busy || start.elapsed() > STATE_TIMEOUT {
            print!("{status}");
            return Ok(());
        }
    }
}

/// Starts the service for someone who found it stopped. Windows asks them first.
pub fn start_as_administrator() -> io::Result<()> {
    let program = admin::windows_dir().join(r"System32\sc.exe");
    match admin::run_elevated_unseen(&program, &format!("start {NAME}"))? {
        0 | ERROR_SERVICE_ALREADY_RUNNING => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

pub fn uninstall() -> io::Result<()> {
    let manager = manager()?;
    // First of all, as Windows would be left without any Task Manager.
    if let Err(e) = gui::replace::set(false) {
        println!("could not bring back Windows' Task Manager: {e}");
    }
    // Even without the service, there may be leftovers to clean up.
    match existing(&manager)? {
        Some(service) => {
            stop(&service)?;
            checked(unsafe { DeleteService(service.0) })?;
            println!("service removed");
        }
        None => println!("the service is not installed"),
    }

    // Refuses to touch a folder that an administrator did not create.
    let data = appdata::secure_dir("")?;
    remove(&data);
    for d in volume::drives().iter().filter(|d| d.kind == Kind::Ntfs) {
        match appdata::remove_drive_dir(d.letter) {
            Ok(true) => println!("deleted the index on {}:", d.letter),
            Ok(false) => {}
            Err(e) => println!("could not delete the index on {}: {e}", d.letter),
        }
    }
    close_window();
    let outcome = crate::mcp::connect(false, false);
    for app in outcome.changed {
        println!("removed from {app}");
    }
    for problem in outcome.problems {
        println!("{problem}");
    }
    gui::tray::start_with_windows(false);
    gui::integrate::remove();
    if let Some(dir) = gui::config::folder().filter(|d| d.exists()) {
        remove(&dir);
    }
    if let Ok(link) = shortcut::start_menu_path() {
        let _ = fs::remove_file(link);
    }
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(APPS).as_ptr()) };
    remove(&program_dir()?);
    Ok(())
}

fn remove(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => println!("deleted {}", dir.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            // Most likely this very program, which Windows can delete on the next start. Under
            // another name, so that this does not hit a copy installed in the meantime.
            let left: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
            for (i, path) in left.iter().enumerate() {
                let renamed = dir.join(format!("removed-{}-{i}", std::process::id()));
                let path = if fs::rename(path, &renamed).is_ok() { &renamed } else { path };
                delete_on_restart(path);
            }
            delete_on_restart(dir);
            println!("{} will be deleted on the next restart", dir.display());
        }
    }
}

/// Folders only go if they are empty by then.
fn delete_on_restart(path: &Path) {
    unsafe { MoveFileExW(wide(path).as_ptr(), null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_program_that_is_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("issai-aside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("issai.exe");
        fs::write(&target, b"old").unwrap();
        // As a running program holds it: no writing, but renaming is allowed.
        let running = OpenOptions::new().read(true).share_mode(0x1 | 0x4).open(&target).unwrap();
        Program::Bytes(b"new").write_when_free(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        drop(running);
        remove_moved_aside(&dir);
        let left: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![OsStr::new("issai.exe").to_owned()]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn installs_one_library_next_to_one_in_use() {
        use crate::gui::integrate::arrive::{LIBRARY, installed_name};
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("issai-libraries-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let names = || {
            let mut all: Vec<_> =
                fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
            all.sort();
            all
        };
        fs::write(dir.join(LIBRARY), b"first").unwrap();
        fs::write(dir.join("issai.exe"), b"").unwrap();
        install_library(&Program::Bytes(b"second"), &dir).unwrap();
        let second = installed_name(b"second");
        assert_eq!(names(), [second.as_str(), "issai.exe"]);
        // As Explorer holds it.
        let running = OpenOptions::new().read(true).share_mode(0x1 | 0x4).open(dir.join(&second)).unwrap();
        install_library(&Program::Bytes(b"second"), &dir).unwrap();
        assert_eq!(names(), [second.as_str(), "issai.exe"]);
        install_library(&Program::Bytes(b"third"), &dir).unwrap();
        assert_eq!(fs::read(dir.join(installed_name(b"third"))).unwrap(), b"third");
        assert!(!dir.join(&second).exists());
        drop(running);
        remove_moved_aside(&dir);
        assert_eq!(names(), [installed_name(b"third").as_str(), "issai.exe"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_the_service_without_special_rights() {
        let manager = opened(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) }).unwrap();
        assert!(find(&manager, SERVICE_QUERY_STATUS).is_ok());
    }

    #[test]
    fn writes_programs_over_older_ones() {
        let dir = std::env::temp_dir().join(format!("issai-programs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (source, target) = (dir.join("new.exe"), dir.join("old.exe"));
        fs::write(&source, b"from a file").unwrap();
        fs::write(&target, b"something old that is longer").unwrap();
        Program::File(source).write_when_free(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"from a file");
        Program::File(target.clone()).write_when_free(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"from a file");
        Program::Bytes(b"held").write_when_free(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"held");
        fs::remove_dir_all(&dir).unwrap();
    }
}
