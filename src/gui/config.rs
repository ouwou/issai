//! What the window remembers between runs. Never any search text or file names.

use std::fs;
use std::io;
use std::path::PathBuf;

use crate::results::Sort;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Left, top, right, bottom.
    pub place: Option<[i32; 4]>,
    pub maximized: bool,
    /// Column widths at 96 DPI, and the order they are shown in.
    pub widths: [i32; 4],
    pub order: [i32; 4],
    pub sort: Sort,
    pub descending: bool,
    /// The menus are always there, not only in a button and with Alt.
    pub menu_bar: bool,
    /// Closing the window keeps it ready in the notification area.
    pub background: bool,
    /// Key in the low byte, HOTKEYF_ flags in the high one. 0 means none.
    pub hotkey: u16,
    /// Whether the user was told that closing only hides the window.
    pub told: bool,
    /// Whether Claude may search through issai. Setup adds issai to Claude only if so.
    pub claude: bool,
    /// Whether that includes drives that may be encrypted or removed.
    pub claude_everywhere: bool,
    /// Whether Claude Code asks issai before it searches, to be kept from slow ones.
    pub claude_guard: bool,
    /// Win+S opens this window instead of Windows search.
    pub win_s: bool,
    /// Win+E opens a folder window instead of File Explorer.
    pub win_e: bool,
    /// Ctrl+Shift+Esc opens the Task Manager here instead of that of Windows.
    pub ctrl_shift_esc: bool,
    /// Alt+Space opens the Quick Launcher.
    pub launcher: bool,
    /// Ctrl+F in Windows Explorer searches with issai.
    pub ctrl_f: bool,
    /// Windows Explorer shows how big folders are.
    pub folder_sizes: bool,
    pub theme: super::theme::Choice,
    /// Whether to ask GitHub once a day for a newer version.
    pub updates: bool,
    /// When that was last done, in seconds since 1970.
    pub update_checked: u64,
    /// The version the user was last told of.
    pub update_told: String,
}

const CONTROL_ALT: u16 = 6 << 8;

impl Default for Config {
    fn default() -> Self {
        Self {
            place: None,
            maximized: false,
            widths: [320, 380, 100, 140],
            order: [0, 1, 2, 3],
            sort: Sort::Name,
            descending: false,
            menu_bar: false,
            background: true,
            hotkey: CONTROL_ALT | b'F' as u16,
            told: false,
            claude: true,
            claude_everywhere: true,
            // It changes what Claude does.
            claude_guard: false,
            // Keys Windows has its own use for are taken only when asked.
            win_s: false,
            win_e: false,
            ctrl_shift_esc: false,
            launcher: false,
            // Nor is another program changed.
            ctrl_f: false,
            folder_sizes: false,
            theme: super::theme::Choice::System,
            // Nothing goes over the network unless asked.
            updates: false,
            update_checked: 0,
            update_told: String::new(),
        }
    }
}

pub fn folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("issai"))
}

impl Config {
    pub fn load() -> Self {
        let text = folder().and_then(|d| fs::read_to_string(d.join("gui.ini")).ok());
        Self::parse(&text.unwrap_or_default())
    }

    pub fn save(&self) -> io::Result<()> {
        let dir = folder().ok_or_else(|| io::Error::other("no local application data folder"))?;
        fs::create_dir_all(&dir)?;
        let (file, temp, text) = (dir.join("gui.ini"), dir.join("gui.tmp"), self.format());
        // This happens each time a window is closed, mostly with nothing new.
        if fs::read_to_string(&file).is_ok_and(|before| before == text) {
            return Ok(());
        }
        fs::write(&temp, text)?;
        fs::rename(temp, file)
    }

    /// Anything missing or nonsensical keeps its default.
    fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let numbers: Vec<i32> = value.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            let four = <[i32; 4]>::try_from(numbers.as_slice()).ok();
            let yes = value.trim() == "1";
            match key.trim() {
                "place" => c.place = four.filter(|p| p[2] - p[0] >= 100 && p[3] - p[1] >= 100),
                "maximized" => c.maximized = yes,
                "widths" => c.widths = four.filter(|w| w.iter().all(|w| (0..5000).contains(w))).unwrap_or(c.widths),
                "order" => {
                    let valid = four.filter(|o| (0..4).all(|i| o.contains(&i)));
                    c.order = valid.unwrap_or(c.order);
                }
                "sort" => {
                    c.sort = match value.trim() {
                        "size" => Sort::Size,
                        "modified" => Sort::Modified,
                        "path" => Sort::Path,
                        _ => Sort::Name,
                    }
                }
                "descending" => c.descending = yes,
                "menu_bar" => c.menu_bar = yes,
                "background" => c.background = yes,
                "hotkey" => c.hotkey = value.trim().parse().unwrap_or(c.hotkey),
                "told" => c.told = yes,
                "claude" => c.claude = yes,
                "claude_everywhere" => c.claude_everywhere = yes,
                "claude_guard" => c.claude_guard = yes,
                "win_s" => c.win_s = yes,
                "updates" => c.updates = yes,
                "update_checked" => c.update_checked = value.trim().parse().unwrap_or(0),
                "update_told" => c.update_told = value.trim().to_string(),
                "win_e" => c.win_e = yes,
                "ctrl_shift_esc" => c.ctrl_shift_esc = yes,
                "launcher" => c.launcher = yes,
                "ctrl_f" => c.ctrl_f = yes,
                "folder_sizes" => c.folder_sizes = yes,
                "theme" => c.theme = super::theme::Choice::from_code(value).unwrap_or_default(),
                _ => {}
            }
        }
        c
    }

    fn format(&self) -> String {
        let list = |n: [i32; 4]| n.map(|n| n.to_string()).join(",");
        let sort = match self.sort {
            Sort::Name => "name",
            Sort::Size => "size",
            Sort::Modified => "modified",
            Sort::Path => "path",
        };
        let mut out = self.place.map(|p| format!("place={}\n", list(p))).unwrap_or_default();
        out += &format!("theme={}\n", self.theme.code());
        out +=
            &format!("widths={}\norder={}\nsort={sort}\nhotkey={}\n", list(self.widths), list(self.order), self.hotkey);
        out += &format!("update_checked={}\nupdate_told={}\n", self.update_checked, self.update_told);
        for (key, value) in [
            ("maximized", self.maximized),
            ("descending", self.descending),
            ("menu_bar", self.menu_bar),
            ("background", self.background),
            ("told", self.told),
            ("claude", self.claude),
            ("claude_everywhere", self.claude_everywhere),
            ("claude_guard", self.claude_guard),
            ("win_s", self.win_s),
            ("updates", self.updates),
            ("win_e", self.win_e),
            ("ctrl_shift_esc", self.ctrl_shift_esc),
            ("launcher", self.launcher),
            ("ctrl_f", self.ctrl_f),
            ("folder_sizes", self.folder_sizes),
        ] {
            out += &format!("{key}={}\n", value as u8);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let c = Config {
            place: Some([-1200, 5, 100, 900]),
            maximized: true,
            widths: [1, 2, 3, 4],
            order: [3, 1, 0, 2],
            sort: Sort::Modified,
            descending: true,
            menu_bar: true,
            background: false,
            hotkey: 0,
            told: true,
            claude: false,
            claude_everywhere: false,
            claude_guard: true,
            win_s: true,
            win_e: true,
            ctrl_shift_esc: true,
            launcher: true,
            ctrl_f: true,
            folder_sizes: true,
            theme: crate::gui::theme::Choice::Dark,
            updates: true,
            update_checked: 1_800_000_000,
            update_told: "0.4.0".into(),
        };
        assert_eq!(Config::parse(&c.format()), c);
        assert_eq!(Config::parse(&Config::default().format()), Config::default());
    }

    /// As 0.1.3 wrote them, which knew nothing of what came later.
    #[test]
    fn keeps_those_of_older_versions() {
        let text = "place=10,20,910,620\nwidths=301,302,103,104\norder=0,2,1,3\nsort=size\nhotkey=1606\n\
                    maximized=0\ndescending=1\nbackground=1\ntold=1\nclaude=1\nclaude_everywhere=0\n";
        let old = Config {
            place: Some([10, 20, 910, 620]),
            widths: [301, 302, 103, 104],
            order: [0, 2, 1, 3],
            sort: Sort::Size,
            hotkey: 1606,
            descending: true,
            background: true,
            told: true,
            claude: true,
            claude_everywhere: false,
            ..Config::default()
        };
        let read = Config::parse(text);
        assert_eq!(read, old);
        assert!(!read.updates && !read.win_s && !read.win_e && !read.ctrl_shift_esc && !read.launcher);
        assert!(!read.ctrl_f && !read.folder_sizes && !read.claude_guard);
        assert_eq!(Config::parse(&read.format()), old);
    }

    #[test]
    fn ignores_nonsense() {
        let text = "place=0,0,5,5\nwidths=1,2,3\norder=0,0,1,2\nhotkey=x\nwidths=-5,1,1,1\n???\nsort=foo\n";
        assert_eq!(Config::parse(text), Config::default());
    }
}
