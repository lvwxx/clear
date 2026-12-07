//! 端到端测试：在临时目录里搭假 HOME，通过 `CLR_HOME` 注入，运行 `clr` 二进制。
//! 删除到废纸篓的路径用 `CLR_TRASH_DIR` 重定向，不碰真实废纸篓。

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

struct Env {
    _dir: TempDir,
    home: PathBuf,
    trash: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let trash = dir.path().join("trash");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&trash).unwrap();
        Env {
            _dir: dir,
            home,
            trash,
        }
    }

    fn write(&self, rel: &str, bytes: usize) -> PathBuf {
        self.write_bytes(rel, &vec![b'x'; bytes])
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> PathBuf {
        let path = self.home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn clr(&self) -> Command {
        let mut cmd = Command::cargo_bin("clr").unwrap();
        cmd.env("CLR_HOME", &self.home)
            .env("CLR_TRASH_DIR", &self.trash);
        cmd
    }

    /// 运行并解析 JSON 输出，返回 (退出码, JSON)。
    fn json(&self, args: &[&str]) -> (i32, Value) {
        let out = self.clr().args(args).arg("--json").output().unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "非 JSON 输出 ({e}): {stdout}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap(), value)
    }

    fn rel(&self, path: &str) -> String {
        Path::new(path)
            .strip_prefix(&self.home)
            .unwrap()
            .display()
            .to_string()
    }

    fn paths(&self, v: &Value) -> Vec<String> {
        let mut out: Vec<String> = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| self.rel(f["path"].as_str().unwrap()))
            .collect();
        out.sort();
        out
    }
}

#[test]
fn junk_scans_by_rules_and_category() {
    let env = Env::new();
    env.write("Library/Caches/com.foo/data", 50_000);
    env.write("Library/Caches/Homebrew/pkg.tar.gz", 80_000);
    env.write("Library/Logs/foo.log", 10_000);
    env.write("Library/Developer/Xcode/DerivedData/App-abc/build", 30_000);
    env.write(".Trash/old.zip", 20_000);
    env.write("Documents/keep.txt", 10_000);

    let (code, v) = env.json(&["junk"]);
    assert_eq!(code, 0);
    assert_eq!(
        env.paths(&v),
        [
            ".Trash/old.zip",
            "Library/Caches/Homebrew",
            "Library/Caches/com.foo",
            "Library/Developer/Xcode/DerivedData/App-abc",
            "Library/Logs/foo.log",
        ]
    );
    let homebrew = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with("Homebrew"))
        .unwrap();
    assert_eq!(homebrew["category"], "dev");
    assert!(homebrew["size"].as_u64().unwrap() >= 80_000);

    let (_, v) = env.json(&["junk", "--category", "xcode,trash"]);
    assert_eq!(
        env.paths(&v),
        [
            ".Trash/old.zip",
            "Library/Developer/Xcode/DerivedData/App-abc"
        ]
    );
}

#[test]
fn junk_user_rules_extend_builtin() {
    let env = Env::new();
    env.write("scratch/tmp1", 5_000);
    env.write_bytes(
        ".config/clear/rules.toml",
        br#"
[[rule]]
id = "scratch"
category = "custom"
paths = ["~/scratch/*"]
"#,
    );
    let (_, v) = env.json(&["junk", "--category", "custom"]);
    assert_eq!(env.paths(&v), ["scratch/tmp1"]);
}

#[test]
fn junk_clean_moves_to_trash_and_permanent_deletes() {
    let env = Env::new();
    let cache = env.write("Library/Caches/com.foo/data", 50_000);
    let log = env.write("Library/Logs/foo.log", 10_000);

    let (code, v) = env.json(&["junk", "--category", "cache", "--clean", "--yes"]);
    assert_eq!(code, 0);
    assert_eq!(v["clean"]["removed"], 1);
    assert!(!cache.exists());
    assert!(env.trash.join("com.foo/data").exists());
    assert!(log.exists());

    let (code, v) = env.json(&[
        "junk",
        "--category",
        "logs",
        "--clean",
        "--yes",
        "--permanent",
    ]);
    assert_eq!(code, 0);
    assert_eq!(v["clean"]["removed"], 1);
    assert!(!log.exists());
    assert!(!env.trash.join("foo.log").exists());
}

#[test]
fn large_threshold_skips_library_and_git() {
    let env = Env::new();
    env.write("Movies/big.mov", 5 << 20);
    env.write("small.txt", 1 << 10);
    env.write("Library/huge.cache", 3 << 20);
    env.write("proj/.git/objects/pack", 3 << 20);

    let (_, v) = env.json(&["large", "--min", "1M"]);
    assert_eq!(env.paths(&v), ["Movies/big.mov"]);

    let (_, v) = env.json(&["large", "--min", "1M", "--include-library"]);
    assert_eq!(env.paths(&v), ["Library/huge.cache", "Movies/big.mov"]);

    // 刚写入的文件不满足「90 天没访问」
    let (_, v) = env.json(&["large", "--min", "1M", "--older", "90d"]);
    assert_eq!(env.paths(&v), Vec::<String>::new());

    let (_, v) = env.json(&["large", "--dirs", "--top", "1"]);
    assert_eq!(env.paths(&v), ["Movies"]);
}

#[test]
fn dupes_groups_identical_content_only() {
    let env = Env::new();
    let content = vec![3u8; 2 << 20];
    let mut near = content.clone();
    *near.last_mut().unwrap() = 4;
    env.write_bytes("a.bin", &content);
    env.write_bytes("backup/old/a.bin", &content);
    env.write_bytes("near.bin", &near);
    fs::hard_link(env.home.join("a.bin"), env.home.join("hard.bin")).unwrap();
    std::os::unix::fs::symlink(env.home.join("a.bin"), env.home.join("link.bin")).unwrap();

    let (_, v) = env.json(&["dupes"]);
    assert_eq!(env.paths(&v), ["backup/old/a.bin"]);

    let (code, v) = env.json(&["dupes", "--clean", "--yes", "--permanent"]);
    assert_eq!(code, 0);
    assert_eq!(v["clean"]["removed"], 1);
    assert!(env.home.join("a.bin").exists());
    assert!(!env.home.join("backup/old/a.bin").exists());
}

fn fake_app(env: &Env, rel: &str, bundle_id: &str) -> PathBuf {
    let app = env.home.join(rel);
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{bundle_id}</string>
</dict></plist>"#
    );
    env.write_bytes(&format!("{rel}/Contents/Info.plist"), plist.as_bytes());
    env.write(&format!("{rel}/Contents/MacOS/Foo"), 4096);
    app
}

#[test]
fn uninstall_matches_leftovers_exactly() {
    let env = Env::new();
    fake_app(&env, "Applications/Foo.app", "com.acme.Foo");
    env.write("Library/Application Support/com.acme.Foo/db", 1000);
    env.write("Library/Application Support/Foo/state", 1000);
    env.write("Library/Preferences/com.acme.Foo.plist", 100);
    env.write("Library/Caches/com.acme.Foo/c", 1000);
    env.write("Library/Containers/com.acme.Foo/Data/x", 1000);
    env.write("Library/Group Containers/TEAM123.com.acme.Foo/y", 1000);
    env.write(
        "Library/Saved Application State/com.acme.Foo.savedState/w",
        100,
    );
    // 这些名字相近但不属于 Foo
    env.write("Library/Application Support/com.acme.FooBar/db", 1000);
    env.write("Library/Preferences/com.acme.FooBar.plist", 100);
    env.write("Library/Preferences/Foo.plist", 100);

    // 按名称查找（忽略大小写）
    let (code, v) = env.json(&["uninstall", "foo"]);
    assert_eq!(code, 0);
    assert_eq!(
        env.paths(&v),
        [
            "Applications/Foo.app",
            "Library/Application Support/Foo",
            "Library/Application Support/com.acme.Foo",
            "Library/Caches/com.acme.Foo",
            "Library/Containers/com.acme.Foo",
            "Library/Group Containers/TEAM123.com.acme.Foo",
            "Library/Preferences/com.acme.Foo.plist",
            "Library/Saved Application State/com.acme.Foo.savedState",
        ]
    );

    let app_path = env.home.join("Applications/Foo.app");
    let (code, v) = env.json(&["uninstall", app_path.to_str().unwrap(), "--clean", "--yes"]);
    assert_eq!(code, 0);
    assert_eq!(v["clean"]["removed"], 8);
    assert!(!app_path.exists());
    assert!(
        env.home
            .join("Library/Application Support/com.acme.FooBar/db")
            .exists()
    );
    assert!(env.home.join("Library/Preferences/Foo.plist").exists());
}

#[test]
fn uninstall_unknown_app_fails_with_code_2() {
    let env = Env::new();
    env.clr()
        .args(["uninstall", "NoSuchApp"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("找不到应用"));
}

#[test]
fn protected_paths_are_never_deleted() {
    let env = Env::new();
    env.write("Documents/important.txt", 100);
    // 恶意用户规则：试图删除 ~/Documents 本身
    env.write_bytes(
        ".config/clear/rules.toml",
        br#"
[[rule]]
id = "evil"
category = "evil"
paths = ["~/Documents"]
"#,
    );
    let (code, v) = env.json(&[
        "junk",
        "--category",
        "evil",
        "--clean",
        "--yes",
        "--permanent",
    ]);
    assert_eq!(code, 1);
    assert_eq!(v["clean"]["removed"], 0);
    assert_eq!(v["clean"]["failed"].as_array().unwrap().len(), 1);
    assert!(env.home.join("Documents/important.txt").exists());
}

#[test]
fn symlinks_are_not_followed_when_deleting() {
    let env = Env::new();
    let precious = env.write("Documents/precious.txt", 100);
    fs::create_dir_all(env.home.join("Library/Caches/com.foo")).unwrap();
    env.write("Library/Caches/com.foo/data", 1000);
    std::os::unix::fs::symlink(
        env.home.join("Documents"),
        env.home.join("Library/Caches/com.foo/docs"),
    )
    .unwrap();

    let (code, _) = env.json(&[
        "junk",
        "--category",
        "cache",
        "--clean",
        "--yes",
        "--permanent",
    ]);
    assert_eq!(code, 0);
    assert!(!env.home.join("Library/Caches/com.foo").exists());
    assert!(precious.exists());
}

#[test]
fn json_clean_requires_yes() {
    let env = Env::new();
    env.clr()
        .args(["junk", "--json", "--clean"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--yes"));
}

#[test]
fn clean_without_tty_requires_yes() {
    let env = Env::new();
    env.write("Library/Logs/a.log", 1000);
    env.clr()
        .args(["junk", "--clean"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--yes"));
    assert!(env.home.join("Library/Logs/a.log").exists());
}

#[test]
fn bad_size_argument_is_usage_error() {
    let env = Env::new();
    env.clr().args(["large", "--min", "5X"]).assert().code(2);
}

#[test]
fn dupes_skips_dependency_dirs_by_default() {
    let env = Env::new();
    let content = vec![5u8; 2 << 20];
    env.write_bytes("proj-a/node_modules/lib/big.js", &content);
    env.write_bytes("proj-b/node_modules/lib/big.js", &content);
    env.write_bytes("go/pkg/mod/x@v1/big.bin", &content);
    env.write_bytes("go/pkg/mod/y@v1/big.bin", &content);

    let (_, v) = env.json(&["dupes"]);
    assert_eq!(env.paths(&v), Vec::<String>::new());

    let (_, v) = env.json(&["dupes", "--include-deps"]);
    assert_eq!(v["findings"].as_array().unwrap().len(), 3);
}

#[test]
fn dupes_skips_trash_and_tool_dirs() {
    let env = Env::new();
    let content = vec![6u8; 2 << 20];
    // 同一个工具装了两份，废纸篓里还有一份旧的
    env.write_bytes(".codex/packages/standalone/releases/1.0/bin/codex", &content);
    env.write_bytes(".codex/packages/daemon/releases/1.0/bin/codex", &content);
    env.write_bytes(".Trash/codex", &content);
    env.write_bytes("Downloads/codex", &content);

    let (_, v) = env.json(&["dupes"]);
    assert_eq!(env.paths(&v), Vec::<String>::new());

    // --include-deps 扫工具目录，但废纸篓里的那份仍不参与比较
    let (_, v) = env.json(&["dupes", "--include-deps"]);
    let paths = env.paths(&v);
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths.iter().all(|p| !p.starts_with(".Trash")), "{paths:?}");

    // 明确指定工具目录作为扫描根目录时照常扫描
    let root = env.home.join(".codex");
    let (_, v) = env.json(&["dupes", root.to_str().unwrap()]);
    assert_eq!(v["findings"].as_array().unwrap().len(), 1);
}

#[test]
fn uninstall_finds_app_by_localized_display_name() {
    let env = Env::new();
    fake_app(
        &env,
        "Applications/DrCleanerX.app",
        "com.example.DrCleanerX",
    );
    // 与真实应用一样，用 UTF-16LE + BOM 的 InfoPlist.strings 定义显示名
    let strings = "\"CFBundleName\" = \"Cleaner Zeta Pro\";\n";
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(strings.encode_utf16().flat_map(|u| u.to_le_bytes()));
    env.write_bytes(
        "Applications/DrCleanerX.app/Contents/Resources/en.lproj/InfoPlist.strings",
        &bytes,
    );

    let (code, v) = env.json(&["uninstall", "cleaner zeta pro"]);
    assert_eq!(code, 0);
    assert_eq!(env.paths(&v), ["Applications/DrCleanerX.app"]);
    assert!(
        v["findings"][0]["note"]
            .as_str()
            .unwrap()
            .starts_with("Cleaner Zeta Pro")
    );

    // Bundle ID 也能找到
    let (code, _) = env.json(&["uninstall", "com.example.DrCleanerX"]);
    assert_eq!(code, 0);
}

#[test]
fn uninstall_without_name_lists_apps() {
    let env = Env::new();
    fake_app(&env, "Applications/Foo.app", "com.acme.Foo");
    fake_app(&env, "Applications/Tools/Bar.app", "com.acme.Bar");

    // 列表里还会有真实 /Applications 下的应用，只检查假 HOME 里的
    let (code, v) = env.json(&["uninstall"]);
    assert_eq!(code, 0);
    let mine: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["note"].as_str().unwrap())
        .filter(|n| n.contains("com.acme."))
        .collect();
    assert_eq!(mine.len(), 2, "{mine:?}");
}

#[test]
fn uninstall_without_name_refuses_yes() {
    let env = Env::new();
    env.clr()
        .args(["uninstall", "--clean", "--yes"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("--yes 必须配合应用名称"));
}

#[test]
fn uninstall_includes_helpers_scripts_and_crash_reports() {
    let env = Env::new();
    fake_app(&env, "Applications/DrFoo.app", "com.acme.DrFoo");
    fake_app(
        &env,
        "Applications/DrFoo.app/Contents/Library/LoginItems/Login.app",
        "com.acme.DrFooLogin",
    );
    // 第三方框架里的 ID 不能算进来
    fake_app(
        &env,
        "Applications/DrFoo.app/Contents/PlugIns/Shared.appex",
        "org.sparkle.Shared",
    );
    env.write("Library/Containers/com.acme.DrFooLogin/x", 100);
    env.write("Library/Application Scripts/com.acme.DrFoo/s", 100);
    env.write(
        "Library/Logs/DiagnosticReports/DrFoo_2026-09-25-231025_host.diag",
        100,
    );
    env.write("Library/Caches/org.sparkle.Shared/c", 100);
    env.write(
        "Library/Logs/DiagnosticReports/DrFooBar_2026-09-25.ips",
        100,
    );

    let (code, v) = env.json(&["uninstall", "DrFoo"]);
    assert_eq!(code, 0);
    assert_eq!(
        env.paths(&v),
        [
            "Applications/DrFoo.app",
            "Library/Application Scripts/com.acme.DrFoo",
            "Library/Containers/com.acme.DrFooLogin",
            "Library/Logs/DiagnosticReports/DrFoo_2026-09-25-231025_host.diag",
        ]
    );
}

#[test]
fn uninstall_orphan_leftovers_by_bundle_id() {
    let env = Env::new();
    env.write("Library/Containers/com.gone.App/x", 100);
    env.write("Library/Containers/com.gone.App.widget/y", 100);
    env.write("Library/Preferences/com.gone.App.plist", 100);
    env.write("Library/Containers/com.gone.AppOther/z", 100);

    let (code, v) = env.json(&["uninstall", "com.gone.App"]);
    assert_eq!(code, 0);
    assert_eq!(
        env.paths(&v),
        [
            "Library/Containers/com.gone.App",
            "Library/Containers/com.gone.App.widget",
            "Library/Preferences/com.gone.App.plist",
        ]
    );

    env.clr()
        .args(["uninstall", "com.nothing.here"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("也没有它的残留"));
}

#[test]
fn projects_finds_build_artifacts_and_cleans_them() {
    let env = Env::new();
    env.write("code/app/Cargo.toml", 10);
    env.write("code/app/target/debug/app", 50_000);
    env.write("code/web/package.json", 10);
    env.write("code/web/node_modules/lib/index.js", 30_000);
    env.write("notes/target/keep.txt", 30_000);
    // ~/.cargo 下的东西不属于项目；HOME 下隐藏目录里是全局安装的工具
    env.write(".cargo/registry/src/x/Cargo.toml", 10);
    env.write(".cargo/registry/src/x/target/y", 30_000);
    env.write(
        ".nvm/versions/node/v22/lib/node_modules/cli/package.json",
        10,
    );
    env.write(
        ".nvm/versions/node/v22/lib/node_modules/cli/node_modules/dep/i.js",
        30_000,
    );

    let (code, v) = env.json(&["projects"]);
    assert_eq!(code, 0);
    assert_eq!(env.paths(&v), ["code/app/target", "code/web/node_modules"]);

    let (code, v) = env.json(&["projects", "--clean", "--yes", "--permanent"]);
    assert_eq!(code, 0);
    assert_eq!(v["clean"]["removed"], 2);
    assert!(!env.home.join("code/app/target").exists());
    assert!(env.home.join("code/app/Cargo.toml").exists());
    assert!(env.home.join("notes/target/keep.txt").exists());
}

#[test]
fn disk_reports_volume_usage() {
    let env = Env::new();
    let (code, v) = env.json(&["disk"]);
    assert_eq!(code, 0);
    let total = v["total"].as_u64().unwrap();
    let used = v["used"].as_u64().unwrap();
    let available = v["available"].as_u64().unwrap();
    assert!(total > 0);
    assert_eq!(used + available, total);
    assert!(v["purgeable"].as_u64().unwrap() <= available);
    let percent = v["percent"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&percent));

    env.clr().args(["disk", "--clean"]).assert().code(2);
}

#[test]
fn cpu_lists_processes_and_refuses_yes() {
    let env = Env::new();
    let (code, v) = env.json(&["cpu", "--min", "0"]);
    assert_eq!(code, 0);
    assert!(v["cores"].as_u64().unwrap() > 0);
    assert_eq!(v["load"].as_array().unwrap().len(), 3);
    let procs = v["processes"].as_array().unwrap();
    assert!(procs.len() <= 15);
    // 测试进程自己和它的祖先不能出现在可退出的列表里
    let me = std::process::id() as u64;
    assert!(procs.iter().all(|p| {
        !p["pids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pid| pid.as_u64() == Some(me))
    }));

    env.clr().args(["cpu", "--clean", "--yes"]).assert().code(2);
}
