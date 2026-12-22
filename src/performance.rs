//! What the computer as a whole is doing: its processors, memory, disks, networks and graphics
//! cards. All of it without administrator rights.

pub mod gpu;

use std::collections::HashMap;
use std::ffi::c_void;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS};
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::*;
use windows_sys::Win32::System::Threading::GetActiveProcessorGroupCount;
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

use crate::volume::{ioctl, letter_mask, open_device};

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQuerySystemInformationEx(
        class: i32,
        input: *const c_void,
        input_size: u32,
        to: *mut c_void,
        size: u32,
        needed: *mut u32,
    ) -> NTSTATUS;
}

/// How often to look for disks and networks that came or went.
const DEVICES: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
    pub available: u64,
    pub cached: u64,
    /// Promised to programs, whether in memory or in page files, and the most there can be.
    pub committed: u64,
    pub commit_limit: u64,
    pub paged_pool: u64,
    pub nonpaged_pool: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Disk {
    pub number: u32,
    /// Such as `C: D:`.
    pub letters: String,
    pub model: String,
    /// `SSD`, `HDD` or empty if it does not say.
    pub kind: &'static str,
    pub capacity: u64,
    /// Percent of the time that it had something to do.
    pub active: f64,
    /// Milliseconds that each read or write took, on average.
    pub response: f64,
    /// Bytes per second.
    pub read: f64,
    pub written: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub id: u64,
    /// As the user sees it, such as `Wi-Fi`.
    pub name: String,
    pub adapter: String,
    pub kind: &'static str,
    /// Bits per second.
    pub speed: u64,
    pub addresses: Vec<String>,
    /// Bytes per second.
    pub received: f64,
    pub sent: f64,
}

/// What changes all the time.
#[derive(Clone, Debug, Default)]
pub struct Now {
    /// Percent, together and each.
    pub cpu: f64,
    pub processors: Vec<f64>,
    pub memory: Memory,
    pub disks: Vec<Disk>,
    pub networks: Vec<Network>,
    pub processes: u32,
    pub threads: u32,
    pub handles: u32,
    /// Since Windows started.
    pub up: Duration,
}

/// What stays as it is.
#[derive(Clone, Debug, Default)]
pub struct Hardware {
    pub processor: String,
    pub base_mhz: u32,
    pub sockets: u32,
    pub cores: u32,
    /// Bytes of each level of cache, all together.
    pub caches: [u64; 3],
    /// Built in, of which Windows may not get all.
    pub installed: u64,
    pub modules: Modules,
}

/// Memory modules, as the firmware describes them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Modules {
    pub slots: u32,
    pub used: u32,
    /// Transfers per second, in millions.
    pub speed: u32,
    /// Such as `DDR5` and `DIMM`, or empty.
    pub kind: &'static str,
    pub form: &'static str,
}

// ---- what stays

impl Hardware {
    pub fn read() -> Self {
        const PROCESSOR: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
        let name = registry_text(PROCESSOR, "ProcessorNameString").unwrap_or_default();
        let tables = firmware();
        let mut out = Self {
            processor: name.split_whitespace().collect::<Vec<_>>().join(" "),
            base_mhz: registry_number(PROCESSOR, "~MHz").unwrap_or(0) as u32,
            modules: modules(&tables),
            ..Self::default()
        };
        let mut kilobytes = 0;
        if unsafe { GetPhysicallyInstalledSystemMemory(&mut kilobytes) } != 0 {
            out.installed = kilobytes * 1024;
        }
        out.read_processors();
        // Windows 10 takes all cores to be like the first, where the firmware knows of two kinds.
        for (known, told) in out.caches.iter_mut().zip(firmware_caches(&tables)) {
            *known = told.max(*known);
        }
        out
    }

    fn read_processors(&mut self) {
        unsafe {
            let mut size = 0;
            GetLogicalProcessorInformationEx(RelationAll, null_mut(), &mut size);
            let mut buffer = vec![0u64; size as usize / 8 + 1];
            if GetLogicalProcessorInformationEx(RelationAll, buffer.as_mut_ptr().cast(), &mut size) == 0 {
                return;
            }
            let start = buffer.as_ptr().cast::<u8>();
            let mut at = 0;
            while at + 8 <= size as usize {
                let entry = start.add(at);
                let (relation, len) = (*entry.cast::<i32>(), *entry.add(4).cast::<u32>());
                #[allow(non_upper_case_globals)]
                match relation {
                    RelationProcessorCore => self.cores += 1,
                    RelationProcessorPackage => self.sockets += 1,
                    RelationCache => {
                        let cache = &*entry.add(8).cast::<CACHE_RELATIONSHIP>();
                        if let Some(level) = self.caches.get_mut((cache.Level as usize).wrapping_sub(1)) {
                            *level += cache.CacheSize as u64;
                        }
                    }
                    _ => {}
                }
                if len == 0 {
                    break;
                }
                at += len as usize;
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn from_wide(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

/// A text below HKEY_LOCAL_MACHINE.
fn registry_text(key: &str, name: &str) -> Option<String> {
    let mut text = [0u16; 512];
    let mut size = size_of_val(&text) as u32;
    let to = text.as_mut_ptr().cast();
    let (key, name) = (wide(key), wide(name));
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), to, &mut size)
    };
    (status == ERROR_SUCCESS).then(|| from_wide(&text))
}

/// A number below HKEY_LOCAL_MACHINE.
fn registry_number(key: &str, name: &str) -> Option<u64> {
    let mut number = 0u64;
    let mut size = 8;
    let to = (&raw mut number).cast();
    let (key, name) = (wide(key), wide(name));
    let flags = RRF_RT_REG_DWORD | RRF_RT_REG_QWORD;
    let status =
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), flags, null_mut(), to, &mut size) };
    (status == ERROR_SUCCESS).then_some(number)
}

/// The tables in which the firmware describes the computer (SMBIOS).
fn firmware() -> Vec<u8> {
    unsafe {
        let size = GetSystemFirmwareTable(RSMB, 0, null_mut(), 0);
        let mut out = vec![0; size as usize];
        let got = GetSystemFirmwareTable(RSMB, 0, out.as_mut_ptr(), size);
        out.truncate(got as usize);
        out
    }
}

/// One thing that the firmware describes, of which only as much may be there as it knew about.
struct Described<'a>(&'a [u8]);

impl Described<'_> {
    fn kind(&self) -> u8 {
        self.0[0]
    }

    fn byte(&self, at: usize) -> u8 {
        self.0.get(at).copied().unwrap_or(0)
    }

    fn word(&self, at: usize) -> u32 {
        u16::from_le_bytes([self.byte(at), self.byte(at + 1)]) as u32
    }
}

fn described(tables: &[u8]) -> impl Iterator<Item = Described<'_>> {
    const HEADER: usize = 8;
    let mut rest = tables.get(HEADER..).unwrap_or_default();
    std::iter::from_fn(move || {
        let len = *rest.get(1)? as usize;
        let entry = rest.get(..len).filter(|_| len >= 4)?;
        // Texts follow, up to an empty one.
        let end = rest[len..].windows(2).position(|w| w == [0, 0]);
        rest = end.map_or(&[][..], |end| &rest[len + end + 2..]);
        Some(Described(entry))
    })
}

fn modules(tables: &[u8]) -> Modules {
    const MEMORY_DEVICE: u8 = 17;
    let mut out = Modules::default();
    for d in described(tables).filter(|d| d.kind() == MEMORY_DEVICE) {
        // The chips that hold the firmware itself are listed too.
        if matches!(d.byte(0x12), 0x09..=0x0C) {
            continue;
        }
        out.slots += 1;
        if d.word(0x0C) == 0 {
            continue;
        }
        out.used += 1;
        // What it runs at, or else the most it can.
        let speed = if d.word(0x20) != 0 { d.word(0x20) } else { d.word(0x15) };
        out.speed = out.speed.max(speed);
        out.form = match d.byte(0x0E) {
            0x09 => "DIMM",
            0x0B => "Row of chips",
            0x0D => "SODIMM",
            _ => "",
        };
        out.kind = match d.byte(0x12) {
            0x18 => "DDR3",
            0x1A => "DDR4",
            0x1B => "LPDDR",
            0x1C => "LPDDR2",
            0x1D => "LPDDR3",
            0x1E => "LPDDR4",
            0x22 => "DDR5",
            0x23 => "LPDDR5",
            _ => "",
        };
    }
    out
}

/// Bytes of the first two levels of cache.
fn firmware_caches(tables: &[u8]) -> [u64; 2] {
    const CACHE: u8 = 7;
    let mut out = [0; 2];
    for d in described(tables).filter(|d| d.kind() == CACHE) {
        // Larger ones are counted in parts of 64 KB.
        let size = d.word(9);
        let size = (size as u64 & 0x7FFF) << if size & 0x8000 != 0 { 16 } else { 10 };
        if let Some(level) = out.get_mut(d.word(5) as usize & 7) {
            *level += size;
        }
    }
    out
}

// ---- what changes

/// SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION, in units of 100 ns.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Times {
    idle: i64,
    /// Including idle.
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupts: u32,
}

fn processor_times() -> Vec<Times> {
    const PROCESSOR_TIMES: i32 = 8;
    let mut out = Vec::new();
    for group in 0..unsafe { GetActiveProcessorGroupCount() } {
        // As many as a group can have.
        let mut times = [Times::default(); 64];
        let mut got = 0;
        let status = unsafe {
            let (from, to) = ((&raw const group).cast(), times.as_mut_ptr().cast());
            NtQuerySystemInformationEx(PROCESSOR_TIMES, from, 2, to, size_of_val(&times) as u32, &mut got)
        };
        if status >= 0 {
            out.extend_from_slice(&times[..got as usize / size_of::<Times>()]);
        }
    }
    out
}

/// Percent that a processor was busy between two times.
fn busy(before: &Times, after: &Times) -> f64 {
    let all = (after.kernel - before.kernel) + (after.user - before.user);
    let idle = after.idle - before.idle;
    if all <= 0 { 0.0 } else { ((all - idle) as f64 / all as f64 * 100.0).clamp(0.0, 100.0) }
}

struct KnownDisk {
    disk: Disk,
    before: Option<DISK_PERFORMANCE>,
}

/// Processors and memory, which Windows can always tell at once. Compares with how it was the last
/// time it was asked.
#[derive(Default)]
pub struct Machine {
    times: Vec<Times>,
}

/// Disks and networks, which may take long to answer when they are busy.
#[derive(Default)]
pub struct Attached {
    disks: Vec<KnownDisk>,
    /// Bytes received and sent so far.
    transferred: HashMap<u64, (u64, u64)>,
    networks_read: Option<Instant>,
    addresses: HashMap<u32, Vec<String>>,
    looked: Option<Instant>,
}

impl Machine {
    /// Without disks and networks.
    pub fn now(&mut self) -> Now {
        let times = processor_times();
        let processors: Vec<f64> = if self.times.len() == times.len() {
            self.times.iter().zip(&times).map(|(b, a)| busy(b, a)).collect()
        } else {
            vec![0.0; times.len()]
        };
        self.times = times;
        let mut now = Now {
            cpu: processors.iter().sum::<f64>() / processors.len().max(1) as f64,
            processors,
            up: Duration::from_millis(unsafe { GetTickCount64() }),
            ..Now::default()
        };
        if let Some(p) = information() {
            now.memory = Memory::of(&p);
            (now.processes, now.threads, now.handles) = (p.ProcessCount, p.ThreadCount, p.HandleCount);
        }
        now
    }
}

fn information() -> Option<PERFORMANCE_INFORMATION> {
    unsafe {
        let mut p: PERFORMANCE_INFORMATION = std::mem::zeroed();
        (GetPerformanceInfo(&mut p, size_of_val(&p) as u32) != 0).then_some(p)
    }
}

impl Memory {
    pub fn now() -> Option<Self> {
        information().map(|p| Self::of(&p))
    }

    fn of(p: &PERFORMANCE_INFORMATION) -> Self {
        let bytes = |pages: usize| (pages * p.PageSize) as u64;
        Self {
            used: bytes(p.PhysicalTotal - p.PhysicalAvailable),
            total: bytes(p.PhysicalTotal),
            available: bytes(p.PhysicalAvailable),
            cached: bytes(p.SystemCache),
            committed: bytes(p.CommitTotal),
            commit_limit: bytes(p.CommitLimit),
            paged_pool: bytes(p.KernelPaged),
            nonpaged_pool: bytes(p.KernelNonpaged),
        }
    }
}

impl Attached {
    pub fn now(&mut self) -> (Vec<Disk>, Vec<Network>) {
        if self.looked.is_none_or(|t| t.elapsed() > DEVICES) {
            self.looked = Some(Instant::now());
            self.find_disks();
            self.addresses = addresses();
        }
        (self.disks.iter_mut().filter_map(KnownDisk::now).collect(), self.networks())
    }

    fn find_disks(&mut self) {
        let letters = letters();
        let mut before = std::mem::take(&mut self.disks);
        for number in 0..32 {
            let known = before.iter().position(|k| k.disk.number == number).map(|i| before.swap_remove(i));
            let Some(mut disk) = Disk::find(number) else { continue };
            let on_it: Vec<String> =
                letters.iter().filter(|(_, n)| *n == number).map(|(letter, _)| format!("{letter}:")).collect();
            disk.letters = on_it.join(" ");
            // Another one may have its number now.
            let before = known.filter(|k| k.disk.model == disk.model).and_then(|k| k.before);
            self.disks.push(KnownDisk { disk, before });
        }
    }

    fn networks(&mut self) -> Vec<Network> {
        let seconds = self.networks_read.replace(Instant::now()).map_or(0.0, |t| t.elapsed().as_secs_f64());
        let before = std::mem::take(&mut self.transferred);
        let rate = |after: u64, before: u64| {
            if seconds > 0.0 { after.saturating_sub(before) as f64 / seconds } else { 0.0 }
        };
        let mut out = Vec::new();
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            if GetIfTable2(&mut table) != ERROR_SUCCESS {
                return out;
            }
            let first = (&raw const (*table).Table).cast::<MIB_IF_ROW2>();
            for r in std::slice::from_raw_parts(first, (*table).NumEntries as usize) {
                const HARDWARE: u8 = 1;
                let kind = match r.Type {
                    IF_TYPE_ETHERNET_CSMACD => "Ethernet",
                    IF_TYPE_IEEE80211 => "Wi-Fi",
                    IF_TYPE_WWANPP | IF_TYPE_WWANPP2 => "Cellular",
                    _ => continue,
                };
                if r.InterfaceAndOperStatusFlags._bitfield & HARDWARE == 0 || r.OperStatus != IfOperStatusUp {
                    continue;
                }
                let adapter = from_wide(&r.Description);
                // Goes nowhere, though it says it is an Ethernet card.
                if adapter.contains("Loopback") {
                    continue;
                }
                let id = r.InterfaceLuid.Value;
                let (was_in, was_out) = before.get(&id).copied().unwrap_or((r.InOctets, r.OutOctets));
                self.transferred.insert(id, (r.InOctets, r.OutOctets));
                out.push(Network {
                    id,
                    name: from_wide(&r.Alias),
                    adapter,
                    kind,
                    speed: r.ReceiveLinkSpeed.max(r.TransmitLinkSpeed),
                    addresses: self.addresses.get(&r.InterfaceIndex).cloned().unwrap_or_default(),
                    received: rate(r.InOctets, was_in),
                    sent: rate(r.OutOctets, was_out),
                });
            }
            FreeMibTable(table.cast());
        }
        out.sort_by_key(|n| n.id);
        out
    }
}

impl Disk {
    /// Asks without access to the data, which neither needs rights nor keeps anyone from it.
    fn find(number: u32) -> Option<Self> {
        let device = open_device(&format!(r"\\.\PhysicalDrive{number}"), 0).ok()?;
        let mut d = [0u8; 1024];
        // An all-zero query asks for the device descriptor.
        ioctl(device.0, IOCTL_STORAGE_QUERY_PROPERTY, &[0; 12], &mut d).ok()?;
        let text = |field: usize| {
            let at = u32::from_le_bytes(d[field..field + 4].try_into().expect("4 bytes")) as usize;
            let bytes = d.get(at..).filter(|_| at != 0).unwrap_or_default();
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).trim().to_string()
        };
        // Who made it, if it says so, and what it is.
        let model = format!("{} {}", text(12), text(16)).trim().to_string();
        const SEEKS: u8 = 7;
        let mut seeks = [0u8; 12];
        let kind = match ioctl(
            device.0,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &[SEEKS, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &mut seeks,
        ) {
            Ok(9..) if seeks[8] != 0 => "HDD",
            Ok(9..) => "SSD",
            _ => "",
        };
        let mut geometry = [0u8; 256];
        let capacity = ioctl(device.0, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geometry)
            .map_or(0, |_| u64::from_le_bytes(geometry[24..32].try_into().expect("8 bytes")));
        Some(Self { number, model, kind, capacity, ..Self::default() })
    }
}

impl KnownDisk {
    fn now(&mut self) -> Option<Disk> {
        // Opened each time, so as not to keep a disk from being taken out.
        let device = open_device(&format!(r"\\.\PhysicalDrive{}", self.disk.number), 0).ok()?;
        let mut bytes = [0u8; size_of::<DISK_PERFORMANCE>()];
        let mut disk = self.disk.clone();
        if ioctl(device.0, IOCTL_DISK_PERFORMANCE, &[], &mut bytes).is_ok() {
            let now = unsafe { bytes.as_ptr().cast::<DISK_PERFORMANCE>().read_unaligned() };
            if let Some(before) = self.before.replace(now) {
                measure(&mut disk, &before, &now);
            }
        }
        Some(disk)
    }
}

fn measure(disk: &mut Disk, before: &DISK_PERFORMANCE, now: &DISK_PERFORMANCE) {
    let time = (now.QueryTime - before.QueryTime) as f64;
    // Counting may have started anew.
    if time <= 0.0 || now.BytesRead < before.BytesRead || now.BytesWritten < before.BytesWritten {
        return;
    }
    let seconds = time / 1e7;
    disk.read = (now.BytesRead - before.BytesRead) as f64 / seconds;
    disk.written = (now.BytesWritten - before.BytesWritten) as f64 / seconds;
    disk.active = (100.0 - (now.IdleTime - before.IdleTime) as f64 / time * 100.0).clamp(0.0, 100.0);
    let count =
        now.ReadCount.wrapping_sub(before.ReadCount) as f64 + now.WriteCount.wrapping_sub(before.WriteCount) as f64;
    if count > 0.0 {
        let spent = (now.ReadTime - before.ReadTime) + (now.WriteTime - before.WriteTime);
        disk.response = (spent as f64 / 1e4 / count).max(0.0);
    }
}

/// Drive letters with the number of the disk that each is on.
fn letters() -> Vec<(char, u32)> {
    let mask = letter_mask();
    let mut out = Vec::new();
    for letter in (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i) as char) {
        let root = wide(&format!(r"{letter}:\"));
        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, DRIVE_FIXED | DRIVE_REMOVABLE) {
            continue;
        }
        // Closed again at once: an open volume cannot be dismounted.
        let Ok(volume) = open_device(&format!(r"\\.\{letter}:"), 0) else { continue };
        let mut extents = [0u8; 8 + 24 * 32];
        if ioctl(volume.0, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut extents).is_err() {
            continue;
        }
        let number = |at: usize| u32::from_le_bytes(extents[at..at + 4].try_into().expect("4 bytes"));
        out.extend((0..(number(0) as usize).min(32)).map(|i| (letter, number(8 + 24 * i))));
    }
    out.dedup();
    out
}

/// The addresses of each network interface, by its index.
fn addresses() -> HashMap<u32, Vec<String>> {
    let mut out: HashMap<u32, Vec<String>> = HashMap::new();
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut buffer: Vec<u64> = vec![0; 2 << 10];
        let mut tries = 0;
        loop {
            let mut size = (buffer.len() * 8) as u32;
            let to = buffer.as_mut_ptr().cast();
            match GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), to, &mut size) {
                ERROR_SUCCESS => break,
                ERROR_BUFFER_OVERFLOW if tries < 4 => buffer.resize(size as usize / 8 + 512, 0),
                _ => return out,
            }
            tries += 1;
        }
        let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !adapter.is_null() {
            let a = &*adapter;
            let mut each = a.FirstUnicastAddress;
            while !each.is_null() {
                let address = (*each).Address.lpSockaddr;
                let text = match (*address).sa_family {
                    AF_INET => {
                        let v4 = &*address.cast::<SOCKADDR_IN>();
                        Some(Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr)).to_string())
                    }
                    AF_INET6 => {
                        let v6 = &*address.cast::<SOCKADDR_IN6>();
                        Some(Ipv6Addr::from(v6.sin6_addr.u.Byte).to_string())
                    }
                    _ => None,
                };
                out.entry(a.Anonymous1.Anonymous.IfIndex).or_default().extend(text);
                each = (*each).Next;
            }
            adapter = a.Next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_this_computer() {
        let h = Hardware::read();
        println!("{h:#?}");
        assert!(!h.processor.is_empty() && h.base_mhz > 100 && h.sockets > 0 && h.cores >= h.sockets);
        let (mut machine, mut attached) = (Machine::default(), Attached::default());
        machine.now();
        attached.now();
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        let mut now = machine.now();
        println!("{:?}", start.elapsed());
        (now.disks, now.networks) = attached.now();
        println!("{:?} {now:#?}", start.elapsed());
        assert!(now.processors.len() >= h.cores as usize);
        assert!((0.0..=100.0).contains(&now.cpu) && now.processors.iter().all(|p| (0.0..=100.0).contains(p)));
        let m = &now.memory;
        assert!(m.used + m.available == m.total && m.total > 0 && m.committed <= m.commit_limit);
        assert!(now.processes > 5 && now.threads > now.processes);
        for d in &now.disks {
            assert!((0.0..=100.0).contains(&d.active) && d.read >= 0.0 && d.written >= 0.0);
        }
    }

    #[test]
    fn measures_processors() {
        let before = Times { idle: 100, kernel: 150, user: 50, ..Times::default() };
        let after = Times { idle: 175, kernel: 235, user: 65, ..Times::default() };
        assert_eq!(busy(&before, &after), 25.0);
        assert_eq!(busy(&before, &before), 0.0);
    }

    #[test]
    fn measures_disks() {
        let mut disk = Disk::default();
        let before = DISK_PERFORMANCE { QueryTime: 5, ..Default::default() };
        let now = DISK_PERFORMANCE {
            QueryTime: 20_000_005,
            IdleTime: 15_000_000,
            BytesRead: 4000,
            BytesWritten: 1000,
            ReadTime: 30_000,
            WriteTime: 10_000,
            ReadCount: 3,
            WriteCount: 1,
            ..Default::default()
        };
        measure(&mut disk, &before, &now);
        assert_eq!((disk.active, disk.read, disk.written, disk.response), (25.0, 2000.0, 500.0, 1.0));
        // Counting started anew: nothing is said.
        let mut other = Disk::default();
        measure(&mut other, &now, &DISK_PERFORMANCE { QueryTime: 30_000_000, ..Default::default() });
        assert_eq!(other, Disk::default());
    }

    #[test]
    fn reads_memory_modules() {
        let device = |size: u16, kind: u8, speed: u16| {
            let mut d = vec![0u8; 0x22];
            (d[0], d[1], d[0x0E], d[0x12]) = (17, 0x22, 9, kind);
            d[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
            d[0x15..0x17].copy_from_slice(&5600u16.to_le_bytes());
            d[0x20..0x22].copy_from_slice(&speed.to_le_bytes());
            d.extend(b"A1\0B\0\0");
            d
        };
        let mut tables = vec![0u8; 8];
        tables.extend([1, 4, 0, 0, 0, 0]);
        tables.extend(device(16384, 0x22, 5200));
        tables.extend(device(0, 0x22, 0));
        // Where the firmware itself is kept.
        tables.extend(device(8, 0x09, 0));
        let want = Modules { slots: 2, used: 1, speed: 5200, kind: "DDR5", form: "DIMM" };
        assert_eq!(modules(&tables), want);
        for (level, size) in [(0u8, 384u16), (0, 512), (1, 0x8100), (2, 0x81E0)] {
            let mut cache = vec![0u8; 0x13];
            (cache[0], cache[1], cache[5]) = (7, 0x13, 0x80 | level);
            cache[9..11].copy_from_slice(&size.to_le_bytes());
            tables.extend(cache);
            tables.extend([0, 0]);
        }
        assert_eq!(firmware_caches(&tables), [896 << 10, 16 << 20]);
        assert_eq!(modules(&tables), want);
        for cut in 0..tables.len() {
            modules(&tables[..cut]);
            firmware_caches(&tables[..cut]);
        }
    }
}
