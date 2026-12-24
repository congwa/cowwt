# 架构说明

**简体中文** | [English](architecture.en.md)

## 核心原则

写时复制只是加速手段，正确性始终由 git 收口。cowwt 从不自己判断“新工作区应该是什么内容”，只负责提前把大概率正确的文件放好，再让 git 核对。

## 创建流程

```text
git worktree add <参数>
  │  参数解析：出现任何不认识的写法，原样交给 git
  ▼
git worktree add --no-checkout <参数>      分支、校验、报错全部由 git 完成
  ▼
选源：同卷、缓存最全、与目标提交差异最小
  ▼
克隆源码：只取源中确定干净的文件，写入带新 stat 的索引
  ▼
git reset --hard                            补齐差异，输出与原生一致
  ▼
带入缓存：白名单 ∩ 目标工作区确实忽略的内容 → 重定位绝对路径
  ▼
post-checkout hook                          参数、环境、退出码与原生一致
```

源码克隆失败时清空目录，由 `git reset --hard` 从头检出。检出失败或收到中断信号时，注销工作区并恢复分支。

## 不变量

1. **源码等价**。只有当文件的大小、mtime、ctime、inode、类型都与源索引一致，并且 mtime 早于索引写入时间，才认为它是干净的。`.gitattributes` 有任何差异时，对应子树全部交给 git 检出。
2. **单一来源**。源码和缓存来自同一个目录。构建工具依靠 mtime 判断新旧，混用来源会让旧产物被误判为有效。
3. **同卷操作**。所有临时文件都建在目标目录旁边，不使用系统临时目录。
4. **索引接管**。支持 v2、v3、v4 以及 SHA-1、SHA-256。拆分索引和稀疏目录索引先由 git 在临时副本上转换，不改动源的索引。
5. **路径重定位**。缓存中的绝对路径改到新工作区；重定位失败的缓存会被整个丢弃，因为它可能反过来改动源目录。
6. **并发安全**。基线按代生成并原子切换，读取方持共享锁，更新方持独占锁。
7. **输出干净**。stdout 与原生 git 一致，提示只写 stderr。

## 三层接入

| 层 | 覆盖对象 | 效果 |
| --- | --- | --- |
| `git` shim | 通过 `PATH` 调用 git 的一切工具 | 源码与缓存都走写时复制 |
| 配置式 `post-checkout` hook | 使用固定路径调用 git 的工具 | 源码正常检出，缓存走写时复制 |
| `cowwt compact` | 不执行 hook 的客户端，以及过去创建的工作区 | 事后共享 |

shim 与 `cowwt` 是同一个程序，按被调用时的名字区分身份。Unix 上使用符号链接：程序升级后自动生效，被删除后 shell 会跳过失效链接、直接找到真实 git。

shim 只识别命令行中直接写出的 `worktree add / remove / prune`。通过 git 别名触发的命令在 git 进程内部展开，由第二层兜底。

## 缓存重定位

| 缓存 | 处理 |
| --- | --- |
| Python 虚拟环境 | shebang、激活脚本、`.pth`、`direct_url.json`、`RECORD`、Windows 启动器 |
| Cargo `target` | 改写 dep-info；编译时固化了源工作区路径的单元（例如使用 `env!("CARGO_MANIFEST_DIR")`）删除指纹，触发重新编译；其余单元保持最新 |
| `node_modules` | `.bin` 脚本与包管理器状态文件 |
| 任意缓存 | 指向源工作区的绝对符号链接与 Windows 目录联接 |

改写后的文件保留原有 mtime。正在构建的 `target`（cargo 持有锁）不会被带入。

新增一种生态只需实现 `Relocator` 并登记到 `RELOCATORS`。

## 代码结构

```text
crates/
├── cowwt-git-shim/    零依赖：参数扫描、真实 git 定位、exec
├── cowwt-core/
│   ├── fs/            三端克隆引擎、stat、目录树、叠加挂载、物理块查询
│   ├── git/           命令封装、参数解析、索引、选源、源码克隆、hook、基线
│   ├── relocate/      各类缓存的重定位规则
│   ├── ops/           add、remove、fill、baseline、compact、stats
│   ├── pattern.rs     缓存路径匹配
│   ├── config.rs      配置合并
│   ├── lock.rs        跨进程文件锁
│   └── interrupt.rs   信号处理
└── cowwt-cli/         命令行、setup / uninstall、doctor、工具 hook 协议
```

## 不做的事

- **不在 NTFS 上使用硬链接**：多个工作区共用同一个文件，任何一处写入都会改坏其他工作区。
- **不对源码使用叠加挂载**：挂载在重启后消失，源码会看起来像被全部删除。叠加只用于可以重新生成的缓存。
- **不使用 Windows 投影文件系统**：需要管理员启用系统组件并常驻后台进程，与“无感”的目标相悖。
- **不接管 `core.hooksPath`**：它会让仓库自己的 hook 全部失效，也会使一些 hook 管理工具拒绝工作。
