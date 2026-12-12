//! Services and drivers that start with Windows. Read from the registry, where they are all
//! there for anyone to see, and changed through Windows.

use std::collections::HashSet;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Services::*;

use super::command::{Files, Found};
use super::{ASIDE, Entry, Kind, Switch, localized};
use crate::registry::{Key, Root, Value, expand};

const SERVICES: &str = r"SYSTEM\CurrentControlSet\Services";

const DRIVER: &str = "Windows or a device may not work without this driver, so it is not turned off here";
const ESSENTIAL: &str = "Windows does not work without this service, so it is not turned off here";

/// Without these, Windows does not start, nobody can sign in, there is no network, or nothing
/// protects the computer.
const NEEDED: [&str; 45] = [
    "appidsvc",
    "appinfo",
    "bfe",
    "brokerinfrastructure",
    "coremessagingregistrar",
    "cryptsvc",
    "dcomlaunch",
    "deviceinstall",
    "dhcp",
    "dnscache",
    "eventlog",
    "eventsystem",
    "gpsvc",
    "keyiso",
    "lsm",
    "mdcoresvc",
    "mpssvc",
    "netprofm",
    "netsetupsvc",
    "nlasvc",
    "nsi",
    "pcasvc",
    "plugplay",
    "power",
    "profsvc",
    "rpceptmapper",
    "rpcss",
    "samss",
    "schedule",
    "securityhealthservice",
    "sens",
    "sgrmbroker",
    "shellhwdetection",
    "staterepository",
    "systemeventsbroker",
    "textinputmanagementservice",
    "themes",
    "timebrokersvc",
    "trustedinstaller",
    "usermanager",
    "wcmsvc",
    "wdnissvc",
    "windefend",
    "winmgmt",
    "wscsvc",
];

// The parts of a service's type.
const IS_SERVICE: u32 = 0x30;
/// A copy that Windows made of one for whoever is signed in.
const IS_COPY: u32 = 0x80;

/// What starts with Windows: 0 and 1 are for drivers, then come services that start by themselves.
fn starts(start: u32) -> bool {
    start <= SERVICE_AUTO_START
}

/// The drivers, in lowercase, that every device of some kind goes through, such as keyboards or
/// disks. Those devices do not work at all when one of them is off.
fn filters() -> HashSet<String> {
    const CLASSES: &str = r"SYSTEM\CurrentControlSet\Control\Class";
    let classes = Key::open(Root::Machine, CLASSES).map(|k| k.keys()).unwrap_or_default();
    let of = |class: String| {
        let key = Key::open(Root::Machine, &format!(r"{CLASSES}\{class}")).ok()?;
        let names = ["UpperFilters", "LowerFilters"].into_iter().filter_map(|n| key.get(n));
        Some(names.flat_map(|v| v.as_texts()).map(|n| n.to_lowercase()).collect::<Vec<_>>())
    };
    classes.into_iter().filter_map(of).flatten().collect()
}

pub fn list(out: &mut Vec<Entry>, files: &mut Files) {
    let filters = filters();
    let Ok(all) = Key::open(Root::Machine, SERVICES) else { return };
    for name in all.keys() {
        let path = format!(r"{SERVICES}\{name}");
        let Ok(key) = Key::open(Root::Machine, &path) else { continue };
        let (Some(kind), Some(start)) = (key.number("Type"), key.number("Start")) else { continue };
        // One that was turned off here or in Autoruns knows how it started before.
        let before = key.number(ASIDE).filter(|&b| start == SERVICE_DISABLED && starts(b));
        let on = starts(start);
        if (!on && before.is_none()) || kind & IS_COPY != 0 {
            continue;
        }
        let is_service = kind & IS_SERVICE != 0;
        let command = key.text("ImagePath").unwrap_or_default();
        let mut found = files.find(&command);
        if command.is_empty() && !is_service {
            // Where drivers are when nothing else is said.
            found = files.find(&format!(r"System32\drivers\{name}.sys"));
        }
        if !is_service && !found.part_of_windows {
            // Drivers that came with Windows may have been installed once more.
            found.part_of_windows = files.is_signed_by_windows(&found.program);
        }
        // Many services are libraries that one program of Windows runs.
        let library = Key::open(Root::Machine, &format!(r"{path}\Parameters"))
            .ok()
            .and_then(|k| k.text("ServiceDll"))
            .or_else(|| key.text("ServiceDll"))
            .filter(|_| found.program.to_lowercase().ends_with(r"\svchost.exe"));
        if let Some(library) = library {
            let host = found.part_of_windows;
            found = files.find(&format!("\"{}\"", expand(&library)));
            found.part_of_windows &= host;
        }
        let Found { program, part_of_windows, missing } = found;
        let shown = key.text("DisplayName").map(|n| localized(&n)).filter(|n| !n.is_empty());
        let switch = match () {
            // 0 is for those that Windows needs to read the disk it starts from.
            _ if !is_service
                && (part_of_windows
                    || before.unwrap_or(start) == SERVICE_BOOT_START
                    || filters.contains(&name.to_lowercase())) =>
            {
                Switch::Locked(DRIVER)
            }
            _ if NEEDED.contains(&name.to_lowercase().as_str()) => Switch::Locked(ESSENTIAL),
            _ => Switch::Service { name: name.clone() },
        };
        out.push(Entry {
            id: format!("service|{name}"),
            name: shown.unwrap_or_else(|| name.clone()),
            kind: if is_service { Kind::Service } else { Kind::Driver },
            command,
            program,
            place: name,
            everyone: true,
            on,
            part_of_windows,
            missing,
            switch,
        });
    }
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

impl Handle {
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(handle)) }
    }
}

/// Needs administrator rights. How it started is written down before it is turned off, and only
/// forgotten once it starts that way again.
pub fn set(name: &str, on: bool) -> io::Result<()> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let manager = Handle::new(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) })?;
    let access = SERVICE_CHANGE_CONFIG | SERVICE_QUERY_CONFIG;
    let service = Handle::new(unsafe { OpenServiceW(manager.0, wide.as_ptr(), access) })?;
    let key = Key::create(Root::Machine, &format!(r"{SERVICES}\{name}"))?;
    let now = key.number("Start").ok_or(io::ErrorKind::NotFound)?;
    let change = |start: u32| {
        let (none, keep) = (null(), SERVICE_NO_CHANGE);
        let tag = null_mut();
        match unsafe { ChangeServiceConfigW(service.0, keep, start, keep, none, none, tag, none, none, none, none) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    if on {
        let before = key.number(ASIDE).filter(|&b| starts(b)).unwrap_or(SERVICE_AUTO_START);
        change(before)?;
        let _ = key.delete(ASIDE);
        return Ok(());
    }
    if !starts(now) {
        return Ok(());
    }
    key.set(ASIDE, &Value::number(now))?;
    change(SERVICE_DISABLED).inspect_err(|_| {
        let _ = key.delete(ASIDE);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_services() {
        let mut out = Vec::new();
        list(&mut out, &mut Files::default());
        let of = |name: &str| out.iter().find(|e| e.place.eq_ignore_ascii_case(name)).unwrap();
        let rpc = of("RpcSs");
        assert!(rpc.on && rpc.part_of_windows && !rpc.missing && rpc.locked().is_some());
        assert!(rpc.program.to_lowercase().ends_with(r"\rpcss.dll"), "{}", rpc.program);
        assert!(out.iter().all(|e| !e.name.is_empty() && !e.name.starts_with('@')));
        assert!(NEEDED.is_sorted() && NEEDED.iter().all(|n| *n == n.to_lowercase()));
    }

    #[test]
    fn changes_nothing_without_rights() {
        if !crate::admin::is_elevated() {
            let e = set("Spooler", false).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(Key::open(Root::Machine, &format!(r"{SERVICES}\Spooler")).unwrap().get(ASIDE).is_none());
        }
    }
}
