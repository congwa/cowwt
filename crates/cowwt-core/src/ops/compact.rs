//! 对已经存在的工作区事后去重：内容相同的文件改为共享数据块。
//!
//! 这里只负责配对、编排与统计，对文件的改动全部由 [`crate::share`] 完成。

use super::fill::worktree_roots;
use crate::capture::source::{self, Listing};
use crate::commit::baseline::clean;
use crate::config::Config;
use crate::evidence::store::{self, Record};
use crate::facts::{wanted, Donor};
use crate::fs::{self, canonical, FileId, Gap, Kind, Stat, Why};
use crate::git::cmd::succeeds;
use crate::git::index::{replace_locked, Index};
use crate::git::tracked::local_path;
use crate::git::{Repo, Worktree};
use crate::pattern::Match;
use crate::repos::register_repo;
use crate::sched::{self, priority, quota};
use crate::share::{self, Done, Outcome, Pair};
use crate::txn::{self, Txn};
use crate::ui;
use anyhow::{ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::Xxh3;

/// 小于一个数据块的文件没有节省空间的意义。
const MIN_SIZE: u64 = 4096;

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// 同时处理忽略的依赖与构建缓存。
    pub caches: bool,
    /// 使用普通优先级。
    pub fast: bool,
    /// 只统计，不读取内容也不改动文件。
    pub dry_run: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub shared: u64,
    pub saved: u64,
    pub already: u64,
    pub different: u64,
    pub busy: u64,
    pub unsupported: u64,
    pub conflicts: u64,
    /// 仅用于 `dry_run`：需要比较的文件数与总大小。
    pub pending: (u64, u64),
    /// 无法处理的文件及原因。
    pub errors: Vec<String>,
    /// 读不了、因此整个跳过的缓存目录及原因。
    pub unreadable: Vec<String>,
}

/// 让 `targets` 逐个与 `reference` 共享内容相同的文件，每完成一个调用一次 `done`。
pub fn run(
    repo: &Repo,
    cfg: &Config,
    reference: &Worktree,
    targets: &[&Worktree],
    options: Options,
    done: impl FnMut(&Worktree, Result<Report>) + Send,
) -> Result<()> {
    let _active = txn::enter(repo)?;
    sched::set_jobs(cfg.jobs);
    sched::set_eager(options.fast);
    let work = move || run_all(repo, cfg, reference, targets, options, done);
    if options.fast || options.dry_run {
        work()
    } else {
        priority::background(work)
    }
}

fn run_all(
    repo: &Repo,
    cfg: &Config,
    reference: &Worktree,
    targets: &[&Worktree],
    options: Options,
    mut done: impl FnMut(&Worktree, Result<Report>),
) -> Result<()> {
    if !options.dry_run {
        txn::tidy(repo);
        clean(repo);
        store::sweep(&repo.state_dir());
        if let Err(e) = register_repo(repo) {
            ui::detail(&format!("{e:#}"));
        }
    }
    let mut source = Source::scan(repo, cfg, reference)?;
    for tree in targets {
        crate::interrupt::check()?;
        done(tree, one(repo, &mut source, tree, options));
    }
    Ok(())
}

/// 磁盘上的一个文件；`stream` 相同说明两个文件的数据完全共享。
#[derive(Clone, Copy)]
struct Known {
    id: FileId,
    stream: Option<u64>,
}

/// 参考工作区。它只扫描一次，结果供全部目标使用。
struct Source<'a> {
    cfg: &'a Config,
    donor: Donor,
    worktrees: Vec<PathBuf>,
    /// 对象 ID 到文件的对应关系。
    objects: HashMap<Vec<u8>, Vec<(PathBuf, Known)>>,
    /// 已扫描过的缓存目录。
    /// 参考工作区里各个缓存目录的文件，以及其中读不了的子目录。
    caches: HashMap<PathBuf, (HashMap<PathBuf, Known>, Vec<String>)>,
}

fn scan_index(repo: &Repo, tree: &Worktree) -> Result<(Donor, Listing, Vec<String>)> {
    let donor = Donor::from_worktree(tree).with_context(|| {
        tr!(
            "{} 没有可用的索引",
            "{} has no usable index",
            tree.root.display()
        )
    })?;
    // 读不了的目录只是没法去重，不妨碍其余文件。
    let listed = source::list(&repo.git, &donor, repo.hash, None, &repo.state_dir())?;
    let (listing, gaps) = listed.partial();
    let missed = unreadable(&donor.root, &gaps);
    Ok((donor, listing, missed))
}

/// 套接字、管道等本来就无从去重，不必说明。
fn unreadable(root: &Path, gaps: &[Gap]) -> Vec<String> {
    gaps.iter()
        .filter(|gap| !matches!(gap.why, Why::Special))
        .map(|gap| format!("{}: {}", root.join(&gap.rel).display(), gap.why))
        .collect()
}

impl<'a> Source<'a> {
    fn scan(repo: &Repo, cfg: &'a Config, tree: &Worktree) -> Result<Self> {
        let (donor, scan, missed) = scan_index(repo, tree)?;
        // 参考工作区只扫描一次，在这里说一次，不在每个工作区的结果里重复。
        for dir in missed {
            ui::warn(&tr!(
                "无法读取，已跳过: {dir}",
                "cannot read, skipped: {dir}"
            ));
        }
        let mut objects: HashMap<Vec<u8>, Vec<(PathBuf, Known)>> = HashMap::new();
        for c in scan.candidates().filter(|c| c.id.size >= MIN_SIZE) {
            let known = Known {
                id: c.id,
                stream: c.stream,
            };
            objects
                .entry(c.oid.to_vec())
                .or_default()
                .push((c.rel, known));
        }
        Ok(Self {
            cfg,
            donor,
            worktrees: worktree_roots(&repo.worktrees()?),
            objects,
            caches: HashMap::new(),
        })
    }

    /// `root` 中某个缓存目录里的文件，路径相对该目录。
    /// 读不了的子目录记入 `missed` 并跳过：其余文件照常处理。
    fn cache(
        &self,
        root: &Path,
        rel: &Path,
        missed: &mut Vec<String>,
    ) -> Result<HashMap<PathBuf, Known>> {
        let at = root.join(rel);
        let scan = fs::scan(&at, &|inner| {
            let full = rel.join(inner);
            let name = full.to_string_lossy().replace('\\', "/");
            self.worktrees.contains(&root.join(&full))
                || self
                    .cfg
                    .exclude
                    .iter()
                    .any(|p| p.matches(&name) == Match::Full)
        })?;
        let (scan, gaps) = scan.partial();
        missed.extend(unreadable(&at, &gaps));
        Ok(scan
            .files
            .into_iter()
            .zip(scan.ids)
            .zip(scan.streams)
            .map(|((rel, id), stream)| (rel, Known { id, stream }))
            .collect())
    }

    /// 目标中每个可能重复的文件，与参考工作区中的对应文件配对。
    fn pairs(
        &mut self,
        target: &Path,
        ours: &Listing,
        caches: bool,
        unreadable: &mut Vec<String>,
    ) -> Result<Vec<Twin>> {
        let mut out = Vec::new();
        // 按对象 ID 配对，文件改过名也能识别。内容可能已被改动，处理时会逐字节比较。
        for c in ours.candidates() {
            let Some(list) = self.objects.get(c.oid) else {
                continue;
            };
            // 多个文件内容相同时，优先选已经共享的，其次是同名的，避免反复改换。
            let best = list
                .iter()
                .max_by_key(|(rel, k)| (k.stream.is_some() && k.stream == c.stream, *rel == c.rel));
            let known = Known {
                id: c.id,
                stream: c.stream,
            };
            if let Some((rel, theirs)) = best {
                out.extend(Twin::new(self.donor.root.join(rel), *theirs, c.rel, known));
            }
        }
        if !caches {
            return Ok(out);
        }
        for item in ours.unknown().iter().filter(|u| u.is_dir) {
            let name = item.rel.to_string_lossy().replace('\\', "/");
            let from = self.donor.root.join(&item.rel);
            if !wanted(&name, self.cfg) || !from.is_dir() {
                continue;
            }
            if !self.caches.contains_key(&item.rel) {
                let mut missed = Vec::new();
                let found = self.cache(&self.donor.root, &item.rel, &mut missed)?;
                self.caches.insert(item.rel.clone(), (found, missed));
            }
            let (theirs, missed) = &self.caches[&item.rel];
            unreadable.extend(missed.iter().cloned());
            for (rel, known) in self.cache(target, &item.rel, unreadable)? {
                if let Some(their) = theirs.get(&rel) {
                    let to = item.rel.join(&rel);
                    out.extend(Twin::new(from.join(&rel), *their, to, known));
                }
            }
        }
        Ok(out)
    }
}

/// 一对大小相同的文件，以及它们是否已知共享。
struct Twin {
    pair: Pair,
    shared: bool,
}

impl Twin {
    fn new(from: PathBuf, theirs: Known, rel: PathBuf, ours: Known) -> Option<Self> {
        let regular = matches!(theirs.id.kind, Kind::File { .. }) && ours.id.is_file();
        let useful = ours.id.size >= MIN_SIZE && ours.id.size == theirs.id.size;
        // 本来就是同一个文件的两个硬链接。
        let same = theirs.id.same_object(&ours.id);
        (regular && useful && !same).then(|| Self {
            shared: ours.stream.is_some() && ours.stream == theirs.stream,
            pair: Pair {
                from,
                from_id: theirs.id,
                rel,
                to_id: ours.id,
            },
        })
    }
}

/// 两个文件在当前状态下的比较结论的编号。
fn pair_key(from: &FileId, to: &FileId) -> u64 {
    let mut h = Xxh3::new();
    from.hash_into(&mut h);
    to.hash_into(&mut h);
    h.digest()
}

fn one(repo: &Repo, source: &mut Source, tree: &Worktree, options: Options) -> Result<Report> {
    // 保留文件时会记下它，其中不能有链接。
    let root = &canonical(&tree.root);
    let state = repo.state_dir();
    let volume = FileId::read(root)?.dev;
    let _turn = if options.dry_run {
        None
    } else {
        quota::compact_turn(volume, || {
            ui::note(pick(
                "等待该卷上的另一个 compact 完成",
                "waiting for another compact on this volume",
            ));
        })?
    };
    quota::yield_to_foreground()?;
    let (target, ours, mut missed) = scan_index(repo, tree)?;
    std::fs::create_dir_all(&state)?;
    // 同卷时在状态目录里探测，不触发目标目录的文件监听。
    let probe = if FileId::read(&state)?.dev == volume {
        &state
    } else {
        root
    };
    ensure!(
        source.donor.shares_storage_with(probe),
        tr!(
            "{} 与参考工作区之间无法写时复制",
            "copy-on-write is not possible between {} and the reference worktree",
            root.display()
        )
    );

    let old = Record::load(&state, root, store::PAIRS, 0).unwrap_or_default();
    let mut record = Record::default();
    let mut report = Report::default();
    let mut todo = Vec::new();
    let pairs = source.pairs(root, &ours, options.caches, &mut missed)?;
    report.unreadable = missed;
    for m in pairs {
        let key = pair_key(&m.pair.from_id, &m.pair.to_id);
        if m.shared || old.yes(key) {
            report.already += 1;
            record.add(key, true);
        } else if old.no(key) {
            report.different += 1;
            record.add(key, false);
        } else {
            todo.push(m.pair);
        }
    }
    if options.dry_run {
        let bytes = todo.iter().map(|p| p.to_id.size).sum();
        report.pending = (todo.len() as u64, bytes);
        return Ok(report);
    }

    let mut moved = HashMap::new();
    let result = if todo.is_empty() {
        Ok(())
    } else {
        let mut txn = Txn::inside(repo, root)?;
        txn.mark_usable()?;
        let result = share::run(
            repo,
            &mut txn,
            root,
            &todo,
            quota::yield_to_foreground,
            |pair, done| {
                if let Some(after) = done.after {
                    match done.outcome {
                        Outcome::Shared | Outcome::Already => {
                            record.add(pair_key(&pair.from_id, &after), true);
                        }
                        Outcome::Different => record.add(pair_key(&pair.from_id, &after), false),
                        _ => {}
                    }
                    if after != pair.to_id {
                        moved.insert(pair.rel.clone(), (pair.to_id, after));
                    }
                }
                report.count(pair, done);
            },
        );
        txn.finish();
        result
    };
    // 中途停止时，已经处理完的部分同样要登记。
    if let Err(e) = record.save(&state, root, store::PAIRS, 0) {
        ui::detail(&format!("{e:#}"));
    }
    if !cfg!(windows) && !moved.is_empty() {
        settled(root, &mut moved);
    }
    if !moved.is_empty() {
        let _normal = priority::normal();
        if let Err(e) = adopt_new_stats(repo, &target, &moved) {
            // 只影响下一次 git status 的速度，git 会自行核对内容。
            ui::detail(&tr!(
                "未更新索引: {e:#}",
                "the index was not updated: {e:#}"
            ));
        }
    }
    result.map(|()| report)
}

impl Report {
    fn count(&mut self, pair: &Pair, done: Done) {
        if let Some(error) = done.error {
            self.errors.push(error);
            return;
        }
        match done.outcome {
            Outcome::Shared => {
                self.shared += 1;
                self.saved += pair.to_id.size;
            }
            Outcome::Already => self.already += 1,
            Outcome::Different => self.different += 1,
            Outcome::Busy => self.busy += 1,
            Outcome::Unsupported => self.unsupported += 1,
            Outcome::Conflict => self.conflicts += 1,
        }
    }
}

/// 等到所有文件的 ctime 都落在过去的某一秒，再去掉期间又变过的文件。
///
/// 常见的 git 只按秒比较时间。换上去的文件 mtime 很旧、ctime 却是刚刚，如果立即登记，
/// 同一秒内恢复了 mtime 的改动会被 git 当成没有改动。这一秒过去之后，任何改动都会
/// 让 ctime 落在另一秒。
fn settled(root: &Path, moved: &mut HashMap<PathBuf, (FileId, FileId)>) {
    let clock = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    };
    let second = |id: &FileId| u64::from(Stat::from(id).ctime.0);
    let started = clock();
    // 时间来自别处、比本机快的文件等不到，不登记。
    moved.retain(|_, (_, after)| second(after) <= started.as_secs());
    if moved
        .values()
        .any(|(_, after)| second(after) == started.as_secs())
    {
        std::thread::sleep(Duration::from_secs(started.as_secs() + 1).saturating_sub(started));
    }
    let now = clock().as_secs();
    moved.retain(|rel, (_, after)| {
        second(after) < now && FileId::read(&root.join(rel)).is_ok_and(|id| id == *after)
    });
}

/// 文件换了 inode，把索引里对应的 stat 改成新的，git 才不必重新读取它们。
fn adopt_new_stats(
    repo: &Repo,
    target: &Donor,
    moved: &HashMap<PathBuf, (FileId, FileId)>,
) -> Result<()> {
    let path = &target.index;
    let mut special = false;
    let mtime = path.metadata()?.modified()?;
    let index_mtime = Stat::read(path)?.mtime;
    replace_locked(
        path,
        || {
            // 等待期间索引可能刚被别人改写过，此时时间戳已经过期，放弃更新。
            if Stat::read(path)?.mtime != index_mtime {
                return Ok(None);
            }
            let Ok(mut index) = Index::parse(std::fs::read(path)?, repo.hash) else {
                special = true;
                return Ok(None);
            };
            let mut changed = false;
            for i in 0..index.entries.len() {
                let entry = &index.entries[i];
                let Some((before, after)) = moved.get(&local_path(&entry.path)) else {
                    continue;
                };
                // 只有交换之前就与索引一致的，换过之后才仍然一致。
                if entry.matches(&Stat::from(before), index_mtime) {
                    index.adopt(i, &Stat::from(after));
                    changed = true;
                }
            }
            Ok(changed.then(|| index.patched()))
        },
        Some(mtime),
    )?;
    if special {
        // 拆分索引等格式由 git 自己更新。
        let mut cmd = repo.git.at(&target.root);
        ensure!(
            succeeds(cmd.args(["update-index", "-q", "--refresh"])),
            "git update-index --refresh"
        );
    }
    Ok(())
}
