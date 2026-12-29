//! 带入的 `target` 不会让新工作区用到源工作区里的文件，也不会以为没有带来的文件还在。

mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 使用真实 HOME 下的工具链；这些项目没有依赖，不需要网络。
fn cargo(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO"))
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env("CARGO_TERM_COLOR", "never")
        .args(args)
        .arg("--offline")
        .output()
        .unwrap();
    text(&ok(&out).stderr) + &text(&out.stdout)
}

fn package(repo: &Path, dir: &str, more: &str, files: &[(&str, &str)]) {
    let name = dir.rsplit('/').next().unwrap();
    let head = format!("[package]\nname=\"{name}\"\nversion=\"0.1.0\"\nedition=\"2021\"\n{more}");
    write(&repo.join(dir).join("Cargo.toml"), &head);
    for (path, content) in files {
        write(&repo.join(dir).join(path), content);
    }
}

/// 建好项目、提交、构建。
fn built(sb: &Sandbox, members: &str, make: impl Fn(&Path)) -> PathBuf {
    let repo = sb.repo("repo");
    let head = format!("[workspace]\nmembers=[{members}]\nresolver=\"2\"\n");
    write(&repo.join("Cargo.toml"), &head);
    make(&repo);
    cargo(&repo, &["generate-lockfile"]);
    sb.commit(&repo, "workspace");
    cargo(&repo, &["build"]);
    repo
}

fn sandbox() -> Option<Sandbox> {
    let sb = Sandbox::new();
    sb.supports_cow().then_some(sb)
}

fn run(dir: &Path) -> String {
    let out = cargo(dir, &["run", "-q", "-p", "app"]);
    out.trim().to_owned()
}

/// 过程宏读到的路径不在 dep-info 里：写进普通函数、泛型函数与没有导出的函数的都要重新编译。
/// 没有用到它们的单元照常沿用。
#[test]
fn paths_written_by_macros() {
    let Some(sb) = sandbox() else { return };
    let repo = built(&sb, "\"mac\",\"lib\",\"plain\",\"app\"", |repo| {
        let body = "use proc_macro::*;\n#[proc_macro] pub fn here(_: TokenStream) -> TokenStream { format!(\"{:?}\", std::env::current_dir().unwrap().join(\"data.txt\")).parse().unwrap() }\n";
        package(
            repo,
            "mac",
            "[lib]\nproc-macro=true\n",
            &[("src/lib.rs", body)],
        );
        let body = "pub fn plain() -> String { std::fs::read_to_string(mac::here!()).unwrap() }\n\
            pub fn generic<T: AsRef<str>>(_: T) -> String { std::fs::read_to_string(mac::here!()).unwrap() }\n\
            #[inline(never)] fn hidden() -> String { std::fs::read_to_string(mac::here!()).unwrap() }\n\
            pub fn outer() -> String { hidden() }\n";
        let on_mac = "[dependencies]\nmac={path=\"../mac\"}\n";
        package(repo, "lib", on_mac, &[("src/lib.rs", body)]);
        let body = "pub fn n<T: ToString>(t: T) -> String { assert!(!t.to_string().is_empty()); t.to_string() }\n";
        package(repo, "plain", "", &[("src/lib.rs", body)]);
        let body = "fn main() { print!(\"{}{}{}{}\", lib::plain(), lib::generic(\"\"), lib::outer(), plain::n(1)); }\n";
        let on_both = "[dependencies]\nlib={path=\"../lib\"}\nplain={path=\"../plain\"}\n";
        package(repo, "app", on_both, &[("src/main.rs", body)]);
        write(&repo.join("data.txt"), "old ");
    });
    assert_eq!(run(&repo), "old old old 1");
    let new = sb.add(&repo, "new");
    // 直接运行也不会读到源工作区里的。
    let program = format!("target/debug/app{}", std::env::consts::EXE_SUFFIX);
    assert!(repo.join(&program).exists() && !new.join(&program).exists());
    write(&new.join("data.txt"), "new ");
    let log = cargo(&new, &["build", "-v"]);
    assert!(
        log.contains("Compiling lib") && log.contains("Fresh plain") && log.contains("Fresh mac"),
        "{log}"
    );
    assert_eq!(run(&new), "new new new 1");
    assert_eq!(run(&repo), "old old old 1");
}

/// 开启链接时优化后，静态库里只有位码，看不出写进了什么。宏来自外部时自己不会重新编译。
#[test]
fn paths_in_optimized_builds() {
    let Some(sb) = sandbox() else { return };
    let body = "use proc_macro::*;\n#[proc_macro] pub fn here(_: TokenStream) -> TokenStream { format!(\"{:?}\", std::env::current_dir().unwrap().join(\"data.txt\")).parse().unwrap() }\n";
    let on_its_own = "[lib]\nproc-macro=true\n[workspace]\n";
    package(&sb.root, "mac", on_its_own, &[("src/lib.rs", body)]);
    let repo = built(&sb, "\"lib\",\"app\"", |repo| {
        let body = "#[inline(never)] pub fn plain() -> String { std::fs::read_to_string(mac::here!()).unwrap() }\n";
        let on_mac = "[dependencies]\nmac={path=\"../../mac\"}\n";
        package(repo, "lib", on_mac, &[("src/lib.rs", body)]);
        let body = "fn main() { print!(\"{}\", lib::plain()); }\n";
        let on_lib = "[dependencies]\nlib={path=\"../lib\"}\n";
        package(repo, "app", on_lib, &[("src/main.rs", body)]);
        let head = std::fs::read_to_string(repo.join("Cargo.toml")).unwrap();
        let head = head + "[profile.dev]\nlto=\"thin\"\n";
        write(&repo.join("Cargo.toml"), &head);
        write(&repo.join("data.txt"), "old");
    });
    let new = sb.add(&repo, "new");
    write(&new.join("data.txt"), "new");
    let log = cargo(&new, &["build", "-v"]);
    assert!(log.contains("Fresh mac"), "{log}");
    assert_eq!(run(&new), "new");
    assert_eq!(run(&repo), "old");
}

/// macOS 的动态库记着自己的完整位置，链接它的程序照着去加载。
#[cfg(target_os = "macos")]
#[test]
fn libraries_are_loaded_from_the_new_worktree() {
    let Some(sb) = sandbox() else { return };
    let script = "fn main() {\n println!(\"cargo:rerun-if-changed=c.c\");\n let out = std::env::var(\"OUT_DIR\").unwrap();\n let to = format!(\"{out}/libmine.dylib\");\n assert!(std::process::Command::new(\"cc\").args([\"-dynamiclib\", \"c.c\", \"-o\", &to]).status().unwrap().success());\n println!(\"cargo:rustc-link-search=native={out}\\ncargo:rustc-link-lib=dylib=mine\");\n}\n";
    let repo = built(&sb, "\"dynamic\",\"native\",\"app\"", |repo| {
        write(
            &repo.join(".cargo/config.toml"),
            "[build]\nrustflags=[\"-Cprefer-dynamic\"]\n",
        );
        let body = "pub fn name() -> &'static str { \"one\" }\n";
        package(
            repo,
            "dynamic",
            "[lib]\ncrate-type=[\"dylib\"]\n",
            &[("src/lib.rs", body)],
        );
        let body =
            "extern \"C\" { fn mine() -> i32; }\npub fn number() -> i32 { unsafe { mine() } }\n";
        let files = [
            ("src/lib.rs", body),
            ("build.rs", script),
            ("c.c", "int mine(void) { return 1; }\n"),
        ];
        package(repo, "native", "", &files);
        let body = "fn main() { println!(\"{} {}\", dynamic::name(), native::number()); }\n";
        let on_both =
            "[dependencies]\ndynamic={path=\"../dynamic\"}\nnative={path=\"../native\"}\n";
        package(repo, "app", on_both, &[("src/main.rs", body)]);
    });
    assert_eq!(run(&repo), "one 1");
    let new = sb.add(&repo, "new");
    sb.baseline(&repo, &["refresh"]);
    assert!(!new.join("target/debug/app").exists());
    assert_eq!(run(&new), "one 1");
    // 源工作区改了代码，新工作区不受影响。
    write(
        &repo.join("dynamic/src/lib.rs"),
        "pub fn name() -> &'static str { \"two\" }\n",
    );
    write(&repo.join("native/c.c"), "int mine(void) { return 2; }\n");
    assert_eq!(run(&repo), "two 2");
    assert_eq!(run(&new), "one 1");
    // 热基线也一样。
    std::fs::remove_dir_all(repo.join("target")).unwrap();
    std::fs::remove_dir_all(new.join("target")).unwrap();
    let third = sb.add(&repo, "third");
    assert!(third.join("target/.rustc_info.json").exists());
    assert_eq!(run(&third), "one 1");
}

/// 构建脚本把文件生成在源码目录里、又被忽略：没有带过来，要重新生成。没有这种文件时照常沿用。
#[test]
fn sources_generated_next_to_the_code() {
    for is_generated in [true, false] {
        let Some(sb) = sandbox() else { return };
        let repo = built(&sb, "\"app\"", |repo| {
            let script = "fn main() {\n println!(\"cargo:rerun-if-changed=in.txt\");\n let v = std::fs::read_to_string(\"in.txt\").unwrap();\n std::fs::write(\"src/made.rs\", format!(\"pub const X: u32 = {};\", v.trim())).unwrap();\n}\n";
            let script = if is_generated {
                script
            } else {
                "fn main() { println!(\"cargo:rerun-if-changed=in.txt\"); }\n"
            };
            let body = "mod made;\nfn main() { println!(\"{}\", made::X); }\n";
            let files = [
                ("src/main.rs", body),
                ("build.rs", script),
                ("in.txt", "5\n"),
            ];
            package(repo, "app", "", &files);
            if is_generated {
                touch(&repo.join(".git/info/exclude"), "app/src/made.rs\n");
            } else {
                write(&repo.join("app/src/made.rs"), "pub const X: u32 = 5;");
            }
        });
        let new = sb.add(&repo, "new");
        assert!(new.join("target/.rustc_info.json").exists());
        assert_eq!(new.join("app/src/made.rs").exists(), !is_generated);
        let log = cargo(&new, &["build", "-v"]);
        assert_eq!(log.contains("Fresh app"), !is_generated, "{log}");
        assert_eq!(run(&new), "5");
    }
}

/// 有一次构建用了项目路径的另一种写法，那次留下的产物同样要认出来。
#[cfg(unix)]
#[test]
fn builds_started_through_a_link() {
    let Some(sb) = sandbox() else { return };
    let body = "fn main() { println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n";
    let repo = built(&sb, "\"app\"", |repo| {
        package(repo, "app", "", &[("src/main.rs", body)]);
    });
    let link = sb.root.join("lnk");
    std::os::unix::fs::symlink(&repo, &link).unwrap();
    std::fs::remove_dir_all(repo.join("target")).unwrap();
    let manifest = link.join("Cargo.toml");
    cargo(
        &sb.root,
        &["build", "--manifest-path", manifest.to_str().unwrap()],
    );
    let new = sb.add(&repo, "new");
    assert!(new.join("target/.rustc_info.json").exists());
    let out = run(&new);
    assert!(Path::new(&out).starts_with(&new), "{out}");
}
