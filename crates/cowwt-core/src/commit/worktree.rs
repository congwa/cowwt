//! 把备好的缓存装入工作区。

use crate::compose::{correct_paths, How, Mounting, Ready};
use crate::config::Config;
use crate::facts::cache::slashed;
use crate::facts::carried::{mark_filled, Carried};
use crate::facts::fit::{matching, Ask, Ignored};
use crate::fs::{self, Anchor, FileId};
use crate::git::Repo;
use crate::ops::overlay::{mount_overlay, release_overlays};
use crate::txn::{self, Installed};
use crate::ui::{self, Cause};
use crate::{checkpoint, interrupt};
use anyhow::{anyhow, Result};
use cowwt_decide::Fit;
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// 装入一项之前，因为规则文件又有变化而重新询问的次数上限。
const MAX_ASKS: usize = 5;
/// 目录里的规则文件会改变其余内容是否被忽略。
const IGNORE_FILE: &str = ".gitignore";

/// 带到工作区的内容。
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

/// 装入哪个工作区。
pub(crate) struct Site<'a> {
    pub repo: &'a Repo,
    pub cfg: &'a Config,
    pub dst: &'a Path,
    /// 工作区私有的 git 目录。
    pub git_dir: &'a Path,
    /// `ask` 使用的索引。
    pub index: &'a Path,
    pub target: &'a Anchor,
    /// 目标是否仍是原处的那个工作区。
    pub intact: &'a dyn Fn() -> bool,
    /// 在目标的上下文里执行 git。
    pub ask: Ask<'a>,
}

/// 目标里此刻的规则对一批条目的判断，以及作出判断时各个规则文件的样子。
struct Judged {
    found: HashMap<String, Ignored>,
    /// 决定判断结果的文件；不存在的也要记下，它随时可能出现。
    inputs: Vec<(PathBuf, Option<FileId>)>,
}

impl Judged {
    fn new(site: &Site, names: &[String]) -> Result<Self> {
        let (ask, common) = (site.ask, &site.repo.common_dir);
        let mut files: BTreeSet<PathBuf> = [
            common.join("info/exclude"),
            common.join("config"),
            site.git_dir.join("config.worktree"),
            // 已被跟踪的文件不算被忽略。
            site.index.to_path_buf(),
        ]
        .into();
        for name in names {
            let above = Path::new(name).ancestors().skip(1);
            files.extend(above.map(|dir| site.dst.join(dir).join(IGNORE_FILE)));
        }
        // 先记下文件的样子再询问，询问期间的改动才不会漏掉。
        let mut inputs = look(&files);
        let mut found = matching(ask, names)?;
        // 用户级的规则文件要问过才知道在哪里。
        let more: BTreeSet<PathBuf> = found
            .iter()
            .filter(|(_, from)| !from.as_os_str().is_empty())
            .map(|(_, from)| site.dst.join(from))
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

/// 把备好的内容装入目标目录。只剩改名，不响应中断：别的程序随时可能改动已经装入的内容，
/// 不能再撤回。目标一旦不是原处的那个工作区就停下，返回 `false`。
///
/// 每一项都在装入的前一刻，按目标里此刻的规则文件确认仍被忽略：用户随时可能改动它们，
/// 或者切换到别的提交。
pub(crate) fn install_caches(
    site: &Site,
    ready: Vec<Ready>,
    report: &mut CacheReport,
) -> Result<bool> {
    let _shield = interrupt::shield();
    let mut left = VecDeque::from(ready);
    let mut judged: Option<Judged> = None;
    let mut brought: Vec<Carried> = Vec::new();
    // 有一项没能装入的那几次安装，其余的也不再装入。
    let mut torn: HashSet<String> = HashSet::new();
    while !left.is_empty() {
        checkpoint::reach("add.cache-installing");
        let mut tries = 0;
        let current = loop {
            if !(site.intact)() {
                return Ok(false);
            }
            if let Some(judged) = judged.take_if(|j| j.holds()) {
                break Some(judged);
            }
            let names: Vec<String> = left.iter().flat_map(|r| r.names.clone()).collect();
            tries += 1;
            let asked = if tries > MAX_ASKS {
                Err(anyhow!(pick(
                    "忽略规则一直在变化",
                    "the ignore rules keep changing"
                )))
            } else {
                Judged::new(site, &names)
            };
            match asked {
                Ok(new) => judged = Some(new),
                Err(e) => {
                    ui::detail(&tr!(
                        "未能带入缓存: {e:#}",
                        "could not bring caches along: {e:#}"
                    ));
                    break None;
                }
            }
        };
        let (Some(current), Some(item)) = (current, left.pop_front()) else {
            break;
        };
        // 同一次安装的先整组看一遍，全都放得进去才开始装入。
        let is_together = |other: &&Ready| item.home.is_some() && other.home == item.home;
        let mut group = std::iter::once(&item).chain(left.iter().filter(is_together));
        let misfit = group.find_map(|one| {
            if !current.allows(one) {
                Some(Fit::NotIgnored)
            } else {
                let is_taken = site.dst.join(&one.rel).symlink_metadata().is_ok();
                (is_taken && one.home.is_some()).then_some(Fit::Occupied)
            }
        });
        judged = Some(current);
        let name = slashed(&item.rel);
        if item.home.as_ref().is_some_and(|home| torn.contains(home)) {
            ui::explain(&name, &Cause::Incomplete);
            continue;
        }
        if let Some(fit) = misfit {
            ui::explain(&name, &Cause::Misfit(fit));
            torn.extend(item.home);
            continue;
        }
        let installed = match &item.how {
            How::Install(staged) => txn::install_at(site.target, staged, &item.rel),
            How::Mount(how) => mount_dir(site, &item.rel, how),
        };
        match installed {
            Ok(Installed::Yes) => {
                report.files += item.count;
                match item.carried {
                    Some(carried) => {
                        report.placed.push(name);
                        brought.push(carried);
                    }
                    None => report.local.push(name),
                }
            }
            Ok(Installed::Occupied) => {
                ui::explain(&name, &Cause::Misfit(Fit::Occupied));
                torn.extend(item.home);
            }
            Err(e) => {
                ui::explain(&name, &Cause::Failed(format!("{e:#}")));
                torn.extend(item.home);
            }
        }
        checkpoint::reach("add.cache-installed");
    }
    let intact = (site.intact)();
    if intact && !brought.is_empty() {
        // 记不下来只会让以后把它们当成这里自己的变化。
        if let Err(e) = mark_filled(site.git_dir, brought) {
            ui::detail(&format!("{e:#}"));
        }
    }
    Ok(intact)
}

fn mount_dir(site: &Site, rel: &Path, how: &Mounting) -> Result<Installed> {
    let target = site.dst.join(rel);
    if !mount_overlay(site.repo, site.dst, &how.lower, &target)? {
        return Ok(Installed::Occupied);
    }
    if let Err(e) = correct_paths(rel, &target, &how.scan, &how.moving, site.cfg) {
        release_overlays(site.repo, |m| m.target == target)?;
        return Err(e);
    }
    Ok(Installed::Yes)
}
