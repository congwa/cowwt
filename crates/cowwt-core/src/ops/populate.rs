//! 把被忽略的内容带到新目录：依赖与构建缓存来自克隆源，`.env` 这类单个文件来自主工作区。
//!
//! 每一项都先在暂存区里做完（克隆、确认源没有变化、改正路径），再不覆盖地装到最终位置。

use crate::config::{Config, Fallback};
use crate::fs::{
    self, overlay, scan_tree, unique_sibling, write_atomic, Anchor, FileId, Parents, TreeScan,
};
use crate::git::baseline::Baseline;
use crate::git::cmd::pipe;
use crate::git::donor::{local_root, wanted, Donor};
use crate::git::tracked::{self, local_path, Unknown};
use crate::git::{Git, Repo, Worktree};
use crate::lock::{self, FileLock};
use crate::pattern::Match;
use crate::relocate::{relocate, Cache, Move};
use crate::txn::{self, Installed};
use crate::{checkpoint, interrupt, ui};
use anyhow::{anyhow, bail, ensure, Context, Result};
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// 没有写时复制能力时，允许直接拷贝的单个配置文件大小上限。
const MAX_PLAIN_COPY: u64 = 1 << 20;
/// 源的内容在克隆期间发生变化时，总共尝试的次数。
const ATTEMPTS: usize = 2;
/// 装入一项之前，因为规则文件又有变化而重新询问的次数上限。
const MAX_ASKS: usize = 5;

/// 带到新工作区的内容。
#[derive(Debug, Default)]
pub struct CacheReport {
    pub placed: Vec<String>,
    /// 带入的单个文件及其来源工作区。
    pub local: Vec<String>,
    pub local_root: Option<PathBuf>,
    pub files: u64,
}

impl CacheReport {
    pub fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.local.is_empty()
    }

    pub fn summary(&self) -> String {
        let sep = pick("、", ", ");
        let mut out = if self.placed.is_empty() {
            pick("无缓存", "no caches").into()
        } else {
            tr!("缓存 {}", "caches: {}", self.placed.join(sep))
        };
        if let Some(root) = self.local_root.as_ref().filter(|_| !self.local.is_empty()) {
            out += &tr!(
                "，本地配置 {}（取自 {}）",
                ", local config: {} (from {})",
                self.local.join(sep),
                root.display()
            );
        }
        out
    }
}

/// 目录型缓存的放置方式。
pub enum Placement {
    /// 写时复制。
    Clone,
    /// 完整字节拷贝，只用于用户显式建立叠加基线。
    FullCopy,
    /// 叠加挂载共享。
    Overlay,
}

/// 依赖与构建缓存的来源。
pub struct Dirs {
    pub root: PathBuf,
    pub unknown: Vec<Unknown>,
    pub placement: Placement,
}

/// 单个文件的来源。
pub struct Local {
    pub root: PathBuf,
    pub unknown: Vec<Unknown>,
}

/// 决定各类内容的来源。`selected` 是能够写时复制的源及其未跟踪条目，
/// `here` 是用户执行命令时所在的目录。
pub fn sources(
    repo: &Repo,
    trees: &[Worktree],
    cfg: &Config,
    dst: &Path,
    here: Option<&Path>,
    selected: Option<(&Donor, &[Unknown])>,
) -> Result<(Option<Dirs>, Option<Local>)> {
    // 读不了的目录只影响它自己，不妨碍带入别处的缓存。
    let scan = |d: &Donor| tracked::scan_readable(&repo.git, d, repo.hash, None, &repo.state_dir());
    let dirs = match selected {
        Some((donor, unknown)) => Some(Dirs {
            root: donor.root.clone(),
            unknown: unknown.to_vec(),
            placement: Placement::Clone,
        }),
        // 叠加的下层必须不可变，因此只接受基线作为来源。
        None if cfg.fallback == Fallback::Overlay && overlay::available() => {
            match Baseline::current(repo) {
                Some(b) => {
                    let donor = Donor::from_baseline(repo, &b);
                    Some(Dirs {
                        unknown: scan(&donor)?.unknown().to_vec(),
                        root: donor.root,
                        placement: Placement::Overlay,
                    })
                }
                None => None,
            }
        }
        None => None,
    };
    let local = match (local_root(trees, cfg, dst, here), selected) {
        (Some(root), Some((donor, unknown))) if donor.root == root => Some(Local {
            root,
            unknown: unknown.to_vec(),
        }),
        (Some(root), _) => trees
            .iter()
            .find(|w| w.root == root)
            .and_then(Donor::from_worktree)
            .map(|d| scan(&d))
            .transpose()?
            .map(|s| Local {
                root,
                unknown: s.unknown().to_vec(),
            }),
        (None, _) => None,
    };
    Ok((dirs, local))
}

fn slashed(rel: &Path) -> String {
    let parts: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// 要不要深入未跟踪目录 `rel` 查找缓存：只有带斜杠的模式值得。
fn may_contain(rel: &Path, cfg: &Config) -> bool {
    let name = slashed(rel);
    rel.file_name() != Some(".git".as_ref())
        && cfg
            .include
            .iter()
            .any(|p| !p.is_floating() && p.matches(&name) == Match::Prefix)
}

/// 放在 `tree`（只有检出的源码）里的缓存 `rel`，以后从那里新建时还找不找得到。
/// 与 [`candidates`] 的查找方式一致：已跟踪的目录都会看，未跟踪的只按带斜杠的模式深入。
pub fn reaches(tree: &Path, rel: &Path, cfg: &Config) -> bool {
    match fs::parents(tree, rel) {
        Parents::Real => true,
        Parents::Blocked => false,
        Parents::Missing(top) => rel
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&top))
            .all(|dir| may_contain(dir, cfg)),
    }
}

/// 从源的未跟踪条目中挑出命中白名单的缓存；必要时深入未跟踪目录查找锚定模式。
fn candidates(root: &Path, unknown: &[Unknown], cfg: &Config) -> Vec<Unknown> {
    let mut out = Vec::new();
    let mut queue: Vec<Unknown> = unknown.to_vec();
    while let Some(item) = queue.pop() {
        let rel = slashed(&item.rel);
        if wanted(&rel, cfg) {
            out.push(item);
            continue;
        }
        if !item.is_dir || !may_contain(&item.rel, cfg) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root.join(&item.rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            queue.push(Unknown {
                rel: item.rel.join(entry.file_name()),
                is_dir: entry.file_type().is_ok_and(|t| t.is_dir()),
            });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

/// 构造在目标工作区的上下文里执行 git 的命令。
type Ask<'a> = &'a dyn Fn() -> Command;

/// 一个条目为什么被忽略。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ignored {
    /// 它自己被忽略，git 不会再看里面，其中的内容不可能例外。
    Whole,
    /// 匹配的是目录里的内容（`dir/*`、`dir/**`），后面的规则可以排除其中一部分。
    Contents,
    No,
}

/// 按目标工作区的规则判断。目录名要带结尾斜杠，这样即使目标中还不存在，
/// `node_modules/` 这类规则也能匹配。
fn ignored(ask: Ask, names: &[String]) -> Result<Vec<Ignored>> {
    let found = matching(ask, names)?;
    Ok(found.into_iter().map(|(verdict, _)| verdict).collect())
}

/// 逐个判断 `items`，连同询问时用的名字一起返回。落在目标的子模块里的去掉。
///
/// 子模块里的路径不归目标管，git 遇到一个就拒绝回答整批。子模块在磁盘上与普通目录没有
/// 区别，要看目标的索引才知道；很少遇到，所以等 git 拒绝了再去看。
fn judge(ask: Ask, mut items: Vec<Unknown>) -> Result<Vec<(Unknown, String, Ignored)>> {
    let name = |u: &Unknown| slashed(&u.rel) + if u.is_dir { "/" } else { "" };
    let mut names: Vec<String> = items.iter().map(name).collect();
    let found = match ignored(ask, &names) {
        Ok(found) => found,
        Err(e) => {
            let inner = submodules(ask)?;
            items.retain(|item| {
                let inside = item.rel.ancestors().skip(1).any(|dir| inner.contains(dir));
                if inside {
                    occupied(&item.rel);
                }
                !inside
            });
            if items.len() == names.len() {
                return Err(e);
            }
            names = items.iter().map(name).collect();
            ignored(ask, &names)?
        }
    };
    let named = items.into_iter().zip(names).zip(found);
    Ok(named.map(|((item, name), f)| (item, name, f)).collect())
}

/// 目标的索引里的子模块。
fn submodules(ask: Ask) -> Result<HashSet<PathBuf>> {
    let out = pipe(ask().args(["ls-files", "--stage", "-z"]), Vec::new(), &[0])?;
    // 每个条目是“模式 对象 阶段<制表符>路径”。
    Ok(out
        .split(|&b| b == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.splitn(2, |&b| b == b'\t').nth(1))
        .map(local_path)
        .collect())
}

/// 同 [`ignored`]，并给出匹配的规则所在的文件；没有匹配时为空。
fn matching(ask: Ask, names: &[String]) -> Result<Vec<(Ignored, PathBuf)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let input: String = names.iter().map(|n| n.clone() + "\0").collect();
    let out = pipe(
        ask().args(["check-ignore", "-z", "-v", "-n", "--stdin"]),
        input.into_bytes(),
        &[0, 1],
    )?;
    // 每个条目输出“来源、行号、规则、路径”四段，顺序与输入一致。
    let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
    let found: Vec<(Ignored, PathBuf)> = names
        .iter()
        .zip(fields.as_chunks::<4>().0)
        .map_while(|(name, group)| {
            let found = (verdict(group[2]), local_path(group[0]));
            (group[3] == name.as_bytes()).then_some(found)
        })
        .collect();
    ensure!(
        found.len() == names.len(),
        "unexpected output from git check-ignore"
    );
    Ok(found)
}

fn verdict(rule: &[u8]) -> Ignored {
    if rule.is_empty() || rule.starts_with(b"!") {
        return Ignored::No;
    }
    let rule = rule.strip_suffix(b"/").unwrap_or(rule);
    let last = rule.rsplit(|&b| b == b'/').next().unwrap_or_default();
    // 只由星号组成的末段能匹配空名字，因此带斜杠的目录名也会命中它。
    if last.iter().all(|&b| b == b'*') {
        Ignored::Contents
    } else {
        Ignored::Whole
    }
}

/// 目录里的规则文件会改变其余内容是否被忽略。
const IGNORE_FILE: &str = ".gitignore";

/// 目标里此刻的规则对一批条目的判断，以及作出判断时各个规则文件的样子。
struct Judged {
    found: HashMap<String, Ignored>,
    /// 决定判断结果的文件；不存在的也要记下，它随时可能出现。
    inputs: Vec<(PathBuf, Option<FileId>)>,
}

impl Judged {
    fn new(
        job: &CacheJob,
        ask: Ask,
        git_dir: &Path,
        index: &Path,
        names: &[String],
    ) -> Result<Self> {
        let common = &job.repo.common_dir;
        let mut files: BTreeSet<PathBuf> = [
            common.join("info/exclude"),
            common.join("config"),
            git_dir.join("config.worktree"),
            // 已被跟踪的文件不算被忽略。
            index.to_path_buf(),
        ]
        .into();
        for name in names {
            let above = Path::new(name).ancestors().skip(1);
            files.extend(above.map(|dir| job.dst.join(dir).join(IGNORE_FILE)));
        }
        // 先记下文件的样子再询问，询问期间的改动才不会漏掉。
        let mut inputs = look(&files);
        let mut found = matching(ask, names)?;
        // 用户级的规则文件要问过才知道在哪里。
        let more: BTreeSet<PathBuf> = found
            .iter()
            .filter(|(_, from)| !from.as_os_str().is_empty())
            .map(|(_, from)| job.dst.join(from))
            .filter(|from| !files.contains(from))
            .collect();
        if !more.is_empty() {
            inputs.extend(look(&more));
            found = matching(ask, names)?;
        }
        let found = names.iter().cloned().zip(found.into_iter().map(|f| f.0));
        Ok(Self {
            found: found.collect(),
            inputs,
        })
    }

    /// 判断依据的文件都没有变过。
    fn holds(&self) -> bool {
        self.inputs
            .iter()
            .all(|(path, id)| FileId::read(path).ok() == *id)
    }

    /// 装入 `item` 不会多出未跟踪的文件。整个目录核对过的，现在也必须整个被忽略。
    fn allows(&self, item: &Ready) -> bool {
        item.names.iter().all(|name| match self.found.get(name) {
            Some(Ignored::Whole) => true,
            Some(Ignored::Contents) => !name.ends_with('/'),
            _ => false,
        })
    }
}

fn look(files: &BTreeSet<PathBuf>) -> Vec<(PathBuf, Option<FileId>)> {
    let mut out = Vec::new();
    for path in files {
        let id = FileId::read(path).ok();
        if id.is_some_and(|id| id.kind == fs::Kind::Symlink) {
            let real = fs::canonical(path);
            let id = FileId::read(&real).ok();
            out.push((real, id));
        }
        out.push((path.clone(), id));
    }
    out
}

/// 找出 `scan` 中没有被忽略的内容，路径相对 `rel`。
fn exposed(ask: Ask, rel: &Path, scan: &TreeScan) -> Result<HashSet<PathBuf>> {
    let all: Vec<&Path> = contents(scan).collect();
    let names: Vec<String> = all.iter().map(|p| slashed(&rel.join(p))).collect();
    let found = ignored(ask, &names)?;
    Ok(all
        .into_iter()
        .zip(found)
        .filter(|(_, i)| *i == Ignored::No)
        .map(|(p, _)| p.to_path_buf())
        .collect())
}

fn contents(scan: &TreeScan) -> impl Iterator<Item = &Path> {
    let links = scan.links.iter().map(|(at, _)| at);
    scan.files.iter().chain(links).map(PathBuf::as_path)
}

/// 来源与去向。
pub struct CacheJob<'a> {
    pub repo: &'a Repo,
    pub cfg: &'a Config,
    pub dst: &'a Path,
    /// 源码所在的目录，与其中已有内容重名的缓存不带入。
    pub present: &'a Path,
    /// 需要避开的其他 worktree 根目录。
    pub worktrees: &'a [PathBuf],
    pub dirs: Option<Dirs>,
    pub local: Option<Local>,
    /// 源里有、这一次却没能带入的条目：克隆失败、源在变化、正在构建。
    /// 按规则本来就不带的（没有被忽略、目标里已有）不算。
    pub missed: RefCell<Vec<String>>,
}

impl CacheJob<'_> {
    fn miss(&self, rel: &Path) {
        self.missed.borrow_mut().push(slashed(rel));
    }
}

/// 已在暂存区里准备好、可以直接装入的一项。
pub struct Ready {
    rel: PathBuf,
    count: u64,
    how: How,
    /// 装入之前要再次确认被忽略的条目。
    names: Vec<String>,
}

enum How {
    /// 改名装入。
    Install(PathBuf),
    /// 挂载之后再改正路径。
    Mount(TreeScan),
}

/// 在暂存区里备好命中白名单的忽略内容，不触碰目标工作区。单项失败只影响该项。
pub fn prepare_caches(job: &CacheJob, stage: &Path, ask: Ask) -> Result<Vec<Ready>> {
    let mut items = Vec::new();
    if let Some(d) = &job.dirs {
        let found = candidates(&d.root, &d.unknown, job.cfg);
        items.extend(found.into_iter().filter(|u| u.is_dir));
    }
    if let Some(l) = &job.local {
        let found = candidates(&l.root, &l.unknown, job.cfg);
        items.extend(found.into_iter().filter(|u| !u.is_dir));
    }
    // 上级目录在目标里是链接或文件的放不进去。git 遇到链接后面的路径会直接报错，
    // 不先去掉的话其余的缓存也一起带不成。
    items.retain(|item| {
        let blocked = fs::parents(job.present, &item.rel) == Parents::Blocked;
        if blocked {
            occupied(&item.rel);
        }
        !blocked
    });
    checkpoint::reach("add.caching");
    let mut ready = Vec::new();
    // 没有被忽略的会变成新工作区里的未跟踪文件，不带入。
    for (n, (item, name, found)) in judge(ask, items)?.into_iter().enumerate() {
        interrupt::check()?;
        if found == Ignored::No {
            continue;
        }
        if job.present.join(&item.rel).symlink_metadata().is_ok() {
            occupied(&item.rel);
            continue;
        }
        let staged = stage.join(format!("cache-{n}"));
        let done = if item.is_dir {
            let partly = (found == Ignored::Contents).then_some(ask);
            prepare_dir(job, &item.rel, name, staged, partly)
        } else {
            prepare_file(job, &item.rel, name, staged)
        };
        match done {
            Ok(found) => ready.extend(found),
            Err(e) => {
                job.miss(&item.rel);
                failed(&item.rel, &e)?;
            }
        }
    }
    Ok(ready)
}

/// 把备好的内容装入目标目录。只剩改名，不响应中断：别的程序随时可能改动已经装入的内容，
/// 不能再撤回。`intact` 判断目标是否仍是原处的那个工作区，一旦不是就停下，返回 `false`。
///
/// 每一项都在装入的前一刻，按目标里此刻的规则文件确认仍被忽略：用户随时可能改动它们，
/// 或者切换到别的提交。`git_dir` 是目标私有的 git 目录，`index` 是 `ask` 使用的索引，
/// `ask` 处在目标的上下文里。
#[allow(clippy::too_many_arguments)]
pub fn install_caches(
    job: &CacheJob,
    ready: Vec<Ready>,
    git_dir: &Path,
    index: &Path,
    target: &Anchor,
    intact: &dyn Fn() -> bool,
    ask: Ask,
    report: &mut CacheReport,
) -> Result<bool> {
    let _shield = interrupt::shield();
    let mut left = VecDeque::from(ready);
    let mut judged: Option<Judged> = None;
    while !left.is_empty() {
        checkpoint::reach("add.cache-installing");
        let mut tries = 0;
        let current = loop {
            if !intact() {
                return Ok(false);
            }
            if let Some(judged) = judged.take_if(|j| j.holds()) {
                break judged;
            }
            let names: Vec<String> = left.iter().flat_map(|r| r.names.clone()).collect();
            tries += 1;
            let asked = if tries > MAX_ASKS {
                Err(anyhow!(pick(
                    "忽略规则一直在变化",
                    "the ignore rules keep changing"
                )))
            } else {
                Judged::new(job, ask, git_dir, index, &names)
            };
            match asked {
                Ok(new) => judged = Some(new),
                Err(e) => {
                    for item in &left {
                        job.miss(&item.rel);
                    }
                    ui::detail(&tr!(
                        "未能带入缓存: {e:#}",
                        "could not bring caches along: {e:#}"
                    ));
                    return Ok(intact());
                }
            }
        };
        let Some(item) = left.pop_front() else {
            break;
        };
        let allowed = current.allows(&item);
        judged = Some(current);
        if !allowed {
            let name = slashed(&item.rel);
            ui::detail(&tr!(
                "{name} 在新工作区中没有被忽略，未带入",
                "{name} is not ignored in the new worktree and was not brought along"
            ));
            continue;
        }
        let name = slashed(&item.rel);
        let is_file = matches!(&item.how, How::Install(at) if !at.is_dir() || at.is_symlink());
        let installed = match item.how {
            How::Install(staged) => txn::install_at(target, &staged, &item.rel),
            How::Mount(scan) => mount_dir(job, &item.rel, &scan),
        };
        match installed {
            Ok(Installed::Yes) => {
                report.files += item.count;
                if is_file {
                    report.local.push(name);
                    report.local_root = job.local.as_ref().map(|l| l.root.clone());
                } else {
                    report.placed.push(name);
                }
            }
            Ok(Installed::Occupied) => occupied(&item.rel),
            Err(e) => {
                job.miss(&item.rel);
                failed(&item.rel, &e)?;
            }
        }
        checkpoint::reach("add.cache-installed");
    }
    Ok(intact())
}

fn occupied(rel: &Path) {
    let name = slashed(rel);
    ui::detail(&tr!(
        "{name} 已存在，未带入",
        "{name} already exists and was left as it is"
    ));
}

fn failed(rel: &Path, e: &anyhow::Error) -> Result<()> {
    interrupt::check()?;
    let name = slashed(rel);
    ui::detail(&tr!(
        "未能带入缓存 {name}: {e:#}",
        "could not bring along the cache {name}: {e:#}"
    ));
    Ok(())
}

/// 按策略跳过时返回 `None`。
///
/// `partly` 表示目录自己没有被忽略，只是其中的内容匹配了规则，需要逐个文件判断。
fn prepare_dir(
    job: &CacheJob,
    rel: &Path,
    name: String,
    staged: PathBuf,
    partly: Option<Ask>,
) -> Result<Option<Ready>> {
    let Some(dirs) = &job.dirs else {
        return Ok(None);
    };
    let src = dirs.root.join(rel);
    let building = || {
        let found = is_building(&src);
        if found {
            job.miss(rel);
            ui::detail(&tr!(
                "{} 正在构建中，跳过",
                "{} is being built, skipped",
                src.display()
            ));
        }
        found
    };
    if building() {
        return Ok(None);
    }
    let skip = |inner: &Path| {
        let full = rel.join(inner);
        let name = slashed(&full);
        let excluded = |p: &crate::pattern::Pattern| p.matches(&name) == Match::Full;
        job.cfg.exclude.iter().any(excluded) || job.worktrees.contains(&dirs.root.join(&full))
    };
    let mut unignored = HashSet::new();
    if let Some(ask) = partly {
        let scan = scan_tree(&src, &skip)?;
        unignored = exposed(ask, rel, &scan)?;
        // 里面的规则文件带过去之后又会改变结果，无法预先判断。
        let nested = contents(&scan).any(|p| p.file_name() == Some(IGNORE_FILE.as_ref()));
        // 叠加挂载只能共享整个目录。
        let all_or_nothing = matches!(dirs.placement, Placement::Overlay);
        if nested || (all_or_nothing && !unignored.is_empty()) {
            ui::detail(&tr!(
                "{} 中只有一部分内容被忽略，跳过",
                "only part of {} is ignored, skipped",
                src.display()
            ));
            return Ok(None);
        }
    }
    let skip = |inner: &Path| unignored.contains(inner) || skip(inner);
    let ready = |scan: &TreeScan, how| {
        let names = match partly {
            Some(_) => contents(scan).map(|p| slashed(&rel.join(p))).collect(),
            None => vec![name],
        };
        Ready {
            rel: rel.to_path_buf(),
            count: scan.count(),
            how,
            names,
        }
    };
    if matches!(dirs.placement, Placement::Overlay) {
        let scan = scan_tree(&src, &skip)?;
        let mut out = ready(&scan, How::Mount(TreeScan::default()));
        out.how = How::Mount(scan);
        return Ok(Some(out));
    }
    let scan = steady_copy(&src, &staged, &skip, &dirs.placement)?;
    // 构建可能在扫描之后才开始，此时的产物同样不完整。
    if building() {
        return Ok(None);
    }
    let mv = Move::new(&dirs.root, job.dst);
    correct_paths(rel, &staged, &scan, &mv, job.cfg)?;
    Ok(Some(ready(&scan, How::Install(staged))))
}

fn mount_dir(job: &CacheJob, rel: &Path, scan: &TreeScan) -> Result<Installed> {
    let Some(dirs) = &job.dirs else {
        return Ok(Installed::Occupied);
    };
    let (src, dst) = (dirs.root.join(rel), job.dst.join(rel));
    if !mount_overlay(job.repo, job.dst, &src, &dst)? {
        return Ok(Installed::Occupied);
    }
    let mv = Move::new(&dirs.root, job.dst);
    if let Err(e) = correct_paths(rel, &dst, scan, &mv, job.cfg) {
        release_overlays(job.repo, |m| m.target == dst)?;
        return Err(e);
    }
    Ok(Installed::Yes)
}

/// 这些名字的目录里是工具随时改写的临时内容，少了它们只是重新生成。
const VOLATILE: [&str; 3] = [".cache", "cache", ".vite"];

/// 克隆整个目录，并确认期间源没有变化：否则得到的可能是几个时刻混在一起的内容。
/// 变化只出在 [`VOLATILE`] 目录里时（开发服务器开着就是这样），其余部分前后一致，
/// 从克隆好的副本里去掉这些目录就能用，不必重来。
fn steady_copy(
    src: &Path,
    staged: &Path,
    skip: &(dyn Fn(&Path) -> bool + Sync),
    placement: &Placement,
) -> Result<TreeScan> {
    let mut before = scan_tree(src, skip)?;
    for attempt in 1..=ATTEMPTS {
        let copied = match placement {
            Placement::FullCopy => fs::copy_tree(src, staged, &before),
            _ => fs::clone_tree(src, staged, &before),
        };
        checkpoint::reach(if attempt == 1 {
            "add.cache-cloned"
        } else {
            "add.cache-recloned"
        });
        let after = scan_tree(src, skip)?;
        let steady = same_tree(&before, &after);
        match copied {
            Ok(()) if steady => return Ok(before),
            Ok(()) => {
                if let Some(roots) = volatile_only(&before, &after) {
                    for root in &roots {
                        txn::discard_staged(staged, root)?;
                    }
                    before.without(&roots);
                    return Ok(before);
                }
            }
            Err(e) if steady || attempt == ATTEMPTS => return Err(e),
            Err(_) => {}
        }
        txn::discard_staged(staged, Path::new(""))?;
        before = after;
    }
    bail!(pick(
        "源目录正在被其他程序修改",
        "another program is modifying the source directory"
    ))
}

/// 两次扫描的差别全部落在 [`VOLATILE`] 目录里时，返回这些目录。
fn volatile_only(before: &TreeScan, after: &TreeScan) -> Option<HashSet<PathBuf>> {
    let roots: Option<HashSet<PathBuf>> = changed(before, after)
        .into_iter()
        .map(volatile_root)
        .collect();
    roots.filter(|found| !found.is_empty())
}

/// 两次扫描之间增加、消失或改动过的条目。
fn changed<'a>(a: &'a TreeScan, b: &'a TreeScan) -> Vec<&'a Path> {
    fn one_way<'a>(a: &'a TreeScan, b: &TreeScan, out: &mut Vec<&'a Path>) {
        let files: HashMap<&Path, &FileId> =
            b.files.iter().map(PathBuf::as_path).zip(&b.ids).collect();
        let dirs: HashSet<&Path> = b.dirs.iter().map(PathBuf::as_path).collect();
        let links: HashSet<&(PathBuf, PathBuf)> = b.links.iter().collect();
        let moved = a.files.iter().zip(&a.ids);
        out.extend(
            moved
                .filter(|(rel, id)| files.get(rel.as_path()) != Some(id))
                .map(|(rel, _)| rel.as_path()),
        );
        out.extend(
            a.dirs
                .iter()
                .map(PathBuf::as_path)
                .filter(|d| !dirs.contains(d)),
        );
        out.extend(
            a.links
                .iter()
                .filter(|l| !links.contains(l))
                .map(|l| l.0.as_path()),
        );
    }
    let mut out = Vec::new();
    one_way(a, b, &mut out);
    one_way(b, a, &mut out);
    out
}

/// `rel` 所在的最外层 [`VOLATILE`] 目录。
fn volatile_root(rel: &Path) -> Option<PathBuf> {
    let mut at = PathBuf::new();
    for part in rel.parent()?.components() {
        at.push(part);
        if VOLATILE.iter().any(|name| part.as_os_str() == *name) {
            return Some(at);
        }
    }
    // 这个目录自己整个出现或消失。
    let own = rel.file_name()?;
    VOLATILE
        .iter()
        .any(|name| own == *name)
        .then(|| rel.to_path_buf())
}

fn same_tree(a: &TreeScan, b: &TreeScan) -> bool {
    let links = |t: &TreeScan| -> HashSet<(PathBuf, PathBuf)> { t.links.iter().cloned().collect() };
    let files: HashMap<&Path, &FileId> = a.files.iter().map(PathBuf::as_path).zip(&a.ids).collect();
    a.dirs == b.dirs
        && a.files.len() == b.files.len()
        && b.files
            .iter()
            .zip(&b.ids)
            .all(|(rel, id)| files.get(rel.as_path()) == Some(&id))
        && links(a) == links(b)
}

/// 路径没改完的缓存可能反过来改动源目录，宁可不要。
fn correct_paths(rel: &Path, at: &Path, scan: &TreeScan, mv: &Move, cfg: &Config) -> Result<()> {
    let n = relocate(&Cache { rel, at, scan, mv }, &cfg.relocate)
        .with_context(|| pick("路径重定位失败", "could not correct the paths"))?;
    ui::detail(&tr!(
        "{}: 重定位 {n} 处",
        "{}: {n} paths corrected",
        slashed(rel)
    ));
    Ok(())
}

/// 按策略跳过时返回 `None`。
fn prepare_file(
    job: &CacheJob,
    rel: &Path,
    name: String,
    staged: PathBuf,
) -> Result<Option<Ready>> {
    let Some(local) = &job.local else {
        return Ok(None);
    };
    let src = local.root.join(rel);
    let mut steady = false;
    for _ in 0..ATTEMPTS {
        let before = FileId::read(&src)?;
        match before.kind {
            fs::Kind::File { .. } => {
                if fs::clone_file(&src, &staged).is_err() {
                    if job.cfg.fallback == Fallback::ReflinkOnly || before.size > MAX_PLAIN_COPY {
                        return Ok(None);
                    }
                    fs::copy_file(&src, &staged)?;
                }
                // 带着锁定标志的副本装不进目标，装进去也改不了。
                if fs::is_locked(&before) {
                    fs::unlock(&staged)?;
                }
            }
            fs::Kind::Symlink => {
                let target = std::fs::read_link(&src)?;
                let mv = Move::new(&local.root, job.dst);
                fs::make_link(&src, &mv.retarget(&target).unwrap_or(target), &staged)?;
            }
            _ => return Ok(None),
        }
        steady = FileId::read(&src)? == before;
        if steady {
            break;
        }
        txn::discard_staged(&staged, Path::new(""))?;
    }
    ensure!(
        steady,
        pick(
            "文件正在被其他程序修改",
            "another program is modifying the file"
        )
    );
    Ok(Some(Ready {
        rel: rel.to_path_buf(),
        count: 1,
        how: How::Install(staged),
        names: vec![name],
    }))
}

/// cargo 构建期间会独占锁文件；此时复制 target 会得到写到一半的产物。
fn is_building(dir: &Path) -> bool {
    const LOCKS: [&str; 2] = [".cargo-lock", ".cargo-build-lock"];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    dir.join(".rustc_info.json").exists()
        && entries
            .flatten()
            .any(|e| LOCKS.iter().any(|l| lock::is_held(&e.path().join(l))))
}

fn overlay_lock(repo: &Repo) -> Result<FileLock> {
    Ok(FileLock::exclusive(&repo.state_dir().join("overlay.lock"))?)
}

/// 目标位置已经有别人的内容时返回 `false`。
fn mount_overlay(repo: &Repo, worktree: &Path, lower: &Path, target: &Path) -> Result<bool> {
    let state = repo.state_dir();
    let _guard = overlay_lock(repo)?;
    let layers = state.join("overlay");
    std::fs::create_dir_all(&layers)?;
    let mount = overlay::Mount {
        worktree: worktree.to_path_buf(),
        target: target.to_path_buf(),
        lower: lower.to_path_buf(),
        layer: unique_sibling(&layers.join("layer")),
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 由自己建立挂载点，已经存在就说明不是本次操作的。
    match std::fs::create_dir(target) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        other => other?,
    }
    mount.mount()?;
    let mut all = overlay::load(&state);
    all.push(mount);
    overlay::save(&state, &all)?;
    Ok(true)
}

/// 卸载并清理符合条件的叠加挂载。
pub fn release_overlays(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    if overlay::load(&repo.state_dir()).is_empty() {
        return Ok(0);
    }
    let _active = txn::enter(repo)?;
    release(repo, matches)
}

/// 调用方须阻止状态目录被清理。
fn release(repo: &Repo, matches: impl Fn(&overlay::Mount) -> bool) -> Result<usize> {
    let state = repo.state_dir();
    if overlay::load(&state).is_empty() {
        return Ok(0);
    }
    let _guard = overlay_lock(repo)?;
    let (gone, kept): (Vec<_>, Vec<_>) =
        overlay::load(&state).into_iter().partition(|m| matches(m));
    for mount in &gone {
        mount.unmount()?;
        txn::discard_state(repo, &mount.layer)?;
    }
    overlay::save(&state, &kept)?;
    Ok(gone.len())
}

/// 仍被挂载引用的下层目录。
pub fn overlays_in_use(repo: &Repo) -> Vec<PathBuf> {
    overlay::load(&repo.state_dir())
        .into_iter()
        .map(|m| m.lower)
        .collect()
}

/// 登记拥有 cowwt 状态的仓库，供卸载时逐一清理。
pub fn register_repo(repo: &Repo) -> Result<()> {
    let file = registry_file();
    let _guard = FileLock::exclusive(&file.with_extension("lock"))?;
    let mut all = registered_repos();
    if !all.contains(&repo.common_dir) {
        all.push(repo.common_dir.clone());
        write_atomic(&file, &serde_json::to_vec_pretty(&all)?)?;
    }
    Ok(())
}

pub fn registered_repos() -> Vec<PathBuf> {
    std::fs::read(registry_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn registry_file() -> PathBuf {
    crate::config::home().join("repos.json")
}

/// 移除某个仓库里的 cowwt 状态，保留区除外。只动 `.git/cowwt`，不碰任何 worktree。
/// 有操作正在进行或没能收尾时返回错误，什么都不删。
pub fn purge_state(git: &Git, common_dir: &Path) -> Result<()> {
    let repo = Repo::at(git, common_dir)?;
    ensure!(
        repo.common_dir == common_dir,
        pick("仓库位置已变化", "the repository has moved")
    );
    txn::purge(&repo, || release(&repo, |_| true).map(drop))
}

pub fn baseline_caches(repo: &Repo) -> Vec<String> {
    Baseline::current(repo).map_or_else(Vec::new, |b| b.caches)
}
