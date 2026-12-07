mod clean;
mod cpu;
mod disk;
mod dupes;
mod finding;
mod junk;
mod large;
mod progress;
mod projects;
mod remove;
mod report;
mod rules;
mod safety;
mod select;
mod size;
mod uninstall;
mod walk;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use finding::Finding;
use remove::{PermanentRemover, Remover, TrashRemover};
use walk::{Skip, Stats};

#[derive(Parser)]
#[command(
    name = "clr",
    version,
    about = "macOS 磁盘清理工具：默认只扫描，加 --clean 才删除"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,

    /// 扫描后选择并删除
    #[arg(long, global = true)]
    clean: bool,

    /// 永久删除，而不是移到废纸篓
    #[arg(long, global = true)]
    permanent: bool,

    /// 跳过确认，删除全部扫描结果
    #[arg(long, short, global = true)]
    yes: bool,

    /// 以 JSON 输出
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 查看平均负载和占用 CPU 最多的应用，加 --clean 选择要退出的应用
    Cpu {
        /// 只列出 CPU 占用不低于这个百分比的应用（100 表示占满一个核）
        #[arg(long, default_value_t = 1.0)]
        min: f64,
        /// 列出的数量
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// 查看磁盘总容量、已用、可用空间和使用率
    Disk {
        /// 查看这个路径所在的卷，默认 HOME
        path: Option<PathBuf>,
    },
    /// 按规则库扫描缓存、日志、Xcode、开发工具缓存等垃圾文件
    Junk {
        /// 只扫描这些类别，逗号分隔（cache,logs,xcode,ios-backup,trash,dev）
        #[arg(long, value_delimiter = ',')]
        category: Vec<String>,
    },
    /// 查找大文件，或用 --dirs 查看目录占用
    Large {
        /// 扫描的目录，默认 HOME
        path: Option<PathBuf>,
        /// 最小占用，如 500M、2G
        #[arg(long, default_value = "500M", value_parser = size::parse_size)]
        min: u64,
        /// 只列出这么久没访问过的文件，如 90d、4w
        #[arg(long, value_parser = size::parse_duration)]
        older: Option<Duration>,
        /// 改为列出占用最多的直接子目录
        #[arg(long)]
        dirs: bool,
        /// --dirs 模式下列出的数量
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// 不跳过 ~/Library
        #[arg(long)]
        include_library: bool,
    },
    /// 查找项目构建产物（target、node_modules、.venv 等），可随时重新生成
    Projects {
        /// 扫描的目录，默认 HOME
        path: Option<PathBuf>,
        /// 只列出这么久没改动过的项目，如 30d、4w
        #[arg(long, value_parser = size::parse_duration)]
        older: Option<Duration>,
    },
    /// 查找内容完全相同的重复文件
    Dupes {
        /// 扫描的目录，默认 HOME
        path: Option<PathBuf>,
        /// 只比较不小于这个大小的文件
        #[arg(long, default_value = "1M", value_parser = size::parse_size)]
        min: u64,
        /// 不跳过 ~/Library
        #[arg(long)]
        include_library: bool,
        /// 不跳过依赖和工具目录（node_modules、~/go/pkg/mod、HOME 下的隐藏目录如 ~/.codex、~/.cargo）；~/.Trash 始终跳过
        #[arg(long)]
        include_deps: bool,
    },
    /// 卸载应用并清理它在 Library 下的残留文件；不指定应用时列出所有应用
    Uninstall {
        /// 应用名称（文件名、Finder 显示名或 Bundle ID）或 .app 路径
        app: Option<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    if cli.json && cli.clean && !cli.yes {
        bail!("--json 与 --clean 同时使用时必须加 --yes");
    }
    let home = home_dir()?;
    if let Cmd::Cpu { min, top } = &cli.cmd {
        return run_cpu(&cli, *min, *top);
    }
    if let Cmd::Disk { path } = &cli.cmd {
        if cli.clean {
            bail!("disk 命令只查看空间，不支持 --clean");
        }
        let usage = disk::usage(&resolve_root(path.as_deref(), &home)?)?;
        if cli.json {
            disk::print_json(&usage);
        } else {
            disk::print(&usage);
        }
        return Ok(ExitCode::SUCCESS);
    }
    // 只在交互终端里显示进度行，JSON 或重定向输出时保持干净
    let stats = if !cli.json && std::io::stderr().is_terminal() {
        Stats::with_progress(progress::Progress::new(&home))
    } else {
        Stats::default()
    };

    // large 结果是用户自己的文件，默认不勾选；其余默认全选
    let (findings, preselect) = match &cli.cmd {
        Cmd::Cpu { .. } | Cmd::Disk { .. } => unreachable!("cpu、disk 已在前面处理"),
        Cmd::Junk { category } => {
            let rules = rules::load(&home)?;
            (junk::scan(&rules, category, &home, &stats), true)
        }
        Cmd::Large {
            path,
            min,
            older,
            dirs,
            top,
            include_library,
        } => {
            let root = resolve_root(path.as_deref(), &home)?;
            let skip = default_skip(&home, *include_library);
            let found = if *dirs {
                large::dirs(&root, *top, &skip, &stats)
            } else {
                large::files(&root, *min, *older, &skip, &stats)
            };
            (found, false)
        }
        Cmd::Projects { path, older } => {
            let root = resolve_root(path.as_deref(), &home)?;
            let mut skip = default_skip(&home, false);
            skip.dirs.extend(dep_cache_dirs(&home));
            skip.dirs.extend(hidden_dirs(&home));
            (projects::scan(&root, *older, &skip, &stats), true)
        }
        Cmd::Dupes {
            path,
            min,
            include_library,
            include_deps,
        } => {
            let root = resolve_root(path.as_deref(), &home)?;
            let mut skip = default_skip(&home, *include_library);
            // 废纸篓里的文件路径短，会被当成「保留」的那份，反而把还在用的副本删掉
            skip.dirs.push(home.join(".Trash"));
            if !include_deps {
                skip_deps(&mut skip, &home);
                // ~/.codex 等工具目录里同一版本装了好几份，删掉任何一份工具就坏了
                skip.dirs.extend(hidden_dirs(&home));
            }
            (dupes::scan(&root, *min, &skip, &stats), true)
        }
        Cmd::Uninstall { app: Some(arg) } => match uninstall::locate(arg, &home) {
            Ok(app) => {
                if cli.clean && uninstall::is_running(&app) {
                    bail!("{} 正在运行，请先退出再卸载", app.display);
                }
                (uninstall::scan(&app, &home, &stats), true)
            }
            // 应用本体已删除，但还能按 Bundle ID 清理残留
            Err(_) if uninstall::looks_like_bundle_id(arg) => {
                let found = uninstall::scan_orphan(arg, &home, &stats);
                if found.is_empty() {
                    bail!("找不到 Bundle ID 为 {arg} 的应用，也没有它的残留文件");
                }
                (found, true)
            }
            Err(e) => return Err(e),
        },
        Cmd::Uninstall { app: None } if !cli.clean => {
            let apps = uninstall::list_with_sizes(&home, &stats);
            let found = apps
                .iter()
                .map(|(app, size)| uninstall::app_finding(app, *size))
                .collect();
            (found, false)
        }
        Cmd::Uninstall { app: None } => {
            if cli.yes {
                bail!("--yes 必须配合应用名称使用，避免一次删除所有应用");
            }
            let apps = uninstall::list_with_sizes(&home, &stats);
            stats.finish();
            let Some(apps) = pick_apps(apps, &home)? else {
                println!("{}", console::style("没有选中任何应用。").dim());
                return Ok(ExitCode::SUCCESS);
            };
            let mut found = Vec::new();
            for app in &apps {
                if uninstall::is_running(app) {
                    bail!("{} 正在运行，请先退出再卸载", app.display);
                }
                found.extend(uninstall::scan(app, &home, &stats));
            }
            (found, true)
        }
    };
    stats.finish();

    if !cli.clean {
        if cli.json {
            report::print_json(&findings, None, stats.skipped());
        } else {
            report::print_table(&findings, &home);
            report::print_skipped(stats.skipped());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let selected = if cli.yes {
        findings.iter().collect()
    } else {
        if !cli.json {
            report::print_skipped(stats.skipped());
        }
        select(&findings, &home, preselect)?
    };
    if selected.is_empty() {
        if cli.json {
            report::print_json(&findings, None, stats.skipped());
        } else {
            println!("{}", console::style("没有选中任何项目。").dim());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let remover: &dyn Remover = if cli.permanent {
        &PermanentRemover
    } else {
        &TrashRemover
    };
    let outcome = clean::execute(&selected, remover, &home);
    if cli.json {
        report::print_json(&findings, Some(&outcome), stats.skipped());
    } else {
        if cli.yes {
            report::print_skipped(stats.skipped());
        }
        report::print_outcome(&outcome, &home, !cli.permanent);
    }
    Ok(if outcome.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn run_cpu(cli: &Cli, min: f64, top: usize) -> Result<ExitCode> {
    let load = cpu::load();
    let procs = cpu::scan(min, top)?;
    if !cli.clean {
        if cli.json {
            cpu::print_json(&load, &procs, None);
        } else {
            cpu::print(&load, &procs);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if cli.yes {
        bail!("cpu --clean 不支持 --yes，避免一次退出所有应用");
    }
    if procs.is_empty() {
        println!("{}", console::style("没有占用 CPU 较高的进程。").dim());
        return Ok(ExitCode::SUCCESS);
    }
    if !std::io::stdin().is_terminal() {
        bail!("非交互终端下无法选择要退出的应用");
    }
    let labels: Vec<String> = procs.iter().map(cpu::label).collect();
    let memory: Vec<u64> = procs.iter().map(|p| p.memory).collect();
    let chosen = select::multi_select(&labels, &memory, false)?.unwrap_or_default();
    if chosen.is_empty() {
        println!("{}", console::style("没有选中任何应用。").dim());
        return Ok(ExitCode::SUCCESS);
    }
    let selected: Vec<&cpu::Proc> = chosen.into_iter().map(|i| &procs[i]).collect();
    let outcome = cpu::quit(&selected);
    cpu::print_outcome(&outcome);
    Ok(if outcome.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn select<'a>(findings: &'a [Finding], home: &Path, preselect: bool) -> Result<Vec<&'a Finding>> {
    if findings.is_empty() {
        println!("没有找到可清理的项目。");
        return Ok(Vec::new());
    }
    if !std::io::stdin().is_terminal() {
        bail!("非交互终端下删除需要加 --yes");
    }
    let labels: Vec<String> = findings.iter().map(|f| report::label(f, home)).collect();
    let sizes: Vec<u64> = findings.iter().map(|f| f.size).collect();
    let chosen = select::multi_select(&labels, &sizes, preselect)?.unwrap_or_default();
    let selected: Vec<&Finding> = chosen.into_iter().map(|i| &findings[i]).collect();
    if !selected.is_empty() {
        report::print_selected(&selected);
    }
    Ok(selected)
}

/// 先选要卸载的应用；一个都没选时返回 None。
fn pick_apps(apps: Vec<(uninstall::App, u64)>, home: &Path) -> Result<Option<Vec<uninstall::App>>> {
    if apps.is_empty() {
        bail!("在 /Applications 和 ~/Applications 中没有找到应用");
    }
    if !std::io::stdin().is_terminal() {
        bail!("非交互终端下请指定要卸载的应用名称");
    }
    let labels: Vec<String> = apps
        .iter()
        .map(|(app, size)| {
            format!(
                "{:>10}  {}  ({})",
                report::human(*size),
                app.display,
                report::display_path(&app.path, home)
            )
        })
        .collect();
    let sizes: Vec<u64> = apps.iter().map(|(_, size)| *size).collect();
    let chosen = select::multi_select(&labels, &sizes, false)?.unwrap_or_default();
    if chosen.is_empty() {
        return Ok(None);
    }
    let mut apps: Vec<Option<uninstall::App>> =
        apps.into_iter().map(|(app, _)| Some(app)).collect();
    Ok(Some(
        chosen.into_iter().filter_map(|i| apps[i].take()).collect(),
    ))
}

/// HOME 目录。环境变量 `CLR_HOME` 优先，供测试注入假 HOME。
fn home_dir() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("CLR_HOME") {
        return Ok(PathBuf::from(h));
    }
    dirs::home_dir().ok_or_else(|| anyhow::anyhow!("无法确定 HOME 目录"))
}

fn resolve_root(path: Option<&Path>, home: &Path) -> Result<PathBuf> {
    let root = match path {
        Some(p) => std::path::absolute(p)?,
        None => home.to_path_buf(),
    };
    if !root.is_dir() {
        bail!("{} 不是目录", root.display());
    }
    Ok(root)
}

fn default_skip(home: &Path, include_library: bool) -> Skip {
    Skip {
        dirs: if include_library {
            vec![]
        } else {
            vec![home.join("Library")]
        },
        names: vec![".git"],
    }
}

/// 依赖目录里的「重复」是包管理器有意为之，删掉会让项目编译不了；
/// Go 模块缓存还是只读的，删除会触发权限问题。
fn skip_deps(skip: &mut Skip, home: &Path) {
    skip.names.push("node_modules");
    skip.dirs.extend(dep_cache_dirs(home));
}

/// HOME 下的隐藏目录（~/.nvm、~/.local、~/.claude、~/.Trash 等）放的是工具、配置和缓存，
/// 不是用户的项目；里面的 node_modules 属于已安装的全局工具，删了工具就坏了。
/// 明确把其中某个目录作为扫描根目录时仍会扫描。
fn hidden_dirs(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// 包管理器的全局缓存目录，里面的东西不属于任何一个项目。
fn dep_cache_dirs(home: &Path) -> Vec<PathBuf> {
    [".gvm", "go/pkg/mod", ".cargo", ".rustup", ".npm"]
        .iter()
        .map(|d| home.join(d))
        .collect()
}
