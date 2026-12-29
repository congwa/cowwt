//! 一项缓存最近变化的时间，只看目录的修改时间。

use super::cache::VOLATILE;
use super::installed::{is_by_tool, MODULES, NPM_MARKER};
use crate::fs::{bulk, FileId, Kind, TreeScan};
use cowwt_decide::{Time, EARLIEST};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// 缓存目录以下看几层：足以覆盖 `target/debug/deps`。
const DEPTH: usize = 2;
/// Python 虚拟环境的包在更深处。
const PACKAGES: &str = "site-packages";

/// `node_modules` 里由包管理器建立的隐藏目录。其余隐藏目录都是别的工具放进来的，例如
/// `.vite-temp`、`.prisma`，它们变了不代表重新装过依赖。
const INSTALLED: [&str; 4] = [".bin", ".pnpm", ".store", ".bun"];
/// 参与比较的目录，相对缓存目录，以及修改时间。
type Dirs = Vec<(PathBuf, Time)>;

/// 怎样看一项缓存。
#[derive(Clone, Copy)]
struct View {
    is_modules: bool,
    /// 是 `node_modules`，而且从装入工作区以来自己的修改时间没有变：没有增加、去掉或换过
    /// 包，不必逐个看。只有 `@` 目录与隐藏目录里面的变化不会反映到这里。
    is_settled: bool,
}

impl View {
    /// `own` 是缓存目录自己的修改时间，`placed` 是带入它的时刻。
    fn of(cache: &Path, own: Time, placed: Option<Time>) -> Self {
        let is_modules = cache.file_name() == Some(OsStr::new(MODULES));
        Self {
            is_modules,
            is_settled: is_modules && placed.is_some_and(|placed| own <= placed),
        }
    }

    /// 第一层里名为 `name` 的要不要看。
    fn wants(self, name: &OsStr) -> bool {
        !self.is_settled || name.to_string_lossy().starts_with(['@', '.'])
    }

    /// 列出 `dir` 里需要看的条目。
    fn list(self, dir: &Path) -> std::io::Result<Vec<(OsString, FileId)>> {
        if !self.is_settled {
            let all = bulk::read_dir(dir)?.into_iter();
            return Ok(all.map(|entry| (entry.name, entry.id)).collect());
        }
        // 读一个文件的属性比读它的名字慢得多，而这里绝大多数都用不上。
        let names = std::fs::read_dir(dir)?.flatten().map(|e| e.file_name());
        let wanted = names.filter(|name| self.wants(name));
        Ok(wanted
            .filter_map(|name| {
                let id = FileId::read(&dir.join(&name)).ok()?;
                Some((name, id))
            })
            .collect())
    }

    /// `node_modules` 只看各个包：换掉一个包会重新建立它的目录，或改动所在的 `@` 目录。
    /// 再往下要逐个打开上千个包，工作区一多，新建就会明显变慢。
    fn depth(self) -> usize {
        if self.is_modules {
            1
        } else {
            DEPTH
        }
    }

    /// `dir` 里名为 `name` 的目录由工具随时改写。
    fn ignores(self, dir: &Path, name: &OsStr) -> bool {
        let is_hidden = || name.to_string_lossy().starts_with('.');
        let is_foreign = self.is_modules && dir == Path::new("") && is_hidden();
        VOLATILE.iter().any(|v| name == *v)
            || is_foreign && !INSTALLED.iter().any(|own| name == *own)
    }

    /// npm 的标记列出了每一个包，之后会逐个核对，不必看根目录自己的修改时间。
    fn is_listed(self, name: &OsStr, id: &FileId) -> bool {
        self.is_modules && id.is_file() && name == NPM_MARKER
    }
}

/// `node_modules` 里由包管理器建立的隐藏条目。
pub(super) fn is_installed(name: &OsStr) -> bool {
    INSTALLED.iter().any(|own| name == *own)
}

/// `rel`（相对 `node_modules`）在别的工具建立的目录里，或者就是那样的目录。
pub(super) fn is_foreign(rel: &Path) -> bool {
    let mut is_in_modules = true;
    rel.components().any(|part| {
        let name = part.as_os_str();
        let is_hidden = || name.to_string_lossy().starts_with('.');
        let is_volatile = VOLATILE.iter().any(|v| name == *v);
        let found = is_volatile || is_in_modules && is_hidden() && !is_installed(name);
        is_in_modules = name == MODULES;
        found
    })
}

pub(super) fn has_dir(scan: &TreeScan, rel: &Path) -> bool {
    let order = |d: &PathBuf| d.as_os_str().cmp(rel.as_os_str());
    scan.dirs.binary_search_by(order).is_ok()
}

/// 取其中最晚的。直接包含易变目录的那一层不算：工具随时会在里面新建或重建它们，那不
/// 代表缓存本身变了。只在轮到某一层时才去看它包含什么，绝大多数目录不必打开。
fn latest(mut dirs: Dirs, is_exempt: impl Fn(&Path, Time) -> bool) -> Time {
    dirs.sort_unstable_by_key(|(_, at)| std::cmp::Reverse(*at));
    dirs.into_iter()
        .find(|(rel, at)| !is_exempt(rel, *at))
        .map_or(EARLIEST, |(_, at)| at)
}

/// 直接读取磁盘上的缓存目录 `at`。`placed` 是带入它的时刻，不是带入的为 `None`；`since` 是
/// `node_modules` 带入或装完的时刻，之后由别的工具引起的变化不算。
pub(super) fn on_disk(
    at: &Path,
    placed: Option<Time>,
    since: Option<Time>,
    skip: &dyn Fn(&Path) -> bool,
) -> std::io::Result<Time> {
    let own = FileId::read(at)?.mtime;
    let view = View::of(at, own, placed);
    let mut dirs = vec![(PathBuf::new(), own)];
    let mut level = vec![PathBuf::new()];
    let (mut is_shared, mut is_listed) = (false, false);
    for depth in 1..=view.depth() {
        let mut below = Vec::new();
        for dir in &level {
            // 下面各层刚好消失或读不了的，不影响其余部分。
            let found = match view.list(&at.join(dir)) {
                Err(e) if depth == 1 => return Err(e),
                found => found.unwrap_or_default(),
            };
            for (name, id) in found {
                is_listed |= depth == 1 && view.is_listed(&name, &id);
                if id.kind != Kind::Dir {
                    continue;
                }
                if view.ignores(dir, &name) {
                    is_shared |= depth == 1;
                    continue;
                }
                let rel = dir.join(&name);
                if !skip(&rel) {
                    dirs.push((rel.clone(), id.mtime));
                    below.push(rel);
                }
            }
        }
        level = below;
    }
    if at.join("pyvenv.cfg").is_file() {
        // `lib/python3.x/site-packages`；Windows 上只有两层，已经算过。
        for dir in level.iter().filter(|dir| dir.starts_with("lib")) {
            let rel = dir.join(PACKAGES);
            if let Ok(id) = FileId::read(&at.join(&rel)) {
                if id.kind == Kind::Dir {
                    dirs.push((rel, id.mtime));
                }
            }
        }
    }
    let since = since.filter(|_| view.is_modules);
    Ok(latest(dirs, |rel, time| {
        let is_root = rel == Path::new("");
        if is_root && is_listed {
            return true;
        }
        if let Some(since) = since {
            return is_by_tool(at, rel, time, since);
        }
        let dir = at.join(rel);
        let mut volatile = VOLATILE.iter();
        (is_root && is_shared) || (!is_root && volatile.any(|name| dir.join(name).is_dir()))
    }))
}

/// 由采集时的扫描得出，与 [`on_disk`] 的结论相同。`own` 是缓存目录 `at` 自己的修改时间。
pub(crate) fn in_scan(
    at: &Path,
    scan: &TreeScan,
    own: Time,
    placed: Option<Time>,
    since: Option<Time>,
) -> Time {
    let view = View::of(at, own, placed);
    let is_venv = scan.files.iter().any(|f| f == Path::new("pyvenv.cfg"));
    let ignores = |rel: &Path| {
        let (dir, name) = (rel.parent(), rel.file_name());
        dir.zip(name).is_some_and(|(d, n)| view.ignores(d, n))
    };
    let counts = |rel: &Path| {
        let depth = rel.components().count();
        let packages = is_venv
            && depth == DEPTH + 1
            && rel.starts_with("lib")
            && rel.file_name() == Some(PACKAGES.as_ref());
        (depth <= view.depth() || packages)
            && !rel.ancestors().any(ignores)
            && rel.file_name().is_some_and(|name| view.wants(name))
    };
    let below = scan.dirs.iter().zip(&scan.dir_times);
    let below = below.filter(|(rel, _)| counts(rel));
    let mut dirs: Dirs = below.map(|(rel, time)| (rel.clone(), *time)).collect();
    dirs.push((PathBuf::new(), own));
    let is_top = |rel: &Path| rel.parent() == Some(Path::new(""));
    let mut files = scan.files.iter().zip(&scan.ids).filter(|(f, _)| is_top(f));
    let is_listed = files.any(|(f, id)| view.is_listed(f.file_name().unwrap_or_default(), id));
    let since = since.filter(|_| view.is_modules);
    latest(dirs, |rel, time| {
        let is_root = rel == Path::new("");
        if is_root && is_listed {
            return true;
        }
        if let Some(since) = since {
            return is_by_tool(at, rel, time, since);
        }
        if is_root {
            return scan.dirs.iter().any(|d| is_top(d) && ignores(d));
        }
        VOLATILE.iter().any(|name| has_dir(scan, &rel.join(name)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{scan, set_mtime};
    use std::time::{Duration, UNIX_EPOCH};

    const NANOS: i64 = 1_000_000_000;

    fn newest(dirs: &[(&str, u64)], files: &[&str]) -> i64 {
        let files: Vec<_> = files.iter().map(|f| (*f, 1)).collect();
        times("cache", dirs, &files)
    }

    /// 在名为 `name` 的缓存里建立一批目录与文件并设定修改时间（秒），返回两种算法共同的
    /// 结论。
    fn times(name: &str, dirs: &[(&str, u64)], files: &[(&str, u64)]) -> i64 {
        times_after(None, name, dirs, files)
    }

    /// 同 [`times`]，缓存在 `placed`（秒）带入。
    fn times_after(
        placed: Option<i64>,
        name: &str,
        dirs: &[(&str, u64)],
        files: &[(&str, u64)],
    ) -> i64 {
        let placed = placed.map(|secs| secs * NANOS);
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join(name);
        for (dir, _) in dirs {
            std::fs::create_dir_all(at.join(dir)).unwrap();
        }
        let after = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        for (file, secs) in files {
            std::fs::write(at.join(file), "").unwrap();
            set_mtime(&at.join(file), after(*secs)).unwrap();
        }
        // 先下后上：设定下级不会再改动上级。
        let mut order: Vec<_> = dirs.to_vec();
        order.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.len()));
        for (dir, secs) in order {
            set_mtime(&at.join(dir), after(secs)).unwrap();
        }
        let disk = on_disk(&at, placed, None, &|_| false).unwrap();
        let listed = scan(&at, &|_| false)
            .unwrap()
            .complete(|_, _| true)
            .unwrap();
        let own = FileId::read(&at).unwrap().mtime;
        assert_eq!(disk, in_scan(&at, &listed, own, placed, None));
        disk / NANOS
    }

    #[test]
    fn looks_two_levels_down() {
        assert_eq!(newest(&[("", 1), ("a", 5), ("a/b", 3)], &[]), 5);
        assert_eq!(newest(&[("", 1), ("a", 2), ("a/b", 3)], &[]), 3);
        assert_eq!(
            newest(&[("", 1), ("a", 2), ("a/b", 3), ("a/b/c", 9)], &[]),
            3
        );
    }

    #[test]
    fn volatile_directories_do_not_count() {
        for name in VOLATILE {
            assert_eq!(newest(&[("", 9), (name, 8), ("pkg", 3)], &[]), 3, "{name}");
            let inner = format!("pkg/{name}");
            let deeper = format!("pkg/lib/{name}");
            let dirs = [
                ("", 2),
                ("pkg", 9),
                (&*inner, 8),
                ("pkg/lib", 7),
                (&*deeper, 9),
            ];
            assert_eq!(newest(&dirs, &[]), 2, "{name}");
        }
    }

    #[test]
    fn installing_a_package_shows_even_next_to_a_volatile_directory() {
        let dirs = [("", 9), (".vite", 9), ("old", 3), ("new", 8)];
        assert_eq!(newest(&dirs, &[]), 8);
    }

    #[test]
    fn python_packages_are_found() {
        let packages = "lib/python3.12/site-packages";
        let dirs = [("", 1), ("lib", 1), ("lib/python3.12", 1), (packages, 7)];
        assert_eq!(newest(&dirs, &["pyvenv.cfg"]), 7);
        assert_eq!(newest(&dirs, &[]), 1);
    }

    /// 别的工具在 `node_modules` 里建立的隐藏目录，不代表重新装过依赖。
    #[test]
    fn hidden_directories_of_other_tools_do_not_count() {
        for name in [".vite-temp", ".tmp", ".prisma", ".astro", ".cache"] {
            let dirs = [("", 9), (name, 9), ("dep", 3), (".bin", 4)];
            assert_eq!(times(MODULES, &dirs, &[]), 4, "{name}");
        }
        for name in INSTALLED {
            let dirs = [("", 2), (name, 9), ("dep", 3)];
            assert_eq!(times(MODULES, &dirs, &[]), 9, "{name}");
        }
        // 别的缓存里，隐藏目录照常算。
        let dirs = [("", 1), ("debug", 1), ("debug/.fingerprint", 7)];
        assert_eq!(times("target", &dirs, &[]), 7);
    }

    /// npm 的标记列出了每一个包，根目录自己的时间说明不了更多。
    #[test]
    fn a_list_of_packages_replaces_the_time_of_the_root() {
        let dirs = [("", 9), ("@s", 4), ("dep", 3)];
        assert_eq!(times(MODULES, &dirs, &[(".package-lock.json", 5)]), 4);
        assert_eq!(times(MODULES, &dirs, &[(".modules.yaml", 5)]), 9);
        assert_eq!(times("target", &dirs, &[(".package-lock.json", 5)]), 9);
    }

    /// 带入之后没有增减或换过包，就不再逐个看，装过的包仍然看得出来。
    #[test]
    fn untouched_modules_are_judged_as_a_whole() {
        let look = |dirs: &[(&str, u64)]| times_after(Some(5), MODULES, dirs, &[]) > 5;
        // 工具在某个包里写了东西。
        assert!(!look(&[("", 5), ("dep", 9), ("@s", 4), (".bin", 4)]));
        for changed in ["@s", ".pnpm"] {
            assert!(look(&[("", 5), (changed, 8)]));
        }
        // 建立了隐藏目录，此时才需要逐个看。
        assert!(!look(&[("", 9), (".vite", 9), ("dep", 4)]));
        assert!(look(&[("", 9), (".vite", 9), ("dep", 8)]));
    }

    /// 包的数量不影响要打开的目录数。
    #[test]
    fn packages_are_not_opened() {
        let dirs = [("", 1), ("dep", 2), ("dep/lib", 9), ("@s", 3), ("@s/x", 9)];
        assert_eq!(times(MODULES, &dirs, &[]), 3);
    }
}
