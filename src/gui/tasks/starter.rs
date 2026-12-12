//! What started a process, past the shells in between: the app someone used, or the AI agent, with
//! the folder it works in.

use std::collections::HashMap;

use super::model::{GENERATIONS, Task, parent, run_of};
use super::scripts::Run;
use crate::processes::IDLE;

/// For what started it having ended since.
pub const ENDED: &str = "(ended)";

/// Programs that start others for someone else.
const BETWEEN: [&str; 16] = [
    "cmd.exe",
    "conhost.exe",
    "openconsole.exe",
    "bash.exe",
    "sh.exe",
    "zsh.exe",
    "powershell.exe",
    "pwsh.exe",
    "nice.exe",
    "env.exe",
    "timeout.exe",
    "xargs.exe",
    "sudo.exe",
    "gsudo.exe",
    "uv.exe",
    "uvx.exe",
];

/// Parts of Windows that start services, tasks and what others ask for.
const WINDOWS: [&str; 8] = [
    "system",
    "smss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "svchost.exe",
    "userinit.exe",
    "taskhostw.exe",
];

/// Agents that run in a terminal, by the names of their programs.
const AGENTS: [(&str, &str); 6] = [
    ("claude.exe", "Claude"),
    ("codex.exe", "Codex"),
    ("gemini.exe", "Gemini CLI"),
    ("opencode.exe", "OpenCode"),
    ("aider.exe", "Aider"),
    ("cursor-agent.exe", "Cursor"),
];

/// The same, where they are scripts.
const AGENT_SCRIPTS: [(&str, &str); 6] = [
    ("@anthropic-ai/claude-code", "Claude"),
    ("@openai/codex", "Codex"),
    ("@google/gemini-cli", "Gemini CLI"),
    ("@github/copilot", "Copilot"),
    ("opencode-ai", "OpenCode"),
    ("aider", "Aider"),
];

fn is_one_of(file: &str, all: &[&str]) -> bool {
    all.iter().any(|a| a.eq_ignore_ascii_case(file))
}

/// What the agent is called, if it is one.
pub fn agent(file: &str, run: Option<&Run>) -> Option<&'static str> {
    let named = AGENTS.iter().find(|a| a.0.eq_ignore_ascii_case(file));
    let script = || match run {
        Some(Run::Script { title, .. }) => AGENT_SCRIPTS.iter().find(|a| a.0.eq_ignore_ascii_case(title)),
        _ => None,
    };
    named.or_else(script).map(|a| a.1)
}

/// An agent, with what it works on if that is known.
pub fn label(agent: &str, folder: &str) -> String {
    if folder.is_empty() { agent.to_string() } else { format!("{agent} in {folder}") }
}

fn folder(task: &Task) -> &str {
    task.detail.as_deref().map_or("", |d| &d.folder)
}

/// A word or two for what started something.
fn name(task: &Task) -> String {
    if let Some(agent) = agent(&task.name, run_of(task)) {
        return label(agent, folder(task));
    }
    if is_one_of(&task.name, &WINDOWS) {
        return "Windows".into();
    }
    if let Some(Run::Script { language, title, .. }) = run_of(task) {
        return format!("{language}: {title}");
    }
    let title = task.detail.as_deref().map_or("", |d| &d.title);
    if title.is_empty() { task.name.clone() } else { title.to_string() }
}

/// Starts others for someone else, and is not a script of its own.
fn is_between(task: &Task) -> bool {
    match run_of(task) {
        Some(Run::Script { title, .. }) => title == "npm" || title == "npx",
        _ => is_one_of(&task.name, &BETWEEN),
    }
}

/// What started a process. `places` tells what each is listed under: an app starts many processes
/// of its own, which says nothing.
pub fn starter(task: &Task, by_pid: &HashMap<u32, &Task>, places: &HashMap<u32, &str>) -> String {
    let own = places.get(&task.id.pid);
    let mut nearest = None;
    let mut at = task;
    let mut ended = false;
    for _ in 0..GENERATIONS {
        let Some(p) = parent(at, by_pid) else {
            ended = at.parent != IDLE;
            break;
        };
        at = p;
        let is_agent = agent(&p.name, run_of(p)).is_some();
        // One agent may have another do something, but then each works in a folder.
        if places.get(&p.id.pid) == own && !(is_agent && !folder(p).is_empty()) {
            continue;
        }
        // Whoever else is in between: this is who wanted it.
        if is_agent {
            return name(p);
        }
        if !is_between(p) {
            nearest = nearest.or(Some(p));
        }
    }
    // Shells often end before what they started, but it was seen then, or it remembers itself.
    if let Some((id, label)) = task.detail.as_deref().and_then(|d| d.agent.as_ref()) {
        let runs = by_pid.get(&id.pid).is_some_and(|t| t.id == *id);
        return if runs { label.clone() } else { format!("{label} {ENDED}") };
    }
    match nearest {
        Some(p) => name(p),
        None if ended => ENDED.into(),
        None => String::new(),
    }
}

/// The same for several processes together.
pub fn together<'a>(all: impl Iterator<Item = &'a str>) -> String {
    let mut different: Vec<&str> = all.filter(|s| !s.is_empty()).collect();
    different.sort_unstable();
    different.dedup();
    if different.len() > 1 {
        different.retain(|s| *s != ENDED);
    }
    let short = |s: &'a str| s.split_once(" in ").map_or(s, |(name, _)| name).trim_end_matches(ENDED).trim_end();
    match different[..] {
        [] => String::new(),
        [one] => one.to_string(),
        [first, ..] if different.iter().all(|s| short(s) == short(first)) => {
            format!("{} ({})", short(first), different.len())
        }
        _ => format!("Several ({})", different.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_agents() {
        assert_eq!(agent("Claude.exe", None), Some("Claude"));
        assert_eq!(agent("chrome.exe", None), None);
        let run = super::super::scripts::run("node.exe", "", r"node.exe C:\n\node_modules\@openai\codex\bin\codex.js");
        assert_eq!(agent("node.exe", run.as_ref()), Some("Codex"));
    }

    #[test]
    fn puts_several_together() {
        let all = |s: &[&'static str]| together(s.iter().copied());
        assert_eq!(all(&[]), "");
        assert_eq!(all(&["Claude in C:\\a", "", "Claude in C:\\a", ENDED]), r"Claude in C:\a");
        assert_eq!(all(&["Claude in C:\\a", "Claude in C:\\b"]), "Claude (2)");
        assert_eq!(all(&["Claude in C:\\a", "Claude (ended)"]), "Claude (2)");
        assert_eq!(all(&["Claude in C:\\a", "Windows"]), "Several (2)");
        assert_eq!(all(&[ENDED, ENDED]), ENDED);
    }
}
