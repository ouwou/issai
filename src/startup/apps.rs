//! Apps from the Microsoft Store and others that come as packages, which say themselves what of
//! theirs may start at sign-in. Windows keeps whether it does.

use std::collections::HashMap;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Entry, Kind, Switch, localized};
use crate::registry::{Key, Root, Value};

const MODEL: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel";

// What Windows knows about each: off by default, off and on as the user wants, and off and on as
// a policy wants.
const OFF_BY_USER: u32 = 1;
const ON: u32 = 2;
const OFF_BY_POLICY: u32 = 3;
const ON_BY_POLICY: u32 = 4;

const POLICY: &str = "This is set by a policy of this computer, and is changed there";

struct Package {
    name: String,
    folder: String,
}

/// The packages of this user, by what stays the same from version to version.
fn packages() -> HashMap<String, Package> {
    let top = format!(r"{MODEL}\Repository\Packages");
    let Ok(all) = Key::open(Root::User, &top) else { return HashMap::new() };
    let read = |full: String| {
        let key = Key::open(Root::User, &format!(r"{top}\{full}")).ok()?;
        let folder = key.text("PackageRootFolder")?;
        // Languages and pictures of others.
        if full.contains("_split.") || full.contains("_~_") {
            return None;
        }
        let name = key.text("DisplayName").map(|n| localized(&n)).unwrap_or_default();
        Some((family(&full)?, Package { name, folder }))
    };
    all.keys().into_iter().filter_map(read).collect()
}

/// `Name_1.2.3.0_x64__publisher` is of the family `Name_publisher`.
fn family(full: &str) -> Option<String> {
    let (name, rest) = full.split_once('_')?;
    Some(format!("{name}_{}", rest.rsplit_once('_')?.1).to_lowercase())
}

/// The program that a package starts for one of its tasks, from what it says about itself.
fn program(manifest: &str, task: &str) -> Option<String> {
    let attribute = |tag: &str, name: &str| {
        let at = tag.find(&format!("{name}=\""))? + name.len() + 2;
        Some(tag[at..].split('"').next()?.to_string())
    };
    let at = manifest.find(&format!("TaskId=\"{task}\""))?;
    let before = &manifest[..at];
    let tag = |name: &str| before.rfind(name).map(|i| before[i..].split('>').next().unwrap_or_default());
    tag("Extension ")
        .and_then(|t| attribute(t, "Executable"))
        .or_else(|| tag("<Application ").and_then(|t| attribute(t, "Executable")))
}

pub fn list(out: &mut Vec<Entry>) {
    let top = format!(r"{MODEL}\SystemAppData");
    let Ok(all) = Key::open(Root::User, &top) else { return };
    let mut packages = None;
    for app in all.keys() {
        let Ok(tasks) = Key::open(Root::User, &format!(r"{top}\{app}")) else { continue };
        for task in tasks.keys() {
            let path = format!(r"{top}\{app}\{task}");
            let Some(state) = Key::open(Root::User, &path).ok().and_then(|k| k.number("State")) else { continue };
            // What is left of an app that is gone starts nothing.
            let Some(package) = packages.get_or_insert_with(self::packages).get(&app.to_lowercase()) else { continue };
            let manifest = std::fs::read_to_string(format!(r"{}\AppxManifest.xml", package.folder)).unwrap_or_default();
            // The same for a task that a newer version no longer has.
            if !manifest.is_empty() && !manifest.contains(&format!("TaskId=\"{task}\"")) {
                continue;
            }
            let program = program(&manifest, &task).map(|p| format!(r"{}\{p}", package.folder)).unwrap_or_default();
            let policy = matches!(state, OFF_BY_POLICY | ON_BY_POLICY);
            out.push(Entry {
                id: format!("app|{app}|{task}"),
                name: if package.name.is_empty() { app.clone() } else { package.name.clone() },
                kind: Kind::App,
                command: program.clone(),
                program,
                place: format!("{app}, {task}"),
                everyone: false,
                on: matches!(state, ON | ON_BY_POLICY),
                part_of_windows: false,
                missing: false,
                switch: if policy { Switch::Locked(POLICY) } else { Switch::App { key: path } },
            });
        }
    }
}

pub fn set(path: &str, on: bool) -> io::Result<()> {
    let key = Key::create(Root::User, path)?;
    key.set("State", &Value::number(if on { ON } else { OFF_BY_USER }))?;
    if on {
        return key.set("UserEnabledStartupOnce", &Value::number(1));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    key.set("LastDisabledTime", &Value::number(now as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Scratch;

    #[test]
    fn reads_names() {
        let want = Some("spotifyab.spotifymusic_zpdnekdrzrea0".to_string());
        assert_eq!(family("SpotifyAB.SpotifyMusic_1.2.3.0_x64__zpdnekdrzrea0"), want);
        assert_eq!(family("nothing"), None);
        let manifest = r#"<Applications><Application Id="A" Executable="main.exe" EntryPoint="x"><Extensions>
            <desktop:Extension Category="windows.startupTask" Executable="bin\start.exe" EntryPoint="y">
              <desktop:StartupTask TaskId="One" Enabled="true" /></desktop:Extension></Extensions></Application>
            <Application Id="B" Executable="other.exe"><uap5:Extension Category="windows.startupTask">
              <uap5:StartupTask TaskId="Two" /></uap5:Extension></Application></Applications>"#;
        assert_eq!(program(manifest, "One").as_deref(), Some(r"bin\start.exe"));
        assert_eq!(program(manifest, "Two").as_deref(), Some("other.exe"));
        assert_eq!(program(manifest, "Three"), None);
    }

    #[test]
    fn switches() {
        let scratch = Scratch::new("app");
        set(&scratch.0, false).unwrap();
        let key = Key::open(Root::User, &scratch.0).unwrap();
        assert_eq!(key.number("State"), Some(OFF_BY_USER));
        assert!(key.number("LastDisabledTime").unwrap() > 1_700_000_000);
        set(&scratch.0, true).unwrap();
        assert_eq!(key.number("State"), Some(ON));
    }
}
