//! 通过 npm 安装时的程序副本。
//!
//! npm 把程序放在 node_modules 里，切换 Node 版本或移除 npm 包之后它就不见了。
//! 因此 setup 另存一份独立副本供 git 的入口使用，并记下来源；npm 包升级后，副本自动换成新版本。

use super::setup::bin_dir;
use anyhow::{Context, Result};
use cowwt_core::config::home;
use cowwt_core::fs::{canonical, copy_file, unique_sibling, write_atomic};
use cowwt_core::git::cmd::capture_text;
use cowwt_core::ui;
use cowwt_git_shim::tr;
use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// npm 主包里的启动脚本通过它告知自己的位置。
const ENTRY_ENV: &str = "COWWT_NPM_ENTRY";
const RECORD: &str = "npm.json";
const MODULES: &str = "node_modules";
const EXE: &str = if cfg!(windows) { "cowwt.exe" } else { "cowwt" };
const COPY: &str = if cfg!(windows) {
    "git-cow.exe"
} else {
    "git-cow"
};
#[cfg(windows)]
const RETIRED: &str = ".old";

/// 副本的来源。`entry` 是不随版本变化的入口，真正的程序每次由它重新查找。
pub struct Source {
    entry: PathBuf,
    exe: PathBuf,
    version: String,
}

impl Source {
    fn find(entry: PathBuf) -> Option<Self> {
        let real = canonical(&entry);
        let exe = if real.extension().is_some_and(|e| e == "js") {
            platform_exe(&real)?
        } else {
            real
        };
        // 平台包的结构固定为 <包>/bin/<程序>。
        let manifest = std::fs::read(exe.parent()?.parent()?.join("package.json")).ok()?;
        let manifest: Value = serde_json::from_slice(&manifest).ok()?;
        let version = manifest.get("version")?.as_str()?.to_owned();
        exe.is_file().then_some(Self {
            entry,
            exe,
            version,
        })
    }

    /// 当前程序若来自 npm 包，返回它的来源。
    pub fn of_current_exe() -> Option<Self> {
        let me = canonical(&std::env::current_exe().ok()?);
        if !me.components().any(|c| c.as_os_str() == MODULES) {
            return None;
        }
        launcher()
            .filter(|s| canonical(&s.exe) == me)
            .or_else(|| Self::find(me))
    }

    /// 把程序存为独立副本并记下来源；返回是否有变化。
    pub fn install(&self, dry_run: bool) -> Result<bool> {
        let changed = !is_file(&copy_path()) || Record::load().is_none_or(|r| !r.matches(self));
        if changed && !dry_run {
            self.copy()?;
        }
        Ok(changed)
    }

    fn copy(&self) -> Result<()> {
        let target = copy_path();
        std::fs::create_dir_all(bin_dir())?;
        place(&target, |tmp| {
            copy_file(&self.exe, tmp)?;
            // 包管理器可能还没写完文件，确认新程序能运行后再启用。
            let got = capture_text(Command::new(tmp).arg("--version")).map_err(io::Error::other)?;
            if got.split_whitespace().last() == Some(&self.version) {
                Ok(())
            } else {
                Err(io::Error::other(tr!(
                    "新程序的版本不符: {got}",
                    "the new program reports an unexpected version: {got}"
                )))
            }
        })
        .with_context(|| tr!("无法写入 {}", "cannot write {}", target.display()))?;
        let record = json!({ "entry": self.entry, "version": self.version });
        write_atomic(&home().join(RECORD), record.to_string().as_bytes())?;
        Ok(())
    }
}

struct Record {
    entry: PathBuf,
    version: String,
}

impl Record {
    fn load() -> Option<Self> {
        let value: Value =
            serde_json::from_slice(&std::fs::read(home().join(RECORD)).ok()?).ok()?;
        let field = |name| Some(value.get(name)?.as_str()?.to_owned());
        Some(Self {
            entry: field("entry")?.into(),
            version: field("version")?,
        })
    }

    fn matches(&self, source: &Source) -> bool {
        self.entry == source.entry && self.version == source.version
    }

    /// 原来的位置失效时，改用正在运行的 npm 包。
    fn source(&self) -> Option<Source> {
        Source::find(self.entry.clone()).or_else(launcher)
    }
}

fn launcher() -> Option<Source> {
    std::env::var_os(ENTRY_ENV)
        .filter(|p| !p.is_empty())
        .and_then(|p| Source::find(stable_entry(p.into())))
}

/// pnpm 给出的路径可能位于带版本号的存储目录，升级后旧目录仍在；改用指向它的固定链接。
fn stable_entry(entry: PathBuf) -> PathBuf {
    const SCRIPT: &str = "cowwt/bin/cowwt.js";
    let real = canonical(&entry);
    entry
        .ancestors()
        .find(|p| p.ends_with(".pnpm"))
        .and_then(Path::parent)
        .and_then(|base| {
            [base.join(MODULES).join(SCRIPT), base.join(SCRIPT)]
                .into_iter()
                .find(|link| link.is_file() && canonical(link) == real)
        })
        .unwrap_or(entry)
}

/// 按 Node 的规则，从启动脚本逐级向上查找当前平台的程序包。
fn platform_exe(script: &Path) -> Option<PathBuf> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let package = Path::new(MODULES).join(format!("cowwt-{os}-{arch}"));
    script
        .ancestors()
        .map(|dir| dir.join(&package).join("bin").join(EXE))
        .find(|p| p.is_file())
}

pub fn copy_path() -> PathBuf {
    bin_dir().join(COPY)
}

fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

/// 正在运行的就是独立副本。
pub fn running_copy() -> bool {
    Record::load().is_some()
        && std::env::current_exe().is_ok_and(|me| canonical(&me) == canonical(&copy_path()))
}

/// 改用其他安装方式后，不再跟随 npm 包。
pub fn forget() -> Result<()> {
    Ok(cowwt_core::fs::remove_any(&home().join(RECORD))?)
}

/// npm 包升级后更新副本。没有升级时只读取两个小文件。
pub fn refresh() {
    let Some(record) = Record::load() else {
        return;
    };
    let Some(source) = record.source().filter(|s| !record.matches(s)) else {
        return;
    };
    let result = source.copy().and_then(|()| Ok(relink_shim()?));
    match result {
        Ok(()) => ui::detail(&tr!("已更新到 npm 包中的版本 {}", "updated to version {} from the npm package", source.version)),
        // 每条 git 命令都会走到这里：当前版本照常可用，不为此打扰用户。
        Err(e) => ui::detail(&tr!("未能更新到 npm 包中的版本 {}，继续使用当前版本: {e:#}", "could not update to version {} from the npm package; still using the current version: {e:#}",
            source.version
        )),
    }
}

/// Unix 的 git 入口是指向副本的符号链接，不需要处理；Windows 上是硬链接，要重新创建。
#[cfg(unix)]
fn relink_shim() -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn relink_shim() -> io::Result<()> {
    let shim = super::setup::shims_dir().join("git.exe");
    if shim.is_file() {
        super::setup::link_program(&copy_path(), &shim)?;
    }
    Ok(())
}

/// 体检用的说明；没有使用 npm 副本时返回 `None`。
pub fn status() -> Option<String> {
    let record = Record::load()?;
    Some(match record.source() {
        Some(s) if s.version == record.version => {
            tr!("{}，随 npm 包自动更新", "{}, updates with the npm package", record.version)
        }
        Some(s) => tr!("{}，npm 包中是 {}", "{}, the npm package has {}", record.version, s.version),
        None => tr!("{}，npm 包已不在 {}，接管继续使用独立副本。重新安装后运行 cowwt setup 可恢复自动更新，不再使用请运行 git cow uninstall", "{}, the npm package is no longer at {}. The separate copy keeps working. To resume updates, reinstall and run cowwt setup. To stop using cowwt, run git cow uninstall",
            record.version,
            record.entry.display()
        ),
    })
}

/// 在旁边准备好新文件再换上，任何时刻都有可用的程序。
pub fn place(target: &Path, make: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let tmp = unique_sibling(target);
    let result = make(&tmp).and_then(|()| swap(&tmp, target));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn swap(tmp: &Path, target: &Path) -> io::Result<()> {
    std::fs::rename(tmp, target)
}

/// Windows 不能覆盖正在运行的程序，但可以给它改名；旧文件在下次更换时删除。
#[cfg(windows)]
fn swap(tmp: &Path, target: &Path) -> io::Result<()> {
    if let Some(entries) = target.parent().and_then(|d| std::fs::read_dir(d).ok()) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(RETIRED) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    if std::fs::rename(tmp, target).is_ok() {
        return Ok(());
    }
    let mut old = unique_sibling(target).into_os_string();
    old.push(RETIRED);
    std::fs::rename(target, &old)?;
    std::fs::rename(tmp, target).inspect_err(|_| {
        let _ = std::fs::rename(&old, target);
    })
}
