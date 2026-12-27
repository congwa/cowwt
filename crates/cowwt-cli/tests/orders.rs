//! 穷举操作的先后顺序。
//!
//! 单独成一个文件：要同时跑很多组，与别的测试放在一起会拖慢那些计时的测试。

mod common;
use common::*;

/// `steps` 的全部排列中，满足“前者先于后者”的那些。
fn orders(steps: &[char], before: &[(char, char)]) -> Vec<Vec<char>> {
    fn extend(done: &[char], left: &[char], out: &mut Vec<Vec<char>>) {
        if left.is_empty() {
            out.push(done.to_vec());
        }
        for (i, step) in left.iter().enumerate() {
            let rest = [&left[..i], &left[i + 1..]].concat();
            extend(&[done, &[*step]].concat(), &rest, out);
        }
    }
    let mut out = Vec::new();
    extend(&[], steps, &mut out);
    out.retain(|order| {
        let at = |c: char| order.iter().position(|s| *s == c);
        before.iter().all(|(a, b)| at(*a) < at(*b))
    });
    out
}

/// 不论合并、构建与移除各个工作区的先后，也不论热基线重建过几次、构建时的提交落后多少：
/// 新工作区里与产物对不上的源码都比产物新。
#[test]
fn kept_caches_never_look_newer_than_changed_sources_in_any_order() {
    // m 合并 feat；b 在旧源码的工作区里构建；v、w、x 移除各个工作区。
    let steps = ['m', 'b', 'v', 'w', 'x'];
    let orders = orders(&steps, &[('b', 'v'), ('m', 'w'), ('m', 'x')]);
    assert_eq!(orders.len(), 20);
    let check = |order: &[char]| {
        let sb = Sandbox::new();
        if !sb.supports_cow() {
            return;
        }
        let repo = sb.repo("repo");
        for name in ["v", "w", "x"] {
            let path = format!("../{name}");
            ok(&sb.git(&repo, &["worktree", "add", "-b", name, &path]));
        }
        // 两个工作区很早就有新源码，其中没有构建产物，但各有新的依赖。
        write(&sb.root.join("w/a.txt"), "beta\n");
        sb.commit(&sb.root.join("w"), "beta");
        ok(&sb.native(&sb.root.join("x"), &["merge", "-q", "--ff-only", "w"]));
        settle();
        for step in order {
            match step {
                'm' => {
                    ok(&sb.native(&repo, &["merge", "-q", "--ff-only", "w"]));
                }
                'b' => write(&sb.root.join("v/target/debug/app"), "built from alpha"),
                name => {
                    let path = format!("../{name}");
                    if *name != 'v' {
                        let dep = format!("{name}/node_modules/{name}/i.js");
                        write(&sb.root.join(dep), "dep");
                    }
                    ok(&sb.cowwt(&repo, &["remove", "--warm", &path]));
                }
            }
            settle();
        }
        for name in ["first", "refreshed"] {
            ok(&sb.git(&repo, &["worktree", "add", &format!("../{name}")]));
            let new = sb.root.join(name);
            assert_eq!(read(&new.join("a.txt")), "beta\n", "{order:?}");
            let built = new.join("target/debug/app");
            assert_eq!(read(&built), "built from alpha", "{order:?} {name}");
            let modified = |at: &std::path::Path| at.metadata().unwrap().modified().unwrap();
            assert!(
                modified(&new.join("a.txt")) > modified(&built),
                "{order:?} {name}: 改过的源码不能比旧产物还旧"
            );
            assert_eq!(sb.status(&new), "", "{order:?}");
            // 不让它当来源，下一次重建仍要靠现有的热基线。
            ok(&sb.native(
                &repo,
                &["worktree", "remove", "--force", &format!("../{name}")],
            ));
            ok(&sb.cowwt(&repo, &["baseline", "refresh"]));
        }
    };
    std::thread::scope(|scope| {
        for part in orders.chunks(5) {
            scope.spawn(move || part.iter().for_each(|order| check(order)));
        }
    });
}
