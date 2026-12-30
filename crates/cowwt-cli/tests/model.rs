//! 操作序列：执行真实命令，每一步之后检查全部不变量。
//!
//! - `COWWT_MODEL_REPLAY='<起始状态> <操作>,<操作>…'` 只重放这一个序列；
//! - `COWWT_MODEL_SEED=<数字>` 指定随机序列的种子。
//!
//! 失败时输出种子与最短的失败序列，格式就是上面的写法。

mod common;
use common::*;
use std::collections::BTreeMap;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const DEPS: &str = "node_modules";
const DEEP: &str = "packages/a/node_modules";
const CACHES: [&str; 4] = [".next", DEPS, DEEP, "target"];
/// 会提交的路径，不含缓存：规则变化之后缓存可能不再被忽略，但用户不会去提交它。
const TRACKED: [&str; 5] = [".gitignore", "a.txt", LOCK, "packages", "src"];

// ---------- 操作 ----------

/// 起始状态。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Start {
    /// 只有主工作区有缓存。
    Main,
    /// 只有热基线有缓存。
    Baseline,
    /// 三个工作区落后程度不同，各有各的缓存。
    Behind,
}

const STARTS: [Start; 3] = [Start::Main, Start::Baseline, Start::Behind];

/// 在哪个工作区里：`repo` 是主工作区，`last` 是最近新建的。已经移除时这一步什么也不做。
type Where = &'static str;
const PLACES: [Where; 5] = ["repo", "w1", "w2", "w3", "last"];
const COMMANDS: [&str; 3] = ["add", "remove", "refresh"];
const POINTS: [&str; 11] = [
    "observed",
    "capture.listed",
    "capture.cloned",
    "capture.confirming",
    "add.indexing",
    "add.installing",
    "add.installed",
    "add.cache-installing",
    "baseline.switching",
    "baseline.cleaning",
    "remove.marked",
];
/// 带一个位置的操作。
const PLACED: [&str; 17] = [
    "commit", "edit", "merge", "pull", "upgrade", "ci", "next", "vite", "build", "clean", "gone",
    "link", "module", "remove", "warm", "from", "again",
];
/// 不带位置的操作。
const PLAIN: [&str; 5] = ["ignore", "add", "refresh", "clear", "prune"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Plain(&'static str),
    At(&'static str, Where),
    /// 命令停在暂停点时强制终止。
    Kill(&'static str, &'static str),
    /// 命令停在暂停点时，那个工作区改了源码并构建。
    During(&'static str, &'static str, Where),
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Plain(what) => f.write_str(what),
            Self::At(what, at) => write!(f, "{what}:{at}"),
            Self::Kill(command, point) => write!(f, "kill:{command}:{point}"),
            Self::During(command, point, at) => write!(f, "during:{command}:{point}:{at}"),
        }
    }
}

impl FromStr for Op {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        fn pick(all: &[&'static str], one: &str) -> Result<&'static str, String> {
            let found = all.iter().find(|x| **x == one);
            found.copied().ok_or_else(|| format!("不认识 {one}"))
        }
        let parts: Vec<&str> = text.trim().split(':').collect();
        Ok(match parts[..] {
            ["kill", command, point] => {
                Self::Kill(pick(&COMMANDS, command)?, pick(&POINTS, point)?)
            }
            ["during", command, point, at] => Self::During(
                pick(&COMMANDS, command)?,
                pick(&POINTS, point)?,
                pick(&PLACES, at)?,
            ),
            [what, at] => Self::At(pick(&PLACED, what)?, pick(&PLACES, at)?),
            [what] => Self::Plain(pick(&PLAIN, what)?),
            _ => return Err(format!("不认识 {text}")),
        })
    }
}

fn show(start: Start, ops: &[Op]) -> String {
    let ops: Vec<String> = ops.iter().map(Op::to_string).collect();
    format!("{start:?} {}", ops.join(","))
}

fn parse(text: &str) -> (Start, Vec<Op>) {
    let (start, ops) = text.split_once(' ').expect("缺少起始状态");
    let start = STARTS.into_iter().find(|s| format!("{s:?}") == start);
    let ops = ops.split(',').map(|op| op.parse().unwrap());
    (start.expect("不认识的起始状态"), ops.collect())
}

// ---------- 仓库 ----------

type Tree = BTreeMap<String, (String, Vec<u8>)>;

/// 某一时刻的全部内容。
struct Seen {
    dirs: BTreeMap<String, Tree>,
    record: Option<serde_json::Value>,
    kept: Tree,
}

struct World {
    sb: Sandbox,
    repo: PathBuf,
    /// 还在的工作区，主工作区除外。
    live: Vec<String>,
    /// 移除到一半的，不能再作为来源；每留下一个移除标记记一次。
    broken: Vec<String>,
    made: usize,
    written: usize,
    /// 原生 git 检出各个提交的结果。
    references: BTreeMap<String, Tree>,
}

fn is_cache(path: &str) -> bool {
    CACHES.iter().any(|c| {
        path == *c
            || path
                .strip_prefix(c)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// 一项缓存的内容，相对它自己。随时改写的临时目录不算。
fn cache_of(tree: &Tree, name: &str) -> Option<Tree> {
    let inside = tree.iter().filter_map(|(path, entry)| {
        let rest = path.strip_prefix(name)?.strip_prefix('/')?;
        let is_volatile = rest.split('/').any(|part| part == ".vite");
        (!is_volatile).then(|| (rest.to_owned(), entry.clone()))
    });
    let found: Tree = inside.collect();
    (!found.is_empty()).then_some(found)
}

/// 装着的依赖正是这里的锁文件要求的那一版。
fn check_deps(dir: &Path, what: &str) {
    for deps in [DEPS, DEEP] {
        if dir.join(deps).symlink_metadata().is_ok() {
            let found = read(&dir.join(deps).join("dep/version"));
            assert_eq!(
                found,
                read(&dir.join(LOCK)),
                "{what}: {deps} 与锁文件不一致"
            );
        }
    }
}

fn copy_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            link(&std::fs::read_link(&src).unwrap(), &dst);
        } else if kind.is_dir() {
            copy_all(&src, &dst);
        } else {
            let copied = cowwt_core::fs::copy_file(&src, &dst);
            copied.unwrap_or_else(|e| panic!("复制 {}: {e}", src.display()));
        }
    }
    cowwt_core::fs::set_mtime(to, modified(from)).unwrap();
}

impl World {
    fn new(start: Start) -> Self {
        let sb = Sandbox::new();
        let repo = sb.root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        ok(&sb.native(&repo, &["init", "-q"]));
        // 提交之后 git 会在后台整理对象，此时复制仓库，会有文件中途消失。
        ok(&sb.native(&repo, &["config", "maintenance.auto", "false"]));
        let mut world = Self {
            sb,
            repo: repo.clone(),
            live: Vec::new(),
            broken: Vec::new(),
            made: 0,
            written: 0,
            references: BTreeMap::new(),
        };
        write(&repo.join(".gitignore"), "node_modules/\n.next/\ntarget/\n");
        write(&repo.join("packages/a/a.txt"), "a");
        write(&repo.join("packages/b/b.txt"), "b");
        write(&repo.join(LOCK), "v0\n");
        write(&repo.join("a.txt"), "a0\n");
        for i in 0..4 {
            write(&repo.join(format!("src/m0/f{i}.txt")), &format!("f{i}\n"));
        }
        world.commit(&repo);
        for i in 1..=3 {
            if start == Start::Behind || i <= 2 {
                let name = format!("w{i}");
                let args = ["worktree", "add", "-q", "-b", &name, &format!("../{name}")];
                ok(&world.sb.native(&repo, &args));
                let dir = world.sb.root.join(&name);
                world.live.push(name);
                if start == Start::Behind {
                    world.fill(&dir, 600 - 100 * i);
                    write(&repo.join("a.txt"), &format!("behind {i}\n"));
                    write(&repo.join(LOCK), &format!("v{i}\n"));
                    world.commit(&repo);
                }
            }
        }
        world.fill(&repo, 100);
        if start == Start::Baseline {
            world.sb.baseline(&repo, &["refresh"]);
            for name in CACHES {
                std::fs::remove_dir_all(repo.join(name)).unwrap();
            }
        }
        world
    }

    /// 装好依赖并构建，一段时间没有再变。
    fn fill(&self, dir: &Path, age: u64) {
        let version = read(&dir.join(LOCK));
        for deps in [DEPS, DEEP] {
            write(&dir.join(deps).join("dep/version"), &version);
        }
        for deps in [DEPS, DEEP] {
            aged(&dir.join(deps), age);
        }
        aged(&dir.join(LOCK), age);
        for product in [".next", "target"] {
            build(dir, product);
            aged(&dir.join(product), age - 50);
        }
    }

    /// 另一个完全相同的仓库。从头建立一遍要执行很多次 git。
    fn duplicate(&self) -> Self {
        let sb = Sandbox::new();
        copy_all(&self.repo, &sb.root.join("repo"));
        let repo = sb.root.join("repo");
        for name in &self.live {
            let to = sb.root.join(name);
            copy_all(&self.sb.root.join(name), &to);
            // 登记与工作区互相记着对方的绝对路径。
            let registration = repo.join(".git/worktrees").join(name);
            for file in [to.join(".git"), registration.join("gitdir")] {
                let was = std::fs::read_to_string(&file).unwrap();
                let at = |root: &Path| root.to_str().unwrap().replace('\\', "/");
                let now = was.replace(&at(&self.sb.root), &at(&sb.root));
                assert_ne!(now, was);
                std::fs::write(&file, now).unwrap();
            }
        }
        // 编号都变了，让索引重新认识这些文件。
        sb.status(&repo);
        settle();
        Self {
            sb,
            repo,
            live: self.live.clone(),
            broken: self.broken.clone(),
            made: self.made,
            written: self.written,
            references: self.references.clone(),
        }
    }

    fn git(&self, dir: &Path, args: &[&str]) -> bool {
        self.sb.native(dir, args).status.success()
    }

    fn output(&self, args: &[&str]) -> String {
        let out = self.sb.native(&self.repo, args);
        text(&out.stdout).trim().to_owned()
    }

    fn unique(&mut self) -> String {
        self.written += 1;
        format!("{}\n", self.written)
    }

    fn commit(&self, dir: &Path) {
        let mut args = vec!["add", "-A", "--"];
        // 不存在也没有跟踪的路径会让整条命令失败。
        let tracked = text(&self.sb.native(dir, &["ls-files"]).stdout);
        let is_known = |path: &str| {
            let mut tracked = tracked.lines();
            dir.join(path).exists() || tracked.any(|file| Path::new(file).starts_with(path))
        };
        args.extend(TRACKED.iter().filter(|path| is_known(path)));
        assert!(self.git(dir, &args), "{args:?}");
        self.git(dir, &["commit", "-qm", "work"]);
    }

    fn dir(&self, at: &str) -> Option<PathBuf> {
        if at == "repo" {
            return Some(self.repo.clone());
        }
        let name = if at == "last" {
            self.live.iter().rfind(|n| n.starts_with('n'))?
        } else {
            self.live.iter().find(|n| *n == at)?
        };
        Some(self.sb.root.join(name))
    }

    fn see(&self) -> Seen {
        let names = std::iter::once("repo").chain(self.live.iter().map(String::as_str));
        let look = |name: &str| (name.to_owned(), snapshot(&self.sb.root.join(name)));
        let tree = self.sb.kept_tree(&self.repo);
        Seen {
            dirs: names.map(look).collect(),
            record: self.sb.record(&self.repo),
            kept: tree.map(|tree| snapshot(&tree)).unwrap_or_default(),
        }
    }

    // ---------- 执行 ----------

    fn run(&mut self, op: Op) {
        settle();
        match op {
            Op::At(what, at) => {
                let Some(dir) = self.dir(at) else { return };
                match what {
                    "remove" | "warm" | "from" if at == "repo" && what != "from" => {}
                    "remove" => self.command(&["git", "worktree", "remove"], Some(&dir)),
                    "warm" => self.command(&["cowwt", "remove", "--warm"], Some(&dir)),
                    "from" => {
                        self.command(&["cowwt", "baseline", "refresh", "--from"], Some(&dir));
                    }
                    "again" if at != "repo" => self.create_again(&dir),
                    _ => self.work(what, &dir),
                }
            }
            Op::Plain("ignore") => self.toggle_ignore(),
            Op::Plain("add") => self.add(),
            Op::Plain("refresh") => self.command(&["cowwt", "baseline", "refresh"], None),
            Op::Plain("clear") => self.command(&["cowwt", "baseline", "clear"], None),
            Op::Plain(_) => self.command(&["git", "worktree", "prune"], None),
            // 没有可以移除的了。
            Op::Kill("remove", _) | Op::During("remove", ..) if self.live.is_empty() => {}
            Op::Kill(command, point) => self.kill(command, point),
            Op::During(command, point, at) => self.during(command, point, at),
        }
    }

    /// 用户在一个工作区里做的事。
    fn work(&mut self, what: &str, dir: &Path) {
        let new = self.unique();
        match what {
            "commit" => {
                write(&dir.join("a.txt"), &new);
                self.commit(dir);
            }
            "edit" => write(&dir.join("src/m0/f0.txt"), &new),
            "merge" | "pull" => {
                self.commit(dir);
                self.commit(&self.repo);
                let branch = dir.file_name().unwrap().to_str().unwrap();
                let (into, from) = if what == "merge" {
                    (self.repo.as_path(), branch)
                } else {
                    (dir, "main")
                };
                let args = ["merge", "-q", "--no-edit", "-X", "theirs", from];
                if !self.git(into, &args) {
                    self.git(into, &["merge", "--abort"]);
                }
            }
            "upgrade" | "ci" => {
                if what == "upgrade" {
                    write(&dir.join(LOCK), &format!("v{new}"));
                    settle();
                }
                let version = std::fs::read_to_string(dir.join(LOCK)).unwrap_or_default();
                for deps in [DEPS, DEEP] {
                    let parent = dir.join(deps).parent().unwrap().to_owned();
                    if parent.is_dir() && !parent.is_symlink() {
                        let _ = std::fs::remove_dir_all(dir.join(deps));
                        write(&dir.join(deps).join("dep/version"), &version);
                    }
                }
            }
            "next" => build(dir, ".next"),
            "build" => build(dir, "target"),
            "vite" => {
                if dir.join(DEPS).exists() {
                    write(&dir.join(DEPS).join(".vite/x.js"), &new);
                }
            }
            "clean" => {
                for name in CACHES {
                    let _ = std::fs::remove_dir_all(dir.join(name));
                }
            }
            "gone" | "link" | "module" => self.replace(dir, what),
            _ => {}
        }
    }

    /// 把带着缓存的目录 `packages/a` 换成别的；已经不是目录时换回来。
    fn replace(&self, dir: &Path, what: &str) {
        let at = dir.join("packages/a");
        let was_dir = at.join("a.txt").exists() && !at.is_symlink();
        if at.is_symlink() {
            std::fs::remove_file(&at)
                .or_else(|_| std::fs::remove_dir(&at))
                .unwrap();
        } else if at.exists() {
            std::fs::remove_dir_all(&at).unwrap();
        }
        self.git(dir, &["rm", "-rq", "--cached", "packages/a"]);
        if !was_dir {
            write(&at.join("a.txt"), "a");
        } else if what == "link" && cfg!(unix) {
            link(Path::new("b"), &at);
        } else if what == "module" {
            std::fs::create_dir(&at).unwrap();
            let module = format!("160000,{},packages/a", "1".repeat(40));
            self.git(dir, &["update-index", "--add", "--cacheinfo", &module]);
            // 按路径暂存会把空目录当成已删除。
            self.git(dir, &["commit", "-qm", "module"]);
            return;
        }
        self.commit(dir);
    }

    fn toggle_ignore(&self) {
        let path = self.repo.join(".gitignore");
        let rules = read(&path);
        let new = match rules.strip_suffix("target/\n") {
            Some(rest) => rest.to_owned(),
            None => rules + "target/\n",
        };
        write(&path, &new);
        self.commit(&self.repo);
    }

    fn start(&mut self, command: &str) -> (&'static str, Vec<String>) {
        let (program, args): (_, &[&str]) = match command {
            "add" => ("git", &["worktree", "add", "--detach"]),
            "remove" => ("git", &["worktree", "remove"]),
            _ => ("cowwt", &["baseline", "refresh"]),
        };
        let mut args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        match command {
            "add" => args.push(format!("../n{}", self.made)),
            "remove" => args.extend(self.live.first().map(|name| format!("../{name}"))),
            _ => {}
        }
        (program, args)
    }

    fn add(&mut self) {
        let before = self.see();
        let name = format!("n{}", self.made);
        self.made += 1;
        let args = ["worktree", "add", "-q", "-b", &name, &format!("../{name}")];
        let out = self.sb.git(&self.repo, &args);
        ok(&out);
        self.live.push(name.clone());
        self.check_new(&name, Some(&before));
        self.check_step(&before, &[&name], true, false);
    }

    fn command(&mut self, command: &[&str], on: Option<&Path>) {
        let before = self.see();
        let mut args = command[1..].to_vec();
        args.extend(on.map(|dir| dir.to_str().unwrap()));
        let out = match command[0] {
            "git" => self.sb.git(&self.repo, &args),
            _ => self.sb.cowwt(&self.repo, &args),
        };
        self.finished(&out);
        let may_get_worse = command.last() == Some(&"--from") || command.last() == Some(&"clear");
        self.check_step(&before, &[], !may_get_worse, true);
    }

    /// 命令已经结束；移除成功的不再列入。
    fn finished(&mut self, out: &Output) {
        let said = log(out);
        assert!(!said.contains("panicked"), "{said}");
        assert!(matches!(out.status.code(), Some(0 | 1 | 128)), "{said}");
        let root = self.sb.root.clone();
        self.live.retain(|name| root.join(name).exists());
        self.broken.retain(|name| root.join(name).exists());
    }

    /// 目录被手动删除之后用 `add -f` 在原处重建。
    fn create_again(&mut self, dir: &Path) {
        let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
        std::fs::remove_dir_all(dir).unwrap();
        self.live.retain(|n| *n != name);
        self.broken.retain(|n| *n != name);
        let before = self.see();
        let args = ["worktree", "add", "-q", "-f", &format!("../{name}"), &name];
        // 最近新建的可能没有分支。
        let out = self.sb.git(&self.repo, &args);
        if !out.status.success() {
            let args = ["worktree", "add", "-q", "-f", "--detach", args[4]];
            ok(&self.sb.git(&self.repo, &args));
        }
        self.live.push(name.clone());
        self.check_new(&name, Some(&before));
        self.check_step(&before, &[&name], true, false);
    }

    fn kill(&mut self, command: &str, point: &str) {
        let before = self.see();
        let (program, args) = self.start(command);
        let target = args.last().unwrap().trim_start_matches("../").to_owned();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let repo = self.repo.clone();
        let mut changed = Vec::new();
        let is_removal = command == "remove" && point == "remove.marked";
        let marked = marks(&repo, &target);
        // 有改动时 git 会拒绝移除，什么都不删，也就不建立标记。
        let is_clean = is_removal && self.sb.status(&self.sb.root.join(&target)).is_empty();
        match self.sb.pause_or_finish(&repo, program, &args, point) {
            Err(out) => self.finished(&out),
            Ok(run) => {
                run.kill();
                if is_removal {
                    let expected = marked + usize::from(is_clean);
                    assert_eq!(marks(&repo, &target), expected, "{target}: 移除标记");
                }
                if is_clean {
                    // git 已经删掉了一部分。
                    let dir = self.sb.root.join(&target);
                    let _ = std::fs::remove_file(dir.join("a.txt"));
                    let _ = std::fs::remove_file(dir.join(DEPS).join("dep/version"));
                    self.broken.push(target.clone());
                    changed.push(target.as_str());
                }
            }
        }
        // 下一个命令负责收尾。
        ok(&self.sb.git(&self.repo, &["worktree", "prune"]));
        if command == "add" {
            self.made += 1;
            if self.sb.root.join(&target).exists() {
                // 留下了登记。索引已经装入的应当完全可用，还没有装入的由用户重来。
                let registration = self.repo.join(".git/worktrees").join(&target);
                if registration.join("index").exists() {
                    self.check_new(&target, None);
                }
                let args = ["worktree", "remove", "--force", &format!("../{target}")];
                ok(&self.sb.native(&self.repo, &args));
            }
        }
        self.check_step(&before, &changed, true, true);
    }

    fn during(&mut self, command: &str, point: &str, at: &str) {
        let Some(dir) = self.dir(at) else { return };
        let before = self.see();
        let (program, args) = self.start(command);
        let target = args.last().unwrap().trim_start_matches("../").to_owned();
        let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let repo = self.repo.clone();
        let out = match self.sb.pause_or_finish(&repo, program, &args, point) {
            Err(out) => out,
            Ok(run) => {
                self.work("edit", &dir);
                settle();
                build(&dir, "target");
                build(&dir, ".next");
                run.resume()
            }
        };
        self.finished(&out);
        let mut changed = vec![name.as_str()];
        if command == "add" {
            ok(&out);
            self.made += 1;
            self.live.push(target.clone());
            // 来源在途中变化，与之前的样子对不上，只看能不能放在一起。
            self.check_new(&target, None);
            changed.push(&target);
        }
        self.check_step(&before, &changed, true, command != "add");
    }

    // ---------- 不变量 ----------

    fn reference(&mut self, commit: &str) -> &Tree {
        if !self.references.contains_key(commit) {
            let args = ["worktree", "add", "-q", "--detach", "../reference", commit];
            ok(&self.sb.native(&self.repo, &args));
            let at = self.sb.root.join("reference");
            let tree = snapshot(&at);
            let args = ["worktree", "remove", "--force", "../reference"];
            ok(&self.sb.native(&self.repo, &args));
            self.references.insert(commit.to_owned(), tree);
        }
        &self.references[commit]
    }

    /// 源码等价：除了缓存，与原生 git 检出的逐字节相同。
    fn check_sources(&mut self, tree: &Tree, commit: &str, what: &str) {
        let sources: Tree = tree
            .iter()
            .filter(|(path, _)| !is_cache(path))
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        let expected = self.reference(commit);
        let differs = |a: &Tree, b: &Tree| -> Vec<String> {
            let found = a.iter().filter(|(path, entry)| b.get(*path) != Some(entry));
            found.map(|(path, _)| path.clone()).collect()
        };
        let found = (differs(&sources, expected), differs(expected, &sources));
        let same = found == (Vec::new(), Vec::new());
        assert!(same, "{what}: 源码与原生检出的不同: {found:?}");
    }

    /// 单一来源：全部缓存都与同一个来源此前的样子相同。
    fn check_source(&self, tree: &Tree, before: &Seen, what: &str) {
        let got: Vec<(&str, Tree)> = CACHES
            .iter()
            .filter_map(|name| Some((*name, cache_of(tree, name)?)))
            .collect();
        let usable = before.dirs.iter().filter(|(n, _)| !self.broken.contains(n));
        let mut sources = usable.map(|(_, tree)| tree).chain([&before.kept]);
        let fits = |source: &Tree| {
            got.iter()
                .all(|(n, tree)| cache_of(source, n).as_ref() == Some(tree))
        };
        let names: Vec<&str> = got.iter().map(|(name, _)| *name).collect();
        assert!(sources.any(fits), "{what}: {names:?} 不是来自同一个来源");
    }

    fn check_new(&mut self, name: &str, before: Option<&Seen>) {
        let dir = self.sb.root.join(name);
        assert_eq!(self.sb.status(&dir), "", "{name}");
        let head = text(&ok(&self.sb.native(&dir, &["rev-parse", "HEAD"])).stdout);
        let tree = snapshot(&dir);
        self.check_sources(&tree, head.trim(), name);
        check_products(&dir, name);
        check_deps(&dir, name);
        if let Some(before) = before {
            self.check_source(&tree, before, name);
        }
    }

    /// `changed` 是这一步里用户改动过的，以及新建的工作区。
    fn check_step(&mut self, before: &Seen, changed: &[&str], never_worse: bool, cleans: bool) {
        // 不丢用户内容。
        let after = self.see();
        for (name, tree) in &after.dirs {
            if !changed.contains(&name.as_str()) {
                assert!(before.dirs.get(name) == Some(tree), "{name}: 内容变了");
            }
        }
        // 不留残余。
        let stray = std::fs::read_dir(&self.sb.root).unwrap().flatten();
        let stray: Vec<_> = stray
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".cowwt-"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
        let state = self.sb.state(&self.repo);
        let left = std::fs::read_dir(state.join("txn")).into_iter().flatten();
        assert_eq!(left.count(), 0, "没有收尾的事务");
        let listed = std::fs::read_dir(self.repo.join(".git/worktrees"));
        let listed = listed.map_or(0, Iterator::count);
        assert_eq!(listed, self.live.len(), "登记: {:?}", self.live);
        for name in &self.live {
            let expected = self.broken.iter().filter(|n| *n == name).count();
            assert!(marks(&self.repo, name) <= expected, "{name}: 多余的标记");
        }
        if cleans {
            let old = self.sb.old_generations(&self.repo);
            assert!(old.is_empty(), "{old:?}");
        }
        // 热基线。
        if after.record == before.record {
            return;
        }
        let Some(record) = after.record.clone() else {
            assert!(!never_worse, "热基线没了");
            return;
        };
        let commit = record["commit"].as_str().unwrap().to_owned();
        self.check_sources(&after.kept, &commit, "热基线");
        let tree = self.sb.kept_tree(&self.repo).unwrap();
        check_products(&tree, "热基线");
        check_deps(&tree, "热基线");
        // 途中变化过的来源与之前对不上。
        let user_changed = changed.iter().any(|name| before.dirs.contains_key(*name));
        if !user_changed {
            self.check_source(&after.kept, before, "热基线");
        }
        if let (true, Some(old)) = (never_worse, &before.record) {
            self.check_not_worse(old, &record);
        }
    }

    /// 热基线不变差，按默认分支此刻的规则与锁文件判断。
    fn check_not_worse(&self, old: &serde_json::Value, new: &serde_json::Value) {
        let rules = self.output(&["show", "main:.gitignore"]);
        let has_dir = self.output(&["cat-file", "-t", "main:packages/a"]) == "tree";
        let lock = self.output(&["rev-parse", &format!("main:{LOCK}")]);
        let is_valid = |name: &str| match name {
            "target" => rules.contains("target/"),
            DEEP => has_dir,
            _ => true,
        };
        // 是否一致，以及最近变化的时间。
        let read = |record: &serde_json::Value| -> BTreeMap<String, (bool, i64)> {
            let all = record["caches"].as_array().unwrap().iter().map(|c| {
                let locks = c["locks"].as_array().unwrap();
                let ids = locks.iter().flat_map(|l| l["ids"].as_array().unwrap());
                let same = ids.into_iter().any(|id| *id == *lock);
                let name = c["path"].as_str().unwrap().to_owned();
                (name, (same, c["changed"].as_i64().unwrap()))
            });
            all.filter(|(name, _)| is_valid(name)).collect()
        };
        let (mut old, new) = (read(old), read(new));
        let matching = |all: &BTreeMap<String, (bool, i64)>,
                        only: &BTreeMap<String, (bool, i64)>| {
            let shared = all.iter().filter(|(name, _)| only.contains_key(*name));
            shared.filter(|(_, (same, _))| *same).count()
        };
        // 对不上的旧依赖换成了对得上的，也是增多。
        let gained = matching(&new, &old) > matching(&old, &old);
        // 默认分支已经换了锁文件，按旧的装的不再有用。
        old.retain(|name, (same, _)| *same || !name.ends_with(DEPS));
        for (name, (was_same, was)) in &old {
            let Some((same, now)) = new.get(name) else {
                panic!("热基线少了 {name}");
            };
            assert!(*same || !was_same, "{name} 变得与锁文件不一致");
            assert!(gained || now >= was, "{name} 变旧了");
        }
    }
}

// ---------- 运行 ----------

/// 同时只运行一个测试，各自再用多个线程。
static TURN: Mutex<()> = Mutex::new(());

/// 每种起始状态只从头建立一次。
struct Templates {
    worlds: Vec<(Start, World)>,
    _turn: MutexGuard<'static, ()>,
}

impl Templates {
    /// 不支持写时复制的卷上不会建立热基线，跳过需要它的起始状态。
    fn new(starts: &[Start]) -> Self {
        let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        let has_cow = Sandbox::new().supports_cow();
        let usable = starts.iter().filter(|s| has_cow || **s != Start::Baseline);
        Self {
            worlds: usable.map(|s| (*s, World::new(*s))).collect(),
            _turn: turn,
        }
    }

    fn get(&self, start: Start) -> &World {
        &self.worlds.iter().find(|(s, _)| *s == start).unwrap().1
    }

    /// 执行一个序列，返回失败的原因。
    fn run(&self, start: Start, ops: &[Op]) -> Result<(), String> {
        Self::run_from(self.get(start), ops).map(drop)
    }

    /// 在 `world` 的副本上执行，返回执行之后的样子。
    fn run_from(world: &World, ops: &[Op]) -> Result<World, String> {
        let done = catch_unwind(AssertUnwindSafe(|| {
            let mut world = world.duplicate();
            for (i, op) in ops.iter().enumerate() {
                let step = catch_unwind(AssertUnwindSafe(|| world.run(*op)));
                if let Err(e) = step {
                    let why = e
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()));
                    panic!("第 {} 步 {op}: {}", i + 1, why.unwrap_or_default());
                }
            }
            world
        }));
        done.map_err(|e| {
            let why = e.downcast_ref::<String>().cloned();
            why.unwrap_or_else(|| "没有原因".into())
        })
    }

    /// 逐个去掉操作，直到每一步都不可缺少。
    fn shrink(&self, start: Start, mut ops: Vec<Op>) -> Vec<Op> {
        let limit = Instant::now() + Duration::from_secs(60);
        let mut at = 0;
        while at < ops.len() && Instant::now() < limit {
            let mut fewer = ops.clone();
            fewer.remove(at);
            if self.run(start, &fewer).is_err() {
                ops = fewer;
            } else {
                at += 1;
            }
        }
        ops
    }

    /// 执行全部序列，报告失败的那些。开头相同的 `shared` 步只执行一次，各自从那时的副本继续。
    fn run_all(&self, all: &[(Start, Vec<Op>)], shared: usize, what: &str) {
        type Group<'a> = (Start, &'a [Op], Vec<&'a [Op]>);
        let mut groups: Vec<Group> = Vec::new();
        let has = |start: Start| self.worlds.iter().any(|(s, _)| *s == start);
        for (start, ops) in all.iter().filter(|(start, _)| has(*start)) {
            let (head, tail) = ops.split_at(shared);
            match groups.last_mut() {
                Some((s, h, tails)) if s == start && *h == head => tails.push(tail),
                _ => groups.push((*start, head, vec![tail])),
            }
        }
        // 每一步都是真实的命令，一部分时间在等待；处理器再多也别占满。
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        let threads = (cores * 2).clamp(4, 12);
        let (next, failed) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        let is_enough = || failed.lock().unwrap().len() >= 10;
        let fail = |start: Start, ops: Vec<Op>, why: String| {
            failed.lock().unwrap().push((start, ops, why));
        };
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some((start, head, tails)) = groups.get(at) else {
                        break;
                    };
                    let world = match Self::run_from(self.get(*start), head) {
                        Ok(world) => world,
                        Err(why) => {
                            fail(*start, head.to_vec(), why);
                            continue;
                        }
                    };
                    for tail in tails {
                        // 其余的多半是同一个原因。
                        if is_enough() {
                            return;
                        }
                        if let Err(why) = Self::run_from(&world, tail) {
                            fail(*start, [head, *tail].concat(), why);
                        }
                    }
                });
            }
        });
        let mut failed = failed.into_inner().unwrap();
        failed.sort_by_key(|(_, ops, _)| ops.len());
        for (start, ops, why) in &failed {
            eprintln!("失败: {}\n  {why}", show(*start, ops));
        }
        if let Some((start, ops, _)) = failed.first() {
            let shortest = self.shrink(*start, ops.clone());
            panic!(
                "{what}: {} 个序列失败，最短的用 COWWT_MODEL_REPLAY='{}' 重放",
                failed.len(),
                show(*start, &shortest)
            );
        }
    }
}

/// 只重放指定的序列时，其余测试都跳过。
fn is_replaying() -> bool {
    std::env::var_os("COWWT_MODEL_REPLAY").is_some()
}

#[test]
fn sequences_replayed() {
    let Ok(sequence) = std::env::var("COWWT_MODEL_REPLAY") else {
        return;
    };
    let (start, ops) = parse(&sequence);
    let templates = Templates::new(&[start]);
    if let Err(why) = templates.run(start, &ops) {
        panic!("{why}");
    }
}

#[test]
fn sequences_can_be_written_down() {
    let ops = [
        Op::Plain("add"),
        Op::At("merge", "w1"),
        Op::Kill("remove", "remove.marked"),
        Op::During("add", "capture.cloned", "repo"),
    ];
    let written = show(Start::Behind, &ops);
    let (start, read) = parse(&written);
    assert_eq!((start, &read[..]), (Start::Behind, &ops[..]), "{written}");
}

/// 每一种操作一个，作用在最能看出差别的位置。
fn operations() -> Vec<Op> {
    let mut all: Vec<Op> = PLAIN.map(Op::Plain).into();
    for what in PLACED {
        let at = match what {
            "gone" | "link" | "module" | "vite" => "repo",
            "edit" | "build" => "repo",
            _ => "w1",
        };
        all.push(Op::At(what, at));
    }
    for (command, point) in [
        ("add", "capture.cloned"),
        ("add", "add.installed"),
        ("remove", "remove.marked"),
        ("refresh", "baseline.switching"),
    ] {
        all.push(Op::Kill(command, point));
    }
    for (command, point) in [("add", "capture.listed"), ("refresh", "capture.cloned")] {
        all.push(Op::During(command, point, "repo"));
    }
    all
}

/// 从一种起始状态出发，任意两个操作的全部排列，然后新建一个工作区。
fn every_pair(start: Start) {
    if is_replaying() {
        return;
    }
    let ops = operations();
    let mut all = Vec::new();
    for first in &ops {
        for second in &ops {
            all.push((start, vec![*first, *second, Op::Plain("add")]));
        }
    }
    Templates::new(&[start]).run_all(&all, 1, "两个操作的排列");
}

#[test]
fn sequences_from_main() {
    every_pair(Start::Main);
}

#[test]
fn sequences_from_baseline() {
    every_pair(Start::Baseline);
}

#[test]
fn sequences_from_behind() {
    every_pair(Start::Behind);
}

/// `steps` 的全部排列中，满足“前者先于后者”的那些。
fn orders(steps: &[char], before: &[(char, char)]) -> Vec<Vec<char>> {
    fn extend(done: &[char], left: &[char], out: &mut Vec<Vec<char>>) {
        if left.is_empty() {
            out.push(done.to_vec());
        }
        for (i, step) in left.iter().enumerate() {
            let rest = [&left[..i], &left[i + 1..]].concat();
            extend(&[done, &[*step]].concat(), &rest, out);
        }
    }
    let mut out = Vec::new();
    extend(&[], steps, &mut out);
    out.retain(|order| {
        let at = |c: char| order.iter().position(|s| *s == c);
        before.iter().all(|(a, b)| at(*a) < at(*b))
    });
    out
}

/// 合并、构建与移除各个工作区的先后，热基线因此经历各种更新与保留。
#[test]
fn sequences_of_hand_overs() {
    if is_replaying() {
        return;
    }
    // m 合并 w2；b 在旧源码的 w1 里构建；v、w、x 移除各个工作区。
    let steps = ['m', 'b', 'v', 'w', 'x'];
    let orders = orders(&steps, &[('b', 'v'), ('m', 'w'), ('m', 'x')]);
    assert_eq!(orders.len(), 20);
    let to_ops = |order: &Vec<char>| {
        let mut ops = vec![Op::At("clean", "w1"), Op::At("commit", "w2")];
        for step in order {
            let at = match step {
                'm' | 'w' => "w2",
                'x' => "w3",
                _ => "w1",
            };
            match step {
                'm' => ops.push(Op::At("merge", at)),
                'b' => ops.push(Op::At("build", at)),
                _ => {
                    // 新装的依赖；不比热基线差时才移交得了，否则照常移除。
                    if *step != 'v' {
                        ops.push(Op::At("ci", at));
                    }
                    ops.push(Op::At("warm", at));
                    ops.push(Op::At("remove", at));
                }
            }
        }
        ops.extend(["add", "refresh", "add"].map(Op::Plain));
        ops
    };
    let mut all = Vec::new();
    for start in [Start::Main, Start::Behind] {
        all.extend(orders.iter().map(|order| (start, to_ops(order))));
    }
    Templates::new(&STARTS).run_all(&all, 0, "移交的先后");
}

/// 简单的伪随机数，同一个种子总是得到同一个序列。
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((x ^ (x >> 31)) % limit as u64).unwrap()
    }

    fn pick<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }

    fn op(&mut self) -> Op {
        match self.below(10) {
            0 => Op::Kill(self.pick(&COMMANDS), self.pick(&POINTS)),
            1 => Op::During(self.pick(&COMMANDS), self.pick(&POINTS), self.pick(&PLACES)),
            2..=4 => Op::Plain(self.pick(&PLAIN)),
            _ => Op::At(self.pick(&PLACED), self.pick(&PLACES)),
        }
    }
}

fn long_sequences(seed: u64, count: u64) -> Vec<(Start, Vec<Op>)> {
    let sequence = |i: u64| {
        let mut random = Random(seed.wrapping_mul(1000).wrapping_add(i));
        let start = random.pick(&STARTS);
        (start, (0..25).map(|_| random.op()).collect())
    };
    (0..count).map(sequence).collect()
}

#[test]
fn sequences_with_a_fixed_seed() {
    if is_replaying() {
        return;
    }
    Templates::new(&STARTS).run_all(&long_sequences(1, 40), 0, "固定种子的长序列");
}

#[test]
fn sequences_with_a_new_seed() {
    if is_replaying() {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let seed = std::env::var("COWWT_MODEL_SEED").map_or_else(
        |_| u64::from(now.unwrap().subsec_nanos()),
        |seed| seed.parse().expect("COWWT_MODEL_SEED 应当是数字"),
    );
    eprintln!("COWWT_MODEL_SEED={seed}");
    Templates::new(&STARTS).run_all(&long_sequences(seed, 40), 0, &format!("种子 {seed}"));
}
