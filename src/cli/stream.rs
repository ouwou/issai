//! `issai find --serve`: answers one search after another for a program that searches often, such
//! as while someone types, so that it need not start issai each time.

use std::io::{self, BufRead, Write};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use super::{FIND_ROWS, Find, fetch, json_report, sort_by_name};
use crate::json::Value;
use crate::pipe::Client;
use crate::results::Sort;

/// The service keeps what was found for as long as it is connected to.
const IDLE: Duration = Duration::from_secs(5);

struct Ask {
    id: Value,
    find: Find,
}

/// Each line is a request, and gets one line back, until input ends.
pub fn serve(pipe: &str, input: impl BufRead + Send + 'static, mut out: impl Write) -> io::Result<()> {
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in input.split(b'\n') {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    let mut client = None;
    loop {
        let first = match lines.recv_timeout(IDLE) {
            Ok(line) => line,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {
                client = None;
                match lines.recv() {
                    Ok(line) => line,
                    Err(_) => return Ok(()),
                }
            }
        };
        let mut latest: Option<Ask> = None;
        for line in std::iter::once(first).chain(lines.try_iter()) {
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() {
                continue;
            }
            match parse(line) {
                // Whoever types on does not want the ones before any more.
                Ok(ask) => {
                    if let Some(before) = latest.replace(ask) {
                        reply(&mut out, before.id, vec![("skipped".into(), true.into())])?;
                    }
                }
                Err((id, problem)) => reply(&mut out, id, vec![("error".into(), problem.into())])?,
            }
        }
        if let Some(Ask { id, find }) = latest {
            let answer = match search(&mut client, pipe, &find) {
                Ok(Value::Object(members)) => members,
                Ok(_) => Vec::new(),
                Err(e) => vec![("error".into(), e.to_string().into())],
            };
            reply(&mut out, id, answer)?;
        }
        out.flush()?;
    }
}

fn reply(out: &mut impl Write, id: Value, mut members: Vec<(String, Value)>) -> io::Result<()> {
    members.insert(0, ("id".into(), id));
    writeln!(out, "{}", Value::Object(members).compact())
}

/// Connects again once, as the service may have been restarted since.
fn search(client: &mut Option<Client>, pipe: &str, find: &Find) -> io::Result<Value> {
    loop {
        let is_fresh = client.is_none();
        let connected = match client {
            Some(c) => c,
            None => client.insert(Client::connect(pipe)?),
        };
        match fetch(connected, find) {
            Ok((found, rows)) => return Ok(json_report(find, &found, &rows)),
            Err(e) => {
                *client = None;
                if is_fresh {
                    return Err(e);
                }
            }
        }
    }
}

/// A request, or its number and what is wrong with it.
fn parse(line: &str) -> Result<Ask, (Value, String)> {
    let request = Value::parse(line).map_err(|e| (Value::Null, e))?;
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let wrong = |what: &str| (id.clone(), what.to_string());
    let given = |key: &str| request.get(key).filter(|v| **v != Value::Null);
    let text = given("query").and_then(Value::as_str).ok_or_else(|| wrong("query must be a text"))?;
    let limit = match given("limit") {
        None => FIND_ROWS,
        Some(Value::Number(n)) => {
            n.parse().ok().filter(|&n| n > 0).ok_or_else(|| wrong("limit must be a whole number above 0"))?
        }
        Some(_) => return Err(wrong("limit must be a whole number above 0")),
    };
    let sort = match given("sort") {
        None => Sort::Name,
        Some(s) => {
            s.as_str().and_then(sort_by_name).ok_or_else(|| wrong("sort must be name, size, modified or path"))?
        }
    };
    let descending = match given("desc") {
        None => false,
        Some(d) => d.as_bool().ok_or_else(|| wrong("desc must be true or false"))?,
    };
    let find = Find { text: text.into(), limit: Some(limit), sort, descending, ..Find::default() };
    Ok(Ask { id, find })
}

/// What `find --help` says of it.
pub const HELP: &str = "\
With --serve, each line of input is a search, such as
  {\"id\":1,\"query\":\"report .pdf\",\"limit\":300,\"sort\":\"modified\",\"desc\":true}
of which only query is needed, and gets one line back: the same as with --json, and the id. When
several wait, only the last is searched for, and the others get {\"id\":1,\"skipped\":true}. What
cannot be answered gets {\"id\":1,\"error\":\"why\"}.

Do not write down the names of results that are \"private\": they are on a drive that may be
encrypted or taken away.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::{Fixed, Server};
    use crate::state::{Shared, State};
    use std::io::{BufReader, PipeWriter, pipe};
    use std::path::Path;

    fn answers(from: &mut impl BufRead, count: usize) -> Vec<Value> {
        let mut line = String::new();
        let mut next = || {
            line.clear();
            from.read_line(&mut line).unwrap();
            Value::parse(line.trim()).unwrap()
        };
        (0..count).map(|_| next()).collect()
    }

    fn started(name: &str) -> (PipeWriter, BufReader<std::io::PipeReader>, std::thread::JoinHandle<()>) {
        let ((read, asks), (told, write)) = (pipe().unwrap(), pipe().unwrap());
        let name = name.to_string();
        let running = std::thread::spawn(move || serve(&name, BufReader::new(read), write).unwrap());
        (asks, BufReader::new(told), running)
    }

    #[test]
    fn answers_line_by_line() {
        let dir = std::env::temp_dir().join(format!("issai-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, size) in [("отчёт.txt", 3), ("report 1.txt", 1), ("report 2.txt", 2)] {
            std::fs::write(dir.join(name), "x".repeat(size)).unwrap();
        }
        let name = format!(r"\\.\pipe\issai-stream-{}", std::process::id());
        let state = State::new(crate::walk::walk(Path::new(&dir)));
        let _server = Server::start(&name, Fixed(vec![Shared::new(dir.to_str().unwrap().into(), state)])).unwrap();
        let (mut asks, mut told, running) = started(&name);
        let paths = |v: &Value| -> Vec<String> {
            let Some(Value::Array(rows)) = v.get("results") else { panic!("{}", v.compact()) };
            rows.iter().map(|r| r.get("path").unwrap().as_str().unwrap().rsplit('\\').next().unwrap().into()).collect()
        };

        asks.write_all("{\"id\":\"a\",\"query\":\"report\",\"sort\":\"size\",\"desc\":true}\r\n".as_bytes()).unwrap();
        let answer = answers(&mut told, 1).remove(0);
        assert_eq!(answer.get("id").unwrap().as_str(), Some("a"));
        assert_eq!(paths(&answer), ["report 2.txt", "report 1.txt"]);

        // Only the last of those that wait. The first may be on its way already.
        asks.write_all(
            b"{\"id\":1,\"query\":\"r\"}\n{\"id\":2,\"query\":\"re\"}\n\n{\"id\":3,\"query\":\"rep\",\"limit\":1}\n",
        )
        .unwrap();
        let several = answers(&mut told, 3);
        let ids: Vec<String> = several.iter().map(|a| a.get("id").unwrap().compact()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!((paths(&several[2]).len(), several[2].get("count").unwrap().compact()), (1, "2".into()));

        asks.write_all("{\"query\":\"отчёт\"}\n".as_bytes()).unwrap();
        assert_eq!(paths(&answers(&mut told, 1)[0]), ["отчёт.txt"]);

        for wrong in ["{", "[]", r#"{"id":4}"#, r#"{"id":4,"query":"x","limit":0}"#, r#"{"query":"x","sort":"y"}"#] {
            asks.write_all(format!("{wrong}\n").as_bytes()).unwrap();
            assert!(answers(&mut told, 1)[0].get("error").is_some(), "{wrong}");
        }
        drop(asks);
        running.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn says_when_nobody_answers() {
        let (mut asks, mut told, running) = started(r"\\.\pipe\issai-stream-nobody-here");
        asks.write_all(b"{\"id\":1,\"query\":\"x\"}\n").unwrap();
        let answer = answers(&mut told, 1).remove(0);
        assert!(answer.get("error").unwrap().as_str().unwrap().contains("not running"), "{}", answer.compact());
        drop(asks);
        running.join().unwrap();
    }
}
