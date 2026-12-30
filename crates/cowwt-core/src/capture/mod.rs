//! 采集：唯一读取来源内容的地方。
//!
//! 一次只针对一个来源，按固定顺序进行：列出、缓存、整体核对、源码并核对身份、确认，
//! 最后才由 git 写出其余文件。带入的产物因此一定不会比内容不同的源文件更晚：从副本来的
//! 源文件从列出到克隆结束都没有变过，由 git 写出的晚于整个采集。
#![allow(clippy::disallowed_types)]

pub(crate) mod caches;
mod inputs;
pub(crate) mod local;
pub(crate) mod pin;
pub mod source;

pub(crate) use caches::{Lost, Taken, Way};

use crate::evidence::Rules;
use crate::facts::baseline::{self, Reading};
use crate::facts::fit::may_contain;
use crate::facts::{checkout_config_in, wanted, Site, Table};
use crate::fs::{canonical, overlay, Why};
use crate::relocate::Move;
use crate::{checkpoint, interrupt, txn, ui};
use anyhow::Result;
use caches::From;
use cowwt_decide::protocol::{self, Broken};
use cowwt_decide::{Storage, Time};
use cowwt_git_shim::tr;
use inputs::Inputs;
use source::{Checks, Listing, Unknown};
use std::path::{Path, PathBuf};
use std::process::Command;

/// 源码克隆到哪里、怎样核对。
pub(crate) struct Place<'a> {
    /// 空目录。
    pub tree: &'a Path,
    /// 目标私有的 git 目录。
    pub git_dir: &'a Path,
    /// git 在这里解析属性文件的相对路径。
    pub home: &'a Path,
    /// 在目标的上下文里执行 git。
    pub ask: &'a dyn Fn() -> Command,
    pub verify_content: bool,
}

/// 采集的要求。
pub(crate) struct Order<'a> {
    /// 只归这一次采集使用的空目录。
    pub stage: &'a Path,
    /// 目标最终所在的位置。
    pub dst: &'a Path,
    /// 目标已经有源码时为 `None`。
    pub place: Option<Place<'a>>,
    /// 见 [`From::registered`]。
    pub registered: Option<Time>,
}

/// 克隆到的源码。
pub(crate) struct Tree {
    pub listing: Listing,
    /// 采纳的文件数；为零时全部由 git 写出。
    pub adopted: usize,
    /// 见 [`Rules::is_simple`]。
    pub simple: bool,
    /// 见 [`Rules::attributes_option`]。
    pub attributes: std::ffi::OsString,
}

/// 从一个来源采集到的副本。它完全属于 cowwt，此后来源怎样变化、是否被删除都与它无关。
pub(crate) struct Copy {
    /// 来源的根目录。
    pub root: PathBuf,
    /// 用来改正缓存里的绝对路径。采集时就算好：之后来源可能已经不在了。
    pub moving: Move,
    pub tree: Option<Tree>,
    pub caches: Vec<Taken>,
    /// 来源里有、这一次却没能带入的。
    pub lost: Vec<Lost>,
    /// 来源里不受跟踪的条目。
    pub unknown: Vec<Unknown>,
    /// 采集结束时来源已经失效：缓存全部放弃，源码逐个核对过内容，可以保留。
    pub broken: Option<Broken>,
}

impl Copy {
    /// 结果与观察时看到的不同。
    pub fn is_short(&self) -> bool {
        self.broken.is_some() || !self.lost.is_empty()
    }
}

/// 从来源的未跟踪条目中挑出命中白名单的；必要时深入未跟踪目录查找带斜杠的模式。
fn candidates(root: &Path, unknown: &[Unknown], cfg: &crate::config::Config) -> Vec<Unknown> {
    let mut out = Vec::new();
    let mut queue: Vec<Unknown> = unknown.to_vec();
    while let Some(item) = queue.pop() {
        let rel = crate::facts::cache::slashed(&item.rel);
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

/// 采集 `source`。单项失败只影响该项；整个来源读不了时得到一份空的副本。
pub(crate) fn collect(table: &Table, source: usize, order: &Order) -> Result<Copy> {
    let site = &table.sites[source];
    let mut out = Copy {
        root: site.donor.root.clone(),
        moving: Move::new(&site.donor.root, order.dst),
        tree: None,
        caches: Vec::new(),
        lost: Vec::new(),
        unknown: Vec::new(),
        broken: None,
    };
    if let Err(e) = fill(table, source, order, &mut out) {
        interrupt::check()?;
        let label = table.label(source);
        ui::explain(&label, &ui::Cause::Failed(format!("{e:#}")));
        discard(&mut out.caches);
        out.tree = None;
    }
    out.moving.leaves_behind = out.unknown.iter().any(|item| {
        let name = item.rel.file_name().unwrap_or_default();
        // 以点开头的是编辑器与系统的文件。
        let is_hidden = name.as_encoded_bytes().starts_with(b".");
        !is_hidden && !wanted(&crate::facts::cache::slashed(&item.rel), table.cfg)
    });
    for item in &out.caches {
        let rel = Path::new(&item.rel);
        let rules = &table.cfg.relocate;
        out.moving.learn_from(rel, &item.at, &item.scan, rules);
    }
    checkpoint::reach("capture.confirming");
    if let Err(broken) = confirm(table, site) {
        discard(&mut out.caches);
        out.broken = Some(broken);
    }
    for (rel, cause) in &out.lost {
        ui::explain(rel, cause);
    }
    Ok(out)
}

fn discard(caches: &mut Vec<Taken>) {
    for item in caches.drain(..).filter(|c| c.way != Way::Mount) {
        let _ = txn::discard_staged(&item.at, Path::new(""));
    }
}

fn confirm(table: &Table, site: &Site) -> Result<(), Broken> {
    let Some(pinned) = &site.pin else {
        let now = site.donor.identity();
        return protocol::confirm_worktree(&site.identity, now.as_ref(), site.donor.is_marked());
    };
    let record = match baseline::read(table.repo) {
        Reading::Current(_) => protocol::Record::Current,
        Reading::Foreign => protocol::Record::Foreign,
        Reading::Missing | Reading::Unreadable => protocol::Record::Missing,
    };
    protocol::confirm_generation(pinned.at.dir().is_dir(), record)
}

fn fill(table: &Table, source: usize, order: &Order, out: &mut Copy) -> Result<()> {
    let (repo, cfg) = (table.repo, table.cfg);
    let site = &table.sites[source];
    let donor = &site.donor;
    let state = repo.state_dir();
    let storage = table.facts.sources[source].storage;
    // 缓存留在热基线里挂载时，源码由 git 写出。
    let place = order.place.as_ref().filter(|_| storage != Storage::Mount);
    let clones = storage == Storage::Clone;
    // 要克隆源码或带入缓存时，才需要与目标提交比较。
    let is_used = table.wants_caches() || (clones && place.is_some());
    let target = is_used.then(|| table.commit());
    let listed = source::list(&repo.git, donor, repo.hash, target, &state)?;
    // 被跟踪的内容里没能列出的，由 git 写出。
    let (mut listing, gaps) = listed.partial();
    out.unknown = listing.unknown().to_vec();
    checkpoint::reach("capture.listed");

    if table.wants_caches() {
        // 不受跟踪的挂载点里也可能有缓存，能不能带由 `From` 判断。
        let mounts = gaps
            .into_iter()
            .filter(|gap| matches!(gap.why, Why::OtherVolume) && !listing.tracks(&gap.rel));
        let mut unknown = out.unknown.clone();
        unknown.extend(mounts.map(|gap| Unknown {
            rel: gap.rel,
            is_dir: true,
        }));
        let found = candidates(&donor.root, &unknown, cfg).into_iter();
        let all = found
            .filter(|u| u.is_dir)
            .map(|u| crate::facts::cache::slashed(&u.rel));
        let (all, misfits): (Vec<String>, Vec<String>) = all.partition(|rel| table.may_fit(rel));
        let (mut names, mut refused) = (Vec::new(), misfits);
        refused.retain(|rel| !table.fit(rel).is_elsewhere());
        for rel in all {
            match table.refusal(source, &rel) {
                Some(cause) => {
                    ui::explain(&rel, &cause);
                    refused.push(rel);
                }
                None => names.push(rel),
            }
        }
        let goal = table.target_locks(&names)?;
        checkpoint::reach("add.caching");
        let record = |rel: &str| table.recorded(source, rel);
        let mounts: Vec<PathBuf> = if storage == Storage::Copy {
            let mine = overlay::load(&state).into_iter();
            let live = mine.filter(overlay::Mount::is_mounted);
            live.map(|m| canonical(&m.target)).collect()
        } else {
            Vec::new()
        };
        let git_dir = site.pin.is_none().then(|| donor.git_dir());
        let inputs = Inputs::new(repo, &donor.root, git_dir, table.commit(), &listing);
        let from = From {
            root: &donor.root,
            cfg,
            roots: &table.roots,
            stage: order.stage,
            way: match storage {
                Storage::Mount => Way::Mount,
                Storage::Copy => Way::Copy,
                Storage::Clone | Storage::Apart => Way::Clone,
            },
            registered: order.registered,
            filled: &site.filled,
            locks: &table.lock_files,
            target: &goal,
            inputs: &inputs,
            hash: repo.hash,
            record: site.pin.is_some().then_some(&record),
            mounts: &mounts,
            is_elsewhere: &|rel| table.is_elsewhere(source, rel),
        };
        (out.caches, out.lost) = from.take(&names, &refused)?;
    }

    if let Some(place) = place {
        let rules = Rules::read(
            (place.ask)(),
            &repo.common_dir,
            place.home,
            &donor.root,
            listing.index(),
        );
        let copied = rules.and_then(|rules| {
            // 这些情况下源文件不能代表目标应有的检出内容，缓存仍可带入，源码交给 git。
            let special = !clones
                || repo.git.overrides_checkout_config()
                || donor.has_private_checkout_config()
                || checkout_config_in(&place.git_dir.join("config.worktree"))
                || rules.needs_checkout();
            let checks = Checks {
                git_dir: place.git_dir,
                scratch: order.stage.join("attributes"),
                rules: &rules,
                verify_content: place.verify_content,
            };
            let mut adopted = 0;
            if !special {
                let (git, root) = (&repo.git, &donor.root);
                adopted = source::copy(git, &state, &mut listing, root, place.tree, &checks)?;
            }
            Ok(Tree {
                adopted,
                simple: rules.is_simple(),
                attributes: rules.attributes_option(),
                listing,
            })
        });
        match copied {
            Ok(tree) => out.tree = Some(tree),
            Err(e) => {
                interrupt::check()?;
                ui::detail(&tr!(
                    "源码克隆未成功，改为正常检出: {e:#}",
                    "could not clone the source files, using a normal checkout: {e:#}"
                ));
                txn::discard_staged(place.tree, Path::new(""))?;
                std::fs::create_dir(place.tree)?;
            }
        }
    }
    Ok(())
}
