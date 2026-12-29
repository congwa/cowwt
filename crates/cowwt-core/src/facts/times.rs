//! 一项缓存最近变化的时间，只看目录的修改时间。

use super::cache::VOLATILE;
use crate::fs::{bulk, FileId, Kind, TreeScan};
use cowwt_decide::{Time, EARLIEST};
use std::path::{Path, PathBuf};

/// 缓存目录以下看几层：足以覆盖 `node_modules/<包>` 与 `target/debug/deps`。
const DEPTH: usize = 2;
/// Python 虚拟环境的包在更深处。
const PACKAGES: &str = "site-packages";

/// 参与比较的目录，相对缓存目录，以及修改时间。
type Dirs = Vec<(PathBuf, Time)>;

/// 取其中最晚的。直接包含易变目录的那一层不算：工具随时会在里面新建或重建它们，那不
/// 代表缓存本身变了。只在轮到某一层时才去看它包含什么，绝大多数目录不必打开。
fn latest(mut dirs: Dirs, holds_volatile: impl Fn(&Path) -> bool) -> Time {
    dirs.sort_unstable_by_key(|(_, at)| std::cmp::Reverse(*at));
    dirs.into_iter()
        .find(|(rel, _)| !holds_volatile(rel))
        .map_or(EARLIEST, |(_, at)| at)
}

fn is_volatile(name: &std::ffi::OsStr) -> bool {
    VOLATILE.iter().any(|v| name == *v)
}

/// 直接读取磁盘上的缓存目录 `at`。
pub(super) fn on_disk(at: &Path, skip: &dyn Fn(&Path) -> bool) -> std::io::Result<Time> {
    let mut dirs = vec![(PathBuf::new(), FileId::read(at)?.mtime)];
    let mut level = vec![PathBuf::new()];
    for depth in 1..=DEPTH {
        let mut below = Vec::new();
        for dir in &level {
            // 下面各层刚好消失或读不了的，不影响其余部分。
            let found = match bulk::read_dir(&at.join(dir)) {
                Err(e) if depth == 1 => return Err(e),
                found => found.unwrap_or_default(),
            };
            for entry in found {
                if entry.id.kind == Kind::Dir && !is_volatile(&entry.name) {
                    let rel = dir.join(&entry.name);
                    if skip(&rel) {
                        continue;
                    }
                    dirs.push((rel.clone(), entry.id.mtime));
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
    Ok(latest(dirs, |rel| {
        let dir = at.join(rel);
        VOLATILE.iter().any(|name| dir.join(name).is_dir())
    }))
}

/// 由采集时的扫描得出，与 [`on_disk`] 的结论相同。`own` 是缓存目录自己的修改时间。
pub(crate) fn in_scan(scan: &TreeScan, own: Time) -> Time {
    let is_venv = scan.files.iter().any(|f| f == Path::new("pyvenv.cfg"));
    let counts = |rel: &Path| {
        let depth = rel.components().count();
        let packages = is_venv
            && depth == DEPTH + 1
            && rel.starts_with("lib")
            && rel.file_name() == Some(PACKAGES.as_ref());
        (depth <= DEPTH || packages) && !rel.iter().any(is_volatile)
    };
    let below = scan.dirs.iter().zip(&scan.dir_times);
    let below = below.filter(|(rel, _)| counts(rel));
    let mut dirs: Dirs = below.map(|(rel, at)| (rel.clone(), *at)).collect();
    dirs.push((PathBuf::new(), own));
    latest(dirs, |rel| {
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

    /// 建立一批目录并设定修改时间（秒），返回两种算法共同的结论。
    fn newest(dirs: &[(&str, u64)], files: &[&str]) -> i64 {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("cache");
        for (dir, _) in dirs {
            std::fs::create_dir_all(at.join(dir)).unwrap();
        }
        for file in files {
            std::fs::write(at.join(file), "").unwrap();
        }
        // 先下后上：设定下级不会再改动上级。
        let mut order: Vec<_> = dirs.to_vec();
        order.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.len()));
        for (dir, secs) in order {
            let time = UNIX_EPOCH + Duration::from_secs(secs);
            set_mtime(&at.join(dir), time).unwrap();
        }
        let disk = on_disk(&at, &|_| false).unwrap();
        let listed = scan(&at, &|_| false)
            .unwrap()
            .complete(|_, _| true)
            .unwrap();
        let own = FileId::read(&at).unwrap().mtime;
        assert_eq!(disk, in_scan(&listed, own));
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
}
