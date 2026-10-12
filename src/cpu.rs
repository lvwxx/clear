//! 占用 CPU 的进程：按应用归并，选择后退出。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use console::style;
use serde::Serialize;

use crate::report::human;

/// 一个应用（同一 .app 下的所有进程）或一个独立进程。
#[derive(Debug, Serialize, PartialEq)]
pub struct Proc {
    pub name: String,
    pub path: PathBuf,
    pub pids: Vec<u32>,
    /// 各进程 CPU 占用之和，100 表示占满一个核
    pub cpu: f64,
    /// 常驻内存（字节）
    pub memory: u64,
}

#[derive(Debug, Serialize)]
pub struct Load {
    pub cores: usize,
    /// 1、5、15 分钟平均负载
    pub load: [f64; 3],
}

/// `ps` 的一行。
#[derive(Debug, PartialEq)]
struct Row {
    pid: u32,
    ppid: u32,
    uid: u32,
    cpu: f64,
    rss_kb: u64,
    comm: String,
}

pub fn load() -> Load {
    let mut load = [0.0; 3];
    // SAFETY: 传入长度为 3 的缓冲区
    unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    Load {
        cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
        load,
    }
}

/// 当前用户可以退出的进程，按应用归并后按 CPU 从高到低排序，只保留 CPU 不低于 `min` 的前 `top` 个。
/// `ps` 的 %CPU 是最近一段时间的衰减平均，不是瞬时值。
pub fn scan(min: f64, top: usize) -> Result<Vec<Proc>> {
    let out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,uid=,pcpu=,rss=,comm="])
        .output()
        .context("无法运行 ps")?;
    if !out.status.success() {
        bail!(
            "ps 运行失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let rows: Vec<Row> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(parse_row)
        .collect();
    // SAFETY: getuid 总是成功
    let uid = unsafe { libc::getuid() };
    let mut procs = group(&rows, uid, std::process::id());
    procs.retain(|p| p.cpu >= min);
    procs.truncate(top);
    Ok(procs)
}

fn parse_row(line: &str) -> Option<Row> {
    let mut rest = line.trim_start();
    let mut field = || {
        let (head, tail) = rest.split_once(char::is_whitespace)?;
        rest = tail.trim_start();
        Some(head)
    };
    let pid = field()?.parse().ok()?;
    let ppid = field()?.parse().ok()?;
    let uid = field()?.parse().ok()?;
    let cpu = field()?.parse().ok()?;
    let rss_kb = field()?.parse().ok()?;
    // comm 是最后一列，路径里可能有空格
    let comm = rest.trim_end().to_string();
    (!comm.is_empty()).then_some(Row {
        pid,
        ppid,
        uid,
        cpu,
        rss_kb,
        comm,
    })
}

/// 系统自带的进程（Dock、Finder 等）退出后会被拉起或影响登录会话，不列出。
fn is_system(comm: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "/System/",
        "/usr/",
        "/bin/",
        "/sbin/",
        "/Library/Apple/",
        "/private/",
    ];
    PREFIXES.iter().any(|p| comm.starts_with(p))
        || matches!(comm, "loginwindow" | "launchd" | "kernel_task")
}

/// 进程所属的最外层 .app；不在应用包里时为 None。
fn app_bundle(comm: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for part in Path::new(comm).components() {
        path.push(part);
        if part.as_os_str().to_string_lossy().ends_with(".app") {
            return Some(path);
        }
    }
    None
}

fn group(rows: &[Row], uid: u32, self_pid: u32) -> Vec<Proc> {
    // 自己和祖先进程（终端、shell）不能退出
    let parent: HashMap<u32, u32> = rows.iter().map(|r| (r.pid, r.ppid)).collect();
    let mut ancestors = vec![self_pid];
    let mut pid = self_pid;
    while let Some(&ppid) = parent.get(&pid) {
        if ppid == 0 || ancestors.contains(&ppid) {
            break;
        }
        ancestors.push(ppid);
        pid = ppid;
    }
    let protected_apps: Vec<PathBuf> = rows
        .iter()
        .filter(|r| ancestors.contains(&r.pid))
        .filter_map(|r| app_bundle(&r.comm))
        .collect();

    let mut procs: Vec<Proc> = Vec::new();
    let mut index: HashMap<PathBuf, usize> = HashMap::new();
    for r in rows {
        if r.uid != uid || ancestors.contains(&r.pid) || is_system(&r.comm) {
            continue;
        }
        let bundle = app_bundle(&r.comm);
        if bundle.as_ref().is_some_and(|b| protected_apps.contains(b)) {
            continue;
        }
        // 不在应用包里的进程各自单列，同名的命令行工具也不合并
        let key = bundle
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("{}#{}", r.comm, r.pid)));
        let i = *index.entry(key).or_insert_with(|| {
            let path = bundle.clone().unwrap_or_else(|| PathBuf::from(&r.comm));
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().trim_end_matches(".app").to_string())
                .unwrap_or_else(|| r.comm.clone());
            procs.push(Proc {
                name,
                path,
                pids: Vec::new(),
                cpu: 0.0,
                memory: 0,
            });
            procs.len() - 1
        });
        let p = &mut procs[i];
        p.pids.push(r.pid);
        p.cpu += r.cpu;
        p.memory += r.rss_kb * 1024;
    }
    // 浮点累加会出现 60.300000000000004 这样的尾数
    for p in &mut procs {
        p.cpu = (p.cpu * 10.0).round() / 10.0;
    }
    procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    procs
}

pub fn label(p: &Proc) -> String {
    let who = if p.pids.len() == 1 {
        format!("pid {}", p.pids[0])
    } else {
        format!("{} 个进程", p.pids.len())
    };
    format!(
        "{:>7.1}%  {:>9}  {}  ({who})",
        p.cpu,
        human(p.memory),
        p.name
    )
}

pub fn print(load: &Load, procs: &[Proc]) {
    let busy = load.load[0] / load.cores as f64;
    let load_text = format!(
        "{:.2} / {:.2} / {:.2}",
        load.load[0], load.load[1], load.load[2]
    );
    let load_text = match busy {
        b if b >= 1.0 => style(load_text).red(),
        b if b >= 0.7 => style(load_text).yellow(),
        _ => style(load_text).green(),
    };
    println!(
        "平均负载 {load_text}  {}",
        style(format!("（1/5/15 分钟，{} 核）", load.cores)).dim()
    );
    if procs.is_empty() {
        println!("{}", style("没有占用 CPU 较高的进程。").dim());
        return;
    }
    println!(
        "\n{}",
        style(format!("{:>8}  {:>7}  进程", "CPU", "内存")).dim()
    );
    for p in procs {
        println!("{}", label(p));
    }
    println!("\n{}", style("用 clr cpu --clean 选择要退出的应用").dim());
}

pub fn print_json(load: &Load, procs: &[Proc], outcome: Option<&Outcome>) {
    let mut value =
        serde_json::json!({ "cores": load.cores, "load": load.load, "processes": procs });
    if let Some(outcome) = outcome {
        value["quit"] = serde_json::json!(outcome);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&value).expect("序列化不会失败")
    );
}

#[derive(Debug, Default, Serialize)]
pub struct Outcome {
    pub quit: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// 给应用的所有进程发 SIGTERM，让它们正常退出、保存状态，而不是强杀。
pub fn quit(selected: &[&Proc]) -> Outcome {
    let mut outcome = Outcome::default();
    for p in selected {
        let mut error = None;
        for &pid in &p.pids {
            // SAFETY: kill 只是发送信号
            if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
                let err = std::io::Error::last_os_error();
                // 进程已经退出（例如被主进程一起带走）不算失败
                if err.raw_os_error() != Some(libc::ESRCH) {
                    error = Some(err.to_string());
                }
            }
        }
        match error {
            Some(e) => outcome.failed.push((p.name.clone(), e)),
            None => outcome.quit.push(p.name.clone()),
        }
    }
    outcome
}

pub fn print_outcome(outcome: &Outcome) {
    for (name, error) in &outcome.failed {
        eprintln!(
            "{} {name}  {}",
            style("✘").red().for_stderr(),
            style(error).dim().for_stderr()
        );
    }
    if !outcome.quit.is_empty() {
        println!(
            "{} 已通知 {} 个应用退出：{}",
            style("✔").green(),
            outcome.quit.len(),
            outcome.quit.join("、")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32, uid: u32, cpu: f64, comm: &str) -> Row {
        Row {
            pid,
            ppid,
            uid,
            cpu,
            rss_kb: 1,
            comm: comm.into(),
        }
    }

    #[test]
    fn parses_paths_with_spaces() {
        let r = parse_row("  42   1  501  12.5  2048 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome").unwrap();
        assert_eq!(r.pid, 42);
        assert_eq!(r.cpu, 12.5);
        assert_eq!(r.rss_kb, 2048);
        assert_eq!(
            r.comm,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        );
        assert!(parse_row("garbage").is_none());
    }

    #[test]
    fn groups_by_app_and_skips_protected() {
        let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let helper = "/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helpers/Helper.app/Contents/MacOS/Helper";
        let rows = [
            row(1, 0, 0, 1.0, "/sbin/launchd"),
            row(10, 1, 501, 5.0, chrome),
            row(11, 10, 501, 20.0, helper),
            row(
                20,
                1,
                501,
                3.0,
                "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock",
            ),
            row(
                30,
                1,
                501,
                50.0,
                "/Applications/iTerm.app/Contents/MacOS/iTerm2",
            ),
            row(
                31,
                30,
                501,
                50.0,
                "/Applications/iTerm.app/Contents/MacOS/iTermServer",
            ),
            row(32, 31, 501, 1.0, "-zsh"),
            row(33, 32, 501, 1.0, "clr"),
            row(
                40,
                1,
                502,
                90.0,
                "/Applications/Other.app/Contents/MacOS/Other",
            ),
            row(50, 1, 501, 70.0, "bfs"),
            row(51, 1, 501, 60.0, "bfs"),
        ];
        let procs = group(&rows, 501, 33);
        let names: Vec<(&str, f64, usize)> = procs
            .iter()
            .map(|p| (p.name.as_str(), p.cpu, p.pids.len()))
            .collect();
        assert_eq!(
            names,
            [
                ("bfs", 70.0, 1),
                ("bfs", 60.0, 1),
                ("Google Chrome", 25.0, 2)
            ]
        );
        assert_eq!(procs[2].path, Path::new("/Applications/Google Chrome.app"));
    }
}
