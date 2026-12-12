//! The Performance page: what the computer as a whole did in the last minute, with the
//! processors, memory, disks, networks and graphics cards to choose from on the left.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::PointF;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::draw::{self, Hue, Smooth};
use crate::gui::{theme, wide};
use crate::performance::{Hardware, Now, gpu};
use crate::space::human;

const CLASS: &str = "issai-performance";
const ID_SUBJECTS: u16 = 710;
/// One for each second of a minute, and both ends.
const POINTS: usize = 61;

/// What there is to choose from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Subject {
    Cpu,
    Memory,
    Disk(u32),
    Network(u64),
    Gpu(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    Percent,
    Bytes,
    BytesPerSecond,
    /// Of bytes per second, as networks are measured.
    Bits,
}

impl Unit {
    fn show(self, value: f64) -> String {
        match self {
            Unit::Percent => format!("{value:.0} %"),
            Unit::Bytes => human(value as u64),
            Unit::BytesPerSecond if value < 1024.0 => format!("{:.0} KB/s", (value / 1024.0).round()),
            Unit::BytesPerSecond => format!("{}/s", human(value as u64)),
            Unit::Bits => bits(value * 8.0),
        }
    }
}

/// Bits per second, or of a link's speed.
fn bits(value: f64) -> String {
    let (mut value, mut unit) = (value / 1000.0, 0);
    const UNITS: [&str; 4] = ["Kbps", "Mbps", "Gbps", "Tbps"];
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        (value, unit) = (value / 1000.0, unit + 1);
    }
    let digits = if value < 10.0 && value.fract() > 0.05 { 1 } else { 0 };
    format!("{value:.digits$} {}", UNITS[unit])
}

/// A round number that is at least `most` and `least`, for the top of a graph. `base` is what a
/// unit has of the one below it.
fn ceiling(most: f64, base: f64, least: f64) -> f64 {
    let most = most.max(least);
    let mut unit = 1.0;
    while most / unit >= base {
        unit *= base;
    }
    let step = [1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0].into_iter().find(|s| s * unit >= most);
    step.unwrap_or(base) * unit
}

/// `4.2 / 15.8 GB`
fn of(part: u64, all: u64) -> String {
    let (unit, name) = if all >= 1 << 30 { (1u64 << 30, "GB") } else { (1 << 20, "MB") };
    format!("{:.1} / {:.1} {name}", part as f64 / unit as f64, all as f64 / unit as f64)
}

fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Days, hours, minutes and seconds.
fn lasting(time: Duration) -> String {
    let s = time.as_secs();
    format!("{}:{:02}:{:02}:{:02}", s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60)
}

fn gigahertz(mhz: f64) -> String {
    format!("{:.2} GHz", mhz / 1000.0)
}

/// In how many columns to put graphs so that each is somewhat wider than high.
fn columns(count: usize, width: f64, height: f64) -> usize {
    const BEST: f64 = 1.7;
    let cost = |columns: usize| {
        let rows = count.div_ceil(columns);
        let shape = (width / columns as f64) / (height / rows as f64);
        (shape / BEST).ln().abs() + (rows * columns - count) as f64 / count as f64
    };
    (1..=count.max(1)).min_by(|a, b| cost(*a).total_cmp(&cost(*b))).unwrap_or(1)
}

/// The last minute of everything that has a graph.
#[derive(Default)]
struct History(HashMap<(Subject, String), VecDeque<f64>>);

impl History {
    fn push(&mut self, subject: Subject, line: impl Into<String>, value: f64) {
        let line = self.0.entry((subject, line.into())).or_default();
        if line.len() == POINTS {
            line.pop_front();
        }
        line.push_back(value);
    }

    fn get(&self, subject: Subject, line: &str) -> Vec<f64> {
        self.0.get(&(subject, line.to_string())).map(|l| l.iter().copied().collect()).unwrap_or_default()
    }
}

struct Line {
    name: &'static str,
    /// Up to now, which is last.
    values: Vec<f64>,
    hue: Hue,
}

struct Graph {
    title: String,
    area: RECT,
    unit: Unit,
    /// What its upper edge stands for.
    top: f64,
    lines: Vec<Line>,
    /// One of many, with nothing but a number in it.
    small: bool,
}

impl Graph {
    fn step(&self) -> f32 {
        (self.area.right - self.area.left - 1) as f32 / (POINTS - 1) as f32
    }

    /// How many seconds ago a place in it stands for.
    fn ago(&self, at: POINT) -> Option<usize> {
        let r = &self.area;
        let inside = (r.left..r.right).contains(&at.x) && (r.top..r.bottom).contains(&at.y);
        inside.then(|| (((r.right - 1 - at.x) as f32 / self.step()).round() as usize).min(POINTS - 1))
    }

    fn point(&self, value: f64, ago: usize) -> PointF {
        let r = &self.area;
        let height = (r.bottom - r.top - 2) as f64;
        let share = if self.top > 0.0 { (value / self.top).clamp(0.0, 1.0) } else { 0.0 };
        PointF {
            X: (r.right - 1) as f32 - ago as f32 * self.step(),
            Y: (r.bottom as f64 - 1.5 - share * height) as f32,
        }
    }

    /// `ago` is the time that the mouse points at.
    unsafe fn draw(&self, dc: HDC, dpi: i32, ago: Option<usize>) {
        unsafe {
            let p = theme::palette();
            let r = &self.area;
            if r.right - r.left < 4 || r.bottom - r.top < 4 {
                return;
            }
            let saved = SaveDC(dc);
            IntersectClipRect(dc, r.left, r.top, r.right, r.bottom);
            if !self.small {
                for i in 1..4 {
                    let y = r.top + (r.bottom - r.top) * i / 4;
                    draw::fill(dc, &RECT { top: y, bottom: y + 1, ..*r }, draw::grid_color());
                }
            }
            if let Some(smooth) = Smooth::new(dc) {
                let scale = dpi as f32 / 96.0;
                for line in self.lines.iter().filter(|l| l.values.len() > 1) {
                    let last = line.values.len() - 1;
                    let points: Vec<PointF> =
                        line.values.iter().enumerate().map(|(i, &v)| self.point(v, last - i)).collect();
                    let mut shape = points.clone();
                    let bottom = r.bottom as f32;
                    shape.push(PointF { X: points[last].X, Y: bottom });
                    shape.push(PointF { X: points[0].X, Y: bottom });
                    smooth.shape(&shape, line.hue.color(), if self.small { 45 } else { 30 });
                    smooth.line(&points, line.hue.color(), if self.small { 1.25 } else { 2.0 } * scale);
                }
                if let Some(ago) = ago {
                    let x = self.point(0.0, ago).X.round() as i32;
                    draw::fill(dc, &RECT { left: x, right: x + 1, ..*r }, p.gray);
                    for line in &self.lines {
                        if let Some(v) = value_at(&line.values, ago) {
                            let at = self.point(v, ago);
                            let size = if self.small { 2.5 } else { 4.0 } * scale;
                            smooth.dot(PointF { ..at }, size + 2.0 * scale, p.window);
                            smooth.dot(at, size, line.hue.color());
                        }
                    }
                }
            }
            RestoreDC(dc, saved);
            draw::frame(dc, r, p.border);
        }
    }
}

fn value_at(values: &[f64], ago: usize) -> Option<f64> {
    values.len().checked_sub(ago + 1).map(|i| values[i])
}

#[derive(Clone, Copy)]
struct Fonts {
    normal: HFONT,
    /// For the numbers that matter.
    large: HFONT,
    heading: HFONT,
    /// Height of a line of the first two.
    line: i32,
    large_line: i32,
}

struct Page {
    window: HWND,
    list: HWND,
    dpi: Cell<i32>,
    fonts: Cell<Fonts>,
    hardware: RefCell<Hardware>,
    now: RefCell<Now>,
    graphics: RefCell<gpu::Now>,
    history: RefCell<History>,
    subjects: RefCell<Vec<Subject>>,
    mouse: Cell<Option<POINT>>,
}

thread_local! {
    static PAGE: OnceCell<Page> = const { OnceCell::new() };
}

fn with_page<T>(f: impl FnOnce(&Page) -> T) -> Option<T> {
    PAGE.with(|p| p.get().map(f))
}

/// Makes the page, hidden. Returns it and the list in it.
pub unsafe fn create(parent: HWND) -> (HWND, HWND) {
    unsafe {
        let instance = GetModuleHandleW(null());
        let name = wide(CLASS);
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(page_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassExW(&class);
        let make = |class: &[u16], style: u32, parent: HWND, id: u16| {
            let (title, id) = (wide(""), id as usize as HMENU);
            let style = WS_CHILD | style;
            CreateWindowExW(0, class.as_ptr(), title.as_ptr(), style, 0, 0, 0, 0, parent, id, instance, null())
        };
        let window = make(&name, WS_CLIPCHILDREN, parent, 0);
        let style = LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT;
        let list = make(&wide("LISTBOX"), WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | style as u32, window, ID_SUBJECTS);
        SetWindowSubclass(list, Some(list_proc), 1, 0);
        let none = null_mut();
        let page = Page {
            window,
            list,
            dpi: Cell::new(96),
            fonts: Cell::new(Fonts { normal: none, large: none, heading: none, line: 0, large_line: 0 }),
            hardware: RefCell::default(),
            now: RefCell::default(),
            graphics: RefCell::default(),
            history: RefCell::default(),
            subjects: RefCell::default(),
            mouse: Cell::new(None),
        };
        PAGE.with(|p| p.set(page).ok().expect("made once"));
        (window, list)
    }
}

pub fn set_hardware(hardware: Hardware) {
    with_page(|p| *p.hardware.borrow_mut() = hardware);
}

/// Goes on a second, if `tick`.
pub unsafe fn update(now: &Now, graphics: Option<&gpu::Now>, tick: bool) {
    with_page(|p| unsafe { p.update(now, graphics, tick) });
}

/// Forgets the last minute, for when the window closes.
pub fn clear() {
    with_page(|p| *p.history.borrow_mut() = History::default());
}

/// Fonts as large as the others are. `normal` stays whose it is.
pub unsafe fn set_fonts(normal: HFONT, large: HFONT, dpi: u32) {
    with_page(|p| unsafe {
        let mut face: LOGFONTW = std::mem::zeroed();
        GetObjectW(normal, size_of::<LOGFONTW>() as i32, (&raw mut face).cast());
        face.lfHeight *= 2;
        let dc = GetDC(p.window);
        let fonts = Fonts {
            normal,
            large,
            heading: CreateFontIndirectW(&face),
            line: draw::text_size(dc, normal, "X").cy,
            large_line: draw::text_size(dc, large, "X").cy,
        };
        ReleaseDC(p.window, dc);
        p.dpi.set(dpi as i32);
        let old = p.fonts.replace(fonts).heading;
        if !old.is_null() {
            DeleteObject(old);
        }
        SendMessageW(p.list, WM_SETFONT, normal as usize, 0);
        SendMessageW(p.list, LB_SETITEMHEIGHT, 0, (2 * fonts.line + p.scaled(18)) as LPARAM);
        p.layout();
    });
}

impl Page {
    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() / 96
    }

    /// Width of the list.
    fn side(&self) -> i32 {
        self.scaled(236)
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut r);
            MoveWindow(self.list, 0, 0, self.side(), r.bottom, 1);
            InvalidateRect(self.window, null(), 0);
        }
    }

    unsafe fn update(&self, now: &Now, graphics: Option<&gpu::Now>, tick: bool) {
        unsafe {
            *self.now.borrow_mut() = now.clone();
            if let Some(g) = graphics {
                *self.graphics.borrow_mut() = g.clone();
            }
            self.list_subjects();
            if tick {
                self.remember();
            }
            if IsWindowVisible(self.window) != 0 {
                InvalidateRect(self.list, null(), 0);
                InvalidateRect(self.window, null(), 0);
            }
        }
    }

    fn remember(&self) {
        let (now, graphics) = (self.now.borrow(), self.graphics.borrow());
        let mut h = self.history.borrow_mut();
        let subjects = self.subjects.borrow();
        h.0.retain(|(subject, _), _| subjects.contains(subject));
        h.push(Subject::Cpu, "", now.cpu);
        for (i, usage) in now.processors.iter().enumerate() {
            h.push(Subject::Cpu, i.to_string(), *usage);
        }
        h.push(Subject::Memory, "", now.memory.used as f64);
        for d in &now.disks {
            let subject = Subject::Disk(d.number);
            h.push(subject, "", d.active);
            h.push(subject, "read", d.read);
            h.push(subject, "written", d.written);
        }
        for n in &now.networks {
            h.push(Subject::Network(n.id), "received", n.received);
            h.push(Subject::Network(n.id), "sent", n.sent);
        }
        for g in &graphics.gpus {
            let subject = Subject::Gpu(g.id);
            h.push(subject, "", g.usage());
            h.push(subject, "memory", g.dedicated_used as f64);
            for (engine, usage) in &g.engines {
                h.push(subject, engine.as_str(), *usage);
            }
        }
    }

    /// Changes the list if a disk or the like came or went.
    unsafe fn list_subjects(&self) {
        let (now, graphics) = (self.now.borrow(), self.graphics.borrow());
        let mut all = vec![Subject::Cpu, Subject::Memory];
        all.extend(now.networks.iter().map(|n| Subject::Network(n.id)));
        all.extend(graphics.gpus.iter().map(|g| Subject::Gpu(g.id)));
        // Last, as there can be many.
        all.extend(now.disks.iter().map(|d| Subject::Disk(d.number)));
        if *self.subjects.borrow() == all {
            return;
        }
        let chosen = self.chosen();
        let at = all.iter().position(|s| *s == chosen).unwrap_or(0);
        let names: Vec<String> = all.iter().map(|s| self.name(*s)).collect();
        *self.subjects.borrow_mut() = all;
        drop((now, graphics));
        unsafe {
            SendMessageW(self.list, LB_RESETCONTENT, 0, 0);
            for name in names {
                SendMessageW(self.list, LB_ADDSTRING, 0, wide(&name).as_ptr() as LPARAM);
            }
            SendMessageW(self.list, LB_SETCURSEL, at, 0);
        }
    }

    fn chosen(&self) -> Subject {
        let at = unsafe { SendMessageW(self.list, LB_GETCURSEL, 0, 0) };
        usize::try_from(at).ok().and_then(|i| self.subjects.borrow().get(i).copied()).unwrap_or(Subject::Cpu)
    }

    fn name(&self, subject: Subject) -> String {
        let now = self.now.borrow();
        match subject {
            Subject::Cpu => "CPU".into(),
            Subject::Memory => "Memory".into(),
            Subject::Disk(number) => match now.disks.iter().find(|d| d.number == number) {
                Some(d) if !d.letters.is_empty() => format!("Disk {number} ({})", d.letters),
                _ => format!("Disk {number}"),
            },
            Subject::Network(id) => now.networks.iter().find(|n| n.id == id).map_or(String::new(), |n| n.name.clone()),
            Subject::Gpu(id) => {
                let graphics = self.graphics.borrow();
                match graphics.gpus.iter().position(|g| g.id == id) {
                    Some(i) if graphics.gpus.len() > 1 => format!("GPU {i}"),
                    _ => "GPU".into(),
                }
            }
        }
    }

    /// What model it is, for next to its name.
    fn model(&self, subject: Subject) -> String {
        let now = self.now.borrow();
        match subject {
            Subject::Cpu => self.hardware.borrow().processor.clone(),
            Subject::Memory => {
                let h = self.hardware.borrow();
                let size = human(if h.installed > 0 { h.installed } else { now.memory.total });
                format!("{size} {}", h.modules.kind).trim_end().to_string()
            }
            Subject::Disk(n) => now.disks.iter().find(|d| d.number == n).map_or(String::new(), |d| d.model.clone()),
            Subject::Network(id) => {
                now.networks.iter().find(|n| n.id == id).map_or(String::new(), |n| n.adapter.clone())
            }
            Subject::Gpu(id) => {
                let graphics = self.graphics.borrow();
                graphics.gpus.iter().find(|g| g.id == id).map_or(String::new(), |g| g.name.clone())
            }
        }
    }

    /// For below its name in the list.
    fn summary(&self, subject: Subject) -> String {
        let now = self.now.borrow();
        let percent = |n: f64| Unit::Percent.show(n);
        let text =
            match subject {
                Subject::Cpu => {
                    let speed = self.graphics.borrow().processor_mhz.map(gigahertz).unwrap_or_default();
                    Some(format!("{}   {speed}", percent(now.cpu)))
                }
                Subject::Memory => {
                    let m = &now.memory;
                    let share = m.used as f64 / m.total.max(1) as f64 * 100.0;
                    Some(format!("{}   {}", percent(share), of(m.used, m.total)))
                }
                Subject::Disk(n) => {
                    let disk = now.disks.iter().find(|d| d.number == n);
                    disk.map(|d| format!("{}   {}", percent(d.active), d.kind))
                }
                Subject::Network(id) => now.networks.iter().find(|n| n.id == id).map(|n| {
                    format!("\u{2193} {}   \u{2191} {}", Unit::Bits.show(n.received), Unit::Bits.show(n.sent))
                }),
                Subject::Gpu(id) => self.graphics.borrow().gpus.iter().find(|g| g.id == id).map(|g| {
                    let heat = g.temperature.map(|t| format!("{t:.0} \u{B0}C")).unwrap_or_default();
                    format!("{}   {heat}", percent(g.usage()))
                }),
            };
        text.unwrap_or_default()
    }

    // ---- graphs

    fn line(&self, subject: Subject, key: &str, name: &'static str, hue: Hue) -> Line {
        Line { name, values: self.history.borrow().get(subject, key), hue }
    }

    /// The one in the list.
    fn small_graph(&self, subject: Subject, area: RECT) -> Graph {
        let (unit, lines) = match subject {
            Subject::Cpu => (Unit::Percent, vec![self.line(subject, "", "", Hue::Blue)]),
            Subject::Memory => (Unit::Bytes, vec![self.line(subject, "", "", Hue::Magenta)]),
            Subject::Disk(_) => (Unit::Percent, vec![self.line(subject, "", "", Hue::Green)]),
            Subject::Network(_) => (
                Unit::Bits,
                vec![
                    self.line(subject, "received", "Receive", Hue::Violet),
                    self.line(subject, "sent", "Send", Hue::Orange),
                ],
            ),
            Subject::Gpu(_) => (Unit::Percent, vec![self.line(subject, "", "", Hue::Orange)]),
        };
        self.graph(String::new(), area, unit, lines, true)
    }

    fn graph(&self, title: String, area: RECT, unit: Unit, lines: Vec<Line>, small: bool) -> Graph {
        let most = lines.iter().flat_map(|l| &l.values).copied().fold(0.0, f64::max);
        let top = match unit {
            Unit::Percent => 100.0,
            Unit::Bytes => self.now.borrow().memory.total as f64,
            Unit::BytesPerSecond => ceiling(most, 1024.0, 102_400.0),
            // Round in bits.
            Unit::Bits => ceiling(most * 8.0, 1000.0, 100_000.0) / 8.0,
        };
        Graph { title, area, unit, top, lines, small }
    }

    /// Everything to draw about something, in the place there is for it, and what else to write
    /// above some of it.
    fn graphs(&self, subject: Subject, area: RECT) -> (Vec<Graph>, Vec<(RECT, String)>) {
        let gap = self.scaled(10);
        let caption = self.fonts.get().line + self.scaled(4);
        // Splits it into rows, with room for a caption above each.
        let rows = |shares: &[i32]| -> Vec<RECT> {
            let all: i32 = shares.iter().sum();
            let room = area.bottom - area.top - gap * (shares.len() as i32 - 1);
            let mut top = area.top;
            shares
                .iter()
                .map(|share| {
                    let bottom = top + room * share / all;
                    let r = RECT { top: (top + caption).min(bottom), bottom, ..area };
                    top = bottom + gap;
                    r
                })
                .collect()
        };
        let mut titles = Vec::new();
        let graphs = match subject {
            Subject::Cpu => {
                let count = self.now.borrow().processors.len();
                let parts = rows(&[2, 3]);
                let line = vec![self.line(subject, "", "", Hue::Blue)];
                let mut out = vec![self.graph("Utilization".into(), parts[0], Unit::Percent, line, false)];
                let r = parts[1];
                titles.push((RECT { top: r.top - caption, bottom: r.top, ..r }, format!("{count} logical processors")));
                let between = self.scaled(4);
                let (w, h) = (r.right - r.left + between, r.bottom - r.top + between);
                let across = columns(count, w as f64, h as f64) as i32;
                let down = (count as i32 + across - 1) / across;
                for i in 0..count as i32 {
                    let (x, y) = (i % across, i / across);
                    let cell = RECT {
                        left: r.left + w * x / across,
                        top: r.top + h * y / down,
                        right: r.left + w * (x + 1) / across - between,
                        bottom: r.top + h * (y + 1) / down - between,
                    };
                    let line = vec![self.line(subject, &i.to_string(), "", Hue::Blue)];
                    out.push(self.graph(String::new(), cell, Unit::Percent, line, true));
                }
                out
            }
            Subject::Memory => {
                let line = vec![self.line(subject, "", "", Hue::Magenta)];
                vec![self.graph("Memory in use".into(), rows(&[1])[0], Unit::Bytes, line, false)]
            }
            Subject::Disk(_) => {
                let parts = rows(&[3, 2]);
                let active = vec![self.line(subject, "", "", Hue::Green)];
                let moved = vec![
                    self.line(subject, "read", "Read", Hue::Green),
                    self.line(subject, "written", "Write", Hue::Blue),
                ];
                vec![
                    self.graph("Active time".into(), parts[0], Unit::Percent, active, false),
                    self.graph("Transfer rate".into(), parts[1], Unit::BytesPerSecond, moved, false),
                ]
            }
            Subject::Network(_) => {
                let lines = vec![
                    self.line(subject, "received", "Receive", Hue::Violet),
                    self.line(subject, "sent", "Send", Hue::Orange),
                ];
                vec![self.graph("Throughput".into(), rows(&[1])[0], Unit::Bits, lines, false)]
            }
            Subject::Gpu(id) => {
                let graphics = self.graphics.borrow();
                let Some(g) = graphics.gpus.iter().find(|g| g.id == id) else { return Default::default() };
                let engines: Vec<&String> = g.engines.iter().take(4).map(|e| &e.0).collect();
                let has_memory = g.dedicated > 0;
                let wide = engines.len().div_ceil(2).max(1);
                let parts = rows(&vec![1; wide + has_memory as usize]);
                let mut out = Vec::new();
                for (i, engine) in engines.into_iter().enumerate() {
                    let r = parts[i / 2];
                    let middle = (r.left + r.right) / 2;
                    let r = if i % 2 == 0 {
                        RECT { right: middle - gap / 2, ..r }
                    } else {
                        RECT { left: middle + gap / 2, ..r }
                    };
                    let line = vec![self.line(subject, engine, "", Hue::Orange)];
                    out.push(self.graph(engine.clone(), r, Unit::Percent, line, false));
                }
                if has_memory {
                    let line = vec![self.line(subject, "memory", "", Hue::Orange)];
                    let title = "Dedicated memory in use".into();
                    let mut graph = self.graph(title, parts[wide], Unit::Bytes, line, false);
                    graph.top = g.dedicated as f64;
                    out.push(graph);
                }
                out
            }
        };
        (graphs, titles)
    }

    // ---- numbers

    /// The numbers that change, and those that describe it.
    fn numbers(&self, subject: Subject) -> (Vec<(&'static str, String)>, Vec<(&'static str, String)>) {
        let now = self.now.borrow();
        let h = self.hardware.borrow();
        let graphics = self.graphics.borrow();
        let percent = |n: f64| Unit::Percent.show(n);
        match subject {
            Subject::Cpu => {
                let mut few = vec![("Utilization", percent(now.cpu))];
                few.extend(graphics.processor_mhz.map(|s| ("Speed", gigahertz(s))));
                few.push(("Up time", lasting(now.up)));
                few.push(("Processes", thousands(now.processes)));
                few.push(("Threads", thousands(now.threads)));
                few.push(("Handles", thousands(now.handles)));
                let mut more = vec![
                    ("Base speed", gigahertz(h.base_mhz as f64)),
                    ("Sockets", h.sockets.to_string()),
                    ("Cores", h.cores.to_string()),
                    ("Logical processors", now.processors.len().to_string()),
                ];
                for (name, size) in ["L1 cache", "L2 cache", "L3 cache"].into_iter().zip(h.caches) {
                    if size > 0 {
                        more.push((name, human(size)));
                    }
                }
                (few, more)
            }
            Subject::Memory => {
                let m = &now.memory;
                let few = vec![
                    ("In use", human(m.used)),
                    ("Available", human(m.available)),
                    ("Committed", of(m.committed, m.commit_limit)),
                    ("Cached", human(m.cached)),
                    ("Paged pool", human(m.paged_pool)),
                    ("Non-paged pool", human(m.nonpaged_pool)),
                ];
                let mut more = Vec::new();
                if h.modules.speed > 0 {
                    more.push(("Speed", format!("{} MT/s", h.modules.speed)));
                }
                if h.modules.slots > 0 {
                    more.push(("Slots used", format!("{} of {}", h.modules.used, h.modules.slots)));
                }
                if !h.modules.form.is_empty() {
                    more.push(("Form factor", h.modules.form.into()));
                }
                if h.installed > m.total {
                    more.push(("Hardware reserved", human(h.installed - m.total)));
                }
                (few, more)
            }
            Subject::Disk(number) => {
                let Some(d) = now.disks.iter().find(|d| d.number == number) else { return Default::default() };
                let few = vec![
                    ("Active time", percent(d.active)),
                    ("Average response time", format!("{:.1} ms", d.response)),
                    ("Read speed", Unit::BytesPerSecond.show(d.read)),
                    ("Write speed", Unit::BytesPerSecond.show(d.written)),
                ];
                let mut more = vec![("Capacity", human(d.capacity))];
                if !d.letters.is_empty() {
                    more.push(("Drives", d.letters.clone()));
                }
                if !d.kind.is_empty() {
                    more.push(("Type", d.kind.into()));
                }
                (few, more)
            }
            Subject::Network(id) => {
                let Some(n) = now.networks.iter().find(|n| n.id == id) else { return Default::default() };
                let few = vec![("Receive", Unit::Bits.show(n.received)), ("Send", Unit::Bits.show(n.sent))];
                let mut more = vec![("Connection", n.kind.to_string()), ("Link speed", bits(n.speed as f64))];
                let (v6, v4): (Vec<&String>, Vec<&String>) = n.addresses.iter().partition(|a| a.contains(':'));
                more.extend(v4.into_iter().take(2).map(|a| ("IPv4 address", a.clone())));
                more.extend(v6.into_iter().take(3).map(|a| ("IPv6 address", a.clone())));
                (few, more)
            }
            Subject::Gpu(id) => {
                let Some(g) = graphics.gpus.iter().find(|g| g.id == id) else { return Default::default() };
                let mut few = vec![("Utilization", percent(g.usage()))];
                few.extend(g.temperature.map(|t| ("Temperature", format!("{t:.0} \u{B0}C"))));
                if g.dedicated > 0 {
                    few.push(("Dedicated memory", of(g.dedicated_used, g.dedicated)));
                }
                if g.shared > 0 {
                    few.push(("Shared memory", of(g.shared_used, g.shared)));
                }
                let mut more = Vec::new();
                if !g.driver.is_empty() {
                    more.push(("Driver version", g.driver.clone()));
                }
                (few, more)
            }
        }
    }

    // ---- drawing

    /// Where everything goes: the heading, the graphs and the numbers.
    unsafe fn parts(&self) -> [RECT; 3] {
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.window, &mut r) };
        let fonts = self.fonts.get();
        let pad = self.scaled(16);
        let (left, right) = (self.side() + pad, r.right - pad);
        let heading = RECT { left, top: self.scaled(6), right, bottom: self.scaled(6) + 2 * fonts.line + pad / 2 };
        // As high for everything, so that nothing jumps.
        let numbers = RECT { left, top: r.bottom - 7 * (fonts.line + self.scaled(2)) - pad / 2, right, ..r };
        let graphs = RECT { left, top: heading.bottom, right, bottom: numbers.top - self.scaled(12) };
        [heading, graphs, numbers]
    }

    unsafe fn paint(&self, dc: HDC, area: RECT) {
        unsafe {
            let p = theme::palette();
            let fonts = self.fonts.get();
            draw::fill(dc, &area, p.window);
            draw::fill(dc, &RECT { left: self.side(), right: self.side() + 1, ..area }, p.line);
            let subject = self.chosen();
            let [heading, graphs, numbers] = self.parts();

            let name = self.name(subject);
            draw::text(dc, fonts.heading, p.text, &name, heading, DT_LEFT | DT_VCENTER);
            let used = draw::text_size(dc, fonts.heading, &name).cx + self.scaled(16);
            let rest = RECT { left: (heading.left + used).min(heading.right), ..heading };
            draw::text(dc, fonts.normal, p.text, &self.model(subject), rest, DT_RIGHT | DT_VCENTER);

            let (graphs, titles) = self.graphs(subject, graphs);
            for (r, title) in titles {
                draw::text(dc, fonts.normal, p.gray, &title, r, DT_LEFT | DT_TOP);
            }
            for graph in &graphs {
                let ago = self.mouse.get().and_then(|m| graph.ago(m));
                graph.draw(dc, self.dpi.get(), ago);
                if graph.small { self.label(dc, graph, ago) } else { self.caption(dc, graph, ago) }
            }

            let (few, more) = self.numbers(subject);
            self.write_numbers(dc, numbers, &few, &more);
        }
    }

    /// In the corner of a small graph, if there is room.
    unsafe fn label(&self, dc: HDC, graph: &Graph, ago: Option<usize>) {
        unsafe {
            let font = self.fonts.get().normal;
            let Some(value) = graph.lines.first().and_then(|l| value_at(&l.values, ago.unwrap_or(0))) else { return };
            let text = graph.unit.show(value);
            let size = draw::text_size(dc, font, "100 %");
            let pad = self.scaled(4);
            let r = &graph.area;
            if r.right - r.left > size.cx + 2 * pad && r.bottom - r.top > size.cy + 2 * pad {
                let inside = RECT { left: r.left + pad, top: r.top + pad / 2, ..*r };
                draw::text(dc, font, theme::palette().text, &text, inside, DT_LEFT | DT_TOP);
            }
        }
    }

    /// Above a graph: what it shows, which line is which, and what its top stands for. Or else
    /// what it was when the mouse points at.
    unsafe fn caption(&self, dc: HDC, graph: &Graph, ago: Option<usize>) {
        unsafe {
            let p = theme::palette();
            let font = self.fonts.get().normal;
            let r = &graph.area;
            let mut row = RECT { top: r.top - self.fonts.get().line - self.scaled(4), bottom: r.top, ..*r };
            let gap = self.scaled(16);
            let write = |row: &mut RECT, color: COLORREF, text: &str| {
                draw::text(dc, font, color, text, *row, DT_LEFT | DT_TOP);
                row.left += draw::text_size(dc, font, text).cx;
            };
            write(&mut row, p.gray, &graph.title);
            let value = |l: &Line| value_at(&l.values, ago.unwrap_or(0)).map(|v| graph.unit.show(v));
            if graph.lines.len() > 1 {
                for line in &graph.lines {
                    row.left += gap;
                    let middle = row.top + self.fonts.get().line / 2;
                    let key = RECT { right: row.left + self.scaled(14), top: middle - 1, bottom: middle + 2, ..row };
                    draw::fill(dc, &key, line.hue.color());
                    row.left = key.right + self.scaled(5);
                    write(&mut row, p.text, &format!("{} {}", line.name, value(line).unwrap_or_default()));
                }
            }
            let right = match ago {
                None => graph.unit.show(graph.top),
                Some(ago) => {
                    let when = match ago {
                        0 => "now".to_string(),
                        1 => "1 second ago".to_string(),
                        n => format!("{n} seconds ago"),
                    };
                    match graph.lines.first().and_then(value) {
                        Some(v) if graph.lines.len() == 1 => format!("{v}, {when}"),
                        _ => when,
                    }
                }
            };
            row.left += gap;
            if row.left < row.right {
                let color = if ago.is_some() { p.text } else { p.gray };
                draw::text(dc, font, color, &right, row, DT_RIGHT | DT_TOP);
            }
        }
    }

    unsafe fn write_numbers(&self, dc: HDC, area: RECT, few: &[(&str, String)], more: &[(&str, String)]) {
        unsafe {
            let p = theme::palette();
            let fonts = self.fonts.get();
            let across = if few.len() > 4 { 3 } else { 2 };
            let width = |text: &str, font: HFONT| draw::text_size(dc, font, text).cx;
            let names = more.iter().map(|(name, _)| width(name, fonts.normal)).max().unwrap_or(0) + self.scaled(14);
            let values = more.iter().map(|(_, value)| width(value, fonts.normal)).max().unwrap_or(0);
            let widest = few.iter().map(|(name, value)| width(name, fonts.normal).max(width(value, fonts.large))).max();
            let widest = widest.unwrap_or(0) + self.scaled(10);
            // Not narrower whenever a number is, as long as there is room for what comes after.
            let step = self.scaled(16).max(1);
            let usual = (widest.max(self.scaled(110)) + self.scaled(10) + step - 1) / step * step;
            let cell = usual.min((area.right - area.left - names - values) / across as i32).max(widest);
            let high = fonts.line + fonts.large_line + self.scaled(10);
            for (i, (name, value)) in few.iter().enumerate() {
                let (x, y) = ((i % across) as i32, (i / across) as i32);
                let r = RECT {
                    left: area.left + x * cell,
                    top: area.top + y * high,
                    right: (area.left + (x + 1) * cell).min(area.right),
                    bottom: area.bottom,
                };
                draw::text(dc, fonts.normal, p.gray, name, r, DT_LEFT | DT_TOP);
                draw::text(dc, fonts.large, p.text, value, RECT { top: r.top + fonts.line, ..r }, DT_LEFT | DT_TOP);
            }
            let left = area.left + across as i32 * cell;
            for (i, (name, value)) in more.iter().enumerate() {
                let top = area.top + i as i32 * (fonts.line + self.scaled(2));
                let r = RECT { left, top, right: area.right, bottom: area.bottom };
                if r.left + names < r.right {
                    draw::text(dc, fonts.normal, p.gray, name, r, DT_LEFT | DT_TOP);
                    let r = RECT { left: r.left + names, ..r };
                    draw::text(dc, fonts.normal, p.text, value, r, DT_LEFT | DT_TOP);
                }
            }
        }
    }

    unsafe fn draw_item(&self, item: &DRAWITEMSTRUCT) {
        unsafe {
            let Some(subject) = self.subjects.borrow().get(item.itemID as usize).copied() else { return };
            draw::buffered(item.hDC, &item.rcItem, |dc| {
                let p = theme::palette();
                let fonts = self.fonts.get();
                let r = item.rcItem;
                let chosen = item.itemState & ODS_SELECTED != 0;
                draw::fill(dc, &r, if chosen { p.hot } else { p.window });
                if chosen {
                    draw::fill(dc, &RECT { right: r.left + self.scaled(3), ..r }, Hue::Blue.color());
                }
                let pad = self.scaled(8);
                let picture = RECT {
                    left: r.left + self.scaled(12),
                    top: r.top + pad,
                    right: r.left + self.scaled(12 + 68),
                    bottom: r.bottom - pad,
                };
                draw::fill(dc, &picture, p.window);
                self.small_graph(subject, picture).draw(dc, self.dpi.get(), None);
                let mut text = RECT { left: picture.right + self.scaled(10), right: r.right - self.scaled(6), ..r };
                text.top = r.top + (r.bottom - r.top - 2 * fonts.line) / 2;
                draw::text(dc, fonts.normal, p.text, &self.name(subject), text, DT_LEFT | DT_TOP);
                text.top += fonts.line;
                draw::text(dc, fonts.normal, p.gray, &self.summary(subject), text, DT_LEFT | DT_TOP);
                if item.itemState & ODS_FOCUS != 0 && item.itemState & ODS_NOFOCUSRECT == 0 {
                    SetTextColor(dc, p.text);
                    SetBkColor(dc, p.window);
                    DrawFocusRect(dc, &r);
                }
            });
        }
    }

    unsafe fn point_at(&self, at: Option<POINT>) {
        let same = match (self.mouse.replace(at), at) {
            (Some(a), Some(b)) => (a.x, a.y) == (b.x, b.y),
            (None, None) => true,
            _ => false,
        };
        if !same {
            unsafe { InvalidateRect(self.window, null(), 0) };
        }
    }
}

unsafe extern "system" fn page_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = theme::control_color(message, wparam) {
            return r;
        }
        match message {
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                draw::paint(window, |dc, area| {
                    with_page(|p| p.paint(dc, area));
                });
                return 0;
            }
            WM_SIZE => {
                with_page(|p| p.layout());
                return 0;
            }
            WM_DRAWITEM => {
                with_page(|p| p.draw_item(&*(lparam as *const DRAWITEMSTRUCT)));
                return 1;
            }
            WM_COMMAND if wparam as u16 == ID_SUBJECTS && (wparam >> 16) as u32 == LBN_SELCHANGE => {
                InvalidateRect(window, null(), 0);
                return 0;
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                let at = POINT { x: lparam as i16 as i32, y: (lparam >> 16) as i16 as i32 };
                with_page(|p| p.point_at(Some(at)));
                return 0;
            }
            WM_MOUSELEAVE => {
                with_page(|p| p.point_at(None));
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn list_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_KEYDOWN if super::page_key(window, wparam as u16) => return 0,
            WM_CHAR if super::is_handled_char(wparam) => return 0,
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_numbers() {
        assert_eq!([0.0, 190_000.0, 1_340_000.0, 1e9].map(bits), ["0 Kbps", "190 Kbps", "1.3 Mbps", "1 Gbps"]);
        assert_eq!(Unit::Bits.show(125_000.0), "1 Mbps");
        assert_eq!([0.0, 600.0, 2048.0].map(|n| Unit::BytesPerSecond.show(n)), ["0 KB/s", "1 KB/s", "2.00 KB/s"]);
        assert_eq!(of(3 << 29, 4 << 30), "1.5 / 4.0 GB");
        assert_eq!([7, 1234, 261_773, 1_000_000].map(thousands), ["7", "1,234", "261,773", "1,000,000"]);
        assert_eq!(lasting(Duration::from_secs(126_294)), "1:11:04:54");
    }

    #[test]
    fn ends_graphs_at_round_numbers() {
        assert_eq!(ceiling(0.0, 1000.0, 100_000.0), 100_000.0);
        assert_eq!(ceiling(130_000.0, 1000.0, 100_000.0), 200_000.0);
        assert_eq!(ceiling(5e6, 1000.0, 100_000.0), 5e6);
        assert_eq!(ceiling(700e6, 1000.0, 100_000.0), 1e9);
        assert_eq!(ceiling(1000.0 * 1024.0, 1024.0, 102_400.0), 1048576.0);
    }

    #[test]
    fn arranges_processors() {
        for count in 1..=256 {
            let across = columns(count, 700.0, 220.0);
            assert!(across >= 1 && across <= count, "{count}");
        }
        assert_eq!([columns(24, 750.0, 220.0), columns(24, 300.0, 600.0)], [8, 3]);
        assert_eq!(columns(0, 700.0, 220.0), 1);
    }

    #[test]
    fn remembers_a_minute() {
        let mut h = History::default();
        for i in 0..100 {
            h.push(Subject::Cpu, "", i as f64);
        }
        let values = h.get(Subject::Cpu, "");
        assert_eq!((values.len(), values[0], values[60]), (61, 39.0, 99.0));
        assert_eq!(
            (value_at(&values, 0), value_at(&values, 60), value_at(&values, 61)),
            (Some(99.0), Some(39.0), None)
        );
        assert!(h.get(Subject::Memory, "").is_empty());
    }

    #[test]
    fn finds_the_time_pointed_at() {
        let area = RECT { left: 100, top: 10, right: 701, bottom: 60 };
        let g = Graph { title: String::new(), area, unit: Unit::Percent, top: 100.0, lines: Vec::new(), small: false };
        let at = |x| g.ago(POINT { x, y: 20 });
        assert_eq!((at(700), at(690), at(100), at(99), at(701)), (Some(0), Some(1), Some(60), None, None));
        let (top, bottom) = (g.point(100.0, 0), g.point(0.0, 60));
        assert!(top.Y < 12.0 && bottom.Y > 57.0 && top.X == 700.0 && (bottom.X - 100.0).abs() < 0.01);
    }
}
