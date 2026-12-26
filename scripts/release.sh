#!/bin/sh
# 发布一个版本：更新版本号、提交、打标签并推送，之后由 GitHub Actions 测试、编译并发布。
# 用法：scripts/release.sh 0.1.1
set -eu

fail() {
  echo "$1" >&2
  exit 1
}

version="${1:-}"
echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$' || fail "用法：scripts/release.sh <版本号>，例如 0.1.1"
tag="v$version"

cd "$(dirname "$0")/.."
[ "$(git branch --show-current)" = main ] || fail "请先切换到 main"
[ -z "$(git status --porcelain)" ] || fail "工作区有未提交的改动"
git config user.email >/dev/null || fail "请先设置 git 的 user.name 和 user.email"
git fetch --quiet --tags origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || fail "本地 main 与远端不一致，请先同步"
if git rev-parse --quiet --verify "refs/tags/$tag" >/dev/null; then
  fail "标签 $tag 已存在，同一版本不能重复发布"
fi

# 把更新记录中“未发布”一节改成这个版本，release.yml 会把它放进 GitHub Release。
if grep -q '^## 未发布 / Unreleased$' CHANGELOG.md; then
  sed "s|^## 未发布 / Unreleased\$|## $version|" CHANGELOG.md >CHANGELOG.md.new
  mv CHANGELOG.md.new CHANGELOG.md
fi

current="$(sed -n '/^\[workspace.package\]/,/^$/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
if [ "$current" != "$version" ]; then
  sed "/^\[workspace.package\]/,/^\$/s/^version = \".*\"/version = \"$version\"/" Cargo.toml >Cargo.toml.new
  mv Cargo.toml.new Cargo.toml
  cargo update --workspace --quiet
fi
if [ -n "$(git status --porcelain)" ]; then
  git commit --quiet -m "发布 $version" Cargo.toml Cargo.lock CHANGELOG.md
fi
git tag "$tag"
git push --quiet --atomic origin main "$tag"
echo "已推送 $tag，进度见 https://github.com/congwa/cowwt/actions"
