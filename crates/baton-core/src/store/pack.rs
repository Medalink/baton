use super::SideRepo;
use crate::error::{Error, IoContext, Result};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const LOOSE_WANTED: usize = 6_700;
const LOOSE_OVERDUE: usize = 16 * LOOSE_WANTED;
const PACKS_MAX: usize = 50;
const IDLE: Duration = Duration::from_secs(5);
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

impl SideRepo {
    fn reopen(&mut self) -> Result<()> {
        self.repo =
            gix::open_opts(&self.dir, gix::open::Options::isolated()).map_err(Error::git)?;
        Ok(())
    }

    pub fn pack_load(&self) -> PackLoad {
        load(&self.dir)
    }

    /// Packs the loose objects that a ref reaches into one new pack and removes the loose copies. Past
    /// 50 packs it rewrites everything into one, keeping unreachable objects. Nothing is ever pruned.
    /// `Ok(None)` means there is no `git` to run.
    pub fn pack(&mut self) -> Result<Option<PackReport>> {
        let started = Instant::now();
        let before = load(&self.dir);
        let consolidated = before.packs > PACKS_MAX;
        if consolidated {
            self.reopen()?;
        }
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
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let output = command.output();
        self.reopen()?;
        let output = match output {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).ctx(|| "starting git".into()),
        };
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let said: String = said.trim().chars().take(400).collect();
            return Err(Error::Git(format!("repack {}: {said}", output.status)));
        }
        Ok(Some(PackReport {
            before,
            after: load(&self.dir),
            consolidated,
            took: started.elapsed(),
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Fine,
    Wanted,
    Overdue,
}

/// Decides when a writer thread packs its repo. A writer calls `wrote` after each job that stored
/// objects, waits for the next job with `wait`, and runs `run` when the wait ends with nothing to do or
/// `overdue` says so.
pub struct Packer {
    state: State,
    residual: usize,
    blocked_until: Option<Instant>,
    held: bool,
    off: bool,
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
        };
        packer.wrote(repo);
        if packer.state == State::Overdue {
            packer.state = State::Wanted;
        }
        packer
    }

    /// Objects were stored that no ref reaches yet, so packing waits for the next `wrote`.
    pub fn hold(&mut self) {
        self.held = true;
    }

    /// A job finished storing objects and moved the ref that reaches them.
    pub fn wrote(&mut self, repo: &SideRepo) {
        self.held = false;
        if self.off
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

    /// How long to wait for a job before packing, or `None` to wait for as long as it takes.
    pub fn wait(&self) -> Option<Duration> {
        (self.state != State::Fine && !self.held).then_some(IDLE)
    }

    pub fn overdue(&self) -> bool {
        self.state == State::Overdue && !self.held
    }

    /// Packs now. The returned line is for the log.
    pub fn run(&mut self, repo: &mut SideRepo) -> String {
        self.state = State::Fine;
        let name = repo.dir().display().to_string();
        match repo.pack() {
            Ok(Some(report)) => {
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
            Ok(None) => {
                self.off = true;
                format!("git was not found, so {name} stays loose")
            }
            Err(e) => {
                self.blocked_until = Some(Instant::now() + RETRY);
                format!("packing {name} failed, trying again in 10 minutes: {e}")
            }
        }
    }
}
