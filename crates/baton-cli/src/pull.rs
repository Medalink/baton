//! `baton pull` and `baton follow`: bringing a thread another machine recorded into a worktree here.

use crate::commands::{describe, open_here};
use anyhow::{Context, Result, anyhow, bail};
use baton_core::{
    Applied, Dirs, Guard, SideRepo, ThreadId, TreeId, TurnId, TurnRecord, apply_tree, simplified,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(50);
const SHOWN_REFUSALS: usize = 20;

pub fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn report(applied: &Applied) {
    println!(
        "  wrote {} files, removed {}, {} already matched",
        applied.written, applied.removed, applied.same
    );
    for refusal in applied.refused.iter().take(SHOWN_REFUSALS) {
        println!("  kept {}: {}", refusal.path, refusal.reason);
    }
    if applied.refused.len() > SHOWN_REFUSALS {
        println!(
            "  ... and {} more kept",
            applied.refused.len() - SHOWN_REFUSALS
        );
    }
}

/// How a directory is named in `pulled.json`: its resolved path, folded where the file system folds case.
fn pulled_key(dir: &Path) -> Result<String> {
    let resolved =
        std::fs::canonicalize(dir).with_context(|| format!("resolving {}", dir.display()))?;
    let text = simplified(&resolved).to_string_lossy().into_owned();
    Ok(if cfg!(any(windows, target_os = "macos")) {
        text.to_lowercase()
    } else {
        text
    })
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum PulledFile {
    TreeByDir(BTreeMap<String, Option<String>>),
    DirsOnly(Vec<String>),
}

enum Held {
    NotPulled,
    Unknown,
    Tree(TreeId),
}

struct Pulled(BTreeMap<String, Option<TreeId>>);

impl Pulled {
    fn load(dirs: &Dirs) -> Self {
        let file = std::fs::read(dirs.pulled_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Self(match file {
            Some(PulledFile::TreeByDir(map)) => map
                .into_iter()
                .map(|(dir, tree)| (dir, tree.and_then(|t| TreeId::parse(&t).ok())))
                .collect(),
            Some(PulledFile::DirsOnly(list)) => list.into_iter().map(|dir| (dir, None)).collect(),
            None => BTreeMap::new(),
        })
    }

    fn held(&self, dir: &Path) -> Held {
        let Ok(key) = pulled_key(dir) else {
            return Held::NotPulled;
        };
        match self.0.get(&key) {
            None => Held::NotPulled,
            Some(None) => Held::Unknown,
            Some(Some(tree)) => Held::Tree(*tree),
        }
    }

    fn save(dirs: &Dirs, dir: &Path, tree: Option<TreeId>) -> Result<()> {
        let key = pulled_key(dir)?;
        let file = dirs.pulled_file();
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let lock_path = file.with_extension("json.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;
        let mut pulled = Self::load(dirs);
        pulled.0.insert(key, tree);
        let map: BTreeMap<&String, Option<String>> = pulled
            .0
            .iter()
            .map(|(dir, tree)| (dir, tree.map(|t| t.to_string())))
            .collect();
        let temp = file.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&temp, serde_json::to_vec(&map)?)
            .with_context(|| format!("writing {}", temp.display()))?;
        std::fs::rename(&temp, &file).with_context(|| format!("replacing {}", file.display()))
    }
}

fn thread_tip(side: &SideRepo, thread: &ThreadId) -> Result<TurnRecord> {
    let tip = side
        .tip(thread)
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| {
            anyhow!("this machine has no turns of {thread}; `baton log` lists the threads it has")
        })?;
    side.read_turn(tip).map_err(|e| anyhow!("{e}"))
}

fn commit_of(root: &Path, rev: &str) -> Option<String> {
    let out = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .ok()?;
    Some(String::from_utf8_lossy(&out).trim().to_owned())
}

fn rev_parse_path(root: &Path, what: &str) -> Result<PathBuf> {
    let out = git(root, &["rev-parse", "--path-format=absolute", what])?;
    let path = PathBuf::from(String::from_utf8_lossy(&out).trim());
    std::fs::canonicalize(&path).with_context(|| format!("resolving {}", path.display()))
}

fn ensure_linked_worktree_of(root: &Path, dir: &Path) -> Result<()> {
    let linked_top_common = || -> Result<Option<PathBuf>> {
        let resolved = std::fs::canonicalize(dir)?;
        let common = rev_parse_path(dir, "--git-common-dir")?;
        let is_linked_top = rev_parse_path(dir, "--show-toplevel")? == resolved
            && rev_parse_path(dir, "--git-dir")? != common;
        Ok(is_linked_top.then_some(common))
    };
    let Ok(Some(common)) = linked_top_common() else {
        bail!(
            "{} is no longer the worktree `baton pull` made; pull into a new directory",
            dir.display()
        );
    };
    if common != rev_parse_path(root, "--git-common-dir")? {
        bail!(
            "{} is a worktree of another repository; run baton from that one",
            dir.display()
        );
    }
    Ok(())
}

fn move_detached_head_and_index(root: &Path, dir: &Path, base: &str) -> Result<()> {
    ensure_linked_worktree_of(root, dir)?;
    if let Ok(branch) = git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        bail!(
            "{} has branch {} checked out; `baton pull` moves only a detached HEAD",
            dir.display(),
            String::from_utf8_lossy(&branch).trim()
        );
    }
    git(dir, &["reset", "--quiet", "--mixed", base])?;
    Ok(())
}

pub fn pull(thread: &str, into: Option<&Path>, fallback: Option<&str>) -> Result<()> {
    let here = open_here()?;
    let thread = ThreadId::parse(thread).map_err(|e| anyhow!("{e}"))?;
    let dirs = Dirs::resolve().map_err(|e| anyhow!("{e}"))?;
    let tip = thread_tip(&here.side, &thread)?;
    let draft = &tip.turn.draft;
    let wanted = draft.base.as_ref().ok_or_else(|| {
        anyhow!("{thread} began in a repository with no commit, so there is nothing to base a worktree on")
    })?;
    let (base, stand_in) = match (commit_of(&here.root, &wanted.to_string()), fallback) {
        (Some(base), _) => (base, false),
        (None, Some(rev)) => {
            let base = commit_of(&here.root, rev)
                .ok_or_else(|| anyhow!("--base {rev} is not a commit in this repository"))?;
            (base, true)
        }
        (None, None) => bail!(
            "the base commit {wanted} of {thread} is not in this repository; run `git fetch` and try \
             again, or pass `--base <commit>` to build on a commit this repository has"
        ),
    };

    let dir: PathBuf = match into {
        Some(dir) => std::path::absolute(dir).context("resolving the target directory")?,
        None => {
            let name = here
                .root
                .file_name()
                .map_or_else(|| "worktree".into(), |n| n.to_string_lossy().into_owned());
            let short: String = thread.as_str().chars().take(8).collect();
            here.root
                .parent()
                .unwrap_or(&here.root)
                .join(format!("{name}-{short}"))
        }
    };
    let keep: HashSet<String> = draft
        .skipped
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect();
    let applied = match Pulled::load(&dirs).held(&dir) {
        Held::Tree(from) => {
            move_detached_head_and_index(&here.root, &dir, &base)?;
            Pulled::save(&dirs, &dir, None)?;
            apply_tree(
                &here.side,
                &dir,
                tip.tree,
                &Guard::Holds { from, keep: &keep },
            )
        }
        Held::Unknown => bail!(
            "{} was pulled before baton recorded what it holds, or its last pull did not finish; \
             pull into a new directory",
            dir.display()
        ),
        Held::NotPulled => {
            let dir_arg = dir.to_string_lossy().into_owned();
            git(
                &here.root,
                &["worktree", "add", "--detach", &dir_arg, &base],
            )?;
            Pulled::save(&dirs, &dir, None)?;
            let listed = git(&dir, &["ls-files", "-z"])?;
            let git_paths: Vec<String> = listed
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();
            apply_tree(
                &here.side,
                &dir,
                tip.tree,
                &Guard::Fresh {
                    git_paths: &git_paths,
                    keep: &keep,
                },
            )
        }
    }
    .map_err(|e| anyhow!("{e}"))?;
    Pulled::save(&dirs, &dir, Some(tip.tree))?;
    println!(
        "pulled {thread}@{} ({}) into {}",
        tip.turn.seq,
        tip.id.short(),
        dir.display()
    );
    if stand_in {
        println!("  based on {base}, since {wanted} is not in this repository");
    } else {
        println!("  based on {base}");
    }
    report(&applied);
    if !applied.refused.is_empty() {
        bail!("{} files were kept as they were", applied.refused.len());
    }
    Ok(())
}

/// The turns after `last` up to `tip`, oldest first, and whether `last` is among their ancestors.
fn turns_since(
    side: &SideRepo,
    tip: TurnId,
    last: Option<TurnId>,
) -> Result<(Vec<TurnRecord>, bool)> {
    let mut chain = Vec::new();
    let mut next = Some(tip);
    while let Some(id) = next.filter(|id| Some(*id) != last) {
        let record = side.read_turn(id).map_err(|e| anyhow!("{e}"))?;
        next = record.parent;
        chain.push(record);
    }
    chain.reverse();
    Ok((chain, next == last))
}

pub fn follow(thread: &str, into: Option<&Path>) -> Result<()> {
    let here = open_here()?;
    let thread = ThreadId::parse(thread).map_err(|e| anyhow!("{e}"))?;
    let dirs = Dirs::resolve().map_err(|e| anyhow!("{e}"))?;
    let mut held = match into.map(|dir| (dir, Pulled::load(&dirs).held(dir))) {
        None => None,
        Some((dir, Held::NotPulled)) => bail!(
            "{} is not a worktree `baton pull` made on this machine; `baton pull {thread} --into {}` makes one",
            dir.display(),
            dir.display()
        ),
        Some((dir, Held::Unknown)) => bail!(
            "{} was pulled before baton recorded what it holds, or its last pull did not finish; \
             `baton pull {thread} --into` a new directory",
            dir.display()
        ),
        Some((dir, Held::Tree(tree))) => {
            ensure_linked_worktree_of(&here.root, dir)?;
            Some(tree)
        }
    };
    let mut last = here.side.tip(&thread).map_err(|e| anyhow!("{e}"))?;
    if into.is_some() && last.is_none() {
        bail!("this machine has no turns of {thread} yet; `baton pull {thread}` first");
    }
    match last {
        Some(tip) => println!("following {thread} from {}", tip.short()),
        None => println!("following {thread}, which has not arrived yet"),
    }
    loop {
        std::thread::sleep(POLL);
        // A ref that is being replaced can fail to read for a moment; the next poll sees it.
        let Ok(Some(now)) = here.side.tip(&thread) else {
            continue;
        };
        if Some(now) == last {
            continue;
        }
        let (chain, descends) = turns_since(&here.side, now, last)?;
        if !descends {
            println!("the history of {thread} was replaced");
        }
        // A replaced history is applied as one step from what the directory holds.
        let steps: &[TurnRecord] = if descends {
            &chain
        } else {
            &chain[chain.len().saturating_sub(1)..]
        };
        for turn in steps {
            describe(&here.side, turn)?;
            if let (Some(dir), Some(from)) = (into, held) {
                let keep: HashSet<String> = turn
                    .turn
                    .draft
                    .skipped
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect();
                let applied = apply_tree(
                    &here.side,
                    dir,
                    turn.tree,
                    &Guard::Holds { from, keep: &keep },
                )
                .map_err(|e| anyhow!("{e}"))?;
                report(&applied);
                Pulled::save(&dirs, dir, Some(turn.tree))?;
            }
            held = Some(turn.tree);
        }
        last = Some(now);
    }
}
