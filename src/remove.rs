//! 删除方式：移到废纸篓，或永久删除。

use std::path::Path;

use anyhow::{Context, Result};
use trash::macos::{DeleteMethod, TrashContextExtMacos};

pub trait Remover {
    fn remove(&self, path: &Path) -> Result<()>;
}

/// 移到废纸篓。用 NSFileManager 而不是 trash crate 默认的 Finder：Finder 每个文件一次
/// AppleScript 调用，遇到只读目录还会逐个弹窗要密码；NSFileManager 不弹窗，
/// 没权限就直接报错。代价是部分系统上废纸篓里没有「放回原处」。
///
/// NSFileManager 对某些文件会报「没有权限」（Cocoa 513），即使文件属于当前用户、可读写，
/// 直接 rename 进 `~/.Trash` 也能成功（例如 Recency 录下的 flac）。所以失败时退回到
/// rename；rename 也失败（比如跨卷）就报 NSFileManager 的原始错误。
///
/// 设置了环境变量 `CLR_TRASH_DIR` 时改为移动到该目录，供集成测试使用，避免碰真实废纸篓。
pub struct TrashRemover;

impl Remover for TrashRemover {
    fn remove(&self, path: &Path) -> Result<()> {
        if let Some(dir) = std::env::var_os("CLR_TRASH_DIR") {
            return move_into(Path::new(&dir), path);
        }
        let mut ctx = trash::TrashContext::default();
        ctx.set_delete_method(DeleteMethod::NsFileManager);
        let Err(err) = ctx.delete(path) else {
            return Ok(());
        };
        let reason = trash_error_reason(&err);
        match std::env::var_os("HOME") {
            Some(home) if move_into(&Path::new(&home).join(".Trash"), path).is_ok() => Ok(()),
            _ => Err(anyhow::anyhow!(reason)),
        }
    }
}

/// 把 `path` rename 进 `dir`，重名时依次加 `.1`、`.2`… 后缀。
fn move_into(dir: &Path, path: &Path) -> Result<()> {
    let name = path.file_name().context("路径没有文件名")?;
    let mut dest = dir.join(name);
    let mut n = 1;
    while dest.symlink_metadata().is_ok() {
        dest = dir.join(format!("{}.{n}", name.to_string_lossy()));
        n += 1;
    }
    std::fs::rename(path, &dest).map_err(Into::into)
}

/// trash crate 的错误会带上完整路径和内部调用名，只保留系统给出的原因。
fn trash_error_reason(err: &trash::Error) -> String {
    match err {
        trash::Error::Unknown { description } => description
            .split_once("failed: ")
            .map_or(description.as_str(), |(_, reason)| reason)
            .to_string(),
        other => other.to_string(),
    }
}

/// 永久删除。目录用 remove_dir_all（它不会跟随内部的符号链接），符号链接只删链接本身。
pub struct PermanentRemover;

impl Remover for PermanentRemover {
    fn remove(&self, path: &Path) -> Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn move_into_suffixes_on_name_clash() {
        let src = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        fs::write(bin.path().join("peer.flac"), "old").unwrap();
        let file = src.path().join("peer.flac");
        fs::write(&file, "new").unwrap();

        move_into(bin.path(), &file).unwrap();
        assert!(!file.exists());
        assert_eq!(fs::read_to_string(bin.path().join("peer.flac")).unwrap(), "old");
        assert_eq!(fs::read_to_string(bin.path().join("peer.flac.1")).unwrap(), "new");
    }

    #[test]
    fn permanent_removes_link_not_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), "x").unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(&tree).unwrap();
        std::os::unix::fs::symlink(&target, tree.join("link")).unwrap();

        PermanentRemover.remove(&tree).unwrap();
        assert!(!tree.exists());
        assert!(target.join("keep").exists());
    }
}
