# cowwt

**简体中文** | [English](README.en.md)

让 `git worktree` 透明地走写时复制（Copy-on-Write）：创建更快、几乎不占额外空间，并且自带热的依赖与构建缓存。

装一次、运行一次 `cowwt setup`，之后照常使用 `git worktree` 和各种 AI 编程工具，不需要改变任何习惯。

## 它解决什么

原生 `git worktree add` 会把整个仓库重新写一遍，而且新目录里没有 `node_modules`、`target`、`.venv` 和 `.env`，每次都是冷启动。同时开几个并行任务时，时间和磁盘都成倍增加。

cowwt 从已有工作区克隆数据块，再让 git 自己核对收口：

- **源码与原生 git 完全等价**：输出、退出码、分支、文件内容都一致，源工作区里未提交的改动不会被带进来。
- **缓存直接可用**：带入被忽略的依赖与构建目录，并修正其中的绝对路径。
- **完全隔离**：写时复制保证任一工作区的写入不影响其他工作区。
- **出错自动退回**：任何加速步骤失败，都会清理干净并改用原生检出。

在一台 Apple 芯片 Mac 上，用 2 万个源码文件（外加 6 万个 `node_modules` 文件）的合成仓库实测：

| 操作 | 用时 | 新增磁盘占用 |
| --- | --- | --- |
| 原生 `git worktree add`（不含依赖） | 1.60 s | 约 157 MB |
| cowwt，只带源码 | 0.49 s | 约 8 MB |
| cowwt，同时带入 `node_modules` | 1.38 s | 约 30 MB |

接管之后，其他 git 命令每次大约多花 1.3 ms。

## 安装

从源码安装（需要 Rust 1.89 或更高版本）：

```bash
cargo install --path crates/cowwt-cli
```

使用已发布的版本：

```bash
curl -fsSL https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.sh | sh
```

Windows（PowerShell）：

```powershell
irm https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.ps1 | iex
```

然后启用：

```bash
cowwt setup
```

重新打开终端即可。`cowwt setup --dry-run` 可以先预览改动，`cowwt doctor` 随时检查状态。

## setup 做了什么

1. 在 `~/.cowwt/shims`（Windows 为 `%LOCALAPPDATA%\cowwt\shims`）放置名为 `git` 的入口，并在 shell 启动文件里把它放到 `PATH` 最前。只有 `git worktree add / remove / prune` 会由 cowwt 处理，其余命令立即交给真实的 git。
2. 在 git 全局配置中登记一个 `post-checkout` hook，兜底那些不经过 `PATH`、直接调用真实 git 的工具：源码由 git 正常检出，随后自动补齐缓存。它使用配置式 hook（git 2.54 及以上），不占用 `core.hooksPath`，与仓库已有的 hook 互不影响。

可选参数：

| 参数 | 作用 |
| --- | --- |
| `--no-shim` | 不接管 `git`，只启用 `git cow` 子命令 |
| `--no-git-hook` | 不登记兜底 hook |
| `--claude-hook` | 把 Claude Code 的 worktree 创建改由 cowwt 的 hook 处理 |
| `--cursor <仓库>` | 在该仓库写入 `.cursor/worktrees.json` |
| `--system-path` | Windows：同时调整系统级 `PATH`，让图形界面程序也能被接管 |

Claude Code 默认就会通过 `PATH` 中的 git 创建工作区，已经能被接管，一般不需要 `--claude-hook`。登记该 hook 会替换 Claude Code 自带的逻辑，子任务结束后的工作区不再自动清理；只有在它绕过了 `PATH` 时才值得启用。

## 日常使用

照常使用 git：

```bash
git worktree add ../feat-login -b feat/login
git worktree remove ../feat-login
```

临时使用完全原生的行为：

```bash
COWWT_BYPASS=1 git worktree add ../raw
```

也可以使用显式命令，`cowwt` 与 `git cow` 等价：

| 命令 | 作用 |
| --- | --- |
| `git cow add -b feat/pay` | 创建工作区，可省略路径 |
| `git cow add --strict …` / `--warm …` | 单次指定是否带入缓存 |
| `git cow remove --warm <路径>` | 删除前把缓存移交给热基线 |
| `git cow compact --all` | 让已有的工作区与主工作区共享相同内容 |
| `git cow baseline refresh` / `status` / `clear` | 管理热基线 |
| `git cow stats` | 查看各工作区的占用与共享情况 |
| `git cow doctor` | 检查环境，说明为什么没有走写时复制 |

`compact` 会替换文件，请在没有程序读写目标工作区时运行。

### 热基线

热基线是 `.git/cowwt` 里的一份隐藏目录，只保存干净源码和预热好的缓存，不会出现在 `git worktree list` 中。删除一个已合并、缓存又有更新的工作区时，cowwt 会自动把它的缓存移交给基线，下一个工作区直接受益。

## 配置

零配置即可使用。需要调整时，在仓库根目录放置 `.cowwt.toml`（可提交共享），个人覆盖写在 `.cowwt.local.toml`，全局默认写在 `~/.cowwt/config.toml`。完整示例见 [docs/cowwt.example.toml](docs/cowwt.example.toml)。

```toml
mode = "warm"            # "strict"：只检出被跟踪的文件

[copy_ignored]
include = ["node_modules", "target", ".venv", ".next", ".env", ".env.local"]
```

只有同时命中 `include`、并且确实被 git 忽略的内容才会被带入。仓库里的 `.worktreeinclude`（`.gitignore` 写法）同样有效，会追加到 `include`。

默认会带入 `.env` 与 `.env.local`。如果不希望密钥出现在每个工作区里，请从 `include` 中去掉它们。

| 环境变量 | 作用 |
| --- | --- |
| `COWWT_BYPASS=1` | 完全绕过 cowwt |
| `COWWT_VERBOSE=1` | 输出详细过程 |
| `COWWT_QUIET=1` | 不输出任何提示 |
| `COWWT_REAL_GIT` | 指定真实 git 的路径 |
| `COWWT_HOME` | 指定数据目录 |

所有提示都写到 stderr，并且默认只在交互终端显示，不会干扰解析 git 输出的脚本。

## 平台支持

是否可用以实测为准，不依赖文件系统名称。

| 平台 | 写时复制 | 不可用时 |
| --- | --- | --- |
| macOS，APFS | `clonefile`，整目录一次完成 | 正常检出，只拷贝 `.env` 之类的小文件 |
| Linux，Btrfs / XFS（reflink）/ bcachefs | `FICLONE`，保留 mtime | 同上，或用 `fuse-overlayfs` 共享基线缓存 |
| Windows，ReFS / Dev Drive | 块克隆 | NTFS 上同样正常检出，只拷贝小文件 |

- 工作区和仓库必须在同一个卷上才能共享数据。
- Linux 的 ext4 可以设置 `fallback = "overlay"`，并先运行一次 `cowwt baseline refresh`。叠加只用于缓存目录；重启后用 `cowwt overlay remount` 恢复。
- Windows 可运行 `cowwt doctor --setup-devdrive` 查看创建 Dev Drive 的步骤。
- 使用稀疏检出，或命令行临时覆盖换行设置时，源码由 git 正常检出，缓存仍会带入。

## 卸载

```bash
cowwt uninstall
```

它会移除 shim、启动文件中的标记块、git 全局配置、hook 和热基线。你在安装之后对这些文件做的其他修改会保留，所有工作区都不受影响。随后用安装时的方式删除程序本身。

请先运行 `cowwt uninstall` 再删除程序。顺序颠倒也不会影响 git：失效的 shim 会被跳过；但如果启用过 `--claude-hook`，需要手动从 Claude Code 的设置里删掉它。

## 开发

工具链由 `mise.toml` 固定：

```bash
mise install
```

```bash
cargo test --workspace
```

设置 `COWWT_TEST_DIR` 可以让集成测试在指定的卷上运行，例如 Btrfs 或 Dev Drive。设计说明见 [docs/architecture.md](docs/architecture.md)。

## 许可证

[PolyForm Noncommercial License 1.0.0](LICENSE)。源码公开，允许非商业用途的使用、修改和分发；不允许商业使用。
