//! What is in a folder, read straight from the file system, and in what order to show it.

use std::cmp::Ordering;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Registry::*;

use crate::space::Sum;

pub const BACKSLASH: u16 = b'\\' as u16;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub fn text(w: &[u16]) -> String {
    String::from_utf16_lossy(w)
}

/// NUL-terminated, for Windows.
pub fn z(w: &[u16]) -> Vec<u16> {
    w.iter().copied().take_while(|&c| c != 0).chain([0]).collect()
}

// ---- paths, kept without a trailing backslash except for roots such as `C:\`

/// Whether it is on another computer, which may take long to answer.
pub fn is_remote(p: &[u16]) -> bool {
    const DRIVE_REMOTE: u32 = 4;
    let is_drive = p.get(1) == Some(&(b':' as u16));
    is_unc(p) || is_drive && unsafe { GetDriveTypeW([p[0], p[1], BACKSLASH, 0].as_ptr()) } == DRIVE_REMOTE
}

fn is_unc(p: &[u16]) -> bool {
    p.starts_with(&[BACKSLASH, BACKSLASH])
}

/// Where the root of a path ends: after `C:\`, or after `\\server\share`.
pub fn root_len(p: &[u16]) -> Option<usize> {
    if p.len() >= 3 && p[1] == b':' as u16 && p[2] == BACKSLASH && (p[0] as u8).is_ascii_alphabetic() && p[0] < 128 {
        return Some(3);
    }
    if is_unc(p) {
        let server_end = p[2..].iter().position(|&c| c == BACKSLASH)? + 2;
        if server_end == 2 {
            return None;
        }
        let share_end =
            p[server_end + 1..].iter().position(|&c| c == BACKSLASH).map_or(p.len(), |i| i + server_end + 1);
        return (share_end > server_end + 1).then_some(share_end);
    }
    None
}

/// A path as typed, made plain: `c:` becomes `C:\`, slashes turn around, and doubled or trailing
/// backslashes go. `None` for anything that is not a full path.
pub fn normalize(typed: &str) -> Option<Vec<u16>> {
    let typed = typed.trim().trim_matches('"').replace('/', "\\");
    let mut p: Vec<u16> = wide(&typed);
    if p.len() == 2 && p[1] == b':' as u16 {
        p.push(BACKSLASH);
    }
    if p.len() >= 2 && p[1] == b':' as u16 && p[0] < 128 {
        p[0] = (p[0] as u8).to_ascii_uppercase() as u16;
    }
    let unc = is_unc(&p);
    let mut out: Vec<u16> = Vec::with_capacity(p.len());
    for (i, &c) in p.iter().enumerate() {
        if c == BACKSLASH && out.last() == Some(&BACKSLASH) && !(unc && i == 1) {
            continue;
        }
        out.push(c);
    }
    let root = root_len(&out)?;
    while out.len() > root && out.last() == Some(&BACKSLASH) {
        out.pop();
    }
    // `.` and `..` would make two names for one folder.
    let parts = out[root..].split(|&c| c == BACKSLASH);
    if parts.into_iter().any(|s| s == [b'.' as u16] || s == [b'.' as u16, b'.' as u16]) {
        return None;
    }
    Some(out)
}

/// Whether two paths name the same place, as Windows compares names.
pub fn same_path(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len() && text(a).to_lowercase() == text(b).to_lowercase()
}

pub fn join(folder: &[u16], name: &[u16]) -> Vec<u16> {
    let mut out = folder.to_vec();
    if !out.is_empty() && out.last() != Some(&BACKSLASH) {
        out.push(BACKSLASH);
    }
    out.extend_from_slice(name);
    out
}

/// The folder a path is in; `None` for a root.
pub fn parent(path: &[u16]) -> Option<Vec<u16>> {
    let root = root_len(path)?;
    if path.len() <= root {
        return None;
    }
    let cut = path.iter().rposition(|&c| c == BACKSLASH)?;
    Some(if cut < root { path[..root].to_vec() } else { path[..cut.max(root)].to_vec() })
}

/// The last part of a path: `b` for `C:\a\b`, `C:\` for a drive, `share` for `\\server\share`.
pub fn last_name(path: &[u16]) -> &[u16] {
    match root_len(path) {
        Some(root) if path.len() <= root => {
            if is_unc(path) {
                let start = path.iter().rposition(|&c| c == BACKSLASH).map_or(0, |i| i + 1);
                &path[start..]
            } else {
                path
            }
        }
        _ => &path[path.iter().rposition(|&c| c == BACKSLASH).map_or(0, |i| i + 1)..],
    }
}

/// Each folder from the root down to `path`, the root first.
pub fn chain(path: &[u16]) -> Vec<Vec<u16>> {
    let mut all = vec![path.to_vec()];
    while let Some(up) = parent(all.last().expect("one at least")) {
        all.push(up);
    }
    all.reverse();
    all
}

/// For Windows calls, long paths get the prefix that lifts the length limit.
pub fn for_windows(path: &[u16]) -> Vec<u16> {
    const LIMIT: usize = 240;
    // Windows would also leave out dots and spaces that end a name.
    let dot = b'.' as u16;
    let is_odd = path
        .split(|&c| c == BACKSLASH)
        .any(|n| n != [dot] && n != [dot, dot] && n.last().is_some_and(|&c| c == dot || c == b' ' as u16));
    if path.len() < LIMIT && !(is_odd && root_len(path).is_some()) {
        return z(path);
    }
    let mut out = if is_unc(path) { wide("\\\\?\\UNC") } else { wide("\\\\?\\") };
    out.extend_from_slice(if is_unc(path) { &path[1..] } else { path });
    z(&out)
}

// ---- what Explorer is set to show

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub hidden: bool,
    /// Protected operating system files: hidden and system both.
    pub protected: bool,
    pub extensions: bool,
}

impl Settings {
    /// As Explorer has them, from the same place it keeps them.
    pub fn read() -> Self {
        const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
        let value = |name: &str, default: u32| unsafe {
            let (mut data, mut size) = (0u32, 4u32);
            let key = z(&wide(KEY));
            let name = z(&wide(name));
            let status = RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&raw mut data).cast(),
                &mut size,
            );
            if status == ERROR_SUCCESS { data } else { default }
        };
        Self {
            hidden: value("Hidden", 2) == 1,
            protected: value("ShowSuperHidden", 0) == 1,
            extensions: value("HideFileExt", 1) == 0,
        }
    }

    pub fn shows(&self, attributes: u32) -> bool {
        let hidden = attributes & FILE_ATTRIBUTE_HIDDEN != 0;
        let system = attributes & FILE_ATTRIBUTE_SYSTEM != 0;
        !hidden || (self.hidden && (!system || self.protected))
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self { hidden: false, protected: false, extensions: true }
    }
}

// ---- entries

#[derive(Clone, Debug, Default)]
pub struct Entry {
    /// As on disk.
    pub name: Box<[u16]>,
    /// Shown in place of the name, for drives and the like.
    pub label: Option<Box<[u16]>>,
    /// Where it is, when that is not the folder shown: for search results and This PC.
    pub folder: Option<Arc<[u16]>>,
    pub attributes: u32,
    pub size: u64,
    /// In 100 ns since 1601, as Windows counts; 0 if unknown.
    pub modified: u64,
    pub created: u64,
    pub accessed: u64,
    /// Sorts names as Explorer does, digits by their value and ignoring case.
    pub key: Box<[u8]>,
    pub kind: Arc<[u16]>,
    /// In the system image list.
    pub icon: i32,
    /// Its icon is its own, not that of its type, and has to be looked up.
    pub own_icon: bool,
    pub overlay: u8,
    /// How much of the name to show: without an extension that is not shown.
    pub shown: u16,
    /// A picture or a video.
    pub visual: bool,
    pub reader: Reader,
    /// Of folders, everything in them, once known.
    pub sum: Option<Sum>,
    /// Of drives: capacity and free space.
    pub space: Option<(u64, u64)>,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    pub fn is_hidden(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_HIDDEN != 0
    }

    pub fn display(&self) -> &[u16] {
        match &self.label {
            Some(l) => l,
            None => &self.name[..(self.shown as usize).min(self.name.len())],
        }
    }

    pub fn path(&self, listed: &[u16]) -> Vec<u16> {
        match &self.folder {
            Some(f) => join(f, &self.name),
            None => join(listed, &self.name),
        }
    }
}

/// Lowercase, without the dot; empty for none. Names such as `.gitignore` have none.
pub fn extension(name: &[u16]) -> Vec<u16> {
    match name.iter().rposition(|&c| c == b'.' as u16) {
        Some(dot) if dot > 0 && dot + 1 < name.len() => text(&name[dot + 1..]).to_lowercase().encode_utf16().collect(),
        _ => Vec::new(),
    }
}

pub fn sort_key(name: &[u16]) -> Box<[u8]> {
    if name.is_empty() {
        return Box::new([]);
    }
    let flags = LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS;
    unsafe {
        let len = name.len().min(i32::MAX as usize) as i32;
        let need = LCMapStringEx(null(), flags, name.as_ptr(), len, null_mut(), 0, null(), null(), 0);
        if need <= 0 {
            return text(name).to_lowercase().into_bytes().into();
        }
        let mut out = vec![0u8; need as usize];
        LCMapStringEx(null(), flags, name.as_ptr(), len, out.as_mut_ptr().cast(), need, null(), null(), 0);
        // The key ends with a zero that would only get in the way of comparing.
        while out.last() == Some(&0) {
            out.pop();
        }
        out.into()
    }
}

/// Everything in a folder that Explorer would show, in no particular order. `describe` fills in
/// what depends on the type: its name, icon and whether the extension is shown.
pub fn read(folder: &[u16], settings: Settings, describe: &mut dyn FnMut(&mut Entry)) -> io::Result<Vec<Entry>> {
    let mut pattern = folder.to_vec();
    pattern.extend(wide(if folder.last() == Some(&BACKSLASH) { "*" } else { "\\*" }));
    let pattern = for_windows(&pattern);
    let mut out = Vec::new();
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let find = FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast(),
            FindExSearchNameMatch,
            null(),
            FIND_FIRST_EX_LARGE_FETCH,
        );
        if find == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            // An empty drive root has nothing at all, not even `.`.
            return if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { Ok(out) } else { Err(e) };
        }
        loop {
            let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            let name = &data.cFileName[..len];
            let dots = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
            if !dots && settings.shows(data.dwFileAttributes) {
                let mut e = Entry {
                    name: name.into(),
                    attributes: data.dwFileAttributes,
                    size: (data.nFileSizeHigh as u64) << 32 | data.nFileSizeLow as u64,
                    modified: filetime(data.ftLastWriteTime),
                    created: filetime(data.ftCreationTime),
                    accessed: filetime(data.ftLastAccessTime),
                    key: sort_key(name),
                    shown: name.len().min(u16::MAX as usize) as u16,
                    icon: -1,
                    ..Default::default()
                };
                if e.is_dir() {
                    e.size = 0;
                }
                describe(&mut e);
                out.push(e);
            }
            if FindNextFileW(find, &mut data) == 0 {
                break;
            }
        }
        FindClose(find);
    }
    Ok(out)
}

pub fn filetime(t: FILETIME) -> u64 {
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

/// The letters Explorer shows in its Attributes column.
pub fn attribute_letters(attributes: u32) -> String {
    [
        (FILE_ATTRIBUTE_READONLY, 'R'),
        (FILE_ATTRIBUTE_HIDDEN, 'H'),
        (FILE_ATTRIBUTE_SYSTEM, 'S'),
        (FILE_ATTRIBUTE_ARCHIVE, 'A'),
        (FILE_ATTRIBUTE_COMPRESSED, 'C'),
        (FILE_ATTRIBUTE_ENCRYPTED, 'E'),
        (FILE_ATTRIBUTE_REPARSE_POINT, 'L'),
        (FILE_ATTRIBUTE_OFFLINE, 'O'),
    ]
    .into_iter()
    .filter(|(flag, _)| attributes & flag != 0)
    .map(|(_, letter)| letter)
    .collect()
}

/// Whether a folder holds any folder that would be shown, for the tree's expand buttons.
pub fn has_folders(folder: &[u16], settings: Settings) -> bool {
    let mut pattern = folder.to_vec();
    pattern.extend(wide(if folder.last() == Some(&BACKSLASH) { "*" } else { "\\*" }));
    let pattern = for_windows(&pattern);
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let find = FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast(),
            FindExSearchLimitToDirectories,
            null(),
            0,
        );
        if find == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut found = false;
        loop {
            let name = &data.cFileName;
            let dots = name[0] == b'.' as u16 && (name[1] == 0 || (name[1] == b'.' as u16 && name[2] == 0));
            if !dots && data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 && settings.shows(data.dwFileAttributes) {
                found = true;
                break;
            }
            if FindNextFileW(find, &mut data) == 0 {
                break;
            }
        }
        FindClose(find);
        found
    }
}

/// What Windows can read from inside the files of a type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reader {
    #[default]
    None,
    /// Who made it and which version it is, as for fonts too.
    Program,
    Picture,
    Any,
}

impl Reader {
    /// Whether files may have a value for a column at all.
    pub fn gives(self, column: Column) -> bool {
        let timed = matches!(
            column,
            Column::Length
                | Column::MediaCreated
                | Column::Artists
                | Column::Album
                | Column::Year
                | Column::Genre
                | Column::Bitrate
                | Column::FrameRate
        );
        match self {
            Reader::None => false,
            Reader::Program => !timed && !matches!(column, Column::Dimensions | Column::Taken | Column::Camera),
            Reader::Picture => !timed,
            Reader::Any => true,
        }
    }
}

/// Has Windows read what is in a folder, so that opening it next does not wait for the disk.
pub fn read_ahead(folder: &[u16]) {
    /// A bigger one takes longer than a double click anyway.
    const MOST: usize = 5000;
    let pattern = for_windows(&join(folder, &[b'*' as u16]));
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let find = FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast(),
            FindExSearchNameMatch,
            null(),
            FIND_FIRST_EX_LARGE_FETCH,
        );
        if find != INVALID_HANDLE_VALUE {
            let _ = (0..MOST).take_while(|_| FindNextFileW(find, &mut data) != 0).count();
            FindClose(find);
        }
    }
}

// ---- order

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Column {
    #[default]
    Name,
    Modified,
    Type,
    Size,
    Folder,
    /// Of drives.
    Free,
    Created,
    Accessed,
    Attributes,
    // Read from inside the files, by what Windows has for each type.
    Length,
    Dimensions,
    Taken,
    MediaCreated,
    Title,
    Artists,
    Album,
    Year,
    Genre,
    Bitrate,
    FrameRate,
    Camera,
    Authors,
    Company,
    FileVersion,
    ProductVersion,
}

impl Column {
    pub const ALL: [Column; 25] = [
        Column::Name,
        Column::Modified,
        Column::Type,
        Column::Size,
        Column::Folder,
        Column::Free,
        Column::Created,
        Column::Accessed,
        Column::Attributes,
        Column::Length,
        Column::Dimensions,
        Column::Taken,
        Column::MediaCreated,
        Column::Title,
        Column::Artists,
        Column::Album,
        Column::Year,
        Column::Genre,
        Column::Bitrate,
        Column::FrameRate,
        Column::Camera,
        Column::Authors,
        Column::Company,
        Column::FileVersion,
        Column::ProductVersion,
    ];

    /// Those a folder can show, in the order of the menu.
    pub const CHOICES: [Column; 23] = [
        Column::Name,
        Column::Modified,
        Column::Type,
        Column::Size,
        Column::Created,
        Column::Accessed,
        Column::Attributes,
        Column::Length,
        Column::Dimensions,
        Column::Taken,
        Column::MediaCreated,
        Column::Title,
        Column::Artists,
        Column::Album,
        Column::Year,
        Column::Genre,
        Column::Bitrate,
        Column::FrameRate,
        Column::Camera,
        Column::Authors,
        Column::Company,
        Column::FileVersion,
        Column::ProductVersion,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Modified => "Date Modified",
            Column::Type => "Type",
            Column::Size => "Size",
            Column::Folder => "Folder",
            Column::Free => "Free Space",
            Column::Created => "Date Created",
            Column::Accessed => "Date Accessed",
            Column::Attributes => "Attributes",
            Column::Length => "Length",
            Column::Dimensions => "Dimensions",
            Column::Taken => "Date Taken",
            Column::MediaCreated => "Media Created",
            Column::Title => "Title",
            Column::Artists => "Artists",
            Column::Album => "Album",
            Column::Year => "Year",
            Column::Genre => "Genre",
            Column::Bitrate => "Bit Rate",
            Column::FrameRate => "Frame Rate",
            Column::Camera => "Camera",
            Column::Authors => "Authors",
            Column::Company => "Company",
            Column::FileVersion => "File Version",
            Column::ProductVersion => "Product Version",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Column::Name => "name",
            Column::Modified => "modified",
            Column::Type => "type",
            Column::Size => "size",
            Column::Folder => "folder",
            Column::Free => "free",
            Column::Created => "created",
            Column::Accessed => "accessed",
            Column::Attributes => "attributes",
            Column::Length => "length",
            Column::Dimensions => "dimensions",
            Column::Taken => "taken",
            Column::MediaCreated => "media_created",
            Column::Title => "title",
            Column::Artists => "artists",
            Column::Album => "album",
            Column::Year => "year",
            Column::Genre => "genre",
            Column::Bitrate => "bitrate",
            Column::FrameRate => "frame_rate",
            Column::Camera => "camera",
            Column::Authors => "authors",
            Column::Company => "company",
            Column::FileVersion => "file_version",
            Column::ProductVersion => "product_version",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code)
    }

    /// Its place in `ALL`, as a bit.
    pub fn bit(self) -> u64 {
        1 << Self::ALL.iter().position(|&c| c == self).unwrap_or(0)
    }

    /// The properties of Windows' property system it shows, the first that a file has.
    pub fn properties(self) -> &'static [&'static str] {
        match self {
            Column::Length => &["System.Media.Duration"],
            Column::Dimensions => &["System.Image.Dimensions"],
            Column::Taken => &["System.Photo.DateTaken"],
            Column::MediaCreated => &["System.Media.DateEncoded"],
            Column::Title => &["System.Title"],
            Column::Artists => &["System.Music.Artist"],
            Column::Album => &["System.Music.AlbumTitle"],
            Column::Year => &["System.Media.Year"],
            Column::Genre => &["System.Music.Genre"],
            Column::Bitrate => &["System.Audio.EncodingBitrate", "System.Video.TotalBitrate"],
            Column::FrameRate => &["System.Video.FrameRate"],
            Column::Camera => &["System.Photo.CameraModel"],
            Column::Authors => &["System.Author"],
            Column::Company => &["System.Company"],
            Column::FileVersion => &["System.FileVersion"],
            Column::ProductVersion => &["System.Software.ProductVersion"],
            _ => &[],
        }
    }

    /// Read from inside files, after the folder is shown.
    pub fn is_detail(self) -> bool {
        !self.properties().is_empty()
    }

    /// Newest, biggest and longest first, as wanted most.
    pub fn starts_descending(self) -> bool {
        matches!(
            self,
            Column::Modified
                | Column::Size
                | Column::Free
                | Column::Created
                | Column::Accessed
                | Column::Taken
                | Column::MediaCreated
                | Column::Length
        )
    }
}

/// A value read from inside a file: as Windows shows it, and how it sorts.
#[derive(Clone, Debug, PartialEq)]
pub struct Detail {
    pub text: Box<[u16]>,
    pub order: Order,
}

#[derive(Clone, Debug)]
pub enum Order {
    Number(f64),
    Text(Box<[u8]>),
}

impl PartialEq for Order {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Order {}

impl PartialOrd for Order {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Order {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Order::Number(a), Order::Number(b)) => a.total_cmp(b),
            (Order::Text(a), Order::Text(b)) => a.cmp(b),
            (Order::Number(_), Order::Text(_)) => Ordering::Less,
            (Order::Text(_), Order::Number(_)) => Ordering::Greater,
        }
    }
}

/// What a folder or drive counts as in size.
fn size_of(e: &Entry) -> Option<u64> {
    match (e.space, e.is_dir()) {
        (Some((capacity, _)), _) => Some(capacity),
        (None, true) => e.sum.map(|s| s.size),
        (None, false) => Some(e.size),
    }
}

fn by_name(a: &Entry, b: &Entry) -> Ordering {
    a.key.cmp(&b.key).then_with(|| a.name.cmp(&b.name))
}

/// Explorer keeps folders together, before the files, when sorting by name or type, in either
/// direction. By date and by size they mix in; folders of unknown size count as smallest.
pub fn compare(a: &Entry, b: &Entry, column: Column, descending: bool) -> Ordering {
    let flip = |o: Ordering| if descending { o.reverse() } else { o };
    match column {
        Column::Name => b.is_dir().cmp(&a.is_dir()).then_with(|| flip(by_name(a, b))),
        Column::Type => b
            .is_dir()
            .cmp(&a.is_dir())
            .then_with(|| flip(sort_key(&a.kind).cmp(&sort_key(&b.kind)).then_with(|| by_name(a, b)))),
        Column::Modified => flip(a.modified.cmp(&b.modified).then_with(|| by_name(a, b))),
        Column::Size => flip(size_of(a).cmp(&size_of(b)).then_with(|| by_name(a, b))),
        Column::Folder => {
            let folder = |e: &Entry| e.folder.as_deref().map(sort_key).unwrap_or_default();
            flip(folder(a).cmp(&folder(b)).then_with(|| by_name(a, b)))
        }
        Column::Free => flip(a.space.map(|s| s.1).cmp(&b.space.map(|s| s.1)).then_with(|| by_name(a, b))),
        Column::Created => flip(a.created.cmp(&b.created).then_with(|| by_name(a, b))),
        Column::Accessed => flip(a.accessed.cmp(&b.accessed).then_with(|| by_name(a, b))),
        Column::Attributes => {
            let letters = |e: &Entry| attribute_letters(e.attributes);
            flip(letters(a).cmp(&letters(b)).then_with(|| by_name(a, b)))
        }
        // Sorted by `sort_by_detail`, which knows the values.
        _ => b.is_dir().cmp(&a.is_dir()).then_with(|| by_name(a, b)),
    }
}

/// By values read from inside the files. Those without one go last either way, folders first
/// among them, so that what has a value is always at the top.
pub fn sort_by_detail(entries: &mut [Entry], descending: bool, value: &dyn Fn(&Entry) -> Option<Order>) {
    let keys: Vec<Option<Order>> = entries.iter().map(value).collect();
    let mut index: Vec<usize> = (0..entries.len()).collect();
    index.sort_by(|&i, &j| {
        let (a, b) = (&entries[i], &entries[j]);
        match (&keys[i], &keys[j]) {
            (Some(x), Some(y)) => {
                let o = x.cmp(y).then_with(|| by_name(a, b));
                if descending { o.reverse() } else { o }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => b.is_dir().cmp(&a.is_dir()).then_with(|| by_name(a, b)),
        }
    });
    let mut taken: Vec<Option<Entry>> = entries.iter_mut().map(|e| Some(std::mem::take(e))).collect();
    for (slot, i) in entries.iter_mut().zip(index) {
        *slot = taken[i].take().expect("each once");
    }
}

pub fn sort(entries: &mut [Entry], column: Column, descending: bool) {
    if column == Column::Type {
        // Each comparison would otherwise work out both keys again.
        let mut keys: std::collections::HashMap<Arc<[u16]>, Box<[u8]>> = Default::default();
        for e in entries.iter() {
            keys.entry(e.kind.clone()).or_insert_with(|| sort_key(&e.kind));
        }
        let flip = |o: Ordering| if descending { o.reverse() } else { o };
        entries.sort_by(|a, b| {
            b.is_dir()
                .cmp(&a.is_dir())
                .then_with(|| flip(keys[&a.kind].cmp(&keys[&b.kind]).then_with(|| by_name(a, b))))
        });
    } else if column == Column::Folder {
        let mut keys: std::collections::HashMap<Option<Arc<[u16]>>, Box<[u8]>> = Default::default();
        for e in entries.iter() {
            keys.entry(e.folder.clone()).or_insert_with(|| e.folder.as_deref().map(sort_key).unwrap_or_default());
        }
        entries.sort_by(|a, b| {
            let o = keys[&a.folder].cmp(&keys[&b.folder]).then_with(|| by_name(a, b));
            if descending { o.reverse() } else { o }
        });
    } else {
        entries.sort_by(|a, b| compare(a, b, column, descending));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(w: &[u16]) -> String {
        text(w)
    }

    #[test]
    fn names_windows_would_change_are_left_alone() {
        for (path, passed) in [
            (r"C:\a\b.txt", r"C:\a\b.txt"),
            (r"C:\a.\b.txt", r"\\?\C:\a.\b.txt"),
            (r"C:\a\..\b", r"C:\a\..\b"),
            (r"C:\a\b ", r"\\?\C:\a\b "),
            (r"\\pc\share\b.", r"\\?\UNC\pc\share\b."),
        ] {
            assert_eq!(s(&for_windows(&wide(path))), format!("{passed}\0"));
        }
    }

    #[test]
    fn sorts_by_folder() {
        let entry = |folder: &str, name: &str| Entry {
            name: wide(name).into(),
            key: sort_key(&wide(name)),
            folder: Some(wide(folder).into()),
            ..Default::default()
        };
        let mut all = vec![entry(r"C:\b", "2"), entry(r"C:\a10", "x"), entry(r"C:\b", "1"), entry(r"C:\a9", "y")];
        let mut order = |descending| {
            sort(&mut all, Column::Folder, descending);
            all.iter().map(|e| text(&e.name)).collect::<String>()
        };
        assert_eq!(order(false), "yx12");
        assert_eq!(order(true), "21xy");
    }

    #[test]
    fn sorts_by_values_read_from_files() {
        let entry = |name: &str| Entry { name: wide(name).into(), key: sort_key(&wide(name)), ..Default::default() };
        let mut all = vec![entry("c"), entry("a"), entry("b"), entry("none")];
        let length = |e: &Entry| match text(&e.name).as_str() {
            "a" => Some(Order::Number(30.0)),
            "b" => Some(Order::Number(10.0)),
            "c" => Some(Order::Number(20.0)),
            _ => None,
        };
        let names = |all: &[Entry]| all.iter().map(|e| text(&e.name)).collect::<Vec<_>>().join(" ");
        sort_by_detail(&mut all, false, &length);
        assert_eq!(names(&all), "b c a none");
        sort_by_detail(&mut all, true, &length);
        assert_eq!(names(&all), "a c b none");
        assert_eq!(attribute_letters(FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE), "RA");
    }

    #[test]
    fn makes_paths_plain() {
        let n = |t: &str| normalize(t).map(|p| s(&p));
        assert_eq!(n("c:"), Some(r"C:\".into()));
        assert_eq!(n(r"c:\"), Some(r"C:\".into()));
        assert_eq!(n(r" C:/Users//me\ "), Some(r"C:\Users\me".into()));
        assert_eq!(n(r#""D:\x y\""#), Some(r"D:\x y".into()));
        assert_eq!(n(r"\\server\share\dir\"), Some(r"\\server\share\dir".into()));
        assert_eq!(n(r"\\server\share"), Some(r"\\server\share".into()));
        for bad in ["", "relative", r"\\server", r"\\", r"C:\a\..\b", r"C:\.", "C", "1:"] {
            assert_eq!(n(bad), None, "{bad}");
        }
    }

    #[test]
    fn walks_up_and_down() {
        let p = |t: &str| wide(t);
        assert_eq!(parent(&p(r"C:\a\b")).map(|x| s(&x)), Some(r"C:\a".into()));
        assert_eq!(parent(&p(r"C:\a")).map(|x| s(&x)), Some(r"C:\".into()));
        assert_eq!(parent(&p(r"C:\")), None);
        assert_eq!(parent(&p(r"\\srv\share\x")).map(|x| s(&x)), Some(r"\\srv\share".into()));
        assert_eq!(parent(&p(r"\\srv\share")), None);
        assert_eq!(s(last_name(&p(r"C:\a\b c"))), "b c");
        assert_eq!(s(last_name(&p(r"C:\"))), r"C:\");
        assert_eq!(s(last_name(&p(r"\\srv\share"))), "share");
        let c: Vec<String> = chain(&p(r"C:\a\b")).iter().map(|x| s(x)).collect();
        assert_eq!(c, [r"C:\", r"C:\a", r"C:\a\b"]);
        assert_eq!(s(&join(&p(r"C:\"), &p("x"))), r"C:\x");
        assert_eq!(s(&join(&p(r"C:\a"), &p("x"))), r"C:\a\x");
        assert_eq!(s(&join(&[], &p(r"D:\"))), r"D:\");
        let long = p(&format!(r"C:\{}", "x".repeat(300)));
        assert!(s(&for_windows(&long)).starts_with(r"\\?\C:\"));
        let unc = p(&format!(r"\\srv\share\{}", "x".repeat(300)));
        assert!(s(&for_windows(&unc)).starts_with(r"\\?\UNC\srv\share\"));
    }

    #[test]
    fn hides_as_explorer_does() {
        let hidden = FILE_ATTRIBUTE_HIDDEN;
        let protected = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
        let default = Settings::default();
        assert!(default.shows(0) && default.shows(FILE_ATTRIBUTE_SYSTEM));
        assert!(!default.shows(hidden) && !default.shows(protected));
        let all = Settings { hidden: true, protected: false, extensions: true };
        assert!(all.shows(hidden) && !all.shows(protected));
        assert!(Settings { protected: true, ..all }.shows(protected));
    }

    fn entry(name: &str, dir: bool, size: u64, modified: u64) -> Entry {
        let name = wide(name);
        Entry {
            key: sort_key(&name),
            shown: name.len() as u16,
            name: name.into(),
            attributes: if dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
            size,
            modified,
            kind: wide(if dir { "File folder" } else { "Text Document" }).into(),
            ..Default::default()
        }
    }

    fn names(e: &[Entry]) -> Vec<String> {
        e.iter().map(|e| s(&e.name)).collect()
    }

    #[test]
    fn sorts_as_explorer_does() {
        let mut all = vec![
            entry("file10.txt", false, 5, 3),
            entry("File2.txt", false, 50, 1),
            entry("zebra", true, 0, 2),
            entry("Alpha", true, 0, 9),
            entry("file1.txt", false, 500, 4),
        ];
        sort(&mut all, Column::Name, false);
        assert_eq!(names(&all), ["Alpha", "zebra", "file1.txt", "File2.txt", "file10.txt"]);
        sort(&mut all, Column::Name, true);
        assert_eq!(names(&all), ["zebra", "Alpha", "file10.txt", "File2.txt", "file1.txt"]);
        sort(&mut all, Column::Modified, true);
        assert_eq!(names(&all), ["Alpha", "file1.txt", "file10.txt", "zebra", "File2.txt"]);
        // Folders of unknown size are the smallest; once known, they mix in.
        sort(&mut all, Column::Size, true);
        assert_eq!(names(&all), ["file1.txt", "File2.txt", "file10.txt", "zebra", "Alpha"]);
        all.iter_mut().find(|e| &*e.name == wide("zebra").as_slice()).unwrap().sum =
            Some(Sum { size: 100, ..Default::default() });
        sort(&mut all, Column::Size, true);
        assert_eq!(names(&all), ["file1.txt", "zebra", "File2.txt", "file10.txt", "Alpha"]);
        sort(&mut all, Column::Type, false);
        assert_eq!(names(&all), ["Alpha", "zebra", "file1.txt", "File2.txt", "file10.txt"]);
    }

    #[test]
    fn finds_extensions() {
        for (name, want) in [("a.TXT", "txt"), ("a.tar.gz", "gz"), (".gitignore", ""), ("none", ""), ("x.", "")] {
            assert_eq!(s(&extension(&wide(name))), want);
        }
    }

    #[test]
    fn reads_folders() {
        let base = std::env::temp_dir().join(format!("issai-test-{}-read", std::process::id()));
        std::fs::create_dir_all(base.join("sub").join("deeper")).unwrap();
        std::fs::create_dir_all(base.join("empty")).unwrap();
        std::fs::write(base.join("файл.txt"), "hello").unwrap();
        let folder = wide(base.to_str().unwrap());
        let mut described = 0;
        let mut all = read(&folder, Settings::default(), &mut |_| described += 1).unwrap();
        sort(&mut all, Column::Name, false);
        assert_eq!(names(&all), ["empty", "sub", "файл.txt"]);
        assert_eq!((all[2].size, all[0].is_dir(), described), (5, true, 3));
        assert!(all[2].modified > 0);
        assert!(has_folders(&folder, Settings::default()));
        assert!(has_folders(&join(&folder, &wide("sub")), Settings::default()));
        assert!(!has_folders(&join(&folder, &wide("empty")), Settings::default()));
        assert!(read(&join(&folder, &wide("missing")), Settings::default(), &mut |_| {}).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
