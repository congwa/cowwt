# 更新记录 / Changelog

## 未发布 / Unreleased

**行为变化**

- `.env` 等单个文件改为取自主工作区，不再取自缓存最多的工作区。设置 `[copy_ignored] local_from = "current"` 可改为取自执行命令时所在的工作区。
- 创建失败或中断时，如果目标目录里有其他程序放进来的文件，会保留目录和登记并逐个列出，不再删除。检出中途停止时，只有前半段的文件可能刚被改过，会移入保留区，可用 `cowwt recover` 取回。
- 开始装入缓存之后才收到中断时，保留已经完整的工作区，跳过 hook，以 130 退出。
- 有操作正在仓库中运行，或有操作没能收尾时，`cowwt uninstall` 不清理该仓库，并以 1 退出。
- `compact` 的退出码：0 正常（包括有文件被跳过），1 出错，3 有文件出现两个版本，另一个版本可用 `cowwt recover` 取回。

**修复**

- 创建工作区期间源文件被修改时，不再出现内容错误而 `git status` 显示干净的情况。
- `compact` 不再覆盖处理期间保存的内容，并保留目标文件的扩展属性、ACL、权限与时间。
- 不再删除其他程序在创建期间放进目标目录的文件；回滚不再改动已被其他进程更新的分支，也不再注销其他工作区，包括在同一路径上重新创建的。
- 取消使用已有空目录的创建后，同一路径可以直接重试。
- 从工作区中运行原生 git 或 Cursor 触发 hook 时，`local_from = "current"` 能取到正确的来源。
- 源工作区暂存了未提交的 `.gitattributes`，或关闭了 `core.symlinks` 时，新工作区与原生 git 一致。
- 保留区里有目录读不到时，`cowwt recover restore` 不再丢失其中的内容。
- 修改换行设置或过滤器后创建的工作区，与原生 git 一致。

**新增**

- `cowwt recover`、`cowwt add --verify`、`cowwt compact --fast` 与 `--dry-run`、`cowwt doctor --verify-content`。
- 配置项 `verify`、`jobs`、`[copy_ignored] local_from`。
- `compact` 的处理器占用大幅降低，默认以后台优先级运行。

**Behavior changes**

- Single files such as `.env` now come from the main worktree instead of the worktree with the most caches. Set `[copy_ignored] local_from = "current"` to take them from the worktree you run the command in.
- When creation fails or is interrupted and other programs have put files in the target directory, the directory and its registration are kept and the files are listed. They are no longer deleted. If the checkout stopped halfway, a file with only its first part may have just been edited, so it is kept aside; get it back with `cowwt recover`.
- An interrupt that arrives once caches are being installed keeps the worktree, which is already complete, skips the hook and exits with 130.
- `cowwt uninstall` leaves a repository alone and exits with 1 while an operation is running in it or could not be finished.
- `compact` exit codes: 0 for success (including skipped files), 1 for an error, 3 when a file ended up with two versions; get the other one back with `cowwt recover`.

**Fixes**

- Changing a source file while a worktree is being created no longer leads to wrong content that `git status` reports as clean.
- `compact` no longer overwrites content saved while it runs, and it keeps the target's extended attributes, ACLs, permissions and times.
- Files that other programs put in the target directory during creation are no longer deleted. Rolling back no longer touches a branch that another process has updated, or unregisters other worktrees, including one created again at the same path.
- After cancelling a creation that used an existing empty directory, the same path can be used again right away.
- `local_from = "current"` finds the right source when plain git run inside a worktree, or Cursor, triggers the hook.
- Worktrees match plain git when the source has a staged but uncommitted `.gitattributes`, or when `core.symlinks` is off.
- `cowwt recover restore` no longer loses the content of a directory it cannot read.
- Worktrees created after changing line-ending settings or filters match plain git.

**Additions**

- `cowwt recover`, `cowwt add --verify`, `cowwt compact --fast` and `--dry-run`, `cowwt doctor --verify-content`.
- Settings `verify`, `jobs` and `[copy_ignored] local_from`.
- `compact` uses far less CPU time and runs at background priority by default.
