#!/bin/sh
# 安装 clr：curl -fsSL https://raw.githubusercontent.com/lvwxx/clear/main/install.sh | sh
#
# 环境变量：
#   CLR_VERSION      安装指定版本，如 v0.2.0；默认最新版
#   CLR_INSTALL_DIR  安装目录；默认 /usr/local/bin 可写时装到那里，否则 ~/.local/bin
set -eu

repo="lvwxx/clear"
asset="clr-macos-universal.tar.gz"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "clr 只支持 macOS" >&2
  exit 1
fi

if [ -n "${CLR_VERSION:-}" ]; then
  base="https://github.com/${repo}/releases/download/${CLR_VERSION}"
else
  base="https://github.com/${repo}/releases/latest/download"
fi

if [ -n "${CLR_INSTALL_DIR:-}" ]; then
  dir="$CLR_INSTALL_DIR"
elif [ -w /usr/local/bin ]; then
  dir=/usr/local/bin
else
  dir="$HOME/.local/bin"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "下载 ${base}/${asset}"
curl -fsSL -o "$tmp/$asset" "${base}/${asset}"
curl -fsSL -o "$tmp/$asset.sha256" "${base}/${asset}.sha256"

want=$(cut -d' ' -f1 "$tmp/$asset.sha256")
have=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)
if [ "$want" != "$have" ]; then
  echo "校验失败：sha256 不一致" >&2
  exit 1
fi

tar -xzf "$tmp/$asset" -C "$tmp"
mkdir -p "$dir"
install -m 755 "$tmp/clr" "$dir/clr"
echo "已安装 $("$dir/clr" --version) 到 $dir/clr"

case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "注意：$dir 不在 PATH 里，请把它加到 shell 配置中" ;;
esac
