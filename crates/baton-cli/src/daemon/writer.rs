//! The only owner of a project's side repo. Every object and ref write for the project goes through
//! this thread, one job at a time, which is what the loose-write measurements require. The link to the
//! server reads and stores through it too, so a followed turn and a local turn never write at once.

use super::link::Link;
use super::log::Log;
use baton_core::{
    BlobPayload, Error, MachineId, Oid, Packer, Pool, ProjectKey, Result, SideRepo, StageTimes,
    Stored, ThreadId, TipMove, TreeEdit, TreeId, TurnDraft, TurnId, TurnRecord, TurnVerdict,
    UnixMillis, Verdict, plan_ingest, store_ingest,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const COMPARED_BASES: usize = 8;

type Reply<T> = oneshot::Sender<Result<T>>;

/// A thread's local ref and the machine that made its tip.
#[derive(Clone, Debug)]
pub struct Tip {
    pub thread: ThreadId,
    pub tip: TurnId,
    pub owner: MachineId,
}

/// The first batch of objects of a push, and the ids still to read.
pub struct Outgoing {
    pub tip: TurnId,
    pub objects: Stored,
    pub rest: Vec<Oid>,
}

/// What became of the turns another machine moved.
pub enum Landed {
    Moved(Box<TurnRecord>, Vec<Oid>),
    Current,
    Missing(Vec<Oid>),
    Rejected(String),
}

enum Job {
    HasTree(TreeId, SyncSender<bool>),
    Apply {
        base: TreeId,
        blobs: Vec<BlobPayload>,
        edits: Vec<TreeEdit>,
        reply: SyncSender<Result<(TreeId, Duration)>>,
    },
    Commit {
        tree: TreeId,
        draft: TurnDraft,
        at: UnixMillis,
        reply: SyncSender<Result<(TurnRecord, StageTimes)>>,
    },
    StoreVerdict {
        turn: TurnId,
        verdict: Box<TurnVerdict>,
        source: &'static str,
        reply: SyncSender<Result<()>>,
    },
    Tips(Reply<Vec<Tip>>),
    Outgoing {
        thread: ThreadId,
        known: Option<TurnId>,
        bases: Vec<TurnId>,
        budget: usize,
        reply: Reply<Option<Outgoing>>,
    },
    Read(Vec<Oid>, usize, Reply<(Stored, usize)>),
    Ingest {
        thread: ThreadId,
        new: TurnId,
        pool: Pool,
        reply: Reply<Landed>,
    },
}

#[derive(Clone)]
pub struct Writer {
    /// Turn commits, pushes and reads; always served before `slow`.
    fast: crossbeam_channel::Sender<Job>,
    /// The follow ingest backlog, which a big download fills for a long time.
    slow: crossbeam_channel::Sender<Job>,
}

fn gone() -> Error {
    Error::Refused("the side repo writer has stopped".into())
}

impl Writer {
    /// Starts the writer thread and returns once the repo is open (or has failed to open). After each
    /// turn it commits, it tells `link` which thread moved.
    pub fn spawn(dir: PathBuf, project: ProjectKey, link: Link, log: Arc<Log>) -> Result<Self> {
        let (fast_tx, fast_rx) = crossbeam_channel::unbounded::<Job>();
        let (slow_tx, slow_rx) = crossbeam_channel::unbounded::<Job>();
        let (ready_tx, ready_rx) = sync_channel(1);
        std::thread::Builder::new()
            .name("baton-writer".into())
            .spawn(move || {
                let mut repo = match SideRepo::open_or_init(&dir) {
                    Ok(repo) => {
                        let _ = ready_tx.send(Ok(()));
                        repo
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut packer = Packer::start(&repo);
                loop {
                    if let Some(line) = packer.poll(&mut repo) {
                        log.line(&line);
                    }
                    if packer.overdue()
                        && let Some(line) = packer.run(&mut repo)
                    {
                        log.line(&line);
                    }
                    let job = crossbeam_channel::select! {
                        recv(fast_rx) -> job => match job {
                            Ok(job) => job,
                            Err(_) => return,
                        },
                        recv(slow_rx) -> job => match job {
                            Ok(job) => job,
                            Err(_) => return,
                        },
                        default(packer.wait().unwrap_or(Duration::from_secs(3600))) => {
                            if let Some(line) = packer.run(&mut repo) {
                                log.line(&line);
                            }
                            continue;
                        }
                    };
                    let stored = matches!(
                        job,
                        Job::Commit { .. } | Job::StoreVerdict { .. } | Job::Ingest { .. }
                    );
                    if matches!(job, Job::Apply { .. }) {
                        packer.hold();
                    }
                    match job {
                        Job::HasTree(tree, reply) => {
                            let _ = reply.send(repo.has_tree(tree));
                        }
                        Job::Apply {
                            base,
                            blobs,
                            edits,
                            reply,
                        } => {
                            let started = Instant::now();
                            let result = repo
                                .write_blobs(&blobs)
                                .and_then(|()| repo.edit_tree(base, &edits))
                                .map(|tree| (tree, started.elapsed()));
                            let _ = reply.send(result);
                        }
                        Job::Commit {
                            tree,
                            draft,
                            at,
                            reply,
                        } => {
                            let committed = repo.commit_turn(tree, &draft, at);
                            if committed.is_ok() {
                                link.dirty(&project, &draft.thread);
                            }
                            let _ = reply.send(committed);
                        }
                        Job::StoreVerdict {
                            turn,
                            verdict,
                            source,
                            reply,
                        } => {
                            let _ = reply.send(repo.store_verdict(turn, &verdict, source));
                        }
                        Job::Tips(reply) => {
                            let _ = reply.send(tips(&repo));
                        }
                        Job::Outgoing {
                            thread,
                            known,
                            bases,
                            budget,
                            reply,
                        } => {
                            let _ = reply.send(outgoing(&repo, &thread, known, &bases, budget));
                        }
                        Job::Read(ids, budget, reply) => {
                            let _ = reply.send(repo.read_batch(&ids, budget));
                        }
                        Job::Ingest {
                            thread,
                            new,
                            pool,
                            reply,
                        } => {
                            let _ = reply.send(ingest(&repo, &thread, new, &pool));
                        }
                    }
                    if stored {
                        packer.wrote(&repo);
                    }
                }
            })
            .map_err(|e| Error::Refused(format!("starting the writer thread: {e}")))?;
        ready_rx.recv().map_err(|_| gone())??;
        Ok(Self {
            fast: fast_tx,
            slow: slow_tx,
        })
    }

    pub fn has_tree(&self, tree: TreeId) -> bool {
        let (reply, answer) = sync_channel(1);
        self.fast.send(Job::HasTree(tree, reply)).is_ok() && answer.recv().unwrap_or(false)
    }

    /// Stores `blobs`, applies `edits` to `base`, and returns the new tree and how long that took.
    pub fn apply(
        &self,
        base: TreeId,
        blobs: Vec<BlobPayload>,
        edits: Vec<TreeEdit>,
    ) -> Result<(TreeId, Duration)> {
        let (reply, answer) = sync_channel(1);
        self.fast
            .send(Job::Apply {
                base,
                blobs,
                edits,
                reply,
            })
            .map_err(|_| gone())?;
        answer.recv().map_err(|_| gone())?
    }

    pub fn commit(
        &self,
        tree: TreeId,
        draft: TurnDraft,
        at: UnixMillis,
    ) -> Result<(TurnRecord, StageTimes)> {
        let (reply, answer) = sync_channel(1);
        self.fast
            .send(Job::Commit {
                tree,
                draft,
                at,
                reply,
            })
            .map_err(|_| gone())?;
        answer.recv().map_err(|_| gone())?
    }

    /// Stores the verdict for a committed turn. It goes through the writer like every other write to the
    /// side repo, so a verdict never races a turn.
    pub fn store_verdict(
        &self,
        turn: TurnId,
        verdict: TurnVerdict,
        source: &'static str,
    ) -> Result<()> {
        let (reply, answer) = sync_channel(1);
        self.fast
            .send(Job::StoreVerdict {
                turn,
                verdict: Box::new(verdict),
                source,
                reply,
            })
            .map_err(|_| gone())?;
        answer.recv().map_err(|_| gone())?
    }

    async fn ask<T>(&self, job: impl FnOnce(Reply<T>) -> Job) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        self.fast.send(job(reply)).map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }

    async fn ask_slow<T>(&self, job: impl FnOnce(Reply<T>) -> Job) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        self.slow.send(job(reply)).map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }

    pub async fn tips(&self) -> Result<Vec<Tip>> {
        self.ask(Job::Tips).await
    }

    /// The objects of the turns after `known` up to the thread's tip, or `None` when there are none.
    /// `bases` are turns the receiver holds; a thread's first turn is compared with the newest ones this
    /// repo has that it differs from least, so a new thread sends only what differs from its siblings.
    pub async fn outgoing(
        &self,
        thread: ThreadId,
        known: Option<TurnId>,
        bases: Vec<TurnId>,
        budget: usize,
    ) -> Result<Option<Outgoing>> {
        self.ask(|reply| Job::Outgoing {
            thread,
            known,
            bases,
            budget,
            reply,
        })
        .await
    }

    pub async fn read(&self, ids: Vec<Oid>, budget: usize) -> Result<(Stored, usize)> {
        self.ask(|reply| Job::Read(ids, budget, reply)).await
    }

    pub async fn ingest(&self, thread: ThreadId, new: TurnId, pool: Pool) -> Result<Landed> {
        self.ask_slow(|reply| Job::Ingest {
            thread,
            new,
            pool,
            reply,
        })
        .await
    }
}

fn tips(repo: &SideRepo) -> Result<Vec<Tip>> {
    let mut out = Vec::new();
    for (thread, tip) in repo.tips()? {
        if let Ok(record) = repo.read_turn(tip) {
            out.push(Tip {
                thread,
                tip,
                owner: record.turn.draft.machine,
            });
        }
    }
    Ok(out)
}

fn closest_base(repo: &SideRepo, tip: TurnId, bases: &[TurnId]) -> Option<TreeId> {
    let mut held: Vec<TurnRecord> = bases
        .iter()
        .filter_map(|turn| repo.read_turn(*turn).ok())
        .collect();
    if held.is_empty() {
        return None;
    }
    let mut first = repo.read_turn(tip).ok()?;
    while let Some(parent) = first.parent {
        first = repo.read_turn(parent).ok()?;
    }
    if let Some(same) = held.iter().find(|record| record.tree == first.tree) {
        return Some(same.tree);
    }
    held.sort_by_key(|record| std::cmp::Reverse(record.at));
    let mut seen = HashSet::new();
    held.retain(|record| seen.insert(record.tree));
    held.truncate(COMPARED_BASES);
    let mut closest = None;
    for base in held {
        let Ok(cost) = repo.objects_beyond(first.tree, base.tree) else {
            continue;
        };
        if closest.is_none_or(|(least, _)| cost < least) {
            closest = Some((cost, base.tree));
        }
        if cost == 0 {
            break;
        }
    }
    closest.map(|(_, tree)| tree)
}

fn outgoing(
    repo: &SideRepo,
    thread: &ThreadId,
    known: Option<TurnId>,
    bases: &[TurnId],
    budget: usize,
) -> Result<Option<Outgoing>> {
    let Some(tip) = repo.tip(thread)? else {
        return Ok(None);
    };
    if Some(tip) == known {
        return Ok(None);
    }
    let base_tree = closest_base(repo, tip, bases);
    let ids: Vec<Oid> = repo
        .turn_objects(tip, known, base_tree)?
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    let (objects, used) = repo.read_batch(&ids, budget)?;
    Ok(Some(Outgoing {
        tip,
        objects,
        rest: ids[used..].to_vec(),
    }))
}

fn ingest(repo: &SideRepo, thread: &ThreadId, new: TurnId, pool: &Pool) -> Result<Landed> {
    let local = repo.tip(thread)?;
    if local == Some(new) {
        return Ok(Landed::Current);
    }
    let intake = match plan_ingest(repo, pool, new, local)? {
        Verdict::Missing(ids) => return Ok(Landed::Missing(ids)),
        Verdict::Invalid(why) => return Ok(Landed::Rejected(why)),
        Verdict::Ready(intake) => intake,
    };
    if intake.chain.iter().any(|r| &r.turn.draft.thread != thread) {
        return Ok(Landed::Rejected(format!(
            "a turn in {} belongs to another thread",
            new.short()
        )));
    }
    store_ingest(repo, pool, &intake)?;
    match repo.move_tip(thread, local, new)? {
        TipMove::Stale(_) => Ok(Landed::Rejected(format!(
            "{thread} moved while {} was being stored",
            new.short()
        ))),
        TipMove::Moved => {
            let stored = intake
                .write
                .into_iter()
                .map(|(_, id)| id)
                .filter(|id| repo.has_object(*id))
                .collect();
            let record = intake
                .chain
                .into_iter()
                .next_back()
                .expect("a new tip has at least one turn");
            Ok(Landed::Moved(Box::new(record), stored))
        }
    }
}
