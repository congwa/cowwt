# 数据安全与 CPU 占用重构方案

范围：新建工作区（`add`、`fill`）、已有工作区去重（`compact`）、热基线、回滚，以及它们的 CPU 占用。

## 依据

以下结论在本机独立复现（macOS 27.0 / arm64 / 12 核 / APFS，Git 2.54.0，`main` 分支 c145b61）。标注“读码”的没有实测。

### 数据安全

| 问题 | 位置 | 影响 | 核实结果 |
| --- | --- | --- | --- |
| 扫描后、克隆前源被改且 mtime 不变，新工作区内容错误而 `git status` 干净，`git reset --hard` 也修不好 | `git/index.rs` `matches_clone`、`git/tracked.rs` `place` | 高 | 已复现，`--strict` 同样出现；mtime 正常变化时能正确拦住 |
| 比较与克隆两次按路径访问源，主工作区的新内容进入目标 | `ops/compact.rs` `relink` | 高 | 已复现 |
| 目标在比较期间被保存（大小与 mtime 相同），新内容被覆盖 | 同上 | 高 | 已复现 |
| 已打开的写句柄继续写旧文件，路径上看不到 | 同上 | 高 | 已复现 |
| 克隆冲突后 `clear_worktree` 清空目录，外部文件被删，退出码仍为 0 | `ops/add.rs` | 高 | 已复现 |
| 目标缓存目录被别的程序抢先创建，随后被当作残留删除 | `fs/tree.rs` `clone_tree`、`ops/populate.rs` `place_caches` | 高 | 已复现，7 个时序全部命中 |
| 单个缓存文件（如 `.env`）存在同样的误删 | `ops/populate.rs` `place_caches` 的错误分支 | 高 | 读码 |
| 整目录克隆后，`purge_strangers` 会删掉别人刚写进去的文件 | `git/tracked.rs` | 高 | 读码 |
| 回滚把被其他进程更新过的分支删除或改回旧值 | `ops/add.rs` `Rollback` | 高 | 已复现；原生 git 不动分支 |
| 回滚失败时执行 `git worktree prune`，会连带注销其他暂时不可达的工作区 | `ops/add.rs` `Rollback` | 中 | 触发条件为读码；`prune` 的连带注销已用 git 实测 |
| 检出失败时删除外部文件 | 同上 | 中 | 已复现，但**原生 git 行为相同**，不是 cowwt 引入的 |
| 扩展属性、ACL、创建时间被源的值替换 | `ops/compact.rs` | 中 | 已复现；ACL 与创建时间是本次新发现 |
| `.env` 取自缓存最多的工作区，而不是起点所在的工作区 | `git/donor.rs` `select` | 中 | 已复现 |
| 修改 `core.autocrlf` 后，克隆沿用旧换行，与原生检出不同 | `git/tracked.rs` | 中 | 已复现 |

### CPU 占用

| 场景 | 墙钟 | user | sys |
| --- | --- | --- | --- |
| `compact` 首次，4 万文件 | 11.4 s | 1.0 s | 24.3 s |
| `compact` 再次，全部已共享 | 1.4 s | 0.2 s | 6.0 s |
| `compact --all` 再次，6 个工作区 | 6.2 s | 0.8 s | 28.3 s |

开销几乎全在内核态，逐字节比较不是主因。来源有四个：

1. **线程过多**。5,000 个文件首次去重：

   | 线程 | 墙钟 | CPU |
   | --- | --- | --- |
   | 1 | 2.97 s | 1.87 s |
   | 2 | 1.80 s | 2.06 s |
   | 4 | 1.88 s | 3.21 s |
   | 8（现状） | 2.02 s | 3.83 s |

   2 线程以上没有变快，多出的 CPU 是内核锁争用。
2. **重复劳动**。确认“已共享”要打开两边的文件，每个文件 54–197 µs；`compact --all` 对每个目标都重新扫描一次主工作区。
3. **换 inode 的连带成本**。替换后 `git update-index --refresh` 要重读并重算所有被替换的文件。
4. **没有跨进程节制**。每个 cowwt 进程各开 8 线程，多个 Agent 同时操作时叠加。

`add` 本身不重：3 万文件 0.60 s，原生 git 为 1.74 s。

### 决定设计的原语实测（macOS）

| 原语 | 结果 | 结论 |
| --- | --- | --- |
| 克隆后重新核对源文件身份 | 拦住 mtime 不变的替换；3 万文件耗时无可测差异（0.60 s 对 0.60 s），现有测试全部通过 | `add` 的默认证明方式 |
| 全量哈希克隆结果 | 3 万文件额外 0.99 s | 只用于首次核对与显式要求 |
| `F_SETLEASE` 文件租约 | 普通用户返回 `EPERM` | 不可用 |
| `ATTR_CMNEXT_CLONEID` | 纯克隆标识相同，改 1 字节即不同，0.7 µs | 取代逐文件打开查物理块 |
| `RENAME_SWAP` 后枚举持有者 | 写句柄可查出（约 15 ms）；加查内存映射约 770 ms；换回后旧句柄的写入在原路径可见 | 按批执行，解决已打开句柄问题 |
| 改名对 ctime 的影响 | 会改变 | 交换后必须比对内容，不能靠元数据 |
| 内存映射写入 | ctime、mtime 都不变，克隆却包含新内容 | 源复核的边界，见“保证与边界” |
| `fcopyfile(COPYFILE_METADATA)` 加写回创建时间 | 扩展属性、ACL、权限、时间全部恢复，仍共享数据块 | 恢复目标元数据 |

---

## 一、终态设计

### 1. 四条不变量

所有写操作都必须满足，代码评审与测试以此为准。

1. **证据先于信任**。只有握有“这份内容等于目标提交在当前检出规则下的结果”的证据，才能写进 git 索引。元数据只能证明“自上次核对后没有变过”，不能单独证明内容正确。
2. **私有区准备，禁止覆盖地安装**。内容先在只有本次操作知道的暂存区里做完，再用“目标存在就失败”的改名装入。失败时只丢弃暂存区。
3. **先移出路径，再判定，最后删除**。文件离开路径后，持有者只会减少，此时的判定才是最终结论。无法证明可以删除，就放回去或保留。
4. **按需付费**。不重复读取没变过的内容；并发度以实测吞吐为准；后台工作让位给前台。

### 2. 分层

```text
cowwt-cli        命令、输出、退出码
   │
ops/             add · fill · compact · baseline · remove · recover
   │             只编排，不直接调用 rename / remove / clone
   ▼
┌─────────────┬──────────────┬──────────────┬──────────────┐
│ evidence/   │ txn/         │ share/       │ sched/       │
│ 内容可信证据 │ 暂存、安装、  │ 已有文件的   │ 并发、优先级、│
│             │ 隔离、日志   │ 安全去重     │ 跨进程配额   │
└─────────────┴──────────────┴──────────────┴──────────────┘
   ▼
fs/              FileId · 批量扫描 · 克隆 · 不覆盖改名 · 交换 · 元数据
git/             索引读写 · 选源 · 检出规则 · 引用事务
```

`remove_any`、`std::fs::rename` 与克隆原语收进 `txn`、`share` 内部，`ops/` 和 `relocate/` 通过 clippy 的 `disallowed-methods` 禁止直接调用。这样“误删别人的文件”在结构上写不出来。

### 3. `fs/`：文件身份与批量扫描

`FileId` 是唯一的身份类型，取代现在散落的长度与 mtime 比较：

```rust
struct FileId {
    dev: u64, ino: u128, size: u64,
    mtime: Nanos, ctime: Nanos,   // Windows 取 ChangeTime，不是创建时间
    mode: u32, nlink: u32, uid: u32, gid: u32, flags: u32,
}
```

`BulkScan` 一次取回整个目录的名字、`FileId` 与共享标识：

| 平台 | 实现 | 共享标识 |
| --- | --- | --- |
| macOS | `getattrlistbulk` | `ATTR_CMNEXT_CLONEID` |
| Linux | `getdents64` + `statx` | 去重记录（见第 6 节） |
| Windows | `GetFileInformationByHandleEx` 目录枚举 | 去重记录 |

`first_extent` 只留给 `stats` 使用。它只比较首个数据块，克隆后改过后半段的文件也会被算成已共享。

### 4. `evidence/`：内容可信证据

**检出规则指纹**。把影响检出结果的输入合成一个摘要：`core.autocrlf`、`core.eol`、`core.symlinks`、全部 `filter.*`、`info/attributes`、`core.attributesFile` 指向的内容。目标提交里的 `.gitattributes` 差异沿用现有的子树判定。

**源的核对记录**。每个源在 `.git/cowwt/evidence/` 下存一份记录，内容是一组事实编号：

```rust
struct Record {                // 与检出规则指纹、源路径一起保存，带格式版本与校验和
    yes: Vec<u64>,             // 已核对：内容等于对象的检出结果
    no: Vec<u64>,              // 已否定：内容不同，不必重复读取
}
// 编号 = xxh3(路径, 对象 ID, 完整 FileId)
```

一个文件可信，当且仅当它此刻的编号在 `yes` 中，且规则指纹未变。路径、对象、大小、inode、权限、mtime、ctime 任何一项变化，编号就不同，旧记录自然失效。这比“核对水位加例外列表”更严格：不依赖系统时钟单调，也不会因为时钟回拨误信旧记录。

其余文件现场核对内容并补上记录。只有 ctime 早于核对开始时刻（取自文件系统时钟）的文件才记录，同一时刻的下次重新核对。每个源只有首次使用和检出规则变化时付出全量成本，平时只核对新变化的文件。记录损坏或丢失时视为没有证据，重新核对。

**核对方式**按属性决定：

| 文件 | 核对方式 |
| --- | --- |
| 没有任何转换 | 进程内计算 git 对象 ID |
| 有 `text` / `eol` / `ident` / `working-tree-encoding` | 把索引中的 `.gitattributes` 写到私有目录并当作工作区，与 `git cat-file --batch --filters` 的输出比较，转换规则由 git 决定，旧版 git 同样可用 |
| Git LFS | 比较指针中的 SHA-256 与大小，不触发下载 |
| 其他自定义过滤器 | 不克隆，交给 git 检出 |

`cat-file --batch --filters` 头部给出的是转换前的长度，与实际输出不符（已实测），不能按长度切分。用自定义格式在每条头部写入随机分隔标记，按标记切分。

**克隆前后的连续性**。扫描时记下源的完整 `FileId`，克隆后再取一次，必须逐字段相等（纳秒精度，不接受“纳秒为 0 即视为相同”）。这证明克隆的正是核对过的那份内容。`verify = "content"` 或 `add --verify` 时，再对克隆结果全量核对一次。

### 5. `txn/`：暂存、安装、隔离

```rust
impl Txn {
    fn beside(repo: &Repo, target: &Path) -> Result<Self>;   // 暂存区在目标旁边，附日志
    fn inside(repo: &Repo, root: &Path) -> Result<Self>;   // 暂存区在 .git/cowwt/txn/
    fn stage(&self) -> &Path;
    fn install(&mut self, staged: &Path, to: &Path) -> Result<Installed>; // 已存在返回 Occupied
    fn swapping(&mut self, batch: &[Swap]) -> Result<()>;    // 交换之前先写日志
    fn quarantine(&mut self, path: &Path) -> Result<PathBuf>;
    fn delete_quarantined(&self) -> Result<()>;
    fn finish(self);                                          // 清理暂存区与日志
}
// 分支的条件更新在 txn::refs，回滚的编排在 ops/rollback.rs
```

- **暂存区**：`add` 与 `fill` 放在目标目录旁边 `.cowwt-<id>/`；`compact` 放在 `.git/cowwt/txn/<id>/`，不在用户目录里产生文件监听事件。无法在同卷建立时不克隆，走原生检出。
- **不覆盖安装**：macOS `renamex_np(RENAME_EXCL)`，Linux `renameat2(RENAME_NOREPLACE)`，Windows `MoveFileExW` 不带 `REPLACE_EXISTING`。
- **日志**：每个会改变用户可见状态的动作，先写 `.git/cowwt/journal/<id>` 再执行。日志文件由所属进程持锁；下次运行工作区相关命令时，凡是拿得到锁的日志都属于已死进程，按记录收尾。
- **保留区**：无法判定归属的文件放进 `.git/cowwt/recovered/<id>/`，保留原相对路径。cowwt 从不自动清空它，`cowwt uninstall` 也会留下。放回时原位置已有文件，就以 `<文件名>.recovered-<id>` 放在旁边。

### 6. `share/`：已有文件的安全去重

三个平台的能力不同，用同一接口、不同协议实现，共同返回 `Shared`、`Already`、`Different`、`Busy`、`Unsupported`、`Conflict` 之一。

**Linux：内核原地去重。** 使用 `FIDEDUPERANGE`，按 16 MiB 分段。内核在锁内比较并共享，不换 inode，没有竞争窗口，也不影响已打开的句柄和扩展属性。文件系统不支持时返回 `Unsupported`，不退回替换方案。

**Windows ReFS：独占句柄内原地去重。**

1. 先把源克隆到暂存区，源不必加锁。
2. 以共享模式 0 打开目标。有任何句柄就返回 `Busy`。
3. 在独占期内比较并执行 `FSCTL_DUPLICATE_EXTENTS_TO_FILE`，每次独占最多处理 16 MiB。
4. 写回时间戳后关闭。文件身份、ACL 与硬链接都不变。

**macOS：批量交换加事后判定。** 没有原地去重接口，租约又不可用，因此使用下面的协议，每批最多 2,048 个文件：

```text
① 批量扫描     cloneid 相同 → Already；硬链接、不可变标志、近期判定过不同 → 跳过
② 固定源       打开源句柄（不跟随链接），fclonefileat 到暂存区
③ 预比较       比较【克隆】与【目标】的真实字节，同时记下目标的摘要与 FileId
④ 恢复元数据   把目标的扩展属性、ACL、权限、标志、时间写到克隆上；核对不一致 → 跳过
⑤ 写日志，RENAME_SWAP（没有权限的计入“不支持”）
⑥ 核对换出的文件   inode 不是③中的那个 → 立即换回（期间有人原子保存）
⑦ 全批完成后，枚举一次句柄与内存映射
⑧ 逐个判定旧文件
     无人持有 且 摘要与③相同  → 删除旧文件，Shared
     仍被持有 或 摘要不同     → 换回旧文件，Busy
     换回时路径上已是别人的新版本 → 路径保持新版本，旧文件进保留区，Conflict
```

⑦ 放在交换之后是关键。交换后没有人能再通过路径打开旧文件，持有者只减不增，“无人持有”因此是稳定结论。换回时，被换下的克隆也要按 ⑦⑧ 的规则判定后才能删除。

`com.apple.provenance` 由系统写入，不参与元数据核对。

以下文件不参与配对或计入“不支持”，其余文件照常完成：可执行位与索引不一致的文件、带有“禁止删除” ACL 或位于只读目录中的文件、内容尚在云端或受系统保护的文件。以 `nosuid` 挂载的 APFS 卷上，批量扫描看不到 setuid 位，这类文件计入“使用中”并保持原样。

**去重记录**。Linux 与 Windows 把已共享的文件对按两端 `FileId` 记入 `.git/cowwt/evidence/`；三个平台都记录“比较过，内容不同”。两端身份都没变时直接跳过，不再读内容。

### 7. 新建流程

```text
git worktree add --no-checkout                      分支、校验、报错由 git 完成
  ▼
选源                                                一次 diff-tree --stdin 比较全部候选
  ▼
evidence：确定可信文件集
  ▼
克隆到暂存区 → 复核源身份 → 在暂存区内剔除多余文件
  ▼
逐个顶层条目不覆盖安装                              已被占用的条目跳过，由 git 处理
  ▼
写索引                                              只登记装入后身份仍可核对的条目
  ▼
git reset --hard                                    补齐其余文件，与原生输出一致
  ▼
缓存：暂存区内克隆 → 复核源目录 → 重定位 → 不覆盖安装
  ▼
post-checkout
```

- 源码克隆失败时丢弃暂存区，目标目录从未被动过，`clear_worktree` 因此不再需要。
- 改名会改变顶层文件自身的 ctime。这类文件安装后按“取身份、比较内容、再取身份”登记；子目录里的文件不受影响，直接与暂存区记录的身份比较。
- 重定位接口区分“当前位置”与“最终位置”，在暂存区内就把路径改成最终值。
- 热基线正在刷新时不等待，改用其他源。
- 缓存在克隆前后各做一次批量扫描。有差异的文件重新克隆一次，仍在变化就放弃该项缓存并提示。cargo 锁在前后各检查一次。
- 安装缓存时发现目标已存在，保留对方的，丢弃自己的，提示“已存在，未带入”。
- `fill`（post-checkout 兜底、Cursor）与热基线走同一套缓存流程。

### 8. 本地配置文件与缓存分开选源

命中 `include` 的条目按实际类型分流：

| 类型 | 来源 | 理由 |
| --- | --- | --- |
| 目录（`node_modules`、`target` 等） | 与源码同一个源 | 构建工具依赖 mtime 一致 |
| 单个文件（`.env`、`.env.local` 等） | 主工作区；裸仓库取执行命令的工作区 | 内容代表环境，不能因为别处缓存多就换来源 |

新增 `[copy_ignored] local_from = "main" | "current"`，默认 `"main"`。来源没有该文件就不带入，也不去别的工作区寻找。热基线不再保存单个文件，避免密钥长期留在隐藏目录。创建摘要里写明本地配置来自哪里。

### 9. 回滚

目录回滚遵循不变量 3：

1. 等待 git 子进程退出。
2. 把目标目录改名到暂存区。改名失败说明仍被占用，保留目录并报告。
3. 找出不属于本次操作的内容：
   - 目标提交之外、也不在安装清单里的文件；
   - 安装后出现在缓存目录里的新条目；
   - 被跟踪路径上，内容既不等于目标内容、也不是其前缀的文件。前缀是 git 检出到一半的产物。使用 LFS 或自定义过滤器的文件，用 `git hash-object --stdin-paths` 转换后再比较。
4. 没有外部内容：删除，并用 `git worktree remove --force --force <路径>` 只注销这一个登记（目录已移走时同样有效，已实测）。
5. 有外部内容：不覆盖地改名放回，保留登记，列出这些文件，退出码保持 git 的失败码。

这比原生 git 更保守：原生会直接删除。只在“创建失败且有外部文件”时有差别。不再调用 `git worktree prune`。

分支回滚使用 `git update-ref --stdin` 事务，带上本次写入的值作为预期旧值：

- 新建的分支：仅当仍指向本次写入的提交，且没有被其他工作区检出时删除，并移除本次新增的 `branch.<名>` 配置。
- `-B` 重置的分支：仅当仍指向本次写入的提交时恢复旧值。
- 用户指定的已有分支：本次没有修改它，回滚完全不碰。
- 预期值不符：保留对方的更新并提示。

### 10. 索引更新

`compact` 在 macOS 上会换 inode。去重后由 cowwt 自己更新索引，取代 `update-index --refresh`：

1. 按 git 协议独占创建 `index.lock`。已存在就放弃，下次 `git status` 会自行核对。
2. 只有交换前的 `FileId` 与索引条目匹配的文件才更新 stat。
3. 原字节就地改写 stat 字段并重算结尾校验和，保留全部扩展。
4. 拆分索引等无法就地改写的格式，改用 `git update-index --refresh`，并检查其退出状态。

Linux 与 Windows 原地去重不换 inode，不需要这一步。

### 11. `sched/`：并发、优先级与配额

- **自适应并发**。后台操作从 1 个工作线程起步，每 200 ms 比较一次吞吐，提升不足 20% 就退回上一档并停止加码。前台的 `add` 与 `compact --fast` 有足够任务时直接用满上限，短操作等不到逐步加码。上限为 `min(核数 / 2, 4)`；macOS 的克隆、改名类操作上限固定为 2，依据是上文实测；读取与比较内容仍可用满 4 个。
- **优先级**。`compact` 与热基线刷新默认以后台优先级运行：macOS `PRIO_DARWIN_BG`，Linux `nice 10` 加空闲 I/O 类，Windows `PROCESS_MODE_BACKGROUND_BEGIN`。`compact --fast` 使用普通优先级。持有 `index.lock` 期间恢复普通优先级。`add` 始终为前台。
- **跨进程配额**。`~/.cowwt/run/` 下用文件锁实现：每个卷同时只运行一个 `compact`；所有 cowwt 进程的工作线程合计不超过核数的一半；`compact` 在每批之间检查是否有 `add` 正在运行，有则暂停。前台操作的主线程全程占一个名额，串行部分也计入合计。名额已满时以单线程继续，不阻塞 `add`，同时请其他进程在 10 ms 内让出多余的线程。
- **减少重复工作**。`compact --all` 只扫描一次主工作区并在各目标间复用；`add` 只列一次工作区，候选比较合并为一个 git 进程（现状 6 个候选要启动 15 个 git 子进程）。
- **等待方式**。`hand_over` 过了登记阶段后直接阻塞等待子进程，由信号唤醒，不再每 5 ms 轮询。

### 12. 对外行为

| 项目 | 终态 |
| --- | --- |
| `compact` 输出 | 分别统计：新共享、原已共享、内容不同、使用中、不支持、冲突 |
| `compact` 退出码 | 0 正常（含跳过）；1 出错；3 有冲突文件进入保留区 |
| 单个文件失败 | 记录并继续，不再中断整个工作区 |
| `compact --dry-run` | 只报告将处理的数量与大小 |
| `cowwt recover list / restore / drop` | 查看、放回、删除保留区内容；`drop` 需要确认 |
| `cowwt doctor` | 增加：未收尾的日志、保留区内容、当前平台的去重协议 |
| 配置 | `verify = "stat" \| "content"`、`jobs`、`[copy_ignored] local_from` |

### 13. 保证与边界

| 操作 | 保证 | 边界 |
| --- | --- | --- |
| `add` | 任何通过写入、截断、改名对源做的并发修改，都不会以“干净”状态进入新工作区 | 正在用内存映射改写源文件的程序不会更新时间戳，git 自己也察觉不到；需要覆盖这种情况时使用 `verify = "content"` |
| `compact`，Linux | 内核保证比较与共享之间没有写入 | 无 |
| `compact`，Windows | 独占期间没有其他句柄 | 仅剩内存映射的写入者不占用共享模式；因为原地操作，写入不会丢到别的文件 |
| `compact`，macOS | 本用户进程的句柄与映射写入不会丢失；冲突双方都保留 | 普通权限看不到其他用户与 root 进程的句柄（实测 823 个进程中 225 个不可见）。这类进程持续写入工作区时，不应运行 `compact` |
| `compact`，macOS | 同上 | 从交换到换回之间，路径上短暂显示的是去重前的内容 |

### 14. 不做的事

- **不默认对每次克隆全量哈希**：3 万文件要多花约 1 秒 CPU，源身份复核加水位已能覆盖除内存映射外的情况。
- **不在 Linux、Windows 上保留替换式去重**：原地接口更安全，多一条路径只会多一类风险。
- **不做常驻守护进程**：配额与恢复用文件锁和日志即可完成，与“无感”的目标一致。
- **不要求 root 或额外授权**：会改变安装方式，也扩大了权限面。
- **不自动检查历史工作区的内容**：旧版本没有留下可用于判定的记录，自动“修复”会覆盖用户的改动。用户可用 `cowwt doctor --verify-content` 只读列出“索引认为干净、内容却不同”的文件。

---

## 二、完整交付清单

**`cowwt-core/src/fs/`**
- `id.rs`：`FileId` 三平台实现，取代 `stat.rs` 中用于判定的部分；`Stat` 只负责索引字段换算。
- `bulk.rs`：批量扫描；`tree.rs` 的 `scan_tree` 改用它。
- `rename.rs`：不覆盖改名、交换。
- `meta.rs`：扩展属性、ACL、标志、创建时间的复制与核对。
- `holders.rs`（macOS）：一次性枚举本用户进程的句柄与内存映射。
- 克隆接口增加“从已打开的句柄克隆”；`clone_tree`、`copy_tree` 只写暂存区，删除其中的失败清理。

**`cowwt-core/src/evidence/`**
- `rules.rs` 规则指纹与属性分类；`verify.rs` `attributes.rs` 写出私有属性文件；`verify.rs` 四种核对方式；`store.rs` 核对与去重记录，带版本号和校验和，原子替换。

**`cowwt-core/src/txn/`**
- `mod.rs` 事务接口；`journal.rs` 日志与崩溃恢复；`recovered.rs` 保留区；`refs.rs` 引用条件更新。

**`cowwt-core/src/share/`**
- `linux.rs`、`windows.rs`、`macos.rs` 三种协议；`mod.rs` 统一结果类型与统计。

**`cowwt-core/src/sched/`**
- `governor.rs` 自适应并发；`priority.rs` 优先级；`quota.rs` 跨进程配额。删除 `fs::pool()` 的固定 8 线程池。

**`cowwt-core/src/git/`**
- `index.rs`：删除 `matches_clone`；增加就地改写 stat 的接口。
- `tracked.rs`：扫描保留完整 `FileId`；`place` 改为“克隆到暂存区、复核、安装、登记”。
- `donor.rs`：候选比较合并为一次 `diff-tree --stdin`；本地配置文件独立选源。

**`cowwt-core/src/ops/`**
- `add.rs`：按新流程重写；删除 `clear_worktree`。
- `rollback.rs`：基于 `txn` 的目录与分支回滚。
- `populate.rs`：缓存在暂存区完成重定位后安装；删除错误分支里的 `remove_any`。
- `compact.rs`：只保留配对与编排，文件操作移交 `share`。
- `baseline.rs`、`fill.rs`、`remove.rs`：接入 `txn` 与 `sched`；热基线不再包含单个文件。
- `recover.rs`：保留区与未收尾日志。

**`cowwt-core/src/relocate/`**
- `Cache` 拆分“当前位置”与“最终位置”；所有规则随之调整。

**`cowwt-cli`**
- `compact` 的 `--fast`、`--dry-run`、新统计与退出码；`add --verify`；`recover` 子命令；`doctor` 增项与 `--verify-content`。全部提示提供中英文。

**配置与旧数据**
- `config.rs` 与 `docs/cowwt.example.toml` 增加 `verify`、`jobs`、`local_from`。
- 旧版热基线缺少新的格式标记时视为不存在，下次刷新时重建并清理旧代。

**文档与发布**
- `docs/architecture.md`、`architecture.en.md`：更新流程图、不变量、代码结构、保证与边界。
- `README.md`、`README.en.md`：更新 `compact` 的使用条件、`.env` 的来源、`recover` 用法。
- `CHANGELOG.md` 写明三处行为变化：`.env` 来源、创建失败时可能保留目录、`compact` 退出码。`release.sh` 把“未发布”一节改成版本号，`release.yml` 把它放进 GitHub Release。
- `ci.yml` 启用 `checkpoints` 特性运行 clippy 与全部测试；`release.yml` 检查每个发布产物不含暂停点。

**测试设施**
- `checkpoints` 编译特性：在扫描后、克隆后、安装前后、交换前后、判定前、写索引前提供暂停点，由测试进程控制。发布构建不包含。
- `tests/concurrency.rs`、`tests/crash.rs`、`tests/metadata.rs`；`clippy.toml` 的 `disallowed-methods`。

### 实施前置条件

- Linux 与 Windows 的去重协议未在本机实测，以 CI 中现有的 Btrfs、XFS、ReFS 任务通过为准。

---

## 三、整体验收标准

### 自动化检查

**新建工作区**

| 场景 | 期望 |
| --- | --- |
| 扫描后分别以原子替换、原地写入修改源，保持大小与 mtime；普通与 `--strict` 各一遍 | 新工作区逐字节等于目标提交 |
| 索引不含纳秒，同一秒内修改源 | 同上 |
| 以内存映射修改源，`verify = "content"` | 同上 |
| 克隆前外部程序创建同名目录和文件 | 外部的未跟踪文件保留，工作区完整 |
| 安装缓存前外部程序创建 `node_modules` 或 `.env` | 外部内容保留，有提示 |
| 源的缓存在克隆期间持续变化 | 不带入该缓存，有提示 |
| 检出失败、Ctrl+C，各分有无外部文件 | 无外部文件时完全清理；有则保留并列出 |
| 回滚期间分支被其他进程更新，分新建、`-B`、已有三种 | 对方的更新保留 |
| 回滚时另一个工作区所在磁盘不可达 | 它的登记仍在 |
| 切换 `core.autocrlf`、`core.eol`、增删过滤器后创建 | 与原生 `git worktree add` 逐字节一致 |
| LFS 文件已下载、仅有指针两种情况 | 与原生一致，核对过程不访问网络 |
| 主工作区与缓存更多的工作区各有 `.env` | 取主工作区的；缓存仍取自后者 |

**去重**

| 场景 | 期望 |
| --- | --- |
| 比较期间替换或原地修改源 | 目标内容不变 |
| 在交换前后各暂停点原子保存、原地写入、删除、改权限 | 用户的最后一次操作在路径上可见，或出现在保留区并返回 3 |
| 目标被写句柄持有，去重后继续写入并 fsync | 写入在原路径可见 |
| 目标仅被可写内存映射持有 | 同上 |
| 目标带扩展属性、ACL、标志、特殊权限、创建时间 | 去重后全部不变，数据块仍共享 |
| 两端扩展属性不同 | 各自保持 |
| 目标为硬链接 | macOS 跳过；Linux、Windows 链接关系不变 |
| 一个文件无法处理 | 其余文件正常完成 |
| 去重后修改任意一端 | 另一端不变 |
| 去重后执行 `git status` | 结果与去重前一致，索引扩展保留 |

**崩溃恢复**：在每个暂停点用 `SIGKILL` 终止进程，再次运行后没有内容丢失、没有残留暂存区，日志清空。

**CPU**（与现状在同一台机器、同一数据集上对比，取 5 次中位数）

| 场景 | 期望 |
| --- | --- |
| `compact` 首次，5,000 个约 15 KB 的文件，`--fast` | CPU 时间不超过现状的 70%，墙钟不慢于现状 |
| `compact` 再次，4 万文件全部已共享 | CPU 时间不超过现状的 20% |
| `compact --all`，6 个工作区全部已共享 | 主工作区只扫描一次，CPU 时间不超过现状的 20% |
| `add`，3 万文件，证据已就绪 | 墙钟不超过现状的 110%，且快于原生 git |
| `add`，6 个候选源 | git 子进程不超过 10 个 |
| 4 个 `add` 与 1 个 `compact` 同时运行 | cowwt 工作线程合计不超过核数一半；`add` 期间 `compact` 暂停 |

**通用**：现有测试全部通过；macOS（APFS、HFS+）、Linux（Btrfs、XFS、ext4）、Windows（ReFS、NTFS）全部运行；`cargo clippy -D warnings` 通过，`ops/` 与 `relocate/` 中没有禁用方法的例外，`git/` 中只有两处（清理私有的临时索引、按 git 协议用 `index.lock` 替换索引）；发布产物中不含暂停点。

### 手工验收场景

1. 用编辑器打开目标工作区的文件，运行 `compact`，继续编辑并保存。磁盘内容与编辑器一致。
2. 开发服务器运行时对其工作区执行 `compact`。服务不中断，热更新仍有效，使用中的文件计入“使用中”。
3. 主工作区正在构建和编辑时，连续创建 20 个工作区。逐一与目标提交做全文件比较，没有差异。
4. 对包含数百个工作区的仓库执行 `compact --all`。前台编辑与编译没有明显卡顿，活动监视器中 cowwt 主要占用能效核心。
5. 执行 `compact` 途中强制退出终端，再运行 `cowwt doctor`。能看到并完成收尾，工作区内容完整。
6. 制造一次冲突，用 `cowwt recover list` 找到保留的文件并放回。
