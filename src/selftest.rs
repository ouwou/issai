//! End-to-end check against the real file system. Needs admin rights; works in its own temporary
//! folders and removes them.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use crate::appdata;
use crate::cli::{mb, usage};
use crate::engine::{Engine, Running};
use crate::history;
use crate::pipe::{Client, Server};
use crate::results::{Results, Sort};
use crate::verify::verify;

const IDLE: Duration = Duration::from_secs(10);
const BIG: u64 = 20 << 20;

struct Test {
    root: PathBuf,
    letter: char,
    failures: u32,
}

pub fn run() -> ExitCode {
    // Both on the same drive, so that the index belongs in the first.
    let dirs = appdata::secure_dir("selftest").and_then(|d| Ok((d, appdata::secure_dir("selftest-files")?)));
    let (store, root) = match dirs {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot create the index folder (is this an administrator terminal?): {e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(letter) = root.to_str().and_then(|s| s.chars().next()).map(|c| c.to_ascii_uppercase()) else {
        eprintln!("cannot tell which drive the test folder is on");
        return ExitCode::FAILURE;
    };
    let mut test = Test { root: root.clone(), letter, failures: 0 };
    let outcome = test.all(&store);
    if let Err(e) = &outcome {
        println!("FAIL  stopped early: {e}");
    }
    for dir in [&root, &store] {
        if let Err(e) = fs::remove_dir_all(dir) {
            println!("note: could not remove {}: {e}", dir.display());
        }
    }
    // Only goes if nothing else is stored there.
    let _ = store.parent().map(fs::remove_dir);
    if outcome.is_ok() && test.failures == 0 {
        println!("\nALL PASSED");
        ExitCode::SUCCESS
    } else {
        println!("\n{} FAILED", test.failures.max(1));
        ExitCode::FAILURE
    }
}

impl Test {
    fn start(&self, store: &Path) -> io::Result<Running> {
        let running = Engine::start(Some(store), Some(vec![self.letter]), |line| println!("      {line}"))?;
        running.wait_ready();
        if running.engine.volumes().is_empty() {
            return Err(io::Error::other("the volume was not indexed (is this an administrator terminal?)"));
        }
        Ok(running)
    }

    fn expect(&mut self, what: &str, ok: bool) {
        println!("{}  {what}", if ok { "PASS" } else { "FAIL" });
        self.failures += !ok as u32;
    }

    /// Compares the live index with the folder on disk.
    fn check(&mut self, running: &Running, what: &str) -> io::Result<()> {
        let start = Instant::now();
        running.sync(self.letter)?;
        let synced = start.elapsed();
        let volumes = running.engine.volumes();
        let live = volumes.first().ok_or_else(|| io::Error::other("volume disappeared"))?;
        let report = verify(&live.shared.state.read().unwrap(), &self.root, SystemTime::now())?;
        let clean = report.is_clean() && report.checked > 0;
        self.expect(&format!("{what}: {} items match, synced in {} ms", report.checked, synced.as_millis()), clean);
        if !clean || !report.wrong_dir_time.is_empty() {
            report.print();
        }
        Ok(())
    }

    fn hits(&self, running: &Running, text: &str) -> usize {
        let volumes: Vec<_> = running.engine.volumes().iter().map(|v| v.shared.clone()).collect();
        Results::search(volumes, text, Sort::Name, false).len()
    }

    /// As an open window asks, without waiting for the next poll.
    fn check_at_once(&mut self, running: &Running, tag: &str) -> io::Result<()> {
        let volumes = || -> Vec<_> { running.engine.volumes().iter().map(|v| v.shared.clone()).collect() };
        let mut slowest = Duration::ZERO;
        let mut all = true;
        for n in 0..5 {
            let mut open = Results::search(volumes(), &format!("{tag}-at-once"), Sort::Name, false);
            fs::write(self.root.join(format!("{tag}-at-once {n}.png")), "x")?;
            let start = Instant::now();
            running.engine.poll_now(Duration::from_secs(5));
            slowest = slowest.max(start.elapsed());
            all &= open.are_outdated(&volumes()) && self.hits(running, &format!("{tag}-at-once")) == n + 1;
        }
        self.expect(&format!("an open search notices new files, within {} ms", slowest.as_millis()), all);
        Ok(())
    }

    fn all(&mut self, store: &Path) -> io::Result<()> {
        let tag = format!("issaiuniq{}", std::process::id());
        println!("first scan");
        let running = self.start(store)?;

        self.create_files(&tag)?;
        self.check(&running, "new files and folders")?;
        self.modify_files(&tag)?;
        self.check(&running, "renames, moves, deletes, hard links, size changes")?;
        let found = self.hits(&running, &format!("{tag} маркер"));
        self.expect("search finds a new Cyrillic name, ignoring case", found == 1);
        let gone = self.hits(&running, &format!("{tag}-deleted"));
        self.expect("search no longer finds a deleted file", gone == 0);
        self.check_at_once(&running, &tag)?;
        fs::File::create(self.root.join("big.bin"))?.set_len(BIG)?;
        self.expect_history(&running, "the history has a new big file")?;

        println!("waiting for folder dates to settle");
        std::thread::sleep(Duration::from_secs(8));
        running.sync(self.letter)?;
        {
            let volumes = running.engine.volumes();
            let state = volumes[0].shared.state.read().unwrap();
            let report = verify(&state, &self.root, SystemTime::now())?;
            let settled = report.is_clean() && report.wrong_dir_time.is_empty();
            if !settled {
                report.print();
            }
            self.expect("folder dates match too", settled);
        }

        let name = format!(r"\\.\pipe\issai-selftest-{}", std::process::id());
        let server = Server::start(&name, running.engine.catalog())?;
        let mut client = Client::connect(&name)?;
        let found = client.search(&format!("{tag} маркер"))?;
        let rows = client.rows(0, 10)?;
        let want = self.root.to_string_lossy().into_owned();
        self.expect(
            "search through the service pipe",
            found.count == 1 && rows.len() == 1 && rows[0].folder == want.as_bytes(),
        );
        drop(client);
        drop(server);

        println!("idle for {} s", IDLE.as_secs());
        let before = usage().cpu;
        std::thread::sleep(IDLE);
        let u = usage();
        println!(
            "      CPU {:.1} ms per second; private memory {:.1} MB, working set {:.1} MB",
            (u.cpu - before) * 1e3 / IDLE.as_secs_f64(),
            mb(u.private),
            mb(u.working_set),
        );

        println!("clean restart, with changes made while stopped");
        running.stop(true);
        self.churn("stopped")?;
        let running = self.start(store)?;
        self.expect_resumed(&running);
        self.check(&running, "changes made while stopped")?;
        self.expect_history(&running, "the history is kept")?;

        println!("crash, with changes before and after it");
        self.churn("before-crash")?;
        running.sync(self.letter)?;
        running.stop(false);
        self.churn("after-crash")?;
        let running = self.start(store)?;
        self.expect_resumed(&running);
        self.check(&running, "changes around a crash")?;
        self.expect_history(&running, "the history counts nothing twice after a crash")?;

        println!("compaction");
        let start = Instant::now();
        for live in running.engine.volumes() {
            running.engine.compact(&live)?;
        }
        println!("      took {:.2} s", start.elapsed().as_secs_f64());
        self.check(&running, "after compaction")?;
        self.churn("compacted")?;
        self.check(&running, "changes after compaction")?;
        running.stop(true);
        let running = self.start(store)?;
        self.expect_resumed(&running);
        self.check(&running, "restart after compaction")?;
        self.expect_history(&running, "the history survives compaction")?;
        running.stop(false);
        Ok(())
    }

    /// A big file is known by name, with exactly its size, however often issai was restarted.
    fn expect_history(&mut self, running: &Running, what: &str) -> io::Result<()> {
        running.sync(self.letter)?;
        let volumes: Vec<_> = running.engine.volumes().iter().map(|v| v.shared.clone()).collect();
        let start = Instant::now();
        let report = history::report(&volumes, &self.root.to_string_lossy(), 0, u32::MAX, 500);
        let report = report.map_err(io::Error::other)?;
        let took = start.elapsed();
        let big = report.items.iter().find(|i| i.path.ends_with("big.bin"));
        let grown = big.map_or(0, |i| i.change.grown);
        self.expect(&format!("{what}, told in {:.1} ms", took.as_secs_f64() * 1e3), grown == BIG);
        if grown != BIG {
            println!("{}", report.describe("the test folder", 0, u32::MAX, history::now(), history::offset()));
        }
        Ok(())
    }

    fn expect_resumed(&mut self, running: &Running) {
        let resumed = running.engine.volumes().iter().all(|v| v.origin.starts_with("resumed"));
        self.expect("resumed from the saved index without a scan", resumed);
    }

    fn create_files(&self, tag: &str) -> io::Result<()> {
        for d in 0..20 {
            let dir = self.root.join(format!("папка {d}")).join("nested");
            fs::create_dir_all(&dir)?;
            for f in 0..100 {
                fs::write(dir.join(format!("file {f}.txt")), vec![b'x'; f * 37])?;
            }
        }
        fs::write(self.root.join(format!("{tag}-МАРКЕР.txt")), "x")?;
        fs::write(self.root.join(format!("{tag}-deleted.txt")), "x")
    }

    fn modify_files(&self, tag: &str) -> io::Result<()> {
        let dir = |d: usize| self.root.join(format!("папка {d}"));
        let file = |d: usize, f: usize| dir(d).join("nested").join(format!("file {f}.txt"));
        fs::remove_file(self.root.join(format!("{tag}-deleted.txt")))?;
        for f in 0..50 {
            fs::rename(file(0, f), file(0, f).with_extension("renamed"))?;
            fs::remove_file(file(1, f))?;
            // Case-only rename, and a rename that replaces an existing file.
            fs::rename(file(2, f), dir(2).join("nested").join(format!("FILE {f}.TXT")))?;
            fs::rename(file(3, f), file(3, f + 50))?;
        }
        fs::rename(dir(4), self.root.join("renamed folder"))?;
        fs::rename(dir(5), dir(6).join("moved inside"))?;
        fs::remove_dir_all(dir(7))?;
        // A folder replaced by a file of the same name, and the reverse.
        fs::remove_dir_all(dir(8))?;
        fs::write(dir(8), "now a file")?;
        fs::remove_file(file(9, 0))?;
        fs::create_dir(file(9, 0))?;
        for f in 0..50 {
            let mut h = OpenOptions::new().append(true).open(file(10, f))?;
            h.write_all(&[b'y'; 5000])?;
            OpenOptions::new().write(true).open(file(11, f))?.set_len(3)?;
            OpenOptions::new()
                .write(true)
                .open(file(12, f))?
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000 + f as u64))?;
        }
        // A sparse file over 4 GiB.
        OpenOptions::new().write(true).open(file(13, 0)).and_then(|f| {
            make_sparse(&f)?;
            f.set_len(5 << 30)
        })?;
        // A few links fit the file's record; many long ones spill into extension records.
        for (f, links, pad) in [(1, 3, 10), (2, 12, 120), (3, 80, 180)] {
            for n in 0..links {
                fs::hard_link(file(13, f), dir(14).join(format!("link {f} {n} {}", "z".repeat(pad))))?;
            }
        }
        for n in 0..6 {
            fs::remove_file(dir(14).join(format!("link 2 {n} {}", "z".repeat(120))))?;
        }
        fs::remove_file(file(13, 1))
    }

    /// A smaller set of changes that is different every time.
    fn churn(&self, label: &str) -> io::Result<()> {
        let dir = self.root.join(format!("churn {label}"));
        fs::create_dir(&dir)?;
        for f in 0..300 {
            fs::write(dir.join(format!("{label} {f}")), vec![b'c'; f])?;
        }
        for f in 0..100 {
            fs::remove_file(dir.join(format!("{label} {f}")))?;
            fs::rename(dir.join(format!("{label} {}", f + 100)), dir.join(format!("renamed {f}")))?;
        }
        fs::rename(&dir, self.root.join(format!("churned {label}")))
    }
}

fn make_sparse(file: &fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut got = 0;
    let ok = unsafe {
        DeviceIoControl(file.as_raw_handle(), FSCTL_SET_SPARSE, null(), 0, null_mut(), 0, &mut got, null_mut())
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}
