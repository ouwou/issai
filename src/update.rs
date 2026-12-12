//! Finding and fetching newer versions, from the releases on GitHub. The only part of issai
//! that uses the network, and only when asked to.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use crate::json::Value;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST: (&str, &str) = ("api.github.com", "/repos/ouwou/issai/releases/latest");
const SETUP: &str = "issai-setup.exe";
/// Nothing is downloaded from anywhere else.
const DOWNLOADS: (&str, &str) = ("github.com", "/ouwou/issai/releases/download/");
const MAX_ANSWER: usize = 4 << 20;
const MAX_SETUP: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// Such as `0.4.0`.
    pub version: String,
    /// What is new, as written for the release.
    pub notes: String,
    /// Below `github.com`.
    path: String,
    sha256: [u8; 32],
}

/// The numbers of a version such as `v0.4.0`.
fn numbers(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.').map(|n| n.parse().ok());
    let all = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(all)
}

impl Release {
    fn read(answer: &str) -> Result<Self, String> {
        let bad = || "GitHub's answer about the latest version makes no sense".to_string();
        let json = Value::parse(answer).map_err(|_| bad())?;
        let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        let version = text(&json, "tag_name").filter(|v| numbers(v).is_some()).ok_or_else(bad)?;
        let Some(Value::Array(assets)) = json.get("assets") else { return Err(bad()) };
        let setup = assets.iter().find(|a| text(a, "name").as_deref() == Some(SETUP)).ok_or_else(bad)?;
        let url = text(setup, "browser_download_url").ok_or_else(bad)?;
        let path = url.strip_prefix("https://").and_then(|u| u.strip_prefix(DOWNLOADS.0));
        let path = path.filter(|p| p.starts_with(DOWNLOADS.1) && !p.contains("..")).ok_or_else(bad)?;
        let digest = text(setup, "digest").ok_or_else(bad)?;
        Ok(Self {
            version: version.trim_start_matches('v').to_string(),
            notes: text(&json, "body").unwrap_or_default().replace('\r', ""),
            path: path.to_string(),
            sha256: digest.strip_prefix("sha256:").and_then(from_hex).ok_or_else(bad)?,
        })
    }

    /// What is new, in no more than `max` lines, without links and the like.
    pub fn summary(&self, max: usize) -> String {
        let lines: Vec<&str> =
            self.notes.lines().filter(|l| !l.trim().is_empty() && !l.contains("**Full Changelog**")).collect();
        let mut out = lines[..lines.len().min(max)].join("\n").replace('`', "").replace("**", "");
        if lines.len() > max {
            out += "\n...";
        }
        out
    }
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, bytes.as_ptr(), bytes.len() as u32, out.as_mut_ptr(), 32)
    };
    out
}

/// The latest release if it is newer than this program.
pub fn check() -> io::Result<Option<Release>> {
    let answer = get(LATEST.0, LATEST.1, MAX_ANSWER, |_| ())?;
    let release = Release::read(&String::from_utf8_lossy(&answer)).map_err(io::Error::other)?;
    Ok((numbers(&release.version) > numbers(CURRENT)).then_some(release))
}

/// A checked installer, which nothing can change for as long as this exists.
pub struct Installer {
    path: PathBuf,
    _locked: File,
}

fn folder() -> io::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or_else(|| io::Error::other("no local application data folder"))?;
    Ok(PathBuf::from(local).join(r"issai\update"))
}

/// Removes what an earlier update left.
pub fn clean() {
    if let Ok(dir) = folder() {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Downloads the installer of a release. `progress` gets how many bytes there are so far.
pub fn download(release: &Release, progress: impl FnMut(usize)) -> io::Result<Installer> {
    let bytes = get(DOWNLOADS.0, &release.path, MAX_SETUP, progress)?;
    keep(&bytes, &release.sha256)
}

fn keep(bytes: &[u8], want: &[u8; 32]) -> io::Result<Installer> {
    let dir = folder()?;
    fs::create_dir_all(&dir)?;
    let path = dir.join(SETUP);
    let mut file = File::create(&path)?;
    file.write_all(bytes)?;
    drop(file);
    // Checked as it is on disk, and from here on nobody else may write to it or replace it:
    // it is about to be given administrator rights.
    let mut locked = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path)?;
    let mut written = Vec::with_capacity(bytes.len());
    locked.rewind()?;
    locked.read_to_end(&mut written)?;
    if sha256(&written) != *want {
        drop(locked);
        let _ = fs::remove_file(&path);
        return Err(io::Error::other("the download is damaged, or not what was released"));
    }
    Ok(Installer { path, _locked: locked })
}

impl Installer {
    /// Installs, which asks for administrator rights and closes every window of issai. Returns
    /// only if that did not happen.
    pub fn run(self) -> io::Result<()> {
        Command::new(&self.path).spawn()?.wait()?;
        Ok(())
    }
}

// ---- the network

/// Closes itself.
struct Internet(*mut std::ffi::c_void);

impl Internet {
    fn new(handle: *mut std::ffi::c_void) -> io::Result<Self> {
        if handle.is_null() { Err(network_error()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Windows has no texts for these where it looks for those of other errors.
fn network_error() -> io::Error {
    let e = io::Error::last_os_error();
    let text = match e.raw_os_error().unwrap_or(0) as u32 {
        ERROR_WINHTTP_NAME_NOT_RESOLVED | ERROR_WINHTTP_CANNOT_CONNECT => "GitHub cannot be reached",
        ERROR_WINHTTP_TIMEOUT => "GitHub did not answer in time",
        ERROR_WINHTTP_CONNECTION_ERROR => "the connection was lost",
        ERROR_WINHTTP_SECURE_FAILURE => "the connection to GitHub is not secure",
        n @ 12000..12200 => return io::Error::other(format!("network error {n}")),
        _ => return e,
    };
    io::Error::other(text)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Over HTTPS only, wherever it is redirected to, with nothing about who asks.
fn get(host: &str, path: &str, limit: usize, mut progress: impl FnMut(usize)) -> io::Result<Vec<u8>> {
    let check = |ok: i32| if ok == 0 { Err(network_error()) } else { Ok(()) };
    unsafe {
        let proxy = WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY;
        let session = Internet::new(WinHttpOpen(wide("issai").as_ptr(), proxy, null(), null(), 0))?;
        check(WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000))?;
        let connection = Internet::new(WinHttpConnect(session.0, wide(host).as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0))?;
        let (verb, path) = (wide("GET"), wide(path));
        let request = Internet::new(WinHttpOpenRequest(
            connection.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        check(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        check(WinHttpReceiveResponse(request.0, null_mut()))?;
        let (mut status, mut size) = (0u32, 4u32);
        let what = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        check(WinHttpQueryHeaders(request.0, what, null(), (&raw mut status).cast(), &mut size, null_mut()))?;
        match status {
            200 => {}
            403 | 429 => return Err(io::Error::other("GitHub wants fewer questions; try again in an hour")),
            n => return Err(io::Error::other(format!("GitHub answered with error {n}"))),
        }
        let mut out = Vec::new();
        let mut part = vec![0u8; 64 << 10];
        loop {
            let mut read = 0;
            check(WinHttpReadData(request.0, part.as_mut_ptr().cast(), part.len() as u32, &mut read))?;
            if read == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&part[..read as usize]);
            if out.len() > limit {
                return Err(io::Error::other("GitHub sent more than expected"));
            }
            progress(out.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn answer(version: &str, url: &str, digest: &str) -> String {
        format!(
            r#"{{"tag_name":"{version}","body":"- One `x`\r\n- Two\r\n\r\n**Full Changelog**: y","assets":[
            {{"name":"other.zip"}},
            {{"name":"issai-setup.exe","browser_download_url":"{url}","digest":"{digest}"}}]}}"#
        )
    }

    #[test]
    fn reads_releases() {
        let url = "https://github.com/ouwou/issai/releases/download/v1.2.3/issai-setup.exe";
        let digest = format!("sha256:{HASH}");
        let r = Release::read(&answer("v1.2.3", url, &digest)).unwrap();
        assert_eq!((r.version.as_str(), r.sha256), ("1.2.3", sha256(b"abc")));
        assert_eq!(r.path, "/ouwou/issai/releases/download/v1.2.3/issai-setup.exe");
        assert_eq!((r.summary(5).as_str(), r.summary(1).as_str()), ("- One x\n- Two", "- One x\n..."));
        for (version, url, digest) in [
            ("latest", url, digest.as_str()),
            ("v1.2.3", "http://github.com/ouwou/issai/releases/download/v1.2.3/issai-setup.exe", &digest),
            ("v1.2.3", "https://github.com.example/ouwou/issai/releases/download/x", &digest),
            ("v1.2.3", "https://github.com/someone/issai/releases/download/x", &digest),
            ("v1.2.3", "https://github.com/ouwou/issai/releases/download/../../../../x", &digest),
            ("v1.2.3", url, ""),
            ("v1.2.3", url, "sha256:12"),
        ] {
            assert!(Release::read(&answer(version, url, digest)).is_err(), "{version} {url} {digest}");
        }
        assert!(Release::read("<html>").is_err() && Release::read("{}").is_err());
    }

    #[test]
    fn compares_versions() {
        assert!(numbers("v0.10.0") > numbers("0.9.9") && numbers("1.0.0") > numbers("0.99.0"));
        assert_eq!(numbers("v0.3.0"), numbers("0.3.0"));
        assert!(numbers(CURRENT).is_some());
        for bad in ["", "1", "1.2", "1.2.3.4", "1.2.x", "1.2.3-beta"] {
            assert_eq!(numbers(bad), None, "{bad}");
        }
    }

    /// Asks GitHub, so only when told to: `cargo test -- --ignored downloads`.
    #[test]
    #[ignore]
    fn downloads_the_latest() {
        let answer = get(LATEST.0, LATEST.1, MAX_ANSWER, |_| ()).unwrap();
        let mut release = Release::read(&String::from_utf8_lossy(&answer)).unwrap();
        let mut seen = 0;
        let installer = download(&release, |n| seen = n).unwrap();
        assert!(seen > 1 << 20);
        // Nobody can swap it now.
        assert!(OpenOptions::new().write(true).open(&installer.path).is_err());
        assert!(fs::remove_file(&installer.path).is_err());
        assert!(fs::rename(&installer.path, installer.path.with_extension("old")).is_err());
        drop(installer);
        release.sha256[0] ^= 1;
        assert!(download(&release, |_| ()).is_err());
        assert!(!folder().unwrap().join(SETUP).exists());
        assert!(get(DOWNLOADS.0, "/ouwou/issai/releases/download/v0.0.0/none", 99, |_| ()).is_err());
        // Which of the two depends on how names are looked up here.
        let unreachable = get("issai.invalid", "/", 99, |_| ()).unwrap_err().to_string();
        assert!(
            ["GitHub cannot be reached", "GitHub did not answer in time"].contains(&&*unreachable),
            "{unreachable}"
        );
        clean();
    }
}
