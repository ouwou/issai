//! Drive discovery and raw volume access.

use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOTE};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn from_wide(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Ntfs,
    /// `subst` alias: the target is already covered by another volume.
    Alias(String),
    Unsupported(String),
}

#[derive(Debug)]
pub struct Drive {
    pub letter: char,
    pub device: String,
    pub kind: Kind,
}

impl Drive {
    /// For display only: nothing depends on recognising particular encryption software.
    pub fn is_veracrypt(&self) -> bool {
        is_veracrypt_device(&self.device)
    }
}

fn is_veracrypt_device(device: &str) -> bool {
    device.starts_with(r"\Device\VeraCryptVolume")
}

/// `subst` drives resolve to an object-manager path instead of a device.
fn alias_target(device: &str) -> Option<&str> {
    device.strip_prefix(r"\??\")
}

/// Whether a volume is on a disk inside the computer, as opposed to one that comes and goes.
/// Anything unfamiliar counts as the latter. Needs no special rights.
pub fn check_internal(drive: &Drive) -> Result<(), String> {
    if drive.is_veracrypt() {
        return Err("VeraCrypt volume".into());
    }
    if !drive.device.starts_with(r"\Device\HarddiskVolume") {
        return Err("not an ordinary disk volume".into());
    }
    let root = wide(&format!(r"{}:\", drive.letter));
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err("removable drive".into());
    }
    let volume =
        open_device(&format!(r"\\.\{}:", drive.letter), 0).map_err(|e| format!("cannot identify the disk: {e}"))?;
    let mut descriptor = [0u8; 1024];
    // An all-zero query asks for the device descriptor.
    ioctl(volume.0, IOCTL_STORAGE_QUERY_PROPERTY, &[0; 12], &mut descriptor)
        .map_err(|e| format!("cannot identify the disk: {e}"))?;
    let bus = i32::from_le_bytes(descriptor[28..32].try_into().expect("four bytes"));
    check_bus(bus, descriptor[10] != 0)
}

/// Whether nothing about what is on a drive may be written down on another: it may be encrypted, or
/// go elsewhere. Anything unfamiliar counts, too.
pub fn is_private(letter: char) -> bool {
    let letter = letter.to_ascii_uppercase();
    letter != crate::admin::system_letter() && !drive(letter).is_some_and(|d| check_internal(&d).is_ok())
}

/// Values of STORAGE_BUS_TYPE.
fn check_bus(bus: i32, removable: bool) -> Result<(), String> {
    match bus {
        _ if removable => Err("removable drive".into()),
        // SCSI, ATA, RAID, SAS, SATA, Storage Spaces, NVMe, storage-class memory
        1 | 3 | 8 | 10 | 11 | 16 | 17 | 18 => Ok(()),
        4 | 7 => Err("external drive".into()),
        9 => Err("network disk".into()),
        12 | 13 => Err("memory card".into()),
        14 | 15 => Err("virtual disk".into()),
        other => Err(format!("unfamiliar kind of disk ({other})")),
    }
}

/// Whether the disk a drive is on has to move something to get from one file to the next, as hard
/// disks do. `None` if it does not say. Needs no special rights.
pub fn seeks(letter: char) -> Option<bool> {
    device_seeks(open_device(&format!(r"\\.\{letter}:"), 0).ok()?.0)
}

/// The same for an open drive or disk.
pub(crate) fn device_seeks(device: HANDLE) -> Option<bool> {
    const SEEKS: u8 = 7;
    let mut answer = [0u8; 12];
    let query = [SEEKS, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    match ioctl(device, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut answer) {
        Ok(9..) => Some(answer[8] != 0),
        _ => None,
    }
}

/// One bit per drive letter in use.
pub fn letter_mask() -> u32 {
    unsafe { GetLogicalDrives() }
}

pub fn drives() -> Vec<Drive> {
    let mask = letter_mask();
    (0..26u8).filter(|i| mask & (1 << i) != 0).filter_map(|i| drive((b'A' + i) as char)).collect()
}

pub fn drive(letter: char) -> Option<Drive> {
    let mut target = [0u16; 1024];
    let name = wide(&format!("{letter}:"));
    let n = unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    if n == 0 {
        return None;
    }
    let device = from_wide(&target);
    let kind = match alias_target(&device) {
        Some(t) => Kind::Alias(t.to_string()),
        None => match file_system(letter) {
            Ok(fs) if fs == "NTFS" => Kind::Ntfs,
            Ok(fs) => Kind::Unsupported(fs),
            Err(e) => Kind::Unsupported(e.to_string()),
        },
    };
    Some(Drive { letter, device, kind })
}

fn file_system(letter: char) -> io::Result<String> {
    let root = wide(&format!(r"{letter}:\"));
    if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE {
        return Ok("network drive".into());
    }
    let mut fs = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(from_wide(&fs)) }
}

/// A raw read-only volume handle. Keep it short-lived: an open handle makes dismounting,
/// locking or ejecting the volume fail with "in use".
pub struct Volume {
    handle: Handle,
    pub info: Info,
}

// The handle is only used for positioned reads, which are thread-safe.
unsafe impl Send for Volume {}
unsafe impl Sync for Volume {}

#[derive(Clone, Copy)]
pub struct Info {
    pub serial: u64,
    pub cluster: u64,
    pub record: usize,
    pub mft_lcn: u64,
    pub mft_len: u64,
}

impl Volume {
    pub fn open(letter: char) -> io::Result<Self> {
        let handle = open_device(&format!(r"\\.\{letter}:"), GENERIC_READ)?;
        let mut vol = Volume { handle, info: Info { serial: 0, cluster: 0, record: 0, mft_lcn: 0, mft_len: 0 } };
        vol.info = vol.query_info()?;
        Ok(vol)
    }

    /// Returns the number of bytes written to `output`.
    pub fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
        ioctl(self.handle.0, code, input, output)
    }

    /// Whether the disk holds the volume's data as is. Compares the boot sector as the volume
    /// shows it with the one on the disk: they differ when something decrypts in between.
    pub fn is_plain_on_disk(&self) -> io::Result<bool> {
        const SECTOR: usize = 512;
        // Room for a volume spread over many disks; only the first extent is needed.
        let mut extents = [0u8; 8 + 24 * 64];
        self.ioctl(IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut extents)?;
        let number = u32::from_le_bytes(extents[8..12].try_into().expect("four bytes"));
        let start = u64::from_le_bytes(extents[16..24].try_into().expect("eight bytes"));
        let disk = open_device(&format!(r"\\.\PhysicalDrive{number}"), GENERIC_READ)?;
        let (mut on_volume, mut on_disk) = (AlignedBuf::new(4096), AlignedBuf::new(4096));
        self.read_at(0, &mut on_volume)?;
        read_at(disk.0, start, &mut on_disk)?;
        Ok(on_volume[..SECTOR] == on_disk[..SECTOR])
    }

    /// A file record as NTFS currently sees it, including changes not yet on disk.
    /// `None` if the record is not in use.
    pub fn file_record(&self, number: u32) -> io::Result<Option<Vec<u8>>> {
        const HEADER: usize = 12;
        let mut out = vec![0u8; HEADER + self.info.record];
        let got = match self.ioctl(FSCTL_GET_NTFS_FILE_RECORD, &(number as u64).to_le_bytes(), &mut out) {
            Ok(n) => n,
            // Past the end of the MFT.
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => return Ok(None),
            Err(e) => return Err(e),
        };
        // NTFS answers with the closest lower record when this one is free.
        let answered = u64::from_le_bytes(out[..8].try_into().unwrap());
        if got < HEADER + self.info.record || crate::ntfs::record_number(answered) != number as u64 {
            return Ok(None);
        }
        Ok(Some(out.split_off(HEADER)))
    }

    /// Opens a file by record number, for metadata only.
    fn open_by_id(&self, number: u32) -> io::Result<Handle> {
        // Only the sequence number of the full reference is missing; the record has it.
        let record = self.file_record(number)?.ok_or(io::ErrorKind::NotFound)?;
        let sequence = u16::from_le_bytes([record[0x10], record[0x11]]);
        let id = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: (number as u64 | (sequence as u64) << 48) as i64 },
        };
        let file = unsafe {
            OpenFileById(
                self.handle.0,
                &id,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        if file == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(file)) }
    }

    /// Modification time as a FILETIME, including updates NTFS has not saved yet.
    pub fn modified_by_id(&self, number: u32) -> io::Result<u64> {
        let file = self.open_by_id(number)?;
        let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.0,
                FileBasicInfo,
                &mut info as *mut _ as *mut c_void,
                size_of_val(&info) as u32,
            )
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(info.LastWriteTime as u64) }
    }

    /// Links and size of a file by way of the file system API: slower than its record, but works
    /// for files whose attribute list is too big to be stored in one.
    pub fn links_by_id(&self, number: u32) -> io::Result<(Vec<(u64, Vec<u16>)>, u64)> {
        let file = self.open_by_id(number)?;
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.0,
                FileStandardInfo,
                &mut info as *mut _ as *mut c_void,
                size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        const FILE_HARD_LINK_INFORMATION: i32 = 46;
        // NTFS allows 1024 links; names are at most 510 bytes.
        let mut buf = vec![0u64; (1 << 20) / 8];
        let mut status_block = [0usize; 2];
        let status = unsafe {
            NtQueryInformationFile(
                file.0,
                &mut status_block,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 8) as u32,
                FILE_HARD_LINK_INFORMATION,
            )
        };
        if status < 0 {
            return Err(io::Error::other(format!("link query failed: {status:#x}")));
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 8) };
        Ok((parse_links(bytes).ok_or(io::ErrorKind::InvalidData)?, info.EndOfFile as u64))
    }

    fn query_info(&self) -> io::Result<Info> {
        let mut d: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
        self.ioctl(FSCTL_GET_NTFS_VOLUME_DATA, &[], unsafe {
            std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, size_of_val(&d))
        })?;
        let info = Info {
            serial: d.VolumeSerialNumber as u64,
            cluster: d.BytesPerCluster as u64,
            record: d.BytesPerFileRecordSegment as usize,
            mft_lcn: d.MftStartLcn as u64,
            mft_len: d.MftValidDataLength as u64,
        };
        let sane = info.cluster.is_power_of_two()
            && info.cluster >= 512
            && info.record.is_power_of_two()
            && (1024..=65536).contains(&info.record);
        if sane { Ok(info) } else { Err(io::Error::other("unexpected NTFS geometry")) }
    }

    /// Reads exactly `buf.len()` bytes. Offset, length and buffer must be sector-aligned.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_at(self.handle.0, offset, buf)
    }
}

pub(crate) fn open_device(path: &str, access: u32) -> io::Result<Handle> {
    let handle = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(handle)) }
}

pub(crate) fn ioctl(handle: HANDLE, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            input.as_ptr() as *const c_void,
            input.len() as u32,
            output.as_mut_ptr() as *mut c_void,
            output.len() as u32,
            &mut got,
            null_mut(),
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(got as usize) }
}

fn read_at(handle: HANDLE, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut got = 0u32;
    let ok = unsafe { ReadFile(handle, buf.as_mut_ptr(), buf.len() as u32, &mut got, &mut ov) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if got as usize != buf.len() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

pub(crate) struct Handle(pub(crate) HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationFile(file: HANDLE, status: *mut [usize; 2], info: *mut c_void, len: u32, class: i32) -> i32;
}

/// FILE_LINKS_INFORMATION: count at 4, then entries of {next, -, parent, length, name}.
fn parse_links(b: &[u8]) -> Option<Vec<(u64, Vec<u16>)>> {
    let u32_at = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize);
    let count = u32_at(4)?;
    let mut out = Vec::new();
    let mut at = 8;
    for _ in 0..count {
        let parent = u64::from_le_bytes(b.get(at + 8..at + 16)?.try_into().ok()?);
        let units = u32_at(at + 16)?;
        let name = b.get(at + 20..at + 20 + units * 2)?;
        let name = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        out.push((parent, name));
        at += u32_at(at)?;
    }
    Some(out)
}

/// Page-aligned buffer, as unbuffered I/O requires.
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let ptr = unsafe { VirtualAlloc(null(), len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        assert!(!ptr.is_null(), "out of memory");
        Self { ptr: ptr as *mut u8, len }
    }
}

impl std::ops::Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl std::ops::DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_device_targets() {
        assert_eq!(alias_target(r"\??\H:\iosbuild"), Some(r"H:\iosbuild"));
        assert_eq!(alias_target(r"\Device\HarddiskVolume2"), None);
        assert!(is_veracrypt_device(r"\Device\VeraCryptVolumeK"));
        assert!(!is_veracrypt_device(r"\Device\HarddiskVolume2"));
    }

    #[test]
    fn only_familiar_internal_buses_count() {
        for bus in [1, 3, 8, 10, 11, 16, 17] {
            assert!(check_bus(bus, false).is_ok());
            assert!(check_bus(bus, true).is_err());
        }
        for bus in [0, 2, 4, 7, 9, 12, 13, 14, 15, 99] {
            assert!(check_bus(bus, false).is_err(), "bus {bus}");
        }
    }

    #[test]
    fn parses_hard_links() {
        let mut b = vec![0u8; 8];
        b[4] = 2;
        for (next, parent, name) in [(40u32, 77u64, "ab"), (0, 78, "c")] {
            let start = b.len();
            b.extend(next.to_le_bytes());
            b.extend([0; 4]);
            b.extend(parent.to_le_bytes());
            b.extend((name.len() as u32).to_le_bytes());
            b.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
            b.resize(start + 40, 0);
        }
        let want = [(77, vec![97, 98]), (78, vec![99])];
        assert_eq!(parse_links(&b).unwrap(), want);
    }

    #[test]
    fn system_drive_is_ntfs() {
        assert_eq!(drive('C').unwrap().kind, Kind::Ntfs);
    }
}
