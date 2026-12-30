# cowwt

**解决 `git worktree` 越开越占磁盘的问题。**

**简体中文** | [English](README.en.md)

原生 git 每创建一个工作区，就重新写一份完整的文件。cowwt 用写时复制（Copy-on-Write）让工作区共享相同的数据，只有改动的部分才占空间。实测新增占用从约 157 MB 降到约 8 MB，创建也更快，依赖和构建缓存一起就位。

![对比动图：依次创建 5 个工作区，原生 git 多占 822 MB，用时 7.1 秒；装了 cowwt 多占 42 MB，用时 2.3 秒](docs/media/demo.zh.gif)

两条命令装好：

```bash
npm install -g cowwt
cowwt setup
```

之后照常使用 `git worktree` 和各种 AI 编程工具，不需要改变任何习惯。

## 它解决什么

同时开几个工作区，磁盘上就有几份几乎一样的源码；每个新目录再装一遍 `node_modules`、`target`、`.venv`，占用更是成倍增加，还要等重新安装和冷构建。

cowwt 让新工作区引用已有工作区的数据块，再让 git 自己核对收口：

- **几乎不多占磁盘**：相同的内容只存一份，改动时才为改动的部分分配空间。依赖和构建目录也一样共享。
- **源码与原生 git 完全等价**：输出、退出码、分支、文件内容都一致，源工作区里未提交的改动不会被带进来。
- **缓存直接可用**：带入被忽略的依赖与构建目录，并修正其中的绝对路径。
- **完全隔离**：写时复制保证任一工作区的写入不影响其他工作区。
- **出错自动退回**：任何加速步骤失败，都会清理干净并改用原生检出。

在一台 Apple 芯片 Mac 上，用 2 万个源码文件（外加 6 万个 `node_modules` 文件）的合成仓库实测：

| 操作 | 新增磁盘占用 | 用时 |
| --- | --- | --- |
| 原生 `git worktree add`（不含依赖） | 约 157 MB | 1.60 s |
| cowwt，只带源码 | 约 8 MB | 0.49 s |
| cowwt，同时带入 `node_modules` | 约 30 MB | 1.38 s |

能否共享取决于文件系统，见[平台支持](#平台支持)。

接管之后，其他 git 命令每次大约多花 1.3 ms。

## 安装

推荐用 npm 安装（需要 Node.js 18 或更高版本），支持 macOS、Linux 和 Windows：

```bash
npm install -g cowwt
cowwt setup
```

重新打开终端即可。`cowwt setup --dry-run` 可以先预览改动，`cowwt doctor` 随时检查状态。

以后运行 `npm install -g cowwt@latest` 即可升级，不需要重新运行 `cowwt setup`。

### 没有 Node.js

macOS 和 Linux：

```bash
curl -fsSL https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.sh | sh
```

Windows（PowerShell）：

```powershell
irm https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.ps1 | iex
```

也可以在仓库目录里从源码安装（需要 Rust 1.89 或更高版本）：

```bash
cargo install --path crates/cowwt-cli
```

装好后同样运行 `cowwt setup` 启用。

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
| `git cow remove --warm <路径>` | 删除前把缓存移交给热基线；缺少缓存、更旧或与锁文件不一致时报错并保留工作区 |
| `git cow add --verify …` | 克隆后再核对一次全部文件的内容 |
| `git cow compact --all` | 让已有的工作区与主工作区共享相同内容 |
| `git cow recover list` / `restore` / `drop` | 查看、放回或删除 cowwt 保留下来的文件 |
| `git cow baseline refresh` / `status` / `clear` | 更新热基线 / 查看它与各工作区的差别 / 清除 |
| `git cow baseline refresh --from <路径>` | 以指定的工作区为准更新热基线，缓存可能变少或变旧 |
| `git cow stats` | 查看各工作区的占用与共享情况 |
| `git cow doctor` | 检查环境，说明为什么没有走写时复制 |

### 事后共享

`compact` 默认以后台优先级运行，有工作区正在创建时会暂停。`--fast` 用普通优先级，`--dry-run` 只显示将处理的数量与大小。

编辑器或开发服务器开着时也可以运行，被别的程序打开着的文件（只读打开的也算）会跳过并计入“使用中”，关掉它们之后再运行一次即可。读不了的目录会跳过并列出，放在另一个卷上的缓存也会跳过，都不算出错。macOS 上查不到其他用户和 root 的进程打开了哪些文件：有用 `sudo` 启动的进程在运行时，文件会跳过并计入“使用中”，不另外提示，等它结束后的下一次运行会处理；确认它不碰工作区、想立刻去重时，可设置环境变量 `COWWT_IGNORE_UNLISTED=1`；以 root 运行的后台服务（例如容器）如果正在写入工作区，请先停下来。在不允许查询其他进程的沙箱里运行时，全部文件同样计入“使用中”；上一次去重如果被强制终止，也要回到不受限制的环境里再运行一次才会收尾。

处理期间恰好有程序保存同一个文件时，两个版本都会保留，命令以退出码 3 结束。用 `cowwt recover list` 查看，`cowwt recover restore <编号>` 放回；原位置已有文件时放在旁边，不会覆盖。

### 热基线

热基线是 `.git/cowwt` 里的一份隐藏目录，只保存干净源码和预热好的缓存，不会出现在 `git worktree list` 中。删除一个已合并、缓存又有更新的工作区时，cowwt 会自动把它的缓存移交给基线，下一个工作区直接受益。

热基线的缓存全部来自同一个工作区，更新时只会变好：不会少掉仍然有效的缓存，没有装完的、与默认分支的锁文件对不上的依赖不会进来。新建工作区时同样如此：说不准的依赖宁可不带，由你重新安装；bun 与 yarn 2 以上无从确认装完没有，`node_modules` 不带入。工作区缺少其中一项，或有一项更差时，就保留现有的热基线。`baseline refresh` 找不到更合适的工作区时，只让热基线的源码跟上默认分支，缓存不变。

缓存一直没有更新时，用 `git cow baseline status` 查看各个工作区缺少什么、哪些更旧或与锁文件不一致。项目不再使用某项缓存，或想换成某个工作区的，用 `baseline refresh --from <路径>` 或 `baseline clear`。

## 配置

零配置即可使用。需要调整时，在仓库根目录放置 `.cowwt.toml`（可提交共享），个人覆盖写在 `.cowwt.local.toml`，全局默认写在 `~/.cowwt/config.toml`。完整示例见 [docs/cowwt.example.toml](docs/cowwt.example.toml)。

```toml
mode = "warm"            # "strict"：只检出被跟踪的文件

[copy_ignored]
include = ["node_modules", "target", ".venv", ".next", ".env", ".env.local"]
```

只有同时命中 `include`、并且确实被 git 忽略的内容才会被带入。仓库里的 `.worktreeinclude`（`.gitignore` 写法）同样有效，会追加到 `include`。

默认会带入 `.env` 与 `.env.local`，它们取自主工作区；设置 `local_from = "current"` 则取自执行命令时所在的工作区。如果不希望密钥出现在每个工作区里，请从 `include` 中去掉它们。

| 环境变量 | 作用 |
| --- | --- |
| `COWWT_BYPASS=1` | 完全绕过 cowwt |
| `COWWT_VERBOSE=1` | 输出详细过程 |
| `COWWT_QUIET=1` | 不输出任何提示 |
| `COWWT_LANG` | 设为 `zh` 或 `en` 时固定提示语言（0.1.1 起） |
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

它会移除 shim、启动文件中的标记块、git 全局配置、hook 和热基线。你在安装之后对这些文件做的其他修改会保留，所有工作区都不受影响。有 cowwt 操作正在某个仓库中运行时，不清理该仓库并以 1 退出，等它结束后再运行一次即可。随后用安装时的方式删除程序本身，例如 `npm uninstall -g cowwt`。

请先运行 `cowwt uninstall` 再删除程序。顺序颠倒也不会影响 git：失效的 shim 会被跳过；但如果启用过 `--claude-hook`，需要手动从 Claude Code 的设置里删掉它。

## 开发

工具链由 `mise.toml` 固定：

```bash
mise install
```

```bash
cargo test --workspace --features cowwt-cli/checkpoints
```

`checkpoints` 特性启用并发、崩溃与操作序列测试需要的暂停点，不加它时这几组测试不会编译。操作序列测试（`--test model`）需要几分钟；失败时会输出最短的失败序列，设置 `COWWT_MODEL_REPLAY` 即可重放。

设置 `COWWT_TEST_DIR` 可以让集成测试在指定的卷上运行，例如 Btrfs 或 Dev Drive。设计说明见 [docs/architecture.md](docs/architecture.md)，发布流程见 [docs/releasing.md](docs/releasing.md)。

## 许可证

[PolyForm Noncommercial License 1.0.0](LICENSE)。源码公开，允许非商业用途的使用、修改和分发；不允许商业使用。
