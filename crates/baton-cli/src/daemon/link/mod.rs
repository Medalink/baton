//! The daemon's link to `baton serve`: one WebSocket for every project on this machine.
//!
//! Ownership: the link task owns the connection and everything about the server. Other threads reach it
//! only through `Link`, an unbounded queue of facts (a project exists, a thread moved), so a slow or
//! absent server never makes a writer or a hook wait.
//!
//! Nothing about what the server has is stored on this machine. After every connect the server's
//! `welcome` lists its heads, and what to push is whatever local refs say that the heads do not.

mod connect;
mod session;

use super::log::Log;
use super::writer::Writer;
use baton_core::{MachineId, ProjectKey, ServerConfig, ThreadId, clean_spill_dirs, new_spill_dir};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(3);
const TOO_LARGE_RETRY: Duration = Duration::from_secs(60);

pub type Projects = BTreeMap<ProjectKey, Writer>;

type Key = (ProjectKey, ThreadId);

pub enum Cmd {
    Project(ProjectKey, Writer),
    Dirty(ProjectKey, ThreadId),
}

/// The sending end, held by the daemon and by each project's writer.
#[derive(Clone)]
pub struct Link {
    tx: UnboundedSender<Cmd>,
}

impl Link {
    pub fn channel() -> (Self, UnboundedReceiver<Cmd>) {
        let (tx, rx) = unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn project(&self, project: &ProjectKey, writer: &Writer) {
        let _ = self.tx.send(Cmd::Project(project.clone(), writer.clone()));
    }

    pub fn dirty(&self, project: &ProjectKey, thread: &ThreadId) {
        let _ = self.tx.send(Cmd::Dirty(project.clone(), thread.clone()));
    }
}

pub enum End {
    Lost(String),
    Shutdown,
}

fn register(projects: &mut Projects, dirty: &mut BTreeSet<Key>, cmd: Cmd) {
    match cmd {
        Cmd::Project(key, writer) => {
            projects.insert(key, writer);
        }
        Cmd::Dirty(project, thread) => {
            dirty.insert((project, thread));
        }
    }
}

/// What one connection's session needs from the link task.
pub struct Handoff<'a> {
    pub machine: &'a MachineId,
    pub rx: &'a mut UnboundedReceiver<Cmd>,
    pub projects: &'a mut Projects,
    /// Turns recorded before the connection, pushed once their project's heads have arrived.
    pub dirty: BTreeSet<Key>,
    pub log: &'a Log,
    pub spill: Option<PathBuf>,
}

/// Runs until the daemon drops its `Link`. Without a `[server]` section it only drains the queue.
/// `spill_base` is where sessions write pooled objects too large for memory.
pub async fn run(
    mut rx: UnboundedReceiver<Cmd>,
    server: Option<ServerConfig>,
    machine: MachineId,
    log: Arc<Log>,
    spill_base: PathBuf,
) {
    let Some(server) = server else {
        while rx.recv().await.is_some() {}
        return;
    };
    clean_spill_dirs(&spill_base);
    log.line(&format!("sync: server {}", server.url.url()));
    let mut projects = Projects::new();
    let mut dirty = BTreeSet::new();
    let mut wait = FIRST_RETRY;
    let mut last_failure = String::new();
    loop {
        while let Ok(cmd) = rx.try_recv() {
            register(&mut projects, &mut dirty, cmd);
        }
        let started = Instant::now();
        let opened = tokio::time::timeout(CONNECT_TIMEOUT, connect::open(&server)).await;
        let spill = new_spill_dir(&spill_base, "link").ok();
        let end = match opened {
            Ok(Ok(ws)) => {
                session::run(
                    ws,
                    Handoff {
                        machine: &machine,
                        rx: &mut rx,
                        projects: &mut projects,
                        dirty: std::mem::take(&mut dirty),
                        log: &log,
                        spill: spill.clone(),
                    },
                )
                .await
            }
            Ok(Err(e)) => End::Lost(format!("{e:#}")),
            Err(_) => End::Lost("timed out connecting".into()),
        };
        if let Some(dir) = &spill {
            let _ = std::fs::remove_dir_all(dir);
        }
        let refused = matches!(&end, End::Lost(why) if why.contains("too_large"));
        match end {
            End::Shutdown => return,
            End::Lost(why) => {
                if why != last_failure {
                    log.line(&format!("sync: disconnected: {why}"));
                    last_failure = why;
                }
            }
        }
        if refused {
            wait = (wait * 4).min(TOO_LARGE_RETRY);
        } else {
            if started.elapsed() > LAST_RETRY {
                wait = FIRST_RETRY;
                last_failure.clear();
            }
            wait = (wait * 2).min(LAST_RETRY);
        }
        let pause = tokio::time::sleep(wait);
        tokio::pin!(pause);
        loop {
            tokio::select! {
                () = &mut pause => break,
                cmd = rx.recv() => match cmd {
                    Some(cmd) => register(&mut projects, &mut dirty, cmd),
                    None => return,
                },
            }
        }
    }
}
