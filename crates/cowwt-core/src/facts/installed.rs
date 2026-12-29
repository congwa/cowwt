//! `node_modules` 有没有装完，是不是照着现在的锁文件装的。
//!
//! 包管理器在最后一步写下标记，标记里又记着装了什么。所以两个问题都有确切的答案，不必从
//! 时间上猜：没有标记，就是没有装完或无从确认；标记里记的与锁文件对不上，就是换过锁文件。
//! 确认不了的一律当作不完整，不带入。
//!
//! 从本地目录复制进来的包，内容取决于装的那一刻那个目录里是什么，锁文件里没有记，同样确认
//! 不了。
//!
//! bun 不写标记。yarn 2 以上在执行安装脚本之前就写好了标记。两者都确认不了。

use super::locks::{above, joined, names};
use crate::fs::{bulk, FileId, Kind, TreeScan};
use cowwt_decide::Time;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

pub(super) const MODULES: &str = "node_modules";
/// 目录比标记晚这么多以内，仍然是同一次安装：标记与目录不是同一时刻写下的。npm 判断自己
/// 的标记是否过期时，用的也是这个数。
pub(super) const JITTER: Time = 10_000_000;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Npm,
    Pnpm,
    /// 1.x。
    Yarn,
    /// 它的标记说明不了有没有装完。
    Unclear,
}

/// npm 的标记，其中列出了每一个包。
pub(super) const NPM_MARKER: &str = ".package-lock.json";
const MARKERS: [(&str, Tool); 4] = [
    (NPM_MARKER, Tool::Npm),
    (".modules.yaml", Tool::Pnpm),
    (".yarn-integrity", Tool::Yarn),
    (".yarn-state.yml", Tool::Unclear),
];
/// pnpm 装完时留下的锁文件副本，相对 `node_modules`。
const PNPM_COPY: &str = ".pnpm/lock.yaml";
/// pnpm 存放全部包的地方，相对 `node_modules`。
const PNPM_STORE: &str = ".pnpm";

/// `cache` 是不是 `node_modules`。
pub(crate) fn is_modules(cache: &str) -> bool {
    cache.rsplit('/').next() == Some(MODULES)
}

/// 一次完整的安装。monorepo 里各个包的 `node_modules` 由同一次安装建立，标记只有一份。
#[derive(Debug)]
pub(crate) struct Install {
    /// 装完的时刻。
    pub at: Time,
    /// 照着现在的锁文件装的。
    pub by_lock: bool,
    /// 在哪个目录里执行的，以 `/` 分隔，根目录是空字符串。
    home: String,
    /// 应当存在的目录与链接，路径相对 `home`。
    listed: Vec<Listed>,
    /// `listed` 包括每一个包，连嵌套在别的包里面的也在内。
    is_thorough: bool,
}

#[derive(Debug)]
struct Listed {
    /// 在其中任何一处都行。
    places: Vec<String>,
    /// 工作区里自己的包以链接的形式放在 `node_modules` 里。`None` 表示哪种都行。
    is_link: Option<bool>,
}

impl Listed {
    fn at(places: impl IntoIterator<Item = String>) -> Self {
        let places = places.into_iter().map(|path| path.replace('\\', "/"));
        Self {
            places: places.collect(),
            is_link: None,
        }
    }
}

type Slot = Arc<OnceLock<Option<Arc<Install>>>>;

/// 各个目录里的安装。标记与锁文件变过之后才重新读取。
#[derive(Debug, Default)]
pub(super) struct Installs(Mutex<HashMap<PathBuf, (Seen, Slot)>>);

/// 各个标记与锁文件当时的样子。
type Seen = Vec<Option<FileId>>;

/// `cache` 是在哪个目录里装的：向上第一个有锁文件或标记的。
pub(crate) fn home<'a>(root: &Path, cache: &'a str) -> Option<&'a str> {
    let has = |dir: &str, name: &str| root.join(joined(dir, name)).is_file();
    above(cache).find(|dir| {
        let modules = joined(dir, MODULES);
        names(cache).iter().any(|name| has(dir, name))
            || MARKERS.iter().any(|(name, _)| has(&modules, name))
    })
}

/// 装 `cache` 的那一次安装最近写下标记的时刻。只看文件的时间，不读内容。
pub(super) fn marked_at(root: &Path, cache: &str) -> Option<Time> {
    let modules = root.join(home(root, cache)?).join(MODULES);
    let time = |(name, _): &(&str, Tool)| {
        let id = FileId::read(&modules.join(name)).ok();
        id.filter(FileId::is_file).map(|id| id.mtime)
    };
    MARKERS.iter().filter_map(time).max()
}

impl Installs {
    /// 装好 `cache` 的那一次安装；没有装完或无从确认时为 `None`。
    pub fn find(&self, root: &Path, cache: &str) -> Option<Arc<Install>> {
        let home = home(root, cache)?;
        let at = root.join(home);
        let modules = at.join(MODULES);
        let id = |path: PathBuf| FileId::read(&path).ok().filter(FileId::is_file);
        let markers: Seen = MARKERS
            .iter()
            .map(|(name, _)| id(modules.join(name)))
            .collect();
        let found = MARKERS.iter().zip(&markers);
        let latest = found
            .filter_map(|((name, tool), id)| Some((id.as_ref()?.mtime, *name, *tool)))
            .max_by_key(|(at, ..)| *at)?;
        let mut seen = markers;
        seen.extend(names(cache).iter().map(|name| id(at.join(name))));
        seen.push(id(modules.join(PNPM_COPY)));
        let slot = {
            let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = all
                .entry(at.clone())
                .or_insert_with(|| (seen.clone(), Slot::default()));
            if entry.0 != seen {
                *entry = (seen, Slot::default());
            }
            entry.1.clone()
        };
        // 不在锁里读，理由与锁文件的内容编号相同。
        slot.get_or_init(|| read(&at, home, latest).map(Arc::new))
            .clone()
    }
}

fn read(at: &Path, home: &str, (time, marker, tool): (Time, &str, Tool)) -> Option<Install> {
    let modules = at.join(MODULES);
    let text = |path: PathBuf| std::fs::read(path).ok();
    let marker = text(modules.join(marker))?;
    let (by_lock, listed): (bool, Vec<Listed>) = match tool {
        Tool::Unclear => return None,
        Tool::Npm => {
            let marker: NpmLock = serde_json::from_slice(&marker).ok()?;
            if marker.packages.values().any(NpmPackage::is_copied) {
                return None;
            }
            let names = ["npm-shrinkwrap.json", "package-lock.json"];
            let lock = names.iter().find_map(|name| text(at.join(name)));
            let lock = lock.and_then(|lock| serde_json::from_slice::<NpmLock>(&lock).ok());
            let by_lock = lock.is_some_and(|lock| marker.follows(&lock));
            let listed = marker.packages.into_iter().map(|(path, package)| Listed {
                places: vec![path],
                is_link: Some(package.link),
            });
            (by_lock, listed.collect())
        }
        Tool::Pnpm => {
            let lock = text(at.join("pnpm-lock.yaml"));
            let copy = text(modules.join(PNPM_COPY));
            let is_copied = |line: &[u8]| String::from_utf8_lossy(line).contains("type: directory");
            if copy.as_ref().is_some_and(|copy| lines(copy).any(is_copied)) {
                return None;
            }
            let same = lock
                .zip(copy.as_ref())
                .is_some_and(|(a, b)| lines(pnpm_main(&a)).eq(lines(pnpm_main(b))));
            // 这种布局把包都放到最外层，放不下的才留在各个项目里。
            let is_hoisted = lines(&marker).any(|line| {
                let line = String::from_utf8_lossy(line);
                line.contains("nodeLinker") && line.contains("hoisted")
            });
            let listed = copy.map(|copy| pnpm_packages(pnpm_main(&copy), is_hoisted));
            (same, listed.unwrap_or_default())
        }
        Tool::Yarn => {
            let marker: YarnMarker = serde_json::from_slice(&marker).ok()?;
            // 只有本地目录没有来处；压缩包有校验和，链接不复制内容。
            let is_copied =
                |(key, from): (&String, &String)| from.is_empty() && !key.contains("@link:");
            if marker.entries.iter().any(is_copied) {
                return None;
            }
            let lock = text(at.join("yarn.lock")).and_then(|lock| String::from_utf8(lock).ok());
            let is_whole = marker.is_whole();
            let entries = lock.and_then(|lock| yarn_entries(&lock));
            // 锁文件换过的话，里面列的就不是当时装的那些了。
            let entries = entries.filter(|entries| {
                let sources = entries.iter().map(|(key, entry)| (key, &entry.from));
                sources.collect::<HashMap<_, _>>() == marker.entries.iter().collect()
            });
            let same = entries.is_some();
            let entries = entries.unwrap_or_default();
            let folders = marker.folders.iter().map(|f| Listed::at([f.clone()]));
            let packages = yarn_packages(&entries).into_iter();
            let packages =
                packages.map(|name| Listed::at(marker.folders.iter().map(|f| joined(f, name))));
            (is_whole && same, folders.chain(packages).collect())
        }
    };
    Some(Install {
        at: time,
        by_lock,
        home: home.to_owned(),
        listed,
        is_thorough: tool == Tool::Npm,
    })
}

/// pnpm 的锁文件里关于依赖的那一段。指定了 pnpm 自己的版本时，前面另有一段只说明那个版本，
/// 装完时留下的副本里没有它。
fn pnpm_main(lock: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut at = 0;
    for line in lock.split_inclusive(|b| *b == b'\n') {
        at += line.len();
        if line.trim_ascii_end() == b"---" {
            start = at;
        }
    }
    &lock[start..]
}

/// pnpm 的锁文件里，各个项目直接依赖的包。可选的可能不适用于这个系统，不算。
fn pnpm_packages(lock: &[u8], is_hoisted: bool) -> Vec<Listed> {
    let mut out = Vec::new();
    let mut modules: Option<String> = None;
    let (mut is_inside, mut is_needed) = (false, false);
    for line in lines(lock) {
        let line = String::from_utf8_lossy(line);
        let indent = line.len() - line.trim_start().len();
        let key = line.trim().strip_suffix(':');
        let key = key.map(|key| key.trim_matches(['\'', '"']));
        match indent {
            _ if line.is_empty() => {}
            0 => is_inside = line == "importers:",
            2 if is_inside => {
                let project = key.filter(|p| !p.split('/').any(|part| part == ".."));
                modules = project.map(|p| joined(if p == "." { "" } else { p }, MODULES));
                is_needed = false;
            }
            4 if is_inside => {
                is_needed = matches!(key, Some("dependencies" | "devDependencies"));
            }
            6 if is_inside && is_needed => {
                if let Some((modules, name)) = modules.as_ref().zip(key) {
                    let outer = is_hoisted.then(|| joined(MODULES, name));
                    out.push(Listed::at([joined(modules, name)].into_iter().chain(outer)));
                }
            }
            _ => {}
        }
    }
    out
}

/// 逐行，不计换行的写法：git 检出锁文件时可能转换换行。
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|b| *b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

/// npm 的锁文件与它的标记格式相同，标记里只列出实际装好的。
#[derive(Debug, Deserialize)]
struct NpmLock {
    /// 1 版的锁文件没有这一项，无从比较。
    packages: HashMap<String, NpmPackage>,
}

#[derive(Debug, Deserialize)]
struct NpmPackage {
    version: Option<String>,
    resolved: Option<String>,
    integrity: Option<String>,
    #[serde(default)]
    link: bool,
    #[serde(default)]
    optional: bool,
    #[serde(default, rename = "devOptional")]
    dev_optional: bool,
}

impl NpmPackage {
    /// 从本地目录复制来的（`install-links`）。压缩包有校验和，链接不复制内容。
    fn is_copied(&self) -> bool {
        let is_local = |from: &String| from.starts_with("file:");
        !self.link && self.integrity.is_none() && self.resolved.as_ref().is_some_and(is_local)
    }

    fn is(&self, other: &Self) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) => a == b,
            // 可以设置为不写入锁文件。
            _ => true,
        };
        self.version == other.version
            && self.link == other.link
            && same(&self.resolved, &other.resolved)
            && same(&self.integrity, &other.integrity)
    }
}

impl NpmLock {
    /// 装好的每个包都是 `lock` 里的那一个，`lock` 里的也都装好了。可选的包装不上不算错。
    fn follows(&self, lock: &Self) -> bool {
        let is_same = |(at, have): (&String, &NpmPackage)| {
            lock.packages.get(at).is_some_and(|want| have.is(want))
        };
        let is_done = |(at, want): (&String, &NpmPackage)| {
            let is_package = at.split('/').any(|part| part == MODULES);
            !is_package || want.optional || want.dev_optional || self.packages.contains_key(at)
        };
        self.packages.iter().all(is_same) && lock.packages.iter().all(is_done)
    }
}

#[derive(Debug, Deserialize)]
struct YarnMarker {
    #[serde(default)]
    flags: Vec<String>,
    /// 锁文件里的每一条，以及它来自哪里。
    #[serde(rename = "lockfileEntries")]
    entries: HashMap<String, String>,
    /// 各处的 `node_modules`。
    #[serde(default, rename = "modulesFolders")]
    folders: Vec<String>,
}

impl YarnMarker {
    /// 没有只装其中一部分。
    fn is_whole(&self) -> bool {
        let is_partial = |flag: &String| flag == "production" || flag.starts_with("focus");
        !self.flags.iter().any(is_partial)
    }
}

/// `yarn.lock` 里的一条。
#[derive(Debug, Clone, Default)]
struct YarnEntry {
    from: String,
    needs: Vec<String>,
    /// 不适用于这个系统时可以不装的。
    may_need: Vec<String>,
}

/// `yarn.lock` 里的每一条。看不懂时为 `None`。
fn yarn_entries(lock: &str) -> Option<HashMap<String, YarnEntry>> {
    let mut out = HashMap::new();
    let (mut keys, mut entry) = (Vec::new(), YarnEntry::default());
    let mut section = "";
    let is_content = |l: &&str| !l.is_empty() && !l.starts_with('#');
    for line in lock.lines().filter(is_content) {
        if !line.starts_with(' ') {
            let entry = std::mem::take(&mut entry);
            let done = std::mem::replace(&mut keys, yarn_keys(line)?).into_iter();
            out.extend(done.map(|key| (key, entry.clone())));
        } else if let Some(needed) = line.strip_prefix("    ") {
            let list = match section {
                "dependencies:" => &mut entry.needs,
                "optionalDependencies:" => &mut entry.may_need,
                _ => continue,
            };
            let (name, range) = needed.rsplit_once(" \"").or(needed.split_once(' '))?;
            let part = |text: &str| text.trim_matches('"').to_owned();
            list.push(format!("{}@{}", part(name), part(range)));
        } else {
            section = line.trim();
            if let Some(from) = section.strip_prefix("resolved ") {
                entry.from = serde_json::from_str(from).unwrap_or_else(|_| from.to_owned());
            }
        }
    }
    out.extend(keys.into_iter().map(|key| (key, entry.clone())));
    Some(out)
}

/// 一定会装的包的名字。同名的可以有几个版本，总有一个放在外层。
fn yarn_packages(entries: &HashMap<String, YarnEntry>) -> HashSet<&str> {
    let mut optional: HashSet<&str> = HashSet::new();
    let mut rest: Vec<&String> = entries.values().flat_map(|e| &e.may_need).collect();
    while let Some(key) = rest.pop() {
        if optional.insert(key) {
            rest.extend(entries.get(key).into_iter().flat_map(|e| &e.needs));
        }
    }
    let needed = entries
        .keys()
        .filter(|key| !optional.contains(key.as_str()));
    // 名字本身可以以 `@` 开头。
    needed
        .filter_map(|key| key.get(1..)?.find('@').map(|at| &key[..=at]))
        .collect()
}

/// `a@^1, "b@>=1, <2":` 这样的一行。
fn yarn_keys(line: &str) -> Option<Vec<String>> {
    let mut rest = line.strip_suffix(':')?;
    let mut out = Vec::new();
    loop {
        let end = if rest.starts_with('"') {
            let mut is_escaped = false;
            let closing = rest.char_indices().skip(1).find(|(_, c)| {
                let is_end = *c == '"' && !is_escaped;
                is_escaped = *c == '\\' && !is_escaped;
                is_end
            });
            closing?.0 + 1
        } else {
            rest.find(',').unwrap_or(rest.len())
        };
        let (key, after) = rest.split_at(end);
        out.push(if key.starts_with('"') {
            serde_json::from_str(key).ok()?
        } else {
            key.to_owned()
        });
        if after.is_empty() {
            return Some(out);
        }
        rest = after.strip_prefix(", ")?;
    }
}

/// 逐层核对 `node_modules` 从装完到现在没有增减过包。`since` 是装完或带入的时刻，较晚的那个。
///
/// 决定来源时只看第一层，这里已经有了完整的清单，于是看到底。`is_skipped` 说明哪些内容
/// 本来就不带。
pub(crate) fn is_whole(
    root: &Path,
    cache: &str,
    scan: &TreeScan,
    own: Time,
    since: Time,
    install: Option<&Install>,
    is_skipped: impl Fn(&Path) -> bool,
) -> bool {
    let limit = since.saturating_add(JITTER);
    let at = root.join(cache);
    let is_settled = |rel: &Path, time: Time| time <= limit || is_by_tool(&at, rel, time, since);
    let mut dirs = scan.dirs.iter().zip(&scan.dir_times);
    let is_untouched = dirs.all(|(rel, time)| !holds_packages(rel) || is_settled(rel, *time))
        // 有包的清单时，少了哪个一查便知。
        && (install.is_some_and(|i| i.is_thorough) || is_settled(Path::new(""), own));
    let links: HashSet<&Path> = scan.links.iter().map(|(at, _)| at.as_path()).collect();
    let is_present = |path: String, is_link: Option<bool>| {
        let Some(rel) = path.strip_prefix(cache).and_then(|r| r.strip_prefix('/')) else {
            // 同一次安装的其他部分。
            return root.join(path).symlink_metadata().is_ok();
        };
        // Windows 上清单里的分隔符不同。
        let rel = &Path::new(rel).components().collect::<PathBuf>();
        (is_link != Some(true) && super::times::has_dir(scan, rel))
            || (is_link != Some(false) && links.contains(rel.as_path()))
            || is_skipped(rel)
    };
    is_untouched
        && install.is_none_or(|i| {
            let mut all = i.listed.iter();
            all.all(|one| {
                let mut places = one.places.iter();
                places.any(|at| is_present(joined(&i.home, at), one.is_link))
            })
        })
}

/// `rel`（相对 `node_modules`）是一个包，或者直接放着各个包的目录。
fn holds_packages(rel: &Path) -> bool {
    // 别的工具建立的隐藏目录里面怎样都行。
    if super::times::is_foreign(rel) {
        return false;
    }
    let up = rel.parent().unwrap_or(Path::new(""));
    is_shelf(rel) || is_shelf(up) && up.file_name() != Some(PNPM_STORE.as_ref())
}

/// `rel`（相对 `node_modules`）里直接放着各个包，它自己不是一个包。
fn is_shelf(rel: &Path) -> bool {
    let is_modules = |dir: &Path| dir == Path::new("") || dir.file_name() == Some(MODULES.as_ref());
    let is_scope = || {
        let name = rel.file_name().map(OsStr::to_string_lossy);
        name.is_some_and(|n| n.starts_with('@')) && rel.parent().is_some_and(is_modules)
    };
    is_modules(rel) || rel == Path::new(PNPM_STORE) || is_scope()
}

/// `modules` 里的目录 `rel` 在装完（`since`）之后的 `time` 变过，是不是只因为有工具在里面写了
/// 自己的东西：prisma、electron 会把下载的程序放进自己的包，vite 会建立 `.vite`。
///
/// 是的话，那一刻写下的文件或目录应当还在。换过的包，整个目录都是后来新建的；删掉了什么的，
/// 找不到能对得上的。
pub(super) fn is_by_tool(modules: &Path, rel: &Path, time: Time, since: Time) -> bool {
    let limit = since.saturating_add(JITTER);
    let dir = modules.join(rel);
    if time <= limit {
        return false;
    }
    let is_shelf = is_shelf(rel);
    let is_old = |id: FileId| id.born(&dir).is_some_and(|born| born <= limit);
    if !is_shelf && !FileId::read(&dir).is_ok_and(is_old) {
        return false;
    }
    let is_then = |at: Time| time.abs_diff(at) <= JITTER.unsigned_abs();
    let explains = |entry: &bulk::Found| {
        let (name, id) = (&entry.name, &entry.id);
        let is_hidden = || name.to_string_lossy().starts_with('.');
        let is_new = || id.born(&dir.join(name)).is_some_and(is_then);
        match id.kind {
            // 删除一个目录里的内容也会改动它的 `ctime`，所以只看建立的时间。
            Kind::Dir if is_shelf => is_hidden() && !super::times::is_installed(name) && is_new(),
            Kind::Dir => name != MODULES && is_new(),
            Kind::Symlink => !is_shelf && is_new(),
            // 先下载到别处再改名的，`ctime` 是改名的时刻。
            _ => is_then(id.ctime) || is_new(),
        }
    };
    bulk::read_dir(&dir).is_ok_and(|all| all.iter().any(explains))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::facts::cache::{examine, Detail};
    use crate::facts::carried::Filled;
    use crate::facts::locks::LockFiles;
    use crate::fs::set_mtime;
    use crate::git::index::HashKind;
    use cowwt_decide::State;
    use std::time::{Duration, SystemTime};

    const PNPM_LOCK: &str = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      dep:\n        specifier: ^1\n        version: 1.0.0\n\n  'packages/a':\n    devDependencies:\n      dep:\n        specifier: ^1\n        version: 1.0.0\n\n  packages/b: {}\n\npackages:\n\n  dep@1.0.0:\n    resolution: {integrity: x}\n";
    const YARN_LOCK: &str = "# yarn lockfile v1\n\n\n\"@s/a@^1.0.0\", \"@s/a@^1.1.0\":\n  version \"1.1.0\"\n  resolved \"https://r/a.tgz#1\"\n  dependencies:\n    b \"1\"\n\nb@1:\n  version \"1.0.0\"\n  resolved \"https://r/b.tgz#2\"\n\nlocal@link:x:\n  version \"1.0.0\"\n";
    const YARN_MARKER: &str = r#"{"flags": [], "modulesFolders": ["node_modules"], "lockfileEntries":
        {"@s/a@^1.0.0": "https://r/a.tgz#1", "@s/a@^1.1.0": "https://r/a.tgz#1",
         "b@1": "https://r/b.tgz#2", "local@link:x": ""}}"#;

    /// 装在一个临时目录里的项目。
    struct Project(tempfile::TempDir);

    impl Project {
        /// `(路径, 内容, 多少秒之前写的)`；目录的时间与其中最早写下的相同。
        fn new(files: &[(&str, &str, u64)]) -> Self {
            let it = Self(tempfile::tempdir().unwrap());
            for (rel, text, _) in files {
                it.write(rel, text);
            }
            for (rel, _, age) in files {
                for at in Path::new(rel).ancestors().filter(|a| *a != Path::new("")) {
                    it.age(at.to_str().unwrap(), *age);
                }
            }
            it
        }

        fn write(&self, rel: &str, text: &str) {
            let at = self.0.path().join(rel);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }

        fn age(&self, rel: &str, secs: u64) {
            let at = SystemTime::now() - Duration::from_secs(secs);
            set_mtime(&self.0.path().join(rel), at).unwrap();
        }

        /// 决定来源时得出的结论。
        fn look(&self, cache: &str) -> Detail {
            let (locks, filled) = (LockFiles::default(), &Filled::Never);
            let skip = |_: &Path| false;
            examine(self.0.path(), cache, filled, &locks, HashKind::Sha1, &skip)
        }

        /// 采集时逐层核对的结论。
        fn is_whole(&self, cache: &str) -> bool {
            let (root, installs) = (self.0.path(), Installs::default());
            let Some(install) = installs.find(root, cache) else {
                return false;
            };
            let at = root.join(cache);
            let scan = crate::fs::scan(&at, &|_| false).unwrap().sound().unwrap();
            let own = FileId::read(&at).unwrap().mtime;
            is_whole(root, cache, &scan, own, install.at, Some(&install), |_| {
                false
            })
        }

        /// 完整，并且照着现在的锁文件装的。
        #[track_caller]
        fn assert_good(&self, cache: &str) {
            let seen = self.look(cache);
            assert_eq!((seen.state, seen.locks.len()), (State::Intact, 1));
            assert!(self.is_whole(cache));
        }

        #[track_caller]
        fn assert_other_lock(&self) {
            let seen = self.look(MODULES);
            assert_eq!((seen.state, seen.locks.len()), (State::Intact, 0));
        }

        #[track_caller]
        fn assert_partial(&self) {
            assert_eq!(self.look(MODULES).state, State::Partial);
        }
    }

    fn npm(marker: &str, lock: &str) -> Project {
        Project::new(&[
            ("package-lock.json", lock, 60),
            ("node_modules/dep/i.js", "x", 61),
            ("node_modules/@s/b/i.js", "x", 61),
            ("node_modules/.package-lock.json", marker, 60),
        ])
    }

    /// 两个包，`more` 接在后面。
    fn packages(version: &str, more: &str) -> String {
        format!(
            r#"{{"lockfileVersion": 3, "packages": {{
                "node_modules/dep": {{"version": "{version}", "resolved": "r", "integrity": "i"}},
                "node_modules/@s/b": {{"version": "2.0.0"}}{more}}}}}"#
        )
    }

    #[test]
    fn npm_lists_what_it_installed() {
        let lock = |more: &str| packages("1.0.0", &format!(r#", "": {{"name": "x"}}{more}"#));
        let marker = packages("1.0.0", "");
        npm(&marker, &lock("")).assert_good(MODULES);
        let optional = r#", "node_modules/fsevents": {"version": "1.0.0", "optional": true}"#;
        npm(&marker, &lock(optional)).assert_good(MODULES);

        // 锁文件已经换过。锁文件的时间不重要。
        npm(&packages("0.9.0", ""), &lock("")).assert_other_lock();
        let added = r#", "node_modules/new": {"version": "1.0.0"}"#;
        npm(&marker, &lock(added)).assert_other_lock();
        npm(&packages("1.0.0", added), &lock("")).assert_other_lock();
        // 1 版的锁文件与看不懂的都无从比较。
        for old in [r#"{"lockfileVersion": 1, "dependencies": {}}"#, "<<<<<<<"] {
            npm(&marker, old).assert_other_lock();
        }
        npm("{", &lock("")).assert_partial();
    }

    #[test]
    fn npm_packages_that_are_gone_are_noticed() {
        let marker = packages("1.0.0", "");
        let gone = |rel: &str| {
            let it = npm(&marker, &marker);
            it.assert_good(MODULES);
            std::fs::remove_dir_all(it.0.path().join(rel)).unwrap();
            it
        };
        for rel in ["node_modules/dep", "node_modules/@s/b", "node_modules/@s"] {
            assert!(!gone(rel).is_whole(MODULES), "{rel}");
        }
        // 旁边有工具随时改写的目录，或者只是删掉了那样的目录，都看得准。
        let it = gone("node_modules/dep");
        it.write("node_modules/.vite/x", "x");
        assert!(!it.is_whole(MODULES));
        let it = npm(&marker, &marker);
        it.write("node_modules/.cache/x", "x");
        std::fs::remove_dir_all(it.0.path().join("node_modules/.cache")).unwrap();
        it.assert_good(MODULES);
    }

    #[test]
    fn an_upgrade_that_did_not_finish_is_noticed() {
        // npm 换掉一个包之后、写下标记之前被终止；标记与锁文件仍然是旧的。
        let it = npm(&packages("1.0.0", ""), &packages("1.0.0", ""));
        it.age("node_modules/dep", 10);
        assert!(!it.is_whole(MODULES));
        // 还没有写过标记。
        let it = npm("", "{}");
        std::fs::remove_file(it.0.path().join("node_modules/.package-lock.json")).unwrap();
        it.assert_partial();
    }

    fn pnpm(copy: &str) -> Project {
        Project::new(&[
            ("pnpm-lock.yaml", PNPM_LOCK, 0),
            ("packages/a/node_modules/dep/i.js", "x", 61),
            (
                "node_modules/.pnpm/dep@1.0.0/node_modules/dep/i.js",
                "x",
                61,
            ),
            ("node_modules/dep/i.js", "x", 61),
            ("node_modules/.pnpm/lock.yaml", copy, 60),
            ("node_modules/.modules.yaml", "x", 60),
        ])
    }

    #[test]
    fn pnpm_keeps_a_copy_of_the_lock_file() {
        let it = pnpm(PNPM_LOCK);
        it.assert_good(MODULES);
        it.assert_good("packages/a/node_modules");
        // git 检出时转换了换行。
        pnpm(&PNPM_LOCK.replace('\n', "\r\n")).assert_good(MODULES);
        pnpm(&PNPM_LOCK.replace("1.0.0", "2.0.0")).assert_other_lock();
        // 前面多出一段，只说明用哪个版本的 pnpm。
        for (dependencies, is_same) in [("1.0.0", true), ("2.0.0", false)] {
            let it = pnpm(&PNPM_LOCK.replace("1.0.0", dependencies));
            let own = "---\nimporters:\n\n  .:\n    packageManagerDependencies:\n      pnpm:\n        version: 1\n\n---\n";
            it.write("pnpm-lock.yaml", &format!("{own}{PNPM_LOCK}"));
            it.age("pnpm-lock.yaml", 61);
            if is_same {
                it.assert_good(MODULES);
            } else {
                it.assert_other_lock();
            }
        }
        // 正在安装：先删掉标记，装完才写回来。
        std::fs::remove_file(it.0.path().join("node_modules/.modules.yaml")).unwrap();
        it.assert_partial();
    }

    #[test]
    fn pnpm_packages_that_are_gone_are_noticed() {
        for rel in [
            "node_modules/.pnpm/dep@1.0.0",
            "node_modules/.pnpm/dep@1.0.0/node_modules/dep",
            "node_modules/dep",
            "packages/a/node_modules",
        ] {
            let it = pnpm(PNPM_LOCK);
            // 真正的锁文件副本不会与删除在同一刻写下。
            std::thread::sleep(Duration::from_millis(50));
            std::fs::remove_dir_all(it.0.path().join(rel)).unwrap();
            let is_seen = it.look(MODULES).state == State::Partial;
            assert!(is_seen || !it.is_whole(MODULES), "{rel}");
        }
        // 建立了别的工具的目录之后，根目录的时间只在那一刻说明不了什么。
        let it = pnpm(PNPM_LOCK);
        it.write("node_modules/.vite/x", "x");
        if born(it.0.path()).is_some() {
            it.assert_good(MODULES);
        }
        std::thread::sleep(Duration::from_millis(50));
        std::fs::remove_dir_all(it.0.path().join("node_modules/dep")).unwrap();
        assert!(!it.is_whole(MODULES));
        // 先删掉，再建立，时间上就看不出来了，但锁文件里列着它。
        std::thread::sleep(Duration::from_millis(50));
        it.write("node_modules/.vite-temp/x", "x");
        assert!(!it.is_whole(MODULES));
    }

    #[test]
    fn packages_that_pnpm_must_have_installed() {
        let lock = "importers:\n\n  .:\n    configDependencies: {}\n    packageManagerDependencies:\n      pnpm:\n        version: 1\n    dependencies:\n      '@s/a':\n        version: 1\n    optionalDependencies:\n      c:\n        version: 1\n  packages/b: {}\n  packages/x:\n    devDependencies:\n      d:\n        version: 1\n  ../out:\n    dependencies:\n      e:\n        version: 1\n\npackages:\n\n  f:\n    dependencies:\n      g: 1\n";
        let places = |is_hoisted| {
            let all = pnpm_packages(lock.as_bytes(), is_hoisted).into_iter();
            all.map(|one| one.places).collect::<Vec<_>>()
        };
        let own = ["node_modules/@s/a", "packages/x/node_modules/d"];
        assert_eq!(places(false), own.map(|at| vec![at.to_owned()]));
        assert_eq!(places(true)[1], [own[1], "node_modules/d"]);
    }

    fn born(path: &Path) -> Option<Time> {
        let found = FileId::read(path).unwrap().born(path);
        // 平时用的几种系统都查得到，除非文件系统不记录。
        assert!(found.is_some() || cfg!(target_os = "linux"));
        found
    }

    /// 别的工具在包里写下自己的文件，不算改动过；包被换掉则算。
    #[test]
    fn what_tools_write_into_packages_is_not_a_change() {
        let it = pnpm(PNPM_LOCK);
        let modules = it.0.path().join(MODULES);
        let dep = modules.join("dep");
        let Some(born) = born(&dep) else { return };
        std::thread::sleep(Duration::from_millis(50));
        let is_by_tool = |since| {
            let time = FileId::read(&dep).unwrap().mtime;
            super::is_by_tool(&modules, Path::new("dep"), time, since)
        };
        it.write("node_modules/dep/engine.node", "x");
        assert!(is_by_tool(born));
        // 整个目录都比装完时晚。
        assert!(!is_by_tool(born - 2 * JITTER));
        std::thread::sleep(Duration::from_millis(50));
        std::fs::remove_file(dep.join("i.js")).unwrap();
        assert!(!is_by_tool(born));
        // 删掉之后马上用同样的名字重新建立。
        std::fs::remove_dir_all(&dep).unwrap();
        it.write("node_modules/dep/i.js", "x");
        assert!(!is_by_tool(born));
    }

    #[test]
    fn yarn_writes_down_the_entries_of_the_lock_file() {
        let yarn = |marker: &str, lock: &str| {
            Project::new(&[
                ("yarn.lock", lock, 0),
                ("node_modules/b/i.js", "x", 61),
                ("node_modules/local/i.js", "x", 61),
                ("node_modules/@s/a/i.js", "x", 61),
                ("node_modules/.yarn-integrity", marker, 60),
            ])
        };
        yarn(YARN_MARKER, YARN_LOCK).assert_good(MODULES);
        let it = yarn(YARN_MARKER, YARN_LOCK);
        std::fs::remove_dir_all(it.0.path().join("node_modules/b")).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        it.write("node_modules/.vite/x", "x");
        assert!(!it.is_whole(MODULES));
        for lock in [
            YARN_LOCK.replace("b.tgz#2", "b.tgz#3"),
            YARN_LOCK.replace("b@1:", "b@2:"),
            format!("{YARN_LOCK}\nc@1:\n  version \"1.0.0\"\n"),
            "\"b@1\n".to_owned(),
        ] {
            yarn(YARN_MARKER, &lock).assert_other_lock();
        }
        let production = YARN_MARKER.replace("[]", "[\"production\"]");
        yarn(&production, YARN_LOCK).assert_other_lock();
    }

    /// 从本地目录复制进来的包，锁文件说明不了里面是什么；压缩包与链接没有这个问题。
    #[test]
    fn packages_copied_from_a_directory_cannot_be_confirmed() {
        let entry = |more: &str| packages("1.0.0", &format!(r#", "node_modules/l": {{{more}}}"#));
        for (more, is_known) in [
            (r#""version": "1.0.0", "resolved": "file:l""#, false),
            (r#""resolved": "l", "link": true"#, true),
            (
                r#""version": "1.0.0", "resolved": "file:l.tgz", "integrity": "x""#,
                true,
            ),
        ] {
            let text = entry(more);
            let it = npm(&text, &text);
            let state = it.look(MODULES).state;
            assert_eq!(state == State::Partial, !is_known, "{more}");
        }
        let lock = format!(
            "{PNPM_LOCK}\n  l@file:l:\n    resolution: {{directory: l, type: directory}}\n"
        );
        let it = pnpm(&lock);
        it.write("pnpm-lock.yaml", &lock);
        it.assert_partial();
        let of_file = |text: &str| text.replace("local@link:x", "local@file:x");
        Project::new(&[
            ("yarn.lock", &of_file(YARN_LOCK), 0),
            ("node_modules/.yarn-integrity", &of_file(YARN_MARKER), 60),
        ])
        .assert_partial();
    }

    #[test]
    fn packages_that_yarn_must_have_installed() {
        let lock = "a@1, a@2:\n  version \"1\"\n  dependencies:\n    \"@s/b\" \"^1 || 2\"\n  optionalDependencies:\n    o \"1\"\n\n\"@s/b@^1 || 2\":\n  version \"1\"\n\no@1:\n  version \"1\"\n  dependencies:\n    p \"1\"\n\np@1:\n  version \"1\"\n\n\"x@npm:y@1\":\n  version \"1\"\n";
        let entries = yarn_entries(lock).unwrap();
        let mut names: Vec<_> = yarn_packages(&entries).into_iter().collect();
        names.sort_unstable();
        assert_eq!(names, ["@s/b", "a", "x"]);
    }

    /// bun 没有标记；yarn 2 以上的标记在执行安装脚本之前就写好了。
    #[test]
    fn package_managers_that_cannot_be_confirmed() {
        for (lock, marker) in [
            ("bun.lock", None),
            ("bun.lockb", None),
            ("yarn.lock", Some(".yarn-state.yml")),
        ] {
            let it = Project::new(&[(lock, "x", 60), ("node_modules/dep/i.js", "x", 60)]);
            if let Some(name) = marker {
                it.write(&format!("node_modules/{name}"), "x");
                it.age(&format!("node_modules/{name}"), 60);
                it.age(MODULES, 60);
            }
            it.assert_partial();
        }
    }

    /// 上级目录的标记不能替自己单独安装的 `node_modules` 作证。
    #[test]
    fn the_nearest_installation_counts() {
        let it = pnpm(PNPM_LOCK);
        for (rel, expected) in [
            (MODULES, ""),
            ("packages/a/node_modules", ""),
            ("packages/b/node_modules", "packages/b"),
        ] {
            it.write("packages/b/bun.lock", "x");
            assert_eq!(home(it.0.path(), rel), Some(expected), "{rel}");
        }
        assert_eq!(home(Path::new("/nonexistent"), MODULES), None);
    }
}
