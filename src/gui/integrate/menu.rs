//! issai's entry in what Windows shows on a right-click: on folders, drives, the empty space in a
//! folder, and files. These are only settings of the user, which have Windows start issai, so
//! nothing of it runs until something is chosen.

use std::io;
use std::path::Path;

use crate::registry::{Key, Root, Value, delete_tree};

pub(in crate::gui) const CLASSES: &str = r"Software\Classes";
const OURS: &str = "issai";

/// What follows the program in each command. Windows fills in what was clicked.
struct Verb {
    title: &'static str,
    argument: &'static str,
}

const FOLDER: [Verb; 4] = [
    Verb { title: "&Search Here", argument: "--search" },
    Verb { title: "&Disk Usage", argument: "--usage" },
    Verb { title: "What &Changed", argument: "--changes" },
    Verb { title: "What's &Using This?", argument: "--using" },
];

/// Where it is shown, and what Windows calls the folder there.
const PLACES: [(&str, &str); 3] = [("Directory", "%1"), (EMPTY_SPACE, "%V"), ("Drive", "%1")];
const EMPTY_SPACE: &str = r"Directory\Background";
const FILES: &str = "*";

fn key(classes: &str, place: &str) -> String {
    format!(r"{classes}\{place}\shell\{OURS}")
}

/// Whether the user turned it on.
pub fn is_on() -> bool {
    Key::open(Root::User, &key(CLASSES, PLACES[0].0)).is_ok()
}

pub fn set(on: bool) -> io::Result<()> {
    if on { add(CLASSES, &std::env::current_exe()?) } else { remove(CLASSES) }
}

pub(in crate::gui) fn add(classes: &str, program: &Path) -> io::Result<()> {
    let program = program.display();
    let icon = Value::text(&format!("\"{program}\",0"));
    let command = |key: &str, argument: &str, what: &str| {
        Key::create(Root::User, &format!(r"{key}\command"))?
            .set("", &Value::text(&format!("\"{program}\" {argument} \"{what}\"")))
    };
    for (place, what) in PLACES {
        let parent = key(classes, place);
        let k = Key::create(Root::User, &parent)?;
        k.set("MUIVerb", &Value::text(OURS))?;
        k.set("Icon", &icon)?;
        // What follows is below this key, rather than somewhere else.
        k.set("SubCommands", &Value::text(""))?;
        // Not once for every folder that is selected. In empty space nothing is, and it would be
        // left out.
        if place != EMPTY_SPACE {
            k.set("MultiSelectModel", &Value::text("Single"))?;
        }
        for (i, verb) in FOLDER.iter().enumerate() {
            let child = format!(r"{parent}\shell\{}", i + 1);
            Key::create(Root::User, &child)?.set("MUIVerb", &Value::text(verb.title))?;
            command(&child, verb.argument, what)?;
        }
    }
    // Only one of them is for files, which needs no menu of its own.
    let file = key(classes, FILES);
    let k = Key::create(Root::User, &file)?;
    k.set("MUIVerb", &Value::text(FOLDER[3].title))?;
    k.set("Icon", &icon)?;
    k.set("MultiSelectModel", &Value::text("Single"))?;
    command(&file, FOLDER[3].argument, "%1")
}

pub(in crate::gui) fn remove(classes: &str) -> io::Result<()> {
    let mut result = Ok(());
    for place in PLACES.iter().map(|p| p.0).chain([FILES]) {
        if let Err(e) = delete_tree(Root::User, &key(classes, place)) {
            result = Err(e);
        }
    }
    result
}

/// What a command was given as its folder. `"C:\"` arrives as `C:"`, because the backslash makes
/// the quotation mark part of the text.
pub fn path(argument: &str) -> String {
    match argument.strip_suffix('"') {
        Some(drive) => format!("{drive}\\"),
        None => argument.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Scratch;

    #[test]
    fn adds_and_removes_all_of_it() {
        let scratch = Scratch::new("menu");
        let classes = scratch.0.as_str();
        // Of another program, which stays.
        let other = format!(r"{classes}\Directory\shell\other");
        Key::create(Root::User, &other).unwrap();

        let program = Path::new(r"C:\Program Files\issai\issai-gui.exe");
        add(classes, program).unwrap();
        // Again, as after an update.
        add(classes, program).unwrap();
        let text = |key: &str, name: &str| Key::open(Root::User, &format!(r"{classes}\{key}")).unwrap().text(name);
        assert_eq!(
            text(r"Directory\shell\issai\shell\2\command", "").unwrap(),
            r#""C:\Program Files\issai\issai-gui.exe" --usage "%1""#
        );
        assert!(text(r"Directory\Background\shell\issai\shell\1\command", "").unwrap().ends_with(r#"--search "%V""#));
        assert_eq!(text(r"Drive\shell\issai\shell\3", "MUIVerb").unwrap(), "What &Changed");
        assert!(text(r"Directory\shell\issai", "MultiSelectModel").is_some());
        assert!(text(r"Directory\Background\shell\issai", "MultiSelectModel").is_none());
        assert!(text(r"*\shell\issai\command", "").unwrap().ends_with(r#"--using "%1""#));

        remove(classes).unwrap();
        // There is nothing to remove the second time.
        remove(classes).unwrap();
        for place in ["Directory", r"Directory\Background", "Drive", "*"] {
            assert!(Key::open(Root::User, &key(classes, place)).is_err(), "{place}");
        }
        assert!(Key::open(Root::User, &other).is_ok());
    }

    #[test]
    fn understands_drives() {
        assert_eq!(path("C:\""), r"C:\");
        assert_eq!(path(r"C:\Users"), r"C:\Users");
    }
}
