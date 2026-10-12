//! 磁盘（卷）容量与使用率。

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use console::style;
use objc2_foundation::{
    NSArray, NSNumber, NSString, NSURL, NSURLResourceKey,
    NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeAvailableCapacityKey,
    NSURLVolumeNameKey, NSURLVolumeTotalCapacityKey,
};
use serde::Serialize;

use crate::report::human;

#[derive(Debug, Serialize)]
pub struct Usage {
    pub volume: String,
    pub total: u64,
    pub used: u64,
    /// 与 Finder 显示的「可用」一致，包含系统需要时可以自动清除的空间。
    pub available: u64,
    /// 可用空间中可清除的部分（本地快照、iCloud 可移除的下载等）。
    pub purgeable: u64,
    pub percent: f64,
}

/// 读取 `path` 所在卷的容量。用 NSURL 资源值而不是 statfs：APFS 上 statfs 的空闲空间
/// 不含可清除空间，比 Finder 显示的少很多。
pub fn usage(path: &Path) -> Result<Usage> {
    let path_str = path.to_str().context("路径不是有效的 UTF-8")?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    // SAFETY: 这些都是 Foundation 导出的常量。
    let (name_key, total_key, avail_key, free_key) = unsafe {
        (
            NSURLVolumeNameKey,
            NSURLVolumeTotalCapacityKey,
            NSURLVolumeAvailableCapacityForImportantUsageKey,
            NSURLVolumeAvailableCapacityKey,
        )
    };
    let keys = NSArray::from_slice(&[name_key, total_key, avail_key, free_key]);
    let values = url.resourceValuesForKeys_error(&keys).map_err(|e| {
        anyhow!(
            "无法读取 {} 的卷信息: {}",
            path.display(),
            e.localizedDescription()
        )
    })?;

    let number = |key: &NSURLResourceKey| -> Result<u64> {
        values
            .objectForKey(key)
            .and_then(|v| v.downcast::<NSNumber>().ok())
            .map(|n| n.unsignedLongLongValue())
            .with_context(|| format!("卷信息缺少 {key}"))
    };
    let total = number(total_key)?;
    let free = number(free_key)?;
    // 部分文件系统（如网络卷）不提供这个值，退回到不含可清除空间的口径
    let available = number(avail_key).unwrap_or(free).max(free).min(total);
    let volume = values
        .objectForKey(name_key)
        .and_then(|v| v.downcast::<NSString>().ok())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let used = total - available;
    let percent = if total == 0 {
        0.0
    } else {
        used as f64 * 100.0 / total as f64
    };
    Ok(Usage {
        volume,
        total,
        used,
        available,
        purgeable: available - free.min(available),
        percent,
    })
}

pub fn print(u: &Usage) {
    const WIDTH: usize = 30;
    let filled = ((u.percent / 100.0 * WIDTH as f64).round() as usize).min(WIDTH);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(WIDTH - filled));
    let bar = match u.percent {
        p if p >= 90.0 => style(bar).red(),
        p if p >= 75.0 => style(bar).yellow(),
        _ => style(bar).green(),
    };
    println!("{}", style(&u.volume).bold());
    println!("{bar}  {}", style(format!("{:.1}%", u.percent)).bold());
    println!("  总容量  {:>10}", human(u.total));
    println!("  已使用  {:>10}", human(u.used));
    if u.purgeable > 0 {
        println!(
            "  可用    {:>10}  {}",
            style(human(u.available)).green().bold(),
            style(format!("（其中可清除 {}）", human(u.purgeable))).dim()
        );
    } else {
        println!("  可用    {:>10}", style(human(u.available)).green().bold());
    }
}

pub fn print_json(u: &Usage) {
    println!(
        "{}",
        serde_json::to_string_pretty(u).expect("序列化不会失败")
    );
}
