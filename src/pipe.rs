//! The local named pipe that the interface uses to search.
//!
//! Anyone who can connect can list every filename, so the server only answers accounts that
//! belong to Administrators, elevated or not. Others could read names they have no access to.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

use crate::index::Meta;
use crate::results::{Results, Row, Sort};
use crate::state::Shared;

pub const PIPE: &str = r"\\.\pipe\issai";

const VERSION: u8 = 5;
const OP_SEARCH: u8 = 1;
const OP_ROWS: u8 = 2;
const OP_STATUS: u8 = 3;
const OP_CHANGES: u8 = 4;

const MAX_REQUEST: usize = 16 << 10;
const MAX_REPLY: usize = 16 << 20;
const MAX_ROWS: u32 = 2000;
const MAX_CLIENTS: usize = 32;
/// Most results that a search can be told to follow.
pub const MAX_FOLLOWED: usize = 200;
const NOWHERE: u64 = u64::MAX;
const BUFFER: u32 = 64 << 10;

/// Read and write, but not FILE_APPEND_DATA: on pipes that is the right to create another
/// instance, which would let a client pose as the server.
const CLIENT_ACCESS: u32 = (FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_APPEND_DATA;

/// What the server makes searchable.
pub trait Catalog: Send + Sync {
    fn volumes(&self) -> Vec<Arc<Shared>>;
    fn status(&self) -> String;
    /// Drives that will be searchable later, for people.
    fn indexing(&self) -> String {
        String::new()
    }
    /// Takes in what has changed just now, if that is quickly done.
    fn catch_up(&self) {}
}

/// A catalog that never changes by itself.
pub struct Fixed(pub Vec<Arc<Shared>>);

impl Catalog for Fixed {
    fn volumes(&self) -> Vec<Arc<Shared>> {
        self.0.clone()
    }
    fn status(&self) -> String {
        "test server\n".into()
    }
}

// ---- wire format: a u32 length, then that many bytes

fn send(pipe: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend((body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    pipe.write_all(&frame)
}

fn receive(pipe: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    pipe.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > limit {
        return Err(malformed());
    }
    let mut body = vec![0; len];
    pipe.read_exact(&mut body)?;
    Ok(body)
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "malformed message")
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend((b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or_else(malformed)?;
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("took N bytes"))
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

// ---- server

pub struct Server {
    inner: Arc<Inner>,
    accepting: Option<std::thread::JoinHandle<()>>,
}

struct Inner {
    name: String,
    catalog: Box<dyn Catalog>,
    stop: AtomicBool,
    clients: AtomicUsize,
    requests: AtomicUsize,
}

impl Server {
    pub fn start(name: &str, catalog: impl Catalog + 'static) -> io::Result<Self> {
        let first = create_instance(name, true)?;
        let inner = Arc::new(Inner {
            name: name.into(),
            catalog: Box::new(catalog),
            stop: AtomicBool::new(false),
            clients: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
        });
        let i = inner.clone();
        let accepting = std::thread::spawn(move || i.accept(first));
        Ok(Self { inner, accepting: Some(accepting) })
    }

    /// Number of requests answered so far.
    pub fn requests(&self) -> usize {
        self.inner.requests.load(Relaxed)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.inner.stop.store(true, Relaxed);
        // Connecting is what wakes the accepting thread.
        let woken = Client::connect(&self.inner.name).is_ok();
        if let Some(thread) = self.accepting.take().filter(|_| woken) {
            let _ = thread.join();
        }
    }
}

/// System and Administrators: everything. Logged-on users: connect. No app containers, no
/// low-integrity processes.
fn access_rules() -> String {
    format!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;{CLIENT_ACCESS:#x};;;AU)S:(ML;;NW;;;ME)")
}

fn create_instance(name: &str, first: bool) -> io::Result<File> {
    // The owner is the service itself, or whoever runs this outside the service.
    create_instance_with(name, first, &access_rules().replace("D:P", "D:P(A;;FA;;;OW)"))
}

fn create_instance_with(name: &str, first: bool, access: &str) -> io::Result<File> {
    let access: Vec<u16> = access.encode_utf16().chain([0]).collect();
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe {
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let pipe = CreateNamedPipeW(
            name.as_ptr(),
            // Refuses to start if something else already owns the name.
            PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER,
            BUFFER,
            0,
            &attributes,
        );
        let error = io::Error::last_os_error();
        LocalFree(descriptor);
        if pipe == INVALID_HANDLE_VALUE { Err(error) } else { Ok(File::from_raw_handle(pipe)) }
    }
}

impl Inner {
    fn accept(self: Arc<Self>, first: File) {
        let mut pipe = first;
        loop {
            let connected = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
            if self.stop.load(Relaxed) {
                return;
            }
            // A new instance must exist before this one goes away, or the name could be taken.
            let next = loop {
                match create_instance(&self.name, false) {
                    Ok(p) => break p,
                    Err(_) if self.stop.load(Relaxed) => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(250)),
                }
            };
            let client = std::mem::replace(&mut pipe, next);
            if !connected || self.clients.load(Relaxed) >= MAX_CLIENTS {
                continue;
            }
            self.clients.fetch_add(1, Relaxed);
            let inner = self.clone();
            std::thread::spawn(move || {
                // An error only ever means that this client is gone or misbehaved.
                let _ = inner.serve(client);
                inner.clients.fetch_sub(1, Relaxed);
            });
        }
    }

    fn serve(&self, mut pipe: File) -> io::Result<()> {
        let mut session = Session::default();
        let mut checked = false;
        loop {
            let request = receive(&mut pipe, MAX_REQUEST)?;
            // Windows only reveals who the client is once something was read from it.
            if !checked && !client_is_administrator(&pipe)? {
                return send(&mut pipe, b"\x01only administrator accounts may search");
            }
            checked = true;
            self.requests.fetch_add(1, Relaxed);
            let reply = match session.answer(&*self.catalog, &request) {
                Ok(mut body) => {
                    body.insert(0, 0);
                    body
                }
                Err(e) => [b"\x01", e.to_string().as_bytes()].concat(),
            };
            send(&mut pipe, &reply)?;
        }
    }
}

#[derive(Default)]
struct Session {
    text: String,
    sort: Sort,
    descending: bool,
    /// What was still being indexed when the results were found.
    indexing: String,
    results: Results,
}

impl Session {
    fn search(&self, catalog: &dyn Catalog) -> Results {
        Results::search(catalog.volumes(), &self.text, self.sort, self.descending)
    }

    fn answer(&mut self, catalog: &dyn Catalog, request: &[u8]) -> io::Result<Vec<u8>> {
        let mut r = Reader(request);
        if r.u8()? != VERSION {
            return Err(io::Error::other("client and service versions differ; reinstall issai"));
        }
        let mut out = Vec::new();
        match r.u8()? {
            OP_SEARCH => {
                self.sort = match r.u8()? {
                    0 => Sort::Name,
                    1 => Sort::Size,
                    2 => Sort::Modified,
                    3 => Sort::Path,
                    _ => return Err(malformed()),
                };
                self.descending = r.u8()? != 0;
                self.text = String::from_utf8_lossy(r.bytes()?).into_owned();
                let mut followed = Vec::new();
                for _ in 0..r.u32()? {
                    followed.push(usize::try_from(r.u64()?).map_err(io::Error::other)?);
                }
                let start = Instant::now();
                let spots = self.results.spots(&followed);
                // Frees the previous results first, so that both are never held at once.
                self.results = Results::default();
                // Before searching, so that a drive that gets ready meanwhile is not missed.
                self.indexing = catalog.indexing();
                self.results = self.search(catalog);
                out.extend((self.results.len() as u64).to_le_bytes());
                out.extend(start.elapsed().as_secs_f64().to_le_bytes());
                put_bytes(&mut out, self.results.problem().unwrap_or("").as_bytes());
                put_bytes(&mut out, self.indexing.as_bytes());
                for position in self.results.positions(&spots) {
                    out.extend(position.map_or(NOWHERE, |p| p as u64).to_le_bytes());
                }
            }
            OP_ROWS => {
                let (offset, count) = (r.u64()?, r.u32()?.min(MAX_ROWS));
                let offset = usize::try_from(offset).map_err(io::Error::other)?;
                let mut changed = false;
                let rows = match self.results.rows(offset, count as usize) {
                    Some(rows) => rows,
                    None => {
                        changed = true;
                        self.results = self.search(catalog);
                        self.results.rows(offset, count as usize).unwrap_or_default()
                    }
                };
                out.push(changed as u8);
                out.extend((rows.len() as u32).to_le_bytes());
                for row in rows {
                    out.push(row.meta.is_dir as u8);
                    out.extend(row.meta.size.to_le_bytes());
                    out.extend(row.meta.modified.to_le_bytes());
                    put_bytes(&mut out, &row.folder);
                    put_bytes(&mut out, &row.name);
                }
            }
            OP_CHANGES => {
                catalog.catch_up();
                let outdated = self.results.are_outdated(&catalog.volumes()) || catalog.indexing() != self.indexing;
                out.push(outdated as u8);
            }
            OP_STATUS => out.extend(catalog.status().into_bytes()),
            _ => return Err(malformed()),
        }
        Ok(out)
    }
}

/// Whether the account is an administrator, even if this process is not elevated: Windows then
/// keeps the group in the token but only for denying access.
fn client_is_administrator(pipe: &File) -> io::Result<bool> {
    let token = unsafe {
        if ImpersonateNamedPipeClient(pipe.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut token: HANDLE = null_mut();
        let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
        let error = io::Error::last_os_error();
        if RevertToSelf() == 0 {
            // Carrying on as someone else is not an option.
            std::process::abort();
        }
        if ok == 0 {
            return Err(error);
        }
        File::from_raw_handle(token)
    };
    let mut needed = 0;
    unsafe {
        GetTokenInformation(token.as_raw_handle(), TokenGroups, null_mut(), 0, &mut needed);
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        if GetTokenInformation(token.as_raw_handle(), TokenGroups, buf.as_mut_ptr().cast(), needed, &mut needed) == 0 {
            return Err(io::Error::last_os_error());
        }
        let groups = buf.as_ptr() as *const TOKEN_GROUPS;
        let list = std::slice::from_raw_parts(
            (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>(),
            (*groups).GroupCount as usize,
        );
        Ok(list.iter().any(|g| IsWellKnownSid(g.Sid, WinBuiltinAdministratorsSid) != 0))
    }
}

// ---- client

pub struct Client {
    pipe: File,
}

pub struct Found {
    pub count: u64,
    pub seconds: f64,
    /// Why the search could not be understood.
    pub problem: Option<String>,
    /// Drives whose files are not among the results yet.
    pub indexing: String,
    /// Where the followed results are now.
    pub moved: Vec<Option<usize>>,
}

impl Client {
    pub fn connect(name: &str) -> io::Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let opened = OpenOptions::new()
                .access_mode(CLIENT_ACCESS)
                // Lets the server see who we are, but not act as us.
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(name);
            match opened {
                Ok(pipe) => return Ok(Self { pipe }),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::new(e.kind(), "the issai service is not running"));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn request(&mut self, op: u8, body: &[u8]) -> io::Result<Vec<u8>> {
        send(&mut self.pipe, &[&[VERSION, op], body].concat())?;
        let mut reply = receive(&mut self.pipe, MAX_REPLY)?;
        if reply.is_empty() {
            return Err(malformed());
        }
        let body = reply.split_off(1);
        if reply[0] == 0 { Ok(body) } else { Err(io::Error::other(String::from_utf8_lossy(&body).into_owned())) }
    }

    pub fn search(&mut self, text: &str) -> io::Result<Found> {
        self.search_sorted(text, Sort::Name, false, &[])
    }

    /// `follow` are positions in the results of the search before, in ascending order.
    pub fn search_sorted(&mut self, text: &str, sort: Sort, descending: bool, follow: &[usize]) -> io::Result<Found> {
        let mut body = vec![sort as u8, descending as u8];
        put_bytes(&mut body, text.as_bytes());
        body.extend((follow.len() as u32).to_le_bytes());
        follow.iter().for_each(|&f| body.extend((f as u64).to_le_bytes()));
        let reply = self.request(OP_SEARCH, &body)?;
        let mut r = Reader(&reply);
        let (count, seconds) = (r.u64()?, f64::from_le_bytes(r.array()?));
        let problem = String::from_utf8_lossy(r.bytes()?).into_owned();
        let indexing = String::from_utf8_lossy(r.bytes()?).into_owned();
        let position = |p: u64| (p != NOWHERE).then_some(p as usize);
        let moved = follow.iter().map(|_| r.u64().map(position)).collect::<io::Result<_>>()?;
        Ok(Found { count, seconds, problem: Some(problem).filter(|p| !p.is_empty()), indexing, moved })
    }

    pub fn rows(&mut self, offset: u64, count: u32) -> io::Result<Vec<Row>> {
        Ok(self.rows_checked(offset, count)?.0)
    }

    /// Also whether the search had to be repeated, in which case earlier rows no longer apply.
    pub fn rows_checked(&mut self, offset: u64, count: u32) -> io::Result<(Vec<Row>, bool)> {
        let mut body = offset.to_le_bytes().to_vec();
        body.extend(count.to_le_bytes());
        let reply = self.request(OP_ROWS, &body)?;
        let mut r = Reader(&reply);
        let changed = r.u8()? != 0;
        let rows = (0..r.u32()?)
            .map(|_| {
                let is_dir = r.u8()? != 0;
                let (size, modified) = (r.u64()?, r.u32()?);
                let meta = Meta { modified, size, is_dir };
                Ok(Row { meta, folder: r.bytes()?.to_vec(), name: r.bytes()?.to_vec() })
            })
            .collect::<io::Result<_>>()?;
        Ok((rows, changed))
    }

    /// Whether repeating the latest search may give something else.
    pub fn is_outdated(&mut self) -> io::Result<bool> {
        Ok(Reader(&self.request(OP_CHANGES, &[])?).u8()? != 0)
    }

    pub fn status(&mut self) -> io::Result<String> {
        Ok(String::from_utf8_lossy(&self.request(OP_STATUS, &[])?).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::tests::volume;
    use crate::state::FileState;
    use std::sync::Mutex;

    struct Changeable(Arc<Mutex<Vec<Arc<Shared>>>>);
    impl Catalog for Changeable {
        fn indexing(&self) -> String {
            if self.0.lock().unwrap().is_empty() { "C: K:".into() } else { String::new() }
        }
        fn volumes(&self) -> Vec<Arc<Shared>> {
            self.0.lock().unwrap().clone()
        }
        fn status(&self) -> String {
            "fine".into()
        }
    }

    fn start(label: &str) -> (String, Server, Arc<Mutex<Vec<Arc<Shared>>>>) {
        let name = format!(r"\\.\pipe\issai-test-{}-{label}", std::process::id());
        let names: Vec<String> = (0..500).map(|i| format!("Файл {i:03}.txt")).collect();
        let volumes = Arc::new(Mutex::new(vec![volume("C:", &names), volume("K:", &names)]));
        let server = Server::start(&name, Changeable(volumes.clone())).unwrap();
        (name, server, volumes)
    }

    #[test]
    fn searches_over_the_pipe() {
        let (name, server, volumes) = start("search");
        let mut c = Client::connect(&name).unwrap();
        let mut other = Client::connect(&name).unwrap();
        assert_eq!(c.search("ФАЙЛ").unwrap().count, 1000);
        assert_eq!(other.search("файл 007").unwrap().count, 2);
        let rows = c.rows(996, 50).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3].name, "Файл 499.txt".as_bytes());
        assert_eq!(rows[3].folder, b"K:\\dir");
        assert_eq!(rows[3].meta.size, 599);
        assert_eq!(other.rows(0, 9).unwrap().len(), 2);
        assert_eq!(c.status().unwrap(), "fine");
        let wrong = c.search("size:big").unwrap();
        assert!(wrong.count == 0 && wrong.problem.unwrap().contains("big"));
        assert_eq!(c.search(r"k:\dir\ size:>=598").unwrap().count, 2);
        let by_size = c.search_sorted("файл", Sort::Size, true, &[]).unwrap();
        assert_eq!((by_size.count, c.rows(0, 1).unwrap()[0].meta.size), (1000, 599));

        assert_eq!(c.search("файл").unwrap().count, 1000);
        assert!(!c.is_outdated().unwrap());
        let file = FileState { meta: Meta::default(), links: vec![(20, "файл 000a.txt".into())] };
        volumes.lock().unwrap()[0].state.write().unwrap().apply(7000, Some(file));
        assert!(c.is_outdated().unwrap());
        let found = c.search_sorted("файл", Sort::Name, false, &[0, 2, 999, 1000]).unwrap();
        assert_eq!((found.count, found.moved), (1001, vec![Some(0), Some(3), Some(1000), None]));
        assert!(!c.is_outdated().unwrap());
        volumes.lock().unwrap()[0].state.write().unwrap().apply(7000, None);
        assert!(Client::connect(&name).unwrap().is_outdated().unwrap(), "never searched");

        // Results say what they lack, until they no longer do.
        let mut early = Client::connect(&name).unwrap();
        let all = std::mem::take(&mut *volumes.lock().unwrap());
        let found = early.search("файл").unwrap();
        assert_eq!((found.count, found.indexing.as_str()), (0, "C: K:"));
        assert!(!early.is_outdated().unwrap());
        *volumes.lock().unwrap() = all;
        assert!(early.is_outdated().unwrap());
        let found = early.search("файл").unwrap();
        assert_eq!((found.count, found.indexing.as_str()), (1000, ""));

        // An unmounted volume disappears from results that are already open.
        volumes.lock().unwrap().pop();
        let (rows, changed) = other.rows_checked(0, 9).unwrap();
        assert!(rows.len() == 1 && changed);
        assert!(!other.rows_checked(0, 9).unwrap().1);
        assert!(server.requests() >= 6);
    }

    #[test]
    fn survives_bad_clients() {
        let (name, _server, _) = start("bad");
        let mut c = Client::connect(&name).unwrap();
        for body in [
            &[][..],
            &[9, OP_SEARCH],
            &[VERSION, 77],
            &[VERSION, OP_SEARCH, 0, 0, 255, 255, 255, 255],
            &[VERSION, OP_SEARCH, 9, 0, 0, 0, 0, 0],
        ] {
            send(&mut c.pipe, body).unwrap();
            assert_eq!(receive(&mut c.pipe, MAX_REPLY).unwrap()[0], 1);
        }
        // Too long: the server hangs up.
        c.pipe.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert!(receive(&mut c.pipe, MAX_REPLY).is_err());
        assert_eq!(Client::connect(&name).unwrap().search("файл").unwrap().count, 1000);
    }

    #[test]
    fn nobody_can_take_over_the_name() {
        let (name, _server, _) = start("squat");
        assert!(create_instance(&name, true).is_err());

        // Without the owner's rights, a client may connect but not add instances.
        let name = name + "-strict";
        let _pipe = create_instance_with(&name, true, &access_rules()).unwrap();
        if std::fs::File::open(r"\\.\C:").is_ok() {
            return; // Elevated, so everything is allowed anyway.
        }
        let denied = create_instance_with(&name, false, &access_rules()).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        assert!(OpenOptions::new().access_mode(CLIENT_ACCESS).open(&name).is_ok());
    }
}
