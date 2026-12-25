//! 提示语言：中文环境显示中文，其余显示英文。
//!
//! 只在第一次输出提示时判断，直接转交给 git 的命令不受影响。

use std::sync::OnceLock;

/// 设为 `zh` 或 `en` 时固定提示语言。
pub const LANG_ENV: &str = "COWWT_LANG";

/// 按优先级排列；与 gettext 相同，空值视为未设置。
const LOCALE_ENVS: [&str; 4] = [LANG_ENV, "LC_ALL", "LC_MESSAGES", "LANG"];

pub fn chinese() -> bool {
    static CHINESE: OnceLock<bool> = OnceLock::new();
    *CHINESE.get_or_init(|| {
        LOCALE_ENVS
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.is_empty())
            .or_else(system_language)
            .is_some_and(|tag| is_chinese(&tag))
    })
}

/// 从两种语言的固定文本中取一个。
pub fn pick(zh: &'static str, en: &'static str) -> &'static str {
    if chinese() {
        zh
    } else {
        en
    }
}

/// 从两种语言的格式串中取一个并格式化，参数相同。
#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::lang::chinese() {
            format!($zh $(, $($arg)*)?)
        } else {
            format!($en $(, $($arg)*)?)
        }
    };
}

/// 形如 `zh_CN.UTF-8`、`zh-Hans-CN`。
fn is_chinese(tag: &str) -> bool {
    let tag = tag.to_ascii_lowercase();
    tag.strip_prefix("zh")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// 图形界面启动的程序往往没有语言环境变量，这时采用系统的首选语言。
#[cfg(target_os = "macos")]
fn system_language() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.split(['(', ')', ',', '"', '\n', ' '])
        .find(|part| !part.is_empty())
        .map(str::to_owned)
}

#[cfg(windows)]
fn system_language() -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    const PRIMARY_LANGUAGE: u16 = 0x3FF;
    const LANG_CHINESE: u16 = 0x04;
    // SAFETY: 该函数没有参数，也没有前置条件。
    let id = unsafe { GetUserDefaultUILanguage() };
    Some(
        if id & PRIMARY_LANGUAGE == LANG_CHINESE {
            "zh"
        } else {
            "en"
        }
        .to_owned(),
    )
}

#[cfg(not(any(target_os = "macos", windows)))]
fn system_language() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::is_chinese;

    #[test]
    fn recognises_chinese_tags() {
        for tag in ["zh", "zh_CN.UTF-8", "zh-Hans-CN", "ZH_tw"] {
            assert!(is_chinese(tag), "{tag}");
        }
        for tag in ["", "C", "C.UTF-8", "POSIX", "en_US.UTF-8", "zha_CN"] {
            assert!(!is_chinese(tag), "{tag}");
        }
    }
}
