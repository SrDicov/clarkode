//! Model-based test of the `clarkode` session CLI, served as a tear Rust host.
//!
//! The app under test is the real binary (`CLARKODE_BIN`, default
//! `../target/debug/clarkode`): each action runs it in a fresh temp dir, so the
//! model observes real filesystem effects, real flock checks and real exit
//! codes. The oracle tracks which sessions should exist and which are locked.
//!
//! `--plant-bug` turns on `remove-locked`: after a failed `sessions rm` the
//! host deletes the directory anyway, which the oracle must catch.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tear_host::{
    expect_eq, serve_tests, Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World,
};

const BUG: &str = "remove-locked";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Act {
    Create(String),
    Lock(String),
    Unlock(String),
    Remove(String),
    List,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Ok,
    Text(String),
    Err(String),
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Snap {
    dirs: Vec<String>,
}

/// Oracle: what the filesystem must contain after the actions so far.
#[derive(Clone, Debug, Default, Serialize)]
pub struct St {
    alive: BTreeSet<String>,
    locked: BTreeSet<String>,
    created: usize,
}

pub struct CliApp {
    cwd: PathBuf,
    bin: PathBuf,
    locks: BTreeMap<String, File>,
}

impl CliApp {
    fn root(&self) -> PathBuf {
        self.cwd.join(".clarkode/sessions")
    }

    fn dirs(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.root())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    fn run(&self, args: &[&str]) -> Reply {
        let out = Command::new(&self.bin)
            .args(args)
            .current_dir(&self.cwd)
            .output()
            .unwrap_or_else(|e| panic!("cannot run {}: {e}", self.bin.display()));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if args.first() == Some(&"sessions") && args.len() == 1 {
            Reply::Text(text)
        } else if out.status.success() {
            Reply::Ok
        } else {
            Reply::Err(text)
        }
    }
}

pub struct CliHost;

impl Host for CliHost {
    type App = CliApp;
    type Action = Act;
    type Reply = Reply;
    type Snap = Snap;

    fn open(&self, _ctx: &HostCtx) -> Result<CliApp, Failure> {
        let bin = std::env::var("CLARKODE_BIN").unwrap_or_else(|_| "../target/debug/clarkode".into());
        let bin = std::path::absolute(&bin).unwrap_or_else(|_| PathBuf::from(bin));
        if !bin.is_file() {
            return Err(Failure::assert(
                "clarkode-bin",
                format!("{} is not a file; build it or set CLARKODE_BIN", bin.display()),
            ));
        }
        let cwd = std::env::temp_dir().join(format!(
            "clarkode-tear-mbt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).map_err(|e| Failure::assert("temp-dir", e.to_string()))?;
        Ok(CliApp {
            cwd,
            bin,
            locks: BTreeMap::new(),
        })
    }

    fn act(&self, app: &mut CliApp, action: Act, ctx: &HostCtx) -> Result<Reply, Failure> {
        match action {
            Act::Create(name) => {
                let dir = app.root().join(&name);
                std::fs::create_dir_all(&dir)
                    .map_err(|e| Failure::assert("create", e.to_string()))?;
                Ok(Reply::Ok)
            }
            Act::Lock(name) => {
                let path = app.root().join(&name).join(".lock");
                let Ok(f) = File::options().create(true).write(true).truncate(false).open(&path)
                else {
                    return Ok(Reply::Err(format!("cannot open {}", path.display())));
                };
                // SAFETY: f is an open descriptor owned here; flock needs only that.
                if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                    return Ok(Reply::Err("lock held".into()));
                }
                app.locks.insert(name, f);
                Ok(Reply::Ok)
            }
            Act::Unlock(name) => {
                app.locks.remove(&name);
                Ok(Reply::Ok)
            }
            Act::Remove(name) => {
                let reply = app.run(&["sessions", "rm", &name]);
                if ctx.bug.as_deref() == Some(BUG) {
                    // Planted bug: the lock must protect the directory.
                    let _ = std::fs::remove_dir_all(app.root().join(&name));
                }
                Ok(reply)
            }
            Act::List => Ok(app.run(&["sessions"])),
        }
    }

    fn observe(&self, app: &CliApp, _ctx: &HostCtx) -> Option<Snap> {
        Some(Snap { dirs: app.dirs() })
    }
}

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct SessionAdmin;

impl Test for SessionAdmin {
    type State = St;
    type Action = Act;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "session-admin".to_owned(),
            description: Some(
                "clarkode sessions: create, lock, unlock, remove, list".to_owned(),
            ),
            max_steps: Some(14),
            bug: Some(BUG.to_owned()),
            services: None,
            hosts: vec!["cli".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("cli", CliHost)
    }

    fn state(&self) -> St {
        St::default()
    }

    fn choices(&self, w: &World<'_, St>) -> Vec<Choice<Act>> {
        let s: &St = w.state;
        let mut c = Vec::new();
        if s.created < 6 {
            c.push(Choice::exact(Act::Create(format!("s{}", s.created))).weight(2));
        }
        for n in &s.alive {
            c.push(Choice::exact(Act::Remove(n.clone())).weight(2));
            if s.locked.contains(n) {
                c.push(Choice::exact(Act::Unlock(n.clone())));
                c.push(Choice::exact(Act::Remove(n.clone())).weight(3));
            } else {
                c.push(Choice::exact(Act::Lock(n.clone())));
            }
        }
        // Error path: removing something that was never created.
        c.push(Choice::exact(Act::Remove("ghost".to_owned())));
        c.push(Choice::exact(Act::List));
        c
    }

    fn act(&self, w: &mut World<'_, St>, action: Act) -> Result<(), Failure> {
        match &action {
            Act::Create(n) => {
                w.state.created += 1;
                w.state.alive.insert(n.clone());
            }
            _ => {}
        }
        w.send("cli", action);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, St>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        let action: Act = sent.decode()?;
        let r: Reply = serde_json::from_value(reply)
            .map_err(|e| Failure::assert("reply", format!("bad reply: {e}")))?;
        match (&action, r) {
            (Act::Create(_), Reply::Ok) => {}
            (Act::Unlock(n), Reply::Ok) => {
                w.state.locked.remove(n);
            }
            (Act::Lock(n), Reply::Ok) => {
                w.state.locked.insert(n.clone());
            }
            (Act::Lock(_), Reply::Err(_)) => {}
            (Act::Remove(n), Reply::Ok) => {
                expect_eq!("remove-unlocked", w.state.locked.contains(n), false);
                w.state.alive.remove(n);
            }
            (Act::Remove(n), Reply::Err(out)) => {
                let should_fail = w.state.locked.contains(n) || !w.state.alive.contains(n);
                if !should_fail {
                    return Err(Failure::assert(
                        "remove-unlocked",
                        format!("rm {n} failed but it was free: {out}"),
                    ));
                }
            }
            (Act::List, Reply::Text(out)) => {
                for n in &w.state.alive {
                    if !out.contains(n.as_str()) {
                        return Err(Failure::assert("list-missing", format!("{n} not in {out}")));
                    }
                }
                for n in &w.state.locked {
                    if !out.contains(&format!("{n} [locked]")) {
                        return Err(Failure::assert("list-locked", format!("{n} not locked in {out}")));
                    }
                }
            }
            (a, r) => {
                return Err(Failure::assert(
                    "shape",
                    format!("unexpected reply {r:?} for {a:?}"),
                ));
            }
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, St>) -> Result<(), Failure> {
        let app = w.app::<CliApp>("cli");
        let dirs = app.dirs();
        let alive: Vec<String> = w.state.alive.iter().cloned().collect();
        expect_eq!("sessions-on-disk", dirs, alive);
        Ok(())
    }
}

fn main() {
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = vec![Box::new(SessionAdmin)];
    if let Err(err) = serve_tests(tests) {
        eprintln!("clarkode tear host error: {err}");
        std::process::exit(1);
    }
}
