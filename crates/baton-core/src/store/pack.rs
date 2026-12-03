use super::SideRepo;
use crate::error::{Error, Result};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LOOSE_WANTED: usize = 6_700;
const LOOSE_OVERDUE: usize = 16 * LOOSE_WANTED;
const PACKS_MAX: usize = 50;
const IDLE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(200);
const RETRY: Duration = Duration::from_secs(600);

/// Loose objects and packs in a repo. The loose count is git's own `gc.auto` estimate: the objects in
/// `objects/17`, times 256.
#[derive(Clone, Copy, Debug)]
pub struct PackLoad {
    pub loose: usize,
    pub packs: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct PackReport {
    pub before: PackLoad,
    pub after: PackLoad,
    pub consolidated: bool,
    pub took: Duration,
}

fn load(dir: &Path) -> PackLoad {
    let objects = dir.join("objects");
    let loose = std::fs::read_dir(objects.join("17")).map_or(0, |entries| {
        entries
            .filter_map(std::result::Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.len() == 38 && n.bytes().all(|b| b.is_ascii_hexdigit()))
            })
            .count()
            * 256
    });
    let packs = std::fs::read_dir(objects.join("pack")).map_or(0, |entries| {
        entries
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|e| e == "pack"))
            .count()
    });
    PackLoad { loose, packs }
}

fn remove_unfinished_packs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir.join("objects").join("pack")) else {
        return;
    };
    for entry in entries.filter_map(std::result::Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("tmp_") || name.starts_with(".tmp-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

struct Running {
    child: Child,
    said: Option<JoinHandle<String>>,
    before: PackLoad,
    consolidated: bool,
    started: Instant,
}

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl SideRepo {
    fn reopen(&mut self) -> Result<()> {
        self.repo =
            gix::open_opts(&self.dir, gix::open::Options::isolated()).map_err(Error::git)?;
        Ok(())
    }

    pub fn pack_load(&self) -> PackLoad {
        load(&self.dir)
    }

    fn start_pack(&mut self) -> Result<Option<Running>> {
        remove_unfinished_packs(&self.dir);
        let before = load(&self.dir);
        let consolidated = before.packs > PACKS_MAX;
        let mut command = Command::new("git");
        command.arg("--git-dir").arg(&self.dir).args([
            "-c",
            "repack.writeBitmaps=false",
            "-c",
            "pack.threads=2",
            "-c",
            "pack.windowMemory=128m",
            "repack",
            "-d",
            "-q",
        ]);
        if consolidated {
            command.args(["-a", "-k"]);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
            if consolidated {
                self.reopen()?;
            }
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Git(format!("starting git: {e}"))),
        };
        let said = child.stderr.take().map(|mut stderr| {
            std::thread::spawn(move || {
                let mut said = String::new();
                let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
                said
            })
        });
        let mut running = Running {
            child,
            said,
            before,
            consolidated,
            started: Instant::now(),
        };
        if cfg!(windows) && consolidated {
            let _ = running.child.wait();
        }
        Ok(Some(running))
    }

    fn end_pack(&mut self, running: &mut Running) -> Option<Result<PackReport>> {
        let status = match running.child.try_wait() {
            Ok(None) => return None,
            Ok(Some(status)) => status,
            Err(e) => return Some(Err(Error::Git(format!("waiting for git: {e}")))),
        };
        if let Err(e) = self.reopen() {
            return Some(Err(e));
        }
        let said = running
            .said
            .take()
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let said: String = said.trim().chars().take(400).collect();
            return Some(Err(Error::Git(format!("repack {status}: {said}"))));
        }
        Some(Ok(PackReport {
            before: running.before,
            after: load(&self.dir),
            consolidated: running.consolidated,
            took: running.started.elapsed(),
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Fine,
    Wanted,
    Overdue,
}

/// Decides when a writer thread packs its repo, and runs the pack as a separate `git repack` so the
/// writer keeps serving jobs meanwhile. A writer calls `wrote` after each job that stored objects, waits
/// for the next job with `wait`, calls `run` when the wait ends with nothing to do or `overdue` says so,
/// and calls `poll` before each job to learn when a pack has ended.
///
/// A pack takes the loose objects that a ref reaches into one new pack and removes their loose copies;
/// past 50 packs it rewrites everything into one, keeping unreachable objects. Nothing is ever pruned.
/// Objects written while it runs stay loose for the next pack. On Windows the rewrite into one blocks the
/// writer, since git cannot delete a pack the writer has mapped. Dropping the packer kills a running
/// pack; git then leaves a temporary file, which the next pack deletes, and every loose object in place.
pub struct Packer {
    state: State,
    residual: usize,
    blocked_until: Option<Instant>,
    held: bool,
    off: bool,
    running: Option<Running>,
}

impl Packer {
    /// A repo that is already loose gets packed the first time its writer is idle.
    pub fn start(repo: &SideRepo) -> Self {
        let mut packer = Self {
            state: State::Fine,
            residual: 0,
            blocked_until: None,
            held: false,
            off: false,
            running: None,
        };
        packer.wrote(repo);
        if packer.state == State::Overdue {
            packer.state = State::Wanted;
        }
        packer
    }

    /// Objects were stored that no ref reaches yet, so no pack starts until the next `wrote`.
    pub fn hold(&mut self) {
        self.held = true;
    }

    /// A job finished storing objects and moved the ref that reaches them.
    pub fn wrote(&mut self, repo: &SideRepo) {
        self.held = false;
        if self.off
            || self.running.is_some()
            || self
                .blocked_until
                .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        let PackLoad { loose, packs } = repo.pack_load();
        let loose = loose.saturating_sub(self.residual);
        self.state = if loose > LOOSE_OVERDUE {
            State::Overdue
        } else if loose > LOOSE_WANTED || packs > PACKS_MAX {
            State::Wanted
        } else {
            State::Fine
        };
    }

    /// How long to wait for a job before calling `run` or `poll`, or `None` to wait for as long as it takes.
    pub fn wait(&self) -> Option<Duration> {
        if self.running.is_some() {
            return Some(POLL);
        }
        (self.state != State::Fine && !self.held).then_some(IDLE)
    }

    pub fn overdue(&self) -> bool {
        self.running.is_none() && self.state == State::Overdue && !self.held
    }

    /// A pack is running.
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    /// Starts a pack unless one is running or none is wanted. The returned line is for the log.
    pub fn run(&mut self, repo: &mut SideRepo) -> Option<String> {
        if self.running.is_some() || self.state == State::Fine || self.held {
            return None;
        }
        self.state = State::Fine;
        match repo.start_pack() {
            Ok(Some(running)) => {
                self.running = Some(running);
                self.poll(repo)
            }
            Ok(None) => {
                self.off = true;
                Some(format!(
                    "git was not found, so {} stays loose",
                    repo.dir().display()
                ))
            }
            Err(e) => Some(self.failed(repo, &e)),
        }
    }

    /// Ends a pack that has finished. The returned line is for the log.
    pub fn poll(&mut self, repo: &mut SideRepo) -> Option<String> {
        let running = self.running.as_mut()?;
        let ended = repo.end_pack(running)?;
        self.running = None;
        let name = repo.dir().display().to_string();
        Some(match ended {
            Ok(report) => {
                self.residual = report.after.loose;
                format!(
                    "packed {name}: loose objects ~{} -> ~{}, packs {} -> {}{} in {} ms",
                    report.before.loose,
                    report.after.loose,
                    report.before.packs,
                    report.after.packs,
                    if report.consolidated {
                        " (all into one)"
                    } else {
                        ""
                    },
                    report.took.as_millis()
                )
            }
            Err(e) => self.failed(repo, &e),
        })
    }

    fn failed(&mut self, repo: &SideRepo, e: &Error) -> String {
        self.blocked_until = Some(Instant::now() + RETRY);
        format!(
            "packing {} failed, trying again in 10 minutes: {e}",
            repo.dir().display()
        )
    }
}
