#!/bin/sh
# 下载并安装 cowwt。可用 COWWT_VERSION 指定版本，例如 COWWT_VERSION=v0.1.0。
set -eu

repo="congwa/cowwt"
dir="${COWWT_HOME:-$HOME/.cowwt}/bin"

# 与程序相同：COWWT_LANG 优先，其次是终端的语言设置，最后是 macOS 的首选语言。
lang="${COWWT_LANG:-${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}}"
if [ -z "$lang" ] && [ "$(uname -s)" = Darwin ]; then
  lang="$(defaults read -g AppleLanguages 2>/dev/null | tr -d ' (),"\n' | cut -c1-2)"
fi

# 参数依次为中文、英文。
say() {
  case "$lang" in
    zh*) echo "$1" ;;
    *) echo "$2" ;;
  esac
}
fail() {
  say "cowwt: $1" "cowwt: $2" >&2
  exit 1
}

case "$(uname -s)" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-musl" ;;
  *) fail "不支持的系统 $(uname -s)，Windows 请使用 install.ps1" "$(uname -s) is not supported. On Windows, use install.ps1" ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch="aarch64" ;;
  x86_64 | amd64) arch="x86_64" ;;
  *) fail "不支持的架构 $(uname -m)" "$(uname -m) is not supported" ;;
esac

file="cowwt-$arch-$os.tar.gz"
if [ -n "${COWWT_VERSION:-}" ]; then
  base="https://github.com/$repo/releases/download/$COWWT_VERSION"
else
  base="https://github.com/$repo/releases/latest/download"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

say "下载 $base/$file" "Downloading $base/$file"
curl -fsSL --retry 3 -o "$tmp/$file" "$base/$file" || fail "下载失败" "Download failed"
curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "下载校验文件失败" "Could not download the checksums"

want="$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS")"
[ -n "$want" ] || fail "校验文件中没有 $file" "No checksum found for $file"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp/$file" | awk '{ print $1 }')"
else
  got="$(shasum -a 256 "$tmp/$file" | awk '{ print $1 }')"
fi
[ "$want" = "$got" ] || fail "校验和不一致，已放弃安装" "Checksum mismatch. Nothing was installed"

mkdir -p "$dir"
tar -xzf "$tmp/$file" -C "$tmp"
# 先写新文件再改名，正在运行的旧版本不受影响。
mv "$tmp/cowwt" "$dir/.cowwt.new"
chmod 755 "$dir/.cowwt.new"
mv -f "$dir/.cowwt.new" "$dir/cowwt"

say "已安装到 $dir/cowwt" "Installed to $dir/cowwt"
say "运行下面的命令启用：" "Run this command to enable it:"
echo "  $dir/cowwt setup"
