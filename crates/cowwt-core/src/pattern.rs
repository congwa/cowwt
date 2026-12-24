//! 缓存路径匹配：`.gitignore` 风格的最小子集。
//!
//! - 不含 `/` 的模式匹配任意层级的同名条目；
//! - 含 `/` 的模式从仓库根锚定；
//! - 支持 `*`、`?` 和 `**`。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    parts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// 完整匹配。
    Full,
    /// 自身不匹配，但其子路径可能匹配。
    Prefix,
    No,
}

impl Pattern {
    /// 空行、注释以及越出仓库的模式返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        let text = raw.trim();
        if text.is_empty() || text.starts_with('#') {
            return None;
        }
        let anchored = text.trim_end_matches('/').contains('/');
        let mut parts: Vec<String> = text
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .map(str::to_owned)
            .collect();
        if parts.is_empty() || parts.iter().any(|p| p == "..") {
            return None;
        }
        if !anchored {
            parts.insert(0, "**".into());
        }
        Some(Self { parts })
    }

    /// 匹配用 `/` 分隔的仓库相对路径。
    pub fn matches(&self, rel: &str) -> Match {
        let path: Vec<&str> = rel.split('/').collect();
        walk(&self.parts, &path)
    }

    /// 是否为“任意层级按名字匹配”的模式。这类模式不要求深入未跟踪目录。
    pub fn is_floating(&self) -> bool {
        self.parts[0] == "**"
    }
}

fn walk(parts: &[String], path: &[&str]) -> Match {
    match (parts.first(), path.first()) {
        (None, None) => Match::Full,
        (None, Some(_)) => Match::No,
        (Some(p), None) if p == "**" && parts.len() == 1 => Match::Full,
        (Some(_), None) => Match::Prefix,
        (Some(p), Some(_)) if p == "**" => {
            let skip = walk(&parts[1..], path);
            if skip == Match::Full {
                return skip;
            }
            match walk(parts, &path[1..]) {
                Match::No => skip,
                other => other,
            }
        }
        (Some(p), Some(name)) if wildcard(p.as_bytes(), name.as_bytes()) => {
            walk(&parts[1..], &path[1..])
        }
        _ => Match::No,
    }
}

fn wildcard(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || (pat[p] != b'*' && pat[p] == text[t])) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pat: &str, path: &str) -> Match {
        Pattern::parse(pat).unwrap().matches(path)
    }

    #[test]
    fn floating_names_match_at_any_depth() {
        assert_eq!(m("node_modules", "node_modules"), Match::Full);
        assert_eq!(m("node_modules/", "a/b/node_modules"), Match::Full);
        assert_eq!(m("**/*.sock", "a/x.sock"), Match::Full);
        assert_ne!(m("node_modules", "node_modules2"), Match::Full);
    }

    #[test]
    fn anchored_patterns_report_prefixes() {
        assert_eq!(m("config/secrets.json", "config"), Match::Prefix);
        assert_eq!(m("config/secrets.json", "config/secrets.json"), Match::Full);
        assert_eq!(m("config/secrets.json", "a/config/secrets.json"), Match::No);
        assert_eq!(m("dist/**/cache", "dist/a/b/cache"), Match::Full);
        assert_eq!(m("dist/**/cache", "dist/a"), Match::Prefix);
        assert_eq!(m("/build", "build"), Match::Full);
        assert_eq!(m("/build", "a/build"), Match::No);
    }

    #[test]
    fn rejects_blank_comment_and_escaping_patterns() {
        for raw in ["", "  ", "# x", "../secret", "a/../../b", "/"] {
            assert!(Pattern::parse(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn wildcards() {
        assert!(wildcard(b".env*", b".env.local"));
        assert!(wildcard(b"a?c*", b"abcde"));
        assert!(!wildcard(b"*.pid", b"x.pids"));
    }
}
