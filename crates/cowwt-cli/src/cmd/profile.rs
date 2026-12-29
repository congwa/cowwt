//! 修改 shell 启动文件：只增删自己的标记块，其余内容一字不动。

use anyhow::Result;
use cowwt_core::config::{home, user_home};
use cowwt_core::fs::{canonical, copy_file, write_atomic};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const BEGIN: &str = "# >>> cowwt >>>";
const END: &str = "# <<< cowwt <<<";

/// 去掉标记块。未闭合的块视为用户手工改动过，不处理。
pub fn strip_block(text: &str) -> Option<String> {
    let start = text.find(BEGIN)?;
    let end = start + text[start..].find(END)? + END.len();
    let tail = text[end..].strip_prefix("\r\n").unwrap_or(&text[end..]);
    let tail = tail.strip_prefix('\n').unwrap_or(tail);
    // 插入时在前面补过一个空行。
    let head = &text[..start];
    let head = head
        .strip_suffix("\n\n")
        .map_or(head, |h| &text[..h.len() + 1]);
    Some(format!("{head}{tail}"))
}

fn with_block(text: &str, body: &str) -> String {
    let mut out = strip_block(text).unwrap_or_else(|| text.to_owned());
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out + &format!("{BEGIN}\n{body}\n{END}\n")
}

/// 写入标记块；内容没有变化时返回 false。
pub fn inject(path: &Path, body: &str, dry_run: bool) -> Result<bool> {
    let old = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new = with_block(&old, body);
    if new == old {
        return Ok(false);
    }
    if !dry_run {
        backup(path)?;
        write_atomic(path, new.as_bytes())?;
    }
    Ok(true)
}

pub fn remove(path: &Path) -> Result<bool> {
    let Ok(old) = std::fs::read_to_string(path) else {
        return Ok(false);
    };
    let Some(new) = strip_block(&old) else {
        return Ok(false);
    };
    if new.is_empty() {
        // 文件是 setup 创建的，里面只有我们的内容。
        std::fs::remove_file(path)?;
    } else {
        write_atomic(path, new.as_bytes())?;
    }
    Ok(true)
}

/// 改动用户文件之前留一份副本。
pub fn backup(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_millis();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let dir = home().join("backups");
    std::fs::create_dir_all(&dir)?;
    // 用 dotfiles 仓库管理时它是链接，备份的是它指向的内容。
    copy_file(
        &canonical(path),
        &dir.join(format!("{}.{stamp}", name.trim_start_matches('.'))),
    )?;
    Ok(())
}

/// 各 shell 需要修改的启动文件。`create` 表示文件不存在时也应当创建。
pub struct Target {
    pub path: PathBuf,
    pub create: bool,
}

pub fn posix_targets() -> Vec<Target> {
    let user = user_home();
    let shell = std::env::var("SHELL").unwrap_or_default();
    let zsh_dir = std::env::var_os("ZDOTDIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| user.clone(), PathBuf::from);
    let uses_zsh = shell.ends_with("zsh");
    let uses_bash = shell.ends_with("bash") || cfg!(windows);
    // bash 登录 shell 只读取第一个存在的文件。
    let login = [".bash_profile", ".bash_login", ".profile"]
        .map(|n| user.join(n))
        .into_iter()
        .find(|p| p.exists());
    let has_zsh = uses_zsh || zsh_dir.join(".zshrc").exists();
    vec![
        // .zshenv 覆盖非交互 shell（自动化工具常用），.zshrc 负责在最后把顺序摆正。
        Target {
            path: zsh_dir.join(".zshenv"),
            create: has_zsh,
        },
        Target {
            path: zsh_dir.join(".zshrc"),
            create: uses_zsh,
        },
        Target {
            path: user.join(".bashrc"),
            create: uses_bash,
        },
        Target {
            path: login.unwrap_or_else(|| user.join(".bash_profile")),
            create: uses_bash,
        },
    ]
}

/// fish 会自动加载 conf.d 下的文件，因此使用独立文件，卸载时整个删除。
pub fn fish_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map_or_else(|| user_home().join(".config"), PathBuf::from)
        .join("fish");
    config
        .is_dir()
        .then(|| config.join("conf.d").join("cowwt.fish"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_round_trip_restores_original() {
        for original in ["", "a\n", "a\nb\n\nc\n"] {
            let once = with_block(original, "x");
            assert_eq!(with_block(&once, "x"), once, "重复写入应当不变");
            assert_eq!(strip_block(&once).unwrap(), original);
        }
    }

    #[test]
    fn later_user_edits_survive_removal() {
        let text = with_block("a\n", "x") + "added later\n";
        assert_eq!(strip_block(&text).unwrap(), "a\nadded later\n");
        assert!(strip_block("# >>> cowwt >>>\nbroken").is_none());
    }
}
