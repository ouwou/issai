//! Which file a command runs, and whether it came with Windows.

use std::collections::HashMap;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
use windows_sys::Win32::Security::WinTrust::*;
use windows_sys::Win32::Storage::FileSystem::SearchPathW;

use crate::admin::windows_dir;
use crate::registry::expand;

/// The account that Windows' own files belong to. Not even administrators can make files in its
/// name without going out of their way, unlike the maker that a file says it is from.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Parts of Windows that run whatever they are told to.
const HOSTS: [&str; 19] = [
    "cmd.exe",
    "powershell.exe",
    "powershell_ise.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "regsvr32.exe",
    "msiexec.exe",
    "conhost.exe",
    "explorer.exe",
    "forfiles.exe",
    "schtasks.exe",
    "wsl.exe",
    "bash.exe",
    "regedit.exe",
    "reg.exe",
    "installutil.exe",
    "msbuild.exe",
    "rundll32.exe",
];

pub struct Found {
    /// With its folder, where that is known.
    pub program: String,
    pub part_of_windows: bool,
    pub missing: bool,
}

/// Remembers whose each file is.
#[derive(Default)]
pub struct Files {
    of_windows: HashMap<String, bool>,
    signed: HashMap<String, bool>,
}

impl Files {
    pub fn find(&mut self, command: &str) -> Found {
        let (program, arguments) = split(&absolute(command));
        let part_of_windows = self.runs_windows(&program, &arguments);
        Found { missing: is_missing(&program), part_of_windows, program }
    }

    fn runs_windows(&mut self, program: &str, arguments: &str) -> bool {
        if !self.is_of_windows(program) {
            return false;
        }
        let name = program.rsplit('\\').next().unwrap_or_default().to_lowercase();
        if name == "rundll32.exe" {
            let library = arguments.split(',').next().unwrap_or_default();
            let library = library.split(' ').find(|p| !p.is_empty() && !p.starts_with('/')).unwrap_or_default();
            let library = library.trim_matches('"');
            let found = locate(library).or_else(|| locate(&format!("{library}.dll")));
            return found.is_some_and(|f| self.is_of_windows(&f));
        }
        arguments.is_empty() || !HOSTS.contains(&name.as_str())
    }

    /// Takes longer, and is not so sure: what is signed like that may have come from elsewhere.
    pub fn is_signed_by_windows(&mut self, path: &str) -> bool {
        let signed = || signer(path).is_some_and(|s| s == "Microsoft Windows");
        *self.signed.entry(path.to_lowercase()).or_insert_with(signed)
    }

    pub fn is_of_windows(&mut self, path: &str) -> bool {
        if path.is_empty() || path.starts_with(r"\\") {
            return false;
        }
        *self.of_windows.entry(path.to_lowercase()).or_insert_with(|| owner(path).as_deref() == Some(TRUSTED_INSTALLER))
    }
}

/// Who vouches for a file, if Windows trusts that and it is as it was then.
fn signer(path: &str) -> Option<String> {
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    unsafe {
        let mut file: WINTRUST_FILE_INFO = std::mem::zeroed();
        file.cbStruct = size_of_val(&file) as u32;
        file.pcwszFilePath = path.as_ptr();
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = size_of_val(&data) as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut file;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        // Never asks the internet.
        data.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let trusted = WinVerifyTrust(null_mut(), &mut action, (&raw mut data).cast()) == 0;
        let mut name = None;
        let state = WTHelperProvDataFromStateData(data.hWVTStateData);
        if trusted && !state.is_null() {
            let signer = WTHelperGetProvSignerFromChain(state, 0, 0, 0);
            if !signer.is_null() && (*signer).csCertChain > 0 {
                let mut text = [0u16; 256];
                let (size, simple) = (text.len() as u32, CERT_NAME_SIMPLE_DISPLAY_TYPE);
                let certificate = (*(*signer).pasCertChain).pCert;
                let len = CertGetNameStringW(certificate, simple, 0, null(), text.as_mut_ptr(), size) as usize;
                name = Some(String::from_utf16_lossy(&text[..len.saturating_sub(1)]));
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(null_mut(), &mut action, (&raw mut data).cast());
        name
    }
}

fn owner(path: &str) -> Option<String> {
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    unsafe {
        let (mut sid, mut descriptor) = (null_mut(), null_mut());
        let none = null_mut();
        let what = OWNER_SECURITY_INFORMATION;
        let status = GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            what,
            &mut sid,
            none,
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut text = null_mut();
        let found = ConvertSidToStringSidW(sid, &mut text) != 0;
        let out = found.then(|| {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
        });
        if found {
            LocalFree(text.cast());
        }
        LocalFree(descriptor);
        out
    }
}

/// Only what can be told at once: a server that is not there is waited for.
fn is_missing(path: &str) -> bool {
    path.as_bytes().get(1) == Some(&b':')
        && matches!(std::fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Writes out what stands for a folder, also in the ways that only services use.
fn absolute(command: &str) -> String {
    let command = expand(command.trim());
    let command = command.strip_prefix(r"\??\").unwrap_or(&command);
    let lower = command.to_lowercase();
    let rest =
        lower.strip_prefix(r"\systemroot\").map(|r| r.len()).or(lower.starts_with(r"system32\").then_some(lower.len()));
    match rest {
        // Lowercase may have another length, though not for what comes before.
        Some(_) if lower.starts_with(r"\systemroot\") => {
            windows_dir().join(&command[r"\systemroot\".len()..]).display().to_string()
        }
        Some(_) => windows_dir().join(command).display().to_string(),
        None => command.to_string(),
    }
}

/// The file itself, also without its extension or folder, as Windows would find it.
fn locate(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let is_file = |p: &str| Path::new(p).is_file();
    if name.contains(['\\', '/']) {
        // Not worth waiting for a server.
        if name.starts_with(r"\\") {
            return Some(name.to_string());
        }
        return if is_file(name) { Some(name.into()) } else { Some(format!("{name}.exe")).filter(|n| is_file(n)) };
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut out = [0u16; 1024];
    let (file, extension) = (wide(name), wide(".exe"));
    let len = unsafe {
        let (size, to) = (out.len() as u32, out.as_mut_ptr());
        SearchPathW(null(), file.as_ptr(), extension.as_ptr(), size, to, null_mut())
    } as usize;
    (len > 0 && len < out.len()).then(|| String::from_utf16_lossy(&out[..len]))
}

/// Takes a command apart, into what is run and with what. Without quotes, a path with spaces
/// ends where there is such a file, as it does for Windows.
fn split(command: &str) -> (String, String) {
    if let Some(rest) = command.strip_prefix('"') {
        let (program, arguments) = rest.split_once('"').unwrap_or((rest, ""));
        return (locate(program).unwrap_or_else(|| program.into()), arguments.trim().into());
    }
    let ends = command.match_indices(' ').map(|(i, _)| i).chain([command.len()]);
    for end in ends {
        if let Some(found) = locate(&command[..end]) {
            return (found, command[end..].trim().into());
        }
    }
    // It is gone. Its name most likely ends in this.
    let end = command.to_ascii_lowercase().find(".exe").map(|i| i + 4).or_else(|| command.find(' '));
    let (program, arguments) = command.split_at(end.unwrap_or(command.len()));
    (program.into(), arguments.trim().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_programs() {
        let windows = windows_dir().display().to_string();
        let notepad = format!(r"{windows}\system32\notepad.exe");
        let found = |command: &str| {
            let (program, arguments) = split(&absolute(command));
            (program.to_lowercase(), arguments)
        };
        let want = |arguments: &str| (notepad.to_lowercase(), arguments.to_string());
        assert_eq!(found(&format!("\"{notepad}\" /a \"b c\"")), want("/a \"b c\""));
        assert_eq!(found(&format!("{notepad} /a")), want("/a"));
        assert_eq!(found(r"%SystemRoot%\system32\notepad"), want(""));
        assert_eq!(found("notepad.exe x y"), want("x y"));
        assert_eq!(found(r"\SystemRoot\System32\notepad.exe"), want(""));
        assert_eq!(found(r"System32\notepad.exe -k"), want("-k"));
        assert_eq!(found(&format!(r"\??\{notepad}")), want(""));
        // Nowhere to be found.
        let (program, arguments) = split(r"C:\no such\a b.exe --c d");
        assert_eq!((program.as_str(), arguments.as_str()), (r"C:\no such\a b.exe", "--c d"));
        assert_eq!(split("gone --c").0, "gone");
        assert_eq!(split("").0, "");
        assert!(is_missing(r"C:\no such\a b.exe") && !is_missing("gone") && !is_missing(r"\\server\x.exe"));
    }

    #[test]
    fn finds_programs_with_spaces() {
        let dir = std::env::temp_dir().join(format!("issai split {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("my program.exe");
        std::fs::write(&file, "").unwrap();
        let path = file.display().to_string();
        assert_eq!(split(&format!("{path} -a b")), (path.clone(), "-a b".to_string()));
        // Made by someone else than Windows.
        assert!(!Files::default().find(&path).part_of_windows);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn knows_what_came_with_windows() {
        let mut files = Files::default();
        let mut own = |command: &str| files.find(command).part_of_windows;
        assert!(own(r"%SystemRoot%\System32\userinit.exe"));
        assert!(own(r"%SystemRoot%\System32\taskhostw.exe /x"));
        // These run something else.
        assert!(own("cmd.exe"));
        assert!(!own(r"cmd.exe /c C:\x.bat"));
        assert!(own(r"rundll32.exe shell32.dll,Control_RunDLL"));
        assert!(own(r"%windir%\system32\rundll32.exe /d shell32,Something"));
        assert!(!own(r"rundll32.exe C:\no\x.dll,Go"));
        assert!(!own("rundll32.exe"));
        assert!(!own(r"C:\no such thing.exe"));
    }
}
