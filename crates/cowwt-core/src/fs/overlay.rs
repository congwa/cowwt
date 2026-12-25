//! Linux 上没有 reflink 时的可选方案：用 `fuse-overlayfs` 共享只读缓存。
//!
//! 只叠加被忽略的缓存目录，绝不叠加源码：挂载在重启后会消失，
//! 丢失的只能是可以重新挂载或重新生成的缓存。

use crate::fs::write_atomic;
use anyhow::{bail, Context, Result};
use cowwt_git_shim::tr;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PROGRAM: &str = "fuse-overlayfs";
const REGISTRY: &str = "overlays.json";

/// 一处缓存挂载。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Mount {
    /// 所属 worktree 根目录。
    pub worktree: PathBuf,
    /// 挂载点。
    pub target: PathBuf,
    /// 只读下层，位于某一代基线中。
    pub lower: PathBuf,
    /// 可写层所在目录，内含 `upper` 与 `work`。
    pub layer: PathBuf,
}

pub fn available() -> bool {
    cfg!(target_os = "linux")
        && Command::new(PROGRAM)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// 逗号和冒号是挂载选项的分隔符，路径中出现时无法安全表达。
fn option_safe(path: &Path) -> bool {
    !path.to_string_lossy().contains([',', ':', '\\'])
}

impl Mount {
    pub fn mount(&self) -> Result<()> {
        let (upper, work) = (self.layer.join("upper"), self.layer.join("work"));
        for p in [&self.lower, &upper, &work] {
            if !option_safe(p) {
                bail!(tr!(
                    "路径含有挂载选项分隔符，无法叠加: {}",
                    "the path contains a mount option separator and cannot be overlaid: {}",
                    p.display()
                ));
            }
        }
        for dir in [&upper, &work, &self.target] {
            std::fs::create_dir_all(dir)?;
        }
        let options = format!(
            "lowerdir={},upperdir={},workdir={}",
            self.lower.display(),
            upper.display(),
            work.display()
        );
        let status = Command::new(PROGRAM)
            .args(["-o", &options])
            .arg(&self.target)
            .stdout(Stdio::null())
            .status()
            .with_context(|| tr!("无法执行 {PROGRAM}", "cannot run {PROGRAM}"))?;
        if !status.success() {
            bail!(tr!(
                "{PROGRAM} 挂载失败: {}",
                "{PROGRAM} could not mount {}",
                self.target.display()
            ));
        }
        Ok(())
    }

    pub fn is_mounted(&self) -> bool {
        // /proc/self/mounts 用八进制转义空白字符。
        let escaped = self
            .target
            .to_string_lossy()
            .replace('\\', "\\134")
            .replace(' ', "\\040")
            .replace('\t', "\\011");
        std::fs::read_to_string("/proc/self/mounts")
            .is_ok_and(|t| t.lines().any(|l| l.split(' ').nth(1) == Some(&escaped)))
    }

    /// 卸载但保留可写层，之后可以重新挂载。
    pub fn unmount(&self) -> Result<()> {
        if !self.is_mounted() {
            return Ok(());
        }
        for (program, flag) in [("fusermount3", "-u"), ("fusermount", "-u")] {
            let done = Command::new(program)
                .arg(flag)
                .arg(&self.target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if done {
                return Ok(());
            }
        }
        bail!(tr!(
            "无法卸载 {}，可能仍有进程在使用该目录",
            "cannot unmount {}; a process may still be using it",
            self.target.display()
        ))
    }
}

pub fn load(state_dir: &Path) -> Vec<Mount> {
    std::fs::read(state_dir.join(REGISTRY))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save(state_dir: &Path, mounts: &[Mount]) -> Result<()> {
    write_atomic(
        &state_dir.join(REGISTRY),
        &serde_json::to_vec_pretty(mounts)?,
    )?;
    Ok(())
}
