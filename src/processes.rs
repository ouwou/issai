//! The programs that are running: what each of them uses, which files they have open, and
//! ending them.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, GetExtendedUdpTable};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::*;

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: i32, to: *mut c_void, size: u32, needed: *mut u32) -> NTSTATUS;
    fn NtQueryInformationProcess(p: HANDLE, class: i32, to: *mut c_void, size: u32, needed: *mut u32) -> NTSTATUS;
    fn NtQueryInformationFile(f: HANDLE, io: *mut [usize; 2], to: *mut c_void, size: u32, class: i32) -> NTSTATUS;
}

const PROCESSES: i32 = 5;
/// The same with more on each process. Only for administrators.
const PROCESSES_IN_FULL: i32 = 148;
const IMAGE_OF_PROCESS: i32 = 88;
const COMMAND_LINE: i32 = 60;
const BASIC: i32 = 0;
const PROCESSES_USING_FILE: i32 = 47;

/// The idle process, whose time is that during which nothing ran.
pub const IDLE: u32 = 0;
/// Windows itself.
pub const SYSTEM: u32 = 4;

/// A process for as long as it lives: its number alone is used again after it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id {
    pub pid: u32,
    /// When it started, in FILETIME units.
    pub started: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub id: Id,
    pub parent: u32,
    pub name: String,
    /// Processor time used so far, in units of 100 ns.
    pub cpu: u64,
    /// Bytes that ending it gives back: all it was given for itself, whether that is in RAM, in the
    /// page file or not used yet. Includes what graphics cards hold for it.
    pub memory: u64,
    /// Bytes of RAM that only it uses now. Windows takes RAM away from programs when it runs out.
    pub in_ram: u64,
    /// Bytes read and written so far, by any means: files, but also the network and pipes.
    pub transferred: u64,
}

/// What a process has read from and written to drives so far, in bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskUse {
    pub pid: u32,
    pub read: u64,
    pub written: u64,
}

/// SYSTEM_PROCESS_INFORMATION.
#[repr(C)]
struct Entry {
    next: u32,
    threads: u32,
    private_working_set: u64,
    hard_faults: u32,
    most_threads: u32,
    cycles: u64,
    created: i64,
    user_time: u64,
    kernel_time: u64,
    name: Text,
    priority: i32,
    pid: usize,
    parent: usize,
    handles: u32,
    session: u32,
    key: usize,
    /// Address space, faults, working set, pools and page file.
    sizes: [usize; 11],
    private_bytes: usize,
    reads: u64,
    writes: u64,
    others: u64,
    bytes_read: u64,
    bytes_written: u64,
    bytes_other: u64,
}

/// UNICODE_STRING.
#[repr(C)]
struct Text {
    bytes: u16,
    capacity: u16,
    start: *mut u16,
}

/// Size of SYSTEM_EXTENDED_THREAD_INFORMATION, one for each thread after an entry in full.
const THREAD_IN_FULL: usize = 136;
const _: () = assert!(size_of::<Entry>() == 256);

impl Text {
    unsafe fn read(&self) -> String {
        if self.start.is_null() {
            return String::new();
        }
        unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(self.start, self.bytes as usize / 2)) }
    }
}

fn failed(status: NTSTATUS) -> io::Error {
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

/// Reads all processes at once, keeping its memory between times.
#[derive(Default)]
pub struct Sampler {
    buffer: Vec<u64>,
}

impl Sampler {
    /// Calls `each` with every entry and the bytes that belong to it.
    unsafe fn read(&mut self, class: i32, mut each: impl FnMut(&Entry, &[u8])) -> io::Result<()> {
        unsafe {
            loop {
                let size = self.buffer.len() * 8;
                let mut needed = 0;
                let status = NtQuerySystemInformation(class, self.buffer.as_mut_ptr().cast(), size as u32, &mut needed);
                match status {
                    0.. => break,
                    STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL => {
                        // More can start meanwhile.
                        let room = (needed as usize).max(size) + (128 << 10);
                        self.buffer.resize(room / 8, 0);
                    }
                    _ => return Err(failed(status)),
                }
            }
            let start = self.buffer.as_ptr().cast::<u8>();
            let size = self.buffer.len() * 8;
            let mut at = 0;
            while at + size_of::<Entry>() <= size {
                let entry = &*start.add(at).cast::<Entry>();
                let next = entry.next as usize;
                let len = if next == 0 { size - at } else { next.min(size - at) };
                each(entry, std::slice::from_raw_parts(start.add(at), len));
                if next == 0 {
                    break;
                }
                at += next;
            }
            Ok(())
        }
    }

    /// Every process, the idle one included.
    pub fn processes(&mut self) -> io::Result<Vec<Process>> {
        let mut out = Vec::new();
        unsafe {
            self.read(PROCESSES, |e, _| {
                let pid = e.pid as u32;
                out.push(Process {
                    id: Id { pid, started: e.created },
                    parent: e.parent as u32,
                    name: if pid == IDLE { "Idle".into() } else { e.name.read() },
                    cpu: e.user_time + e.kernel_time,
                    memory: e.private_bytes as u64,
                    in_ram: e.private_working_set,
                    transferred: e.bytes_read.wrapping_add(e.bytes_written),
                });
            })?;
        }
        Ok(out)
    }

    /// What each process did with drives. Only administrators may ask.
    pub fn disk(&mut self) -> io::Result<Vec<DiskUse>> {
        let mut out = Vec::new();
        unsafe {
            self.read(PROCESSES_IN_FULL, |e, bytes| {
                let at = size_of::<Entry>() + e.threads as usize * THREAD_IN_FULL;
                let number = |at: usize| {
                    bytes.get(at..at + 8).map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes"))).unwrap_or(0)
                };
                let (read, written) = (number(at), number(at + 8));
                if read | written != 0 {
                    out.push(DiskUse { pid: e.pid as u32, read, written });
                }
            })?;
        }
        Ok(out)
    }
}

/// Closes itself.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> io::Result<Handle> {
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
}

/// When a process started, and whether it has ended since.
fn times(process: &Handle) -> io::Result<(i64, bool)> {
    let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [created, exited, kernel, user] = &mut times;
    if unsafe { GetProcessTimes(process.0, created, exited, kernel, user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let ended = exited.dwHighDateTime | exited.dwLowDateTime != 0;
    Ok(((created.dwHighDateTime as i64) << 32 | created.dwLowDateTime as i64, ended))
}

/// Whether a process is no longer there, even if something still holds on to what is left of it.
fn is_gone(id: Id) -> bool {
    match open(id.pid, PROCESS_QUERY_LIMITED_INFORMATION) {
        Ok(p) => times(&p).is_ok_and(|(started, ended)| ended || started != id.started),
        Err(e) => e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32),
    }
}

/// The drive letters of devices such as `\Device\HarddiskVolume3`.
#[derive(Default)]
pub struct Devices(Vec<(String, char)>);

impl Devices {
    pub fn read() -> Self {
        let mut out = Vec::new();
        for letter in 'A'..='Z' {
            let name = wide(&format!("{letter}:"));
            let mut to = [0u16; 512];
            let n = unsafe { QueryDosDeviceW(name.as_ptr(), to.as_mut_ptr(), to.len() as u32) };
            if n > 0 {
                let len = to.iter().position(|&c| c == 0).unwrap_or(0);
                out.push((String::from_utf16_lossy(&to[..len]), letter));
            }
        }
        Self(out)
    }

    fn letter_path(&self, path: &str) -> Option<String> {
        self.0.iter().find_map(|(device, letter)| {
            let rest = path.strip_prefix(device.as_str())?;
            rest.starts_with('\\').then(|| format!("{letter}:{rest}"))
        })
    }
}

/// The program a process runs, even where the process itself may not be opened.
pub fn image(pid: u32, devices: &mut Devices) -> Option<String> {
    #[repr(C)]
    struct Request {
        pid: usize,
        name: Text,
    }
    let mut buf = vec![0u16; 32 << 10];
    let mut request = Request { pid: pid as usize, name: Text { bytes: 0, capacity: 65534, start: buf.as_mut_ptr() } };
    let path = unsafe {
        let size = size_of::<Request>() as u32;
        if NtQuerySystemInformation(IMAGE_OF_PROCESS, (&raw mut request).cast(), size, null_mut()) < 0 {
            return None;
        }
        request.name.read()
    };
    if path.is_empty() {
        return None;
    }
    if let Some(share) = path.strip_prefix(r"\Device\Mup\") {
        return Some(format!(r"\\{share}"));
    }
    devices.letter_path(&path).or_else(|| {
        // A drive may have come since.
        *devices = Devices::read();
        devices.letter_path(&path)
    })
}

/// What a process was started with, if it may be known.
pub fn command_line(pid: u32) -> Option<String> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut buf = vec![0u64; 512];
    loop {
        let mut needed = 0;
        let size = (buf.len() * 8) as u32;
        let status =
            unsafe { NtQueryInformationProcess(process.0, COMMAND_LINE, buf.as_mut_ptr().cast(), size, &mut needed) };
        match status {
            0.. => return Some(unsafe { (*buf.as_ptr().cast::<Text>()).read() }),
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW if needed > size => {
                buf.resize(needed as usize / 8 + 1, 0);
            }
            _ => return None,
        }
    }
}

/// What a process was given when it started, which only its own memory tells. Not that of programs
/// that run as someone else.
struct Given {
    process: Handle,
    /// Where its RTL_USER_PROCESS_PARAMETERS are.
    at: usize,
}

impl Given {
    // As they are in 64-bit Windows.
    const IN_PEB: usize = 0x20;
    const FOLDER: usize = 0x38;
    const VARIABLES: usize = 0x80;
    const VARIABLES_SIZE: usize = 0x3F0;

    fn open(pid: u32) -> Option<Self> {
        let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ).ok()?;
        // PROCESS_BASIC_INFORMATION, the second of which is where the PEB is.
        let (mut basic, mut needed) = ([0usize; 6], 0);
        let size = size_of_val(&basic) as u32;
        let status =
            unsafe { NtQueryInformationProcess(process.0, BASIC, basic.as_mut_ptr().cast(), size, &mut needed) };
        if status < 0 || basic[1] == 0 {
            return None;
        }
        let mut out = Self { process, at: 0 };
        let [at] = out.read(basic[1] + Self::IN_PEB, 1)?[..] else { return None };
        out.at = at;
        Some(out)
    }

    fn read<T: Copy + Default>(&self, from: usize, count: usize) -> Option<Vec<T>> {
        let (mut out, mut got) = (vec![T::default(); count], 0);
        let size = count * size_of::<T>();
        let ok = unsafe {
            ReadProcessMemory(self.process.0, from as *const c_void, out.as_mut_ptr().cast(), size, &mut got)
        };
        (ok != 0 && got == size).then_some(out)
    }
}

/// The folder a process works in.
pub fn folder(pid: u32) -> Option<String> {
    let given = Given::open(pid)?;
    // A UNICODE_STRING: its size in bytes, and where it is.
    let text: Vec<usize> = given.read(given.at + Given::FOLDER, 2)?;
    let units: Vec<u16> = given.read(text[1], (text[0] & 0xFFFF) / 2)?;
    let path = String::from_utf16_lossy(&units);
    let short = path.trim_end_matches('\\');
    Some(if short.ends_with(':') { format!(r"{short}\") } else { short.to_string() })
}

/// One of the environment variables a process was started with. The others may be secret, and are
/// forgotten at once.
pub fn variable(pid: u32, name: &str) -> Option<String> {
    const MOST: usize = 1 << 20;
    let given = Given::open(pid)?;
    let start: Vec<usize> = given.read(given.at + Given::VARIABLES, 1)?;
    let size: Vec<usize> = given.read(given.at + Given::VARIABLES_SIZE, 1)?;
    let units: Vec<u16> = given.read(start[0], size[0].min(MOST) / 2)?;
    let mut all = units.split(|&u| u == 0).map(String::from_utf16_lossy);
    all.find_map(|v| v.split_once('=').filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| value.into()))
}

/// Whether Windows stops when this process does.
pub fn is_critical(pid: u32) -> bool {
    if pid <= SYSTEM {
        return true;
    }
    let mut critical = 0;
    open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
        .is_ok_and(|p| unsafe { IsProcessCritical(p.0, &mut critical) } != 0 && critical != 0)
}

/// Ends a process, with no chance to save anything. Fine if it is gone already.
pub fn end(id: Id) -> io::Result<()> {
    let result = open(id.pid, PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION).and_then(|process| {
        // Another process may have its number by now.
        if times(&process)?.0 != id.started || unsafe { TerminateProcess(process.0, 1) } != 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    });
    // Windows refuses to end what has just ended.
    if result.is_err() && is_gone(id) { Ok(()) } else { result }
}

/// The services each process runs, by the names people see.
pub fn services() -> HashMap<u32, Vec<String>> {
    let mut out: HashMap<u32, Vec<String>> = HashMap::new();
    unsafe {
        let manager = OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE);
        if manager.is_null() {
            return out;
        }
        let mut buf = vec![0u64; 32 << 10];
        let mut resume = 0;
        loop {
            let (mut needed, mut count) = (0, 0);
            let ok = EnumServicesStatusExW(
                manager,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_ACTIVE,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut needed,
                &mut count,
                &mut resume,
                null(),
            ) != 0;
            let more = !ok && GetLastError() == ERROR_MORE_DATA;
            if !ok && !more {
                break;
            }
            let found = std::slice::from_raw_parts(buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(), count as usize);
            for s in found {
                let len = (0..).take_while(|&i| *s.lpDisplayName.add(i) != 0).count();
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(s.lpDisplayName, len));
                out.entry(s.ServiceStatusProcess.dwProcessId).or_default().push(name);
            }
            if !more || count == 0 {
                break;
            }
        }
        CloseServiceHandle(manager);
    }
    out
}

/// The network ports of this computer in use, with the process that uses each.
pub fn ports() -> HashSet<(u16, u32)> {
    // Every connection and listener with its process.
    const TCP_ALL: i32 = 5;
    ports_of(TCP_ALL, true)
}

/// Only those on which something waits for others to connect.
pub fn listening() -> HashSet<(u16, u32)> {
    const TCP_LISTENERS: i32 = 3;
    ports_of(TCP_LISTENERS, false)
}

fn ports_of(tcp_kind: i32, with_udp: bool) -> HashSet<(u16, u32)> {
    const UDP_ALL: i32 = 1;
    const IPV4: u32 = 2;
    const IPV6: u32 = 23;
    /// Numbers in a row, and which are the port and the process.
    const LAYOUTS: [(bool, u32, usize, usize, usize); 4] =
        [(true, IPV4, 6, 2, 5), (true, IPV6, 14, 5, 13), (false, IPV4, 3, 1, 2), (false, IPV6, 7, 5, 6)];
    let mut out = HashSet::new();
    for (tcp, family, width, port, process) in LAYOUTS.into_iter().filter(|l| l.0 || with_udp) {
        let mut buf = vec![0u32; 16 << 10];
        // The list can grow between asking for its size and reading it.
        for _ in 0..5 {
            let mut size = (buf.len() * 4) as u32;
            let to = buf.as_mut_ptr().cast();
            let result = unsafe {
                if tcp {
                    GetExtendedTcpTable(to, &mut size, 0, family, tcp_kind, 0)
                } else {
                    GetExtendedUdpTable(to, &mut size, 0, family, UDP_ALL, 0)
                }
            };
            if result == ERROR_INSUFFICIENT_BUFFER {
                buf.resize(size as usize / 4 + 4096, 0);
                continue;
            }
            if result == 0 {
                let count = buf[0] as usize;
                out.extend(
                    buf[1..].chunks_exact(width).take(count).map(|r| ((r[port] as u16).swap_bytes(), r[process])),
                );
            }
            break;
        }
    }
    out.retain(|&(_, pid)| pid != 0);
    out
}

// ---- who uses a file

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// For paths of any length.
fn exact(path: &str) -> Vec<u16> {
    let is_drive = path.as_bytes().get(1..3) == Some(br":\");
    wide(&if is_drive { format!(r"\\?\{path}") } else { path.to_string() })
}

fn open_file(path: &str, access: u32) -> io::Result<Handle> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // A link itself, so that a file kept in the cloud is not fetched.
    let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
    let h = unsafe { CreateFileW(exact(path).as_ptr(), access, share, null(), OPEN_EXISTING, flags, null_mut()) };
    if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
}

/// The processes that have this file or folder open, or run it. Takes Windows some 30 ms.
pub fn using(path: &str) -> io::Result<Vec<u32>> {
    let file = open_file(path, FILE_READ_ATTRIBUTES)?;
    let mut buf = vec![0usize; 1024];
    loop {
        let mut io = [0; 2];
        let size = (buf.len() * size_of::<usize>()) as u32;
        let status =
            unsafe { NtQueryInformationFile(file.0, &mut io, buf.as_mut_ptr().cast(), size, PROCESSES_USING_FILE) };
        match status {
            0.. => {
                let count = (buf[0] as u32 as usize).min(buf.len() - 1);
                return Ok(buf[1..=count].iter().map(|&p| p as u32).collect());
            }
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL if buf.len() < 1 << 20 => {
                let more = buf.len() * 4;
                buf.resize(more, 0);
            }
            _ => return Err(failed(status)),
        }
    }
}

/// Whether something keeps this file or folder from being deleted. Far quicker than asking who,
/// and changes nothing: the file is only opened.
fn is_held(path: &str) -> bool {
    matches!(open_file(path, DELETE), Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

/// Files that programs run without holding them open in a way that `is_held` sees.
fn is_code(name: &str) -> bool {
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    ["dll", "ocx", "pyd", "node", "cpl", "drv", "ax"].iter().any(|e| extension.eq_ignore_ascii_case(e))
}

/// Most libraries in a folder to ask about, at some 30 ms each.
const MAX_CODE: usize = 500;

/// Looks for everything that uses a file, or a folder or anything in it. Calls `found` with a
/// process and what it uses, and `progress` with how many files were looked at; that one returns
/// whether to go on.
pub fn find_users(
    path: &str,
    mut found: impl FnMut(u32, &str),
    mut progress: impl FnMut(usize) -> bool,
) -> io::Result<()> {
    let mut report = |path: &str| {
        for pid in using(path).unwrap_or_default() {
            found(pid, path);
        }
    };
    let is_folder = std::fs::metadata(path)?.is_dir();
    if !is_folder {
        // The one thing asked about, so why it failed matters.
        for pid in using(path)? {
            found(pid, path);
        }
        return Ok(());
    }
    report(path);
    let mut folders = vec![path.to_string()];
    let mut code = Vec::new();
    let mut looked = 0;
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            looked += 1;
            if looked % 256 == 0 && !progress(looked) {
                return Ok(());
            }
            let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else { continue };
            let full = if folder.ends_with('\\') { format!("{folder}{name}") } else { format!(r"{folder}\{name}") };
            if is_held(&full) {
                report(&full);
                if !progress(looked) {
                    return Ok(());
                }
            } else if kind.is_file() && code.len() < MAX_CODE && is_code(&name) {
                code.push(full.clone());
            }
            // Links lead elsewhere, perhaps in circles.
            if kind.is_dir() && !kind.is_symlink() {
                folders.push(full);
            }
        }
    }
    for file in code {
        report(&file);
        if !progress(looked) {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    fn sample() -> Vec<Process> {
        Sampler::default().processes().unwrap()
    }

    /// A program that waits for its input to end.
    fn waiting() -> Child {
        Command::new("cmd.exe")
            .args(["/k", "rem issai test"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn counts_memory_that_is_not_in_ram() {
        const SIZE: u64 = 512 << 20;
        let own = || sample().into_iter().find(|p| p.id.pid == std::process::id()).unwrap();
        let before = own();
        let unused: Vec<u8> = std::hint::black_box(Vec::with_capacity(SIZE as usize));
        let after = own();
        drop(unused);
        // Other tests take and return some meanwhile.
        assert!(after.memory > before.memory + SIZE / 2, "{before:?} {after:?}");
        assert!(after.in_ram < before.in_ram + SIZE / 2, "{before:?} {after:?}");
        assert!(own().memory < after.memory - SIZE / 2);
    }

    #[test]
    fn knows_itself() {
        let all = sample();
        let me = std::process::id();
        let own = all.iter().find(|p| p.id.pid == me).unwrap();
        assert!(own.memory > 0 && own.in_ram > 0 && own.parent != 0 && own.name.ends_with(".exe"));
        assert!(all.iter().any(|p| p.id.pid == IDLE) && all.iter().any(|p| p.id.pid == SYSTEM && p.name == "System"));
        let exe = std::env::current_exe().unwrap();
        let mut devices = Devices::read();
        assert!(image(me, &mut devices).unwrap().eq_ignore_ascii_case(exe.to_str().unwrap()));
        assert!(command_line(me).unwrap().contains("issai"));
        let here = std::env::current_dir().unwrap();
        assert!(folder(me).unwrap().eq_ignore_ascii_case(here.to_str().unwrap()));
        assert_eq!(folder(SYSTEM), None);
        assert_eq!(variable(me, "SystemRoot"), std::env::var("SystemRoot").ok());
        assert_eq!(variable(me, "issai no such"), None);
        assert_eq!(image(SYSTEM, &mut devices), None);
        assert!(!is_critical(me) && is_critical(SYSTEM));
    }

    #[test]
    fn ends_only_what_was_meant() {
        let mut child = waiting();
        let id = sample().iter().find(|p| p.id.pid == child.id()).unwrap().id;
        // Same number, other process.
        end(Id { started: id.started + 1, ..id }).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        assert!(!is_gone(id));
        end(id).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(1));
        // Once while its handle is still open, and once after.
        end(id).unwrap();
        drop(child);
        end(id).unwrap();
        assert!(is_gone(id));
    }

    #[test]
    fn finds_who_uses_a_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("issai-using-{}", std::process::id()));
        let inner = dir.join("some folder");
        std::fs::create_dir_all(&inner).unwrap();
        for i in 0..20 {
            std::fs::write(inner.join(format!("{i}.txt")), "x").unwrap();
        }
        let users = |path: &str| {
            let mut out = Vec::new();
            find_users(path, |pid, p| out.push((pid, p.to_string())), |_| true).unwrap();
            out
        };
        let (dir_text, file) = (dir.to_str().unwrap(), inner.join("7.txt"));
        let me = std::process::id();
        assert!(!users(dir_text).iter().any(|u| u.0 == me));
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&file).unwrap();
        let want = (me, file.to_str().unwrap().to_string());
        assert!(users(dir_text).contains(&want) && users(&want.1).contains(&want));
        drop(held);
        assert!(!users(&want.1).contains(&want));
        // A program whose current folder it is.
        let mut child = Command::new("cmd.exe")
            .args(["/k", "rem"])
            .current_dir(&inner)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut seen = false;
        for _ in 0..50 {
            seen = users(dir_text).iter().any(|u| u.0 == child.id());
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(seen);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(find_users(r"C:\no such thing", |_, _| (), |_| true).is_err());
    }

    #[test]
    fn finds_who_uses_a_port() {
        let me = std::process::id();
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(listener) = std::net::TcpListener::bind(address) else { continue };
            let port = listener.local_addr().unwrap().port();
            assert!(ports().contains(&(port, me)) && listening().contains(&(port, me)), "{address}");
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let port = client.local_addr().unwrap().port();
            assert!(ports().contains(&(port, me)) && !listening().contains(&(port, me)), "{address}");
        }
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(ports().contains(&(socket.local_addr().unwrap().port(), me)));
    }

    #[test]
    fn names_services() {
        let services = services();
        assert!(services.len() > 5 && services.values().flatten().all(|n| !n.is_empty()));
    }
}
