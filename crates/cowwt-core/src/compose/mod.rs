//! 合成：由**一份**副本与目标提交得到备好的内容，只写私有目录，不读取来源。
//!
//! 函数签名里没有第二份副本的位置，不同来源的缓存拼不到一起。

use crate::capture::local::Local;
use crate::capture::{Copy, Taken, Way};
use crate::config::Config;
use crate::facts::cache::slashed;
use crate::facts::carried::Carried;
use crate::facts::fit::{ignored, Ask, Ignored, Judge};
use crate::facts::Table;
use crate::fs::TreeScan;
use crate::git::index::write_locked;
use crate::relocate::{relocate, Cache, Move};
use crate::ui::{self, Cause};
use crate::{interrupt, txn};
use anyhow::{Context, Result};
use cowwt_decide::Fit;
use cowwt_git_shim::lang::pick;
use cowwt_git_shim::tr;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 目录里的规则文件会改变其余内容是否被忽略。
const IGNORE_FILE: &str = ".gitignore";

/// 已经备好、可以直接装入的一项。
pub(crate) struct Ready {
    pub rel: PathBuf,
    pub count: u64,
    pub how: How,
    /// 装入之前要再次确认被忽略的条目。
    pub names: Vec<String>,
    /// 单个文件为 `None`。
    pub carried: Option<Carried>,
    /// 见 [`Taken::home`]。
    pub home: Option<String>,
}

impl Ready {
    /// 一次安装的几个 `node_modules` 里最外层的那个。
    fn is_outermost(&self) -> bool {
        let is_at = |home: &String| self.rel.parent() == Some(Path::new(home));
        self.home.as_ref().is_some_and(is_at)
    }
}

pub(crate) enum How {
    /// 改名装入。
    Install(PathBuf),
    /// 挂载之后再改正路径。
    Mount(Box<Mounting>),
}

pub(crate) struct Mounting {
    pub lower: PathBuf,
    pub scan: TreeScan,
    pub moving: Move,
}

/// 合成的结果。
#[derive(Default)]
pub(crate) struct Composed {
    pub ready: Vec<Ready>,
    /// 副本里有、却没能备好的缓存。
    pub dropped: Vec<String>,
}

/// 写出采纳的源文件的索引，其余由 git 按它写出。
pub(crate) fn write_index(copy: &Copy, index: &Path) -> Result<()> {
    match &copy.tree {
        Some(tree) if tree.adopted > 0 => write_locked(index, &tree.listing.index().serialize()),
        _ => Ok(()),
    }
}

/// 用目标的规则判断每一项放不放得进去，改正其中的绝对路径。`table` 里还不知道的 `fit`
/// 在这里得到答案。没有副本时只处理单个文件。
pub(crate) fn settle(
    table: &mut Table,
    copy: Option<&mut Copy>,
    locals: Vec<Local>,
    judge: &Judge,
) -> Result<Composed> {
    let files: Vec<(PathBuf, bool)> = locals.iter().map(|l| (l.rel.clone(), false)).collect();
    // 单个文件与缓存一起询问，不多启动进程。
    let mut fits = None;
    table.resolve_fits_by(|items| {
        let mut found = judge.fits(&[items, &files].concat())?;
        fits = Some(found.split_off(items.len()));
        Ok(found)
    })?;
    let fits = match fits {
        Some(fits) => fits,
        None => judge.fits(&files)?,
    };
    let mut out = Composed::default();
    for (local, fit) in locals.into_iter().zip(fits) {
        if fit.allows() {
            out.ready.push(Ready {
                names: vec![slashed(&local.rel)],
                rel: local.rel,
                count: 1,
                how: How::Install(local.at),
                carried: None,
                home: None,
            });
        } else {
            ui::explain(&slashed(&local.rel), &Cause::Misfit(fit));
        }
    }
    let Some(copy) = copy else {
        return Ok(out);
    };
    // 一次安装的几个 `node_modules` 同进同出，理由见 `From::keep_together`。
    let mut torn: HashSet<String> = HashSet::new();
    for item in std::mem::take(&mut copy.caches) {
        interrupt::check()?;
        let home = item.home.clone();
        let rel = item.rel.clone();
        let staged = (item.way != Way::Mount).then(|| item.at.clone());
        let fit = table.fit(&rel);
        match prepare(item, fit, &copy.moving, judge.ask, table.cfg) {
            Ok(ready) => out.ready.push(ready),
            Err(cause) => {
                if let Some(staged) = staged {
                    txn::discard_staged(&staged, Path::new(""))?;
                }
                ui::explain(&rel, &cause);
                out.dropped.push(rel);
                torn.extend(home.filter(|_| !fit.is_elsewhere()));
            }
        }
    }
    for item in std::mem::take(&mut out.ready) {
        if item.home.as_ref().is_none_or(|home| !torn.contains(home)) {
            out.ready.push(item);
            continue;
        }
        if let How::Install(staged) = &item.how {
            txn::discard_staged(staged, Path::new(""))?;
        }
        let rel = slashed(&item.rel);
        ui::explain(&rel, &Cause::Incomplete);
        out.dropped.push(rel);
    }
    // 最外层的最后装入：中途装不下去时，少的是找不到，而不是换成另一个版本。
    for i in 0..out.ready.len() {
        let item = &out.ready[i];
        let is_mate = |other: &Ready| item.is_outermost() && other.home == item.home;
        let last = out.ready.iter().rposition(is_mate).unwrap_or(i);
        if last > i {
            out.ready[i..=last].rotate_left(1);
        }
    }
    Ok(out)
}

fn failed(e: &anyhow::Error) -> Cause {
    Cause::Failed(format!("{e:#}"))
}

fn prepare(
    mut item: Taken,
    fit: Fit,
    moving: &Move,
    ask: Ask,
    cfg: &Config,
) -> Result<Ready, Cause> {
    if !fit.allows() {
        return Err(Cause::Misfit(fit));
    }
    let rel = PathBuf::from(&item.rel);
    let mut names = vec![item.rel.clone() + "/"];
    if fit == Fit::Partly {
        // 目录自己没有被忽略，只是其中的内容匹配了规则，需要逐个文件判断。
        let exposed = exposed(ask, &rel, &item.scan).map_err(|e| failed(&e))?;
        // 里面的规则文件带过去之后又会改变结果，无法预先判断。
        let nested = contents(&item.scan).any(|p| p.file_name() == Some(IGNORE_FILE.as_ref()));
        // 叠加挂载只能共享整个目录。
        if nested || (item.way == Way::Mount && !exposed.is_empty()) {
            return Err(Cause::PartlyIgnored);
        }
        for inner in &exposed {
            txn::discard_staged(&item.at, inner).map_err(|e| failed(&e))?;
        }
        item.scan.without(&exposed);
        names = contents(&item.scan)
            .map(|p| slashed(&rel.join(p)))
            .collect();
    }
    let count = item.scan.count();
    let carried = Some(item.detail.carried(&item.rel));
    let how = if item.way == Way::Mount {
        How::Mount(Box::new(Mounting {
            lower: item.at,
            scan: item.scan,
            moving: moving.clone(),
        }))
    } else {
        correct_paths(&rel, &item.at, &item.scan, moving, cfg).map_err(|e| failed(&e))?;
        How::Install(item.at)
    };
    Ok(Ready {
        rel,
        count,
        how,
        names,
        carried,
        home: item.home,
    })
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

/// 路径没改完的缓存可能反过来改动源目录，宁可不要。
pub(crate) fn correct_paths(
    rel: &Path,
    at: &Path,
    scan: &TreeScan,
    mv: &Move,
    cfg: &Config,
) -> Result<()> {
    let n = relocate(&Cache { rel, at, scan, mv }, &cfg.relocate)
        .with_context(|| pick("路径重定位失败", "could not correct the paths"))?;
    ui::detail(&tr!(
        "{}: 重定位 {n} 处",
        "{}: {n} paths corrected",
        slashed(rel)
    ));
    Ok(())
}
