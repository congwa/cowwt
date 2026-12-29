//! 一项缓存最近变化与安装的时间，只看目录与包管理器自己的标记的修改时间。

use super::cache::VOLATILE;
use crate::fs::{bulk, FileId, Kind, TreeScan};
use cowwt_decide::{Time, EARLIEST};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// 缓存目录以下看几层：足以覆盖 `target/debug/deps`。
const DEPTH: usize = 2;
/// Python 虚拟环境的包在更深处。
const PACKAGES: &str = "site-packages";

const MODULES: &str = "node_modules";
/// `node_modules` 里由包管理器建立的隐藏目录。其余隐藏目录都是别的工具放进来的，例如
/// `.vite-temp`、`.prisma`，它们变了不代表重新装过依赖。
const INSTALLED: [&str; 4] = [".bin", ".pnpm", ".store", ".bun"];
/// npm、pnpm、yarn 1 与 yarn 2 以上各自在装完时改写的标记。
const MARKERS: [&str; 4] = [
    ".package-lock.json",
    ".modules.yaml",
    ".yarn-integrity",
    ".yarn-state.yml",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Times {
    /// 最近一次变化。
    pub changed: Time,
    /// 最近一次由包管理器装完；没有它的标记时就是 `changed`。
    pub installed: Time,
}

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

    fn is_marker(self, name: &OsStr) -> bool {
        self.is_modules && MARKERS.iter().any(|m| name == *m)
    }
}

/// 取其中最晚的。直接包含易变目录的那一层不算：工具随时会在里面新建或重建它们，那不
/// 代表缓存本身变了。只在轮到某一层时才去看它包含什么，绝大多数目录不必打开。
fn latest(mut dirs: Dirs, marker: Option<Time>, holds_volatile: impl Fn(&Path) -> bool) -> Times {
    dirs.sort_unstable_by_key(|(_, at)| std::cmp::Reverse(*at));
    let changed = dirs
        .into_iter()
        .find(|(rel, _)| !holds_volatile(rel))
        .map_or(EARLIEST, |(_, at)| at);
    let changed = marker.map_or(changed, |at| changed.max(at));
    Times {
        changed,
        installed: marker.unwrap_or(changed),
    }
}

/// 直接读取磁盘上的缓存目录 `at`。`placed` 是带入它的时刻，不是带入的为 `None`。
pub(super) fn on_disk(
    at: &Path,
    placed: Option<Time>,
    skip: &dyn Fn(&Path) -> bool,
) -> std::io::Result<Times> {
    let own = FileId::read(at)?.mtime;
    let view = View::of(at, own, placed);
    let mut dirs = vec![(PathBuf::new(), own)];
    let mut level = vec![PathBuf::new()];
    let mut marker = None;
    let mut is_shared = false;
    for depth in 1..=view.depth() {
        let mut below = Vec::new();
        for dir in &level {
            // 下面各层刚好消失或读不了的，不影响其余部分。
            let found = match view.list(&at.join(dir)) {
                Err(e) if depth == 1 => return Err(e),
                found => found.unwrap_or_default(),
            };
            for (name, id) in found {
                if depth == 1 && id.is_file() && view.is_marker(&name) {
                    marker = marker.max(Some(id.mtime));
                }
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
    Ok(latest(dirs, marker, |rel| {
        if rel == Path::new("") {
            return is_shared;
        }
        let dir = at.join(rel);
        VOLATILE.iter().any(|name| dir.join(name).is_dir())
    }))
}

/// 由采集时的扫描得出，与 [`on_disk`] 的结论相同。`own` 是缓存目录 `cache` 自己的修改时间。
pub(crate) fn in_scan(cache: &Path, scan: &TreeScan, own: Time, placed: Option<Time>) -> Times {
    let view = View::of(cache, own, placed);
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
    let mut dirs: Dirs = below.map(|(rel, at)| (rel.clone(), *at)).collect();
    dirs.push((PathBuf::new(), own));
    let is_top = |rel: &Path| rel.parent() == Some(Path::new(""));
    let markers = scan.files.iter().zip(&scan.ids);
    let markers =
        markers.filter(|(f, _)| is_top(f) && f.file_name().is_some_and(|n| view.is_marker(n)));
    let marker = markers.map(|(_, id)| id.mtime).max();
    latest(dirs, marker, |rel| {
        if rel == Path::new("") {
            return scan.dirs.iter().any(|d| is_top(d) && ignores(d));
        }
        let by_name = |name: &&str| {
            let path = rel.join(name);
            let order = |d: &PathBuf| d.as_os_str().cmp(path.as_os_str());
            scan.dirs.binary_search_by(order).is_ok()
        };
        VOLATILE.iter().any(by_name)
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
        times("cache", dirs, &files).0
    }

    /// 在名为 `name` 的缓存里建立一批目录与文件并设定修改时间（秒），返回两种算法共同的
    /// 结论：最近变化与最近装完的时间。
    fn times(name: &str, dirs: &[(&str, u64)], files: &[(&str, u64)]) -> (i64, i64) {
        times_after(None, name, dirs, files)
    }

    /// 同 [`times`]，缓存在 `placed`（秒）带入。
    fn times_after(
        placed: Option<i64>,
        name: &str,
        dirs: &[(&str, u64)],
        files: &[(&str, u64)],
    ) -> (i64, i64) {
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
        let disk = on_disk(&at, placed, &|_| false).unwrap();
        let listed = scan(&at, &|_| false)
            .unwrap()
            .complete(|_, _| true)
            .unwrap();
        let own = FileId::read(&at).unwrap().mtime;
        assert_eq!(disk, in_scan(Path::new(name), &listed, own, placed));
        (disk.changed / NANOS, disk.installed / NANOS)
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
            assert_eq!(times(MODULES, &dirs, &[]), (4, 4), "{name}");
        }
        for name in INSTALLED {
            let dirs = [("", 2), (name, 9), ("dep", 3)];
            assert_eq!(times(MODULES, &dirs, &[]), (9, 9), "{name}");
        }
        // 别的缓存里，隐藏目录照常算。
        let dirs = [("", 1), ("debug", 1), ("debug/.fingerprint", 7)];
        assert_eq!(times("target", &dirs, &[]), (7, 7));
    }

    #[test]
    fn markers_tell_when_dependencies_were_installed() {
        for name in MARKERS {
            let dirs = [("", 9), ("dep", 3), ("@s", 5)];
            assert_eq!(times(MODULES, &dirs, &[(name, 4)]), (9, 4), "{name}");
            let dirs = [("", 9), (".vite", 9), ("dep", 3)];
            assert_eq!(times(MODULES, &dirs, &[(name, 4)]), (4, 4), "{name}");
            assert_eq!(times("target", &dirs, &[(name, 4)]), (3, 3), "{name}");
        }
    }

    /// 带入之后没有增减或换过包，就不再逐个看，装过的包仍然看得出来。
    #[test]
    fn untouched_modules_are_judged_as_a_whole() {
        let look = |dirs: &[(&str, u64)], files: &[(&str, u64)]| {
            let (changed, installed) = times_after(Some(5), MODULES, dirs, files);
            (changed > 5, installed > 5)
        };
        // 工具在某个包里写了东西。
        let same = [("", 5), ("dep", 9), ("@s", 4), (".bin", 4)];
        assert_eq!(look(&same, &[]), (false, false));
        assert_eq!(look(&same, &[(".package-lock.json", 3)]), (false, false));
        assert_eq!(look(&same, &[(".package-lock.json", 8)]), (true, true));
        for changed in ["@s", ".pnpm"] {
            assert_eq!(look(&[("", 5), (changed, 8)], &[]), (true, true));
        }
        // 建立了隐藏目录，此时才需要逐个看。
        let dirs = [("", 9), (".vite", 9), ("dep", 4)];
        assert_eq!(look(&dirs, &[]), (false, false));
        let dirs = [("", 9), (".vite", 9), ("dep", 8)];
        assert_eq!(look(&dirs, &[]), (true, true));
    }

    /// 包的数量不影响要打开的目录数。
    #[test]
    fn packages_are_not_opened() {
        let dirs = [("", 1), ("dep", 2), ("dep/lib", 9), ("@s", 3), ("@s/x", 9)];
        assert_eq!(times(MODULES, &dirs, &[]), (3, 3));
    }
}
