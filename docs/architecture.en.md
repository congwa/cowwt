# Architecture

[简体中文](architecture.md) | **English**

## Core principle

Copy-on-write is only an accelerator; git always has the final say on correctness. cowwt never decides for itself what a new worktree should contain. It only puts files it has checked in place ahead of time and leaves the rest to git.

Every write follows four rules:

1. **Evidence before trust**. Content is recorded in the git index only after it has been checked. A file's times and size can show that nothing changed since the check, not that the content is right.
2. **Prepare in private, install without overwriting**. Content is finished in a staging area, then moved in with a rename that fails if the target exists. On failure, only the staging area is discarded.
3. **Move out of the path, then judge, then delete**. Anything that cannot be shown to be safe to delete is put back or kept.
4. **Pay only for what is needed**. Unchanged content is not read again, and background work gives way to foreground work.

## Five steps

Which caches to use depends entirely on the current state of things. Code that decides while it reads the disk cannot be tested exhaustively, so creating a worktree, filling in caches, handing them over and updating the warm baseline all follow the same path: collect the state into one table of facts, let a pure function decide, then act.

```text
Observe ──► Decide ──► Capture ──► Compose ──► Commit
 facts       a plan     one copy    a prepared   installed or
   ▲          │  ▲         │        directory    switched to
   └─ look ───┘  └─ news ──┘
     closer
```

| Step | What it does | What it must not do |
| --- | --- | --- |
| Observe (`facts/`) | Finds out the state of each source, each cache and each place in the target | Clone content, make choices |
| Decide (`cowwt-decide`) | Picks a source, or names the ones that need a closer look, and says why the others lost | Any I/O, starting processes, reading the clock |
| Capture (`capture/`) | Makes one immutable copy of one source | Judge whether it was the right choice |
| Compose (`compose/`) | Lets git write the remaining files in a private directory and corrects absolute paths in caches | Read the source |
| Commit (`commit/`, `txn/`) | Installs into the new worktree, or switches to a new generation of the warm baseline | Pick another source |

| Command | The copy comes from | It is committed to |
| --- | --- | --- |
| `add` | A worktree or the warm baseline | The new worktree |
| `fill` (the hook after a git checkout) | A worktree or the warm baseline, caches only | The worktree git checked out |
| The hand-over in `remove` | The worktree being removed | A new generation of the warm baseline |
| `baseline refresh` | A worktree or the current warm baseline | A new generation of the warm baseline |
| `baseline status` | Nothing is captured; it shows the decision and the reasons | Nothing |

`cowwt-decide` is declared `no_std`, so code that does I/O, starts processes or reads the clock does not compile there. The decision function and the judgements of the concurrency protocol are covered by exhaustive tests, which share their code with the program.

### Observe

A cache is in one of six states: missing, empty, has content (not looked at closely yet), incomplete (dependencies that were not fully installed, were modified afterwards, or cannot be confirmed), changing (changed within the last 10 seconds, or a build tool holds its lock) or intact. All worktrees get a quick look first, and the decision function then names the few that need a closer one, so a suitable source is never missed however many worktrees there are.

- **The time of the last change is kept per cache.** It is the latest modification time of the cache directory and two levels of subdirectories, plus `site-packages` for Python virtual environments. For `node_modules` it is one level only: opening every one of a thousand packages would slow creation down with each additional worktree. If the modification time of `node_modules` itself has not changed since it was brought along, no package was added, removed or replaced, and even the first level is not looked at one by one. `.cache`, `cache`, `.vite`, `.vite-temp` and `.tmp` are rewritten by tools all the time and do not count; neither do hidden directories in `node_modules` that no package manager created, such as `.prisma`. When a cache is brought along, its time in the source is recorded in `cowwt-filled` in the registration directory; otherwise every cloned directory would look like the newest.
- **For caches with a lock file, what counts first is which lock file they were installed from.** A time says when something was installed, not what: after `npm ci` on an older commit, the old dependencies have the latest time. A cache matches only if the path and content of its lock files equal those in the target commit; line endings converted by git do not matter. For `node_modules`, the package manager's marker tells which lock file was used. `target` and `.venv` have no marker, so a lock file newer than their last change counts as unknown. The lock files are recorded when a cache is brought along, and the record holds as long as the cache does not change.
- **One function answers whether a cache fits the target.** Caches that are not ignored, whose place is taken, whose parent directory is a link or a file, that belong to a submodule, or whose parent directory is not part of the checkout are left out, and nothing else is affected.
- **Whether `node_modules` is fully installed, and what is in it, is answered by the package manager's marker**, not guessed from times. Markers are written in the last step. npm's `.package-lock.json` lists every installed package and is compared with the lock file entry by entry. pnpm's `.modules.yaml` does not exist during an install, and `.pnpm/lock.yaml` next to it is a copy of the lock file that was used, compared line by line. Yarn 1's `.yarn-integrity` records every entry of the lock file. Without a marker, the cache is incomplete. So it is with a package directory newer than the marker (by more than 0.01 seconds, the same rule npm uses), with one exception: the directory itself was there before, and something written at that very moment is still in it. Then a tool has only added files of its own, such as the programs that Prisma and Electron download, or `.vite`. A replaced package is a new directory altogether, and a deletion leaves nothing that fits the time. On file systems that do not record when a directory was created, the two cannot be told apart, and every change counts. Packages listed in the lock file are also checked one by one: all of them for npm, those that are always installed for Yarn 1, and the direct dependencies of each project for pnpm. bun writes no marker, and Yarn 2 and later write theirs before running install scripts; neither can be confirmed, so their `node_modules` is not brought along. Packages copied from a local directory (`file:` and `injected` in pnpm, `install-links` in npm, `file:` in Yarn 1) hold whatever that directory contained at install time. The lock file does not record it, so they cannot be confirmed either; links to such a directory are fine.

### Decide

Caches that are incomplete are never brought along, and neither are those whose lock file exists in the target commit but is not the one they were installed from. They do not take part in the comparison either: a missing cache is simply generated again, while a wrong version or a few missing packages go unnoticed.

Sources are then compared by the number of caches that match the lock files (changing ones count too), the number of intact ones, the number of changing ones, the difference in source files and the times of the last change, in that order; if all are equal, the warm baseline wins. Worktrees being removed do not take part. Matching comes first: right after an install, or while a dev server is writing `.next`, the main worktree does not lose to a warm baseline with old dependencies.

If the capture turns out differently from what was observed (the source was removed, a cache is being written, something does not fit the target), the result goes back into the facts and the decision is made again. Another source is used if it is sure to bring more caches that match the lock files, or as many of those and more in total; caches that are changing are not sure and do not count. There are at most two captures, the better copy by the same measure is used, and the result is never worse than the first. Caches found only after a capture are not on the list of the earlier copy and count as not brought.

The several `node_modules` directories of one install (a monorepo) go together or not at all, also when composing, installing and building the warm baseline: with one of them missing, the packages in it would silently resolve to another version in a parent directory. Before the first is installed, all of them are checked to fit. The outermost goes in last, so if installing stops halfway, a package is not found rather than replaced by another version. A package that does not exist in the target does not count as missing: no source files there would use it.

### Capture

The order is fixed: **list → caches → check them all together → source files, checking identities → confirm**. Git writes the remaining files last.

Build tools rely on modification times to tell what is up to date. With this order, build output that is brought along is never newer than a source file whose content differs: source files from the copy did not change during the whole capture, and those written by git are newer than all of it. Caches depend on each other too (`.next` is built from `node_modules`), so they are checked together after all of them have been cloned, not one by one.

A cache that differs between the two scans is left out; if no other source has it, it is cloned and checked once more. If only `.cache`, `cache`, `.vite`, `.vite-temp` or `.tmp` changed, only those directories are dropped. Finally, cowwt confirms that the source is still the same one and is not being removed. If not, all caches are given up, while source files, whose content was checked one by one, are kept. After that nothing that happens to the source affects the copy, which is why removing a worktree does not wait for commands that are reading it.

When `fill` runs, git has already written the source files, so a cache that has any file not older than the registration is left out. If all such files are in the constantly rewritten directories above, only those directories are dropped.

## Creation flow

```text
git worktree add <args>
  │  Parse arguments: anything unrecognized is passed to git unchanged
  ▼
git worktree add --no-checkout <args>      git handles branches, validation and errors
  ▼
Observe and decide: pick a source
  ▼
Capture into a private directory next to the target: caches first,
then the source files whose content equals the target commit
  ▼
Run git read-tree in that directory         Fill in the differences without touching any ref
  ▼
Drop caches the target does not ignore      Capture once more if another source
and correct absolute paths                  can bring more
  ▼
Confirm the target was not moved, replaced or used
  ▼
Run custom filters, if any,                 Everything can be undone before this point;
one by one in index order                   nothing is rolled back after it
  ▼
Install source files, write the index and install caches, never overwriting
  ▼
post-checkout hook                          Arguments, environment and exit code match plain git
```

If cloning the source files fails, the private directory is emptied and git checks everything out from scratch. If the parent directory is not writable and no private directory can be created, git checks out directly into the target without overwriting files that were there before it started.

**No ref is written after registration.** Someone may already have committed in the new worktree, and `git reset` would move the branch back to the commit creation started from. So the checkout uses `git read-tree` with that commit given explicitly; the branch, `HEAD` and the reflog are written only once, by git, during registration.

**Custom filters run in the target directory and see the same files as in a plain checkout.** A filter can read other files in any way, such as through a wildcard or a script, and its command does not reveal what it depends on. So the files that come before it in the index are installed first, then that one filter runs, and so on; `index.lock` is held meanwhile, as in a plain checkout. The identity of every file installed early is recorded, along with a digest of its content if it was only just written, so a cancelled or failed run can still be undone completely, while files someone has changed are recognized and kept. Standard Git LFS does not depend on its directory and is checked out in the private directory as usual.

**Only the directory this run created is written to.** Others may reuse the path or the name while a worktree is being created. If the target is nested in the main worktree and gets moved away, looking upwards from the old path even finds the main repository. So the target directory is opened right after registration, and a random marker is left in `.git/worktrees/<name>` until creation ends. Before writing the marker, cowwt confirms that this registration points back to the directory: `.git` may just have been changed to point to another worktree. If that cannot be confirmed, no registration is removed. From then on, writes go through the open directory and git commands are given the registration directory explicitly; nothing is looked up by path again. If the directory is moved or replaced, if its `.git` now points to another repository, or if someone has already staged, committed or changed the worktree config in it, writing stops and everything is left in place.

Whether caches and `.env` are ignored is checked right before each item is installed, using the ignore files present in the target at that moment. Anything no longer ignored is not brought along. If another commit has been checked out, nothing more is installed. The commit is checked once more right before post-checkout runs; if it has changed, the hook is not run, so it never receives an outdated commit ID.

During installation, directories with the same name are merged; files with the same name are left as they are and reported. Changes made after installation are never overwritten, and `git status` shows them.

If the checkout fails or an interrupt arrives before installation starts, the target should contain only `.git` and the files installed early for filters, and the registration should have no index. Rolling back relies on that:

| Situation | Action |
| --- | --- |
| The marker does not match: the path now holds someone else's worktree | Touch nothing |
| The directory has any other file, a file installed early was changed, or someone staged, committed, switched branches or changed the worktree config in it | Keep the directory, registration and index, and list the evidence |
| Anything else | Delete the directory and unregister it by its marker |

The branch is kept, as plain git does: someone may have just saved commits on a branch of the same name, and nothing proves that it belongs only to this run. If the target directory already existed, the same empty directory is left behind.

If an interrupt arrives after installation has started, installation finishes and the worktree is kept; the hook is skipped and the exit code is 130.

If the process is killed, its journal stays in `.git/cowwt/journal`. The next worktree command finishes the cleanup from it. If the journal, the staging area or the marker in it cannot be read because of permissions or I/O errors, nothing is cleaned up and no permissions are changed: everything is kept, and the unreadable file is named, until the problem is fixed. Every journal record has a checksum; if the journal is damaged or incomplete, nothing is deleted either, and the locations of the journal and the staging area are reported.

## Sharing after the fact

`compact` makes existing worktrees share identical content. The three platforms offer different primitives, so the method differs:

| Platform | Method |
| --- | --- |
| Linux | `FIDEDUPERANGE`: the kernel locks both files, compares them and shares in place |
| Windows ReFS | Opens the target exclusively, compares, then shares in place with block cloning; skips files other programs have open |
| macOS | Prepares a replacement in the staging area and swaps it with the original, then checks who still has the old file open; swaps back if it is in use or has changed |

Files whose owner cannot be determined go to `.git/cowwt/recovered`. Use `cowwt recover` to view them or put them back; cowwt never deletes them on its own. If a directory in there cannot be read, or the original location is unknown, putting files back moves nothing; fix the problem and try again. Links are not followed when files are put back, so they always stay inside the original worktree. If a directory above the worktree has been replaced by a link, nothing is put back and the files stay where they are.

On macOS, the git index must be updated for files that were swapped. Before that, the new content is checked once more, and cowwt waits until the second of its last change has passed: common builds of git compare times by the second, so updating too early would hide edits made within that second.

## Mutual exclusion

Operations that change worktrees or cowwt state hold `.git/cowwt.lock` in shared mode; `cowwt uninstall` holds it exclusively while it cleans a repository. During an operation, the staging area may hold the only copy of a file. So if an operation is running, or one could not be finished, `uninstall` leaves that repository alone, explains why and exits with 1.

## Warm baseline

The warm baseline is simply a stored copy: it comes from one source and never changes once it is built.

```text
.git/cowwt/
├── baseline.json            The current generation, its caches, when each last changed and the lock files it was installed from
├── baseline.lock            Excludes rebuilds from each other, nothing else
└── baseline/
    ├── <id>/{tree,index}    Immutable
    └── <id>.pin             Held in shared mode by readers and by the command building it;
                             a generation is deleted only by whoever holds it exclusively
```

- **Updating**: the new generation is built alongside, then `baseline.json` is replaced atomically. Meanwhile new worktrees keep reading the current generation without waiting.
- **It only gets better**: a source must have every cache of the baseline that is still valid (one that does not match the lock files of the default branch no longer is), complete and matching the lock files; unless more of them match than before, none may be older. Otherwise the automatic hand-over keeps the current generation, `remove --warm` reports an error and keeps the worktree, and `baseline refresh` uses the current baseline itself as the source, so that only the source files catch up with the default branch.
- **The default branch is the remote one**, unless the local one already contains it, that is, after a merge that has not been pushed yet.
- **Your choice**: `baseline refresh --from` goes by the worktree you name. Caches may be lost or become older, and are listed.
- **Cleanup**: old generations that nobody reads and no mount uses are deleted after a rebuild and when `remove`, `prune` or `compact` starts. What a killed rebuild leaves behind is cleaned up the same way.
- **Visible reasons**: `baseline status` lists which caches each source lacks, which are older or do not match the lock files, and what to do about it.

Removing a worktree hands its caches over first. It is still intact meanwhile, and other commands can keep using it. Before git starts deleting, `cowwt-removing.<random suffix>` is created in `.git/worktrees/<name>/`; a worktree that has one is no longer used as a source. The marker disappears together with the registration. If git refuses the removal, the command deletes its own marker; if the removal is killed halfway, the marker stays until the worktree is removed again. The automatic hand-over does not queue behind another rebuild: it is skipped while one is running. `remove --warm`, `baseline refresh` and `clear` wait.

## Invariants

1. **Source equivalence**. The files of a new worktree and its `git status` match a plain `git worktree add`. The first time each state of a file is used, its content is read and checked against the git object. The result is stored in `.git/cowwt/evidence` by path, object and file identity. The identity covers device, inode, size, permissions, mtime and ctime; if any of them changes, the file is checked again, and it must be exactly the same before and after cloning. Everything is checked again when settings that affect checkout change, such as line endings or filters. A relative `core.attributesFile` is resolved against the new worktree, as git does. If any `.gitattributes` differs between the source's index (including staged but uncommitted changes) and the target commit, git checks out the whole corresponding subtree. When `core.symlinks` is off, git checks out symbolic links as well.
2. **No user content is lost**. Whatever fails, is interrupted or runs at the same time, content you wrote is still in place or among the kept files.
3. **Single source**. All cache directories of a worktree or of a baseline generation come from one copy. Each source file either comes from that copy too, or is written by git after those caches. Composing accepts only one copy, so caches from different sources cannot be mixed, and modification times are never adjusted to make up for it. Single files such as `.env` describe an environment rather than a build, so they come from the main worktree by default; `local_from` changes this. Inside a hook the current directory is already the new worktree, so cowwt walks up the parent processes to find where git was run. Windows does not offer this; cowwt says so and uses the main worktree.
4. **The warm baseline never gets worse**. Unless you name a source or clear it, an update never loses a cache that is still valid and never replaces one that matches the lock files with one that does not; unless more of them match than before, it never replaces one with an older one either. Incomplete dependencies never enter the baseline.
5. **Creating never waits**. Creating a worktree does not wait for a rebuild of the warm baseline or for the removal of a worktree.
6. **Problems stay isolated**. A problem with one file, directory or cache affects only that one. Scans report what cannot be read, is on another volume, or is a socket, pipe and so on as gaps, and callers have to say what to do with them. An untracked mount point does not get in the way of checking source files; caches that cowwt itself has overlaid are copied as usual when the warm baseline is updated, although they are on another volume. When commits are compared, one that cannot be read only ranks its own source last.
7. **Copies are clean**. A copy made by cowwt can always be renamed, changed and deleted: all cloning and copying goes through `fs/replica.rs`, and copies are never locked or append-only.

The implementation also follows these rules:

- **Same-volume operations**. Temporary files are created next to the target directory or inside `.git/cowwt`, never in the system temporary directory.
- **Index takeover**. Supports v2, v3 and v4, with SHA-1 and SHA-256. Split indexes and sparse directory indexes are first converted by git on a temporary copy; the source's index is not modified.
- **Path relocation**. Absolute paths in caches are changed to the new worktree. A cache that cannot be relocated is discarded entirely, because it could end up modifying the source directory.
- **Locking has three outcomes**: taken, busy, or cannot be opened. If a lock cannot be opened, operations that only affect speed give up the speed-up and finish normally. For those that delete content or change shared state, cowwt stops its own part and says why; the git command you ran still goes ahead.
- **Registering a worktree is locked**. Git itself takes no lock there, so when several worktrees are created at once, one process can fail on a registration another has only half written. Creations handed over to git unchanged also hold the lock while registering and release it right after. A removal first waits for registrations in progress, but holds no lock while deleting. A command waits at most 10 seconds in total, after which it proceeds the way plain git would.
- **No network for its own sake**. In a partial clone, cowwt's own queries treat objects that are not there as missing instead of downloading them. Git fetches them on demand only when it checks out the worktree you asked for, or when you run `baseline refresh` or `remove --warm` yourself.
- **Clean output**. stdout matches plain git; messages go only to stderr. Reasons that do not affect the correctness of the result are shown only with `COWWT_VERBOSE=1`.
- **Restrained resource use**. All cowwt processes together use at most half of the cores for worker threads. `compact` and `baseline refresh` run at background priority (the hand-over while removing a worktree runs at normal priority, because the user is waiting for that command), only one `compact` runs per volume, and it pauses while a worktree is being created.

## Guarantees and limits

| Operation | Guarantee | Limit |
| --- | --- | --- |
| Creating a worktree | Changes made to the source by writing, truncating or renaming during creation never enter the new worktree marked as clean | On macOS, source files that a program of the current user has mapped writable are not trusted and are checked out by git. On other platforms, and for processes of other users and root, writes through a memory map do not update timestamps and git cannot see them either; use `cowwt add --verify` or `verify = "content"` to cover them. Within one second of creation, an edit that keeps the size and restores the mtime is invisible to a git that compares times by the second. When git checks out directly, files that appear at the same paths during the checkout are overwritten, as with plain git |
| `compact`, Linux | No write can happen between comparing and sharing | None |
| `compact`, Windows | No other program has the target open while it is processed | Programs with an existing memory map are not kept out; since the operation is in place, their writes do not go to a different file |
| `compact`, macOS | Files that the current user's programs have open or mapped (even read-only; watchers that only receive change events excepted) are never replaced, so writes are not lost; when a file is opened and written only after the check, both versions are kept | The files opened by processes of other users and root cannot be listed. While a process started with `sudo` is running (it has a terminal, or one of its ancestors belongs to the current user), everything is skipped (set `COWWT_IGNORE_UNLISTED=1` once you are sure they do not touch the worktree); while another logged-in user has processes, files that others can write to are skipped (judged by permission bits, owner and ACL). Skipped files are only counted as "in use", with no further message, and are handled by a later run. Root background processes that detached from the terminal cannot be told apart, so do not run it while they keep writing; inside a sandbox that does not allow looking at other processes everything is skipped, and a compact that was killed is finished only outside it; for a file opened only after the check, the path briefly holds a replacement with the same content between the swap and the swap back |
| The source is removed while a worktree is being created | Incomplete content is never brought along | Deletions that bypass cowwt leave no marker, for example plain git run by its absolute path, `rm -rf`, or deleting in Finder or File Explorer. Changes during the capture are still noticed, but a worktree left incomplete by a deletion that stopped halfway cannot be told apart |
| Updating the warm baseline | No cache that is still valid is lost, and a `node_modules` that is not fully installed or lacks a few packages never takes its place | A cache the project no longer uses but still ignores keeps other, newer caches out. So does one cache that is older than the baseline's in a worktree that does not bring more caches matching the lock files. In both cases, follow the advice of `baseline status`. An automatic hand-over spends at most 10 seconds writing source files and does not use the network; if that is not enough, the current baseline is kept |
| Dependencies match the lock files | `node_modules` is complete and holds exactly what the lock file of the target commit asks for; anything uncertain is left out | Only packages being added, removed or replaced are noticed, not the files inside them: overwriting an existing file in a package cannot be seen, just as package managers themselves do not see it. With bun and Yarn 2 or later, which leave no conclusive marker, in projects whose own scripts add or remove packages after the install, and when another tool has reformatted pnpm's lock file, every new worktree has to install once. After you delete `.vite` or `.cache` from a `node_modules` installed by pnpm or Yarn 1, it is not brought along until the next install. If several branches upgrade different dependencies, none matches after merging, and a new worktree has to install once. `target` and `.venv` have no marker and can only be judged by time: a build or install that stopped halfway cannot be told apart, and a lock file rewritten with the same content is wrongly taken not to match. Caches without a lock file are compared by time only, so one generated later on an older commit is taken to be newer |
| Dependencies that depend on files of the repository | `node_modules` is left out if the `*.patch` files of the target commit are not those present at install time, or if the schema next to a generated Prisma client equals none in the target commit. `.venv` is left out if it holds packages copied from a local directory, if an editable install needs build output in the repository that is not tracked (`.so`, `.pyd` or the build directory of meson-python), or if its activation script names another environment | Patches added or changed after the install are accepted only after the next install; a patch that was never committed and then deleted altogether is not noticed. With a Prisma schema split into several files, the generated copy equals none of them and the cache is left out. Whatever else a project rewrites or generates inside `node_modules` cannot be known and is brought along as it is |
| Single source | Source files and cache directories belong together | Build output that was already outdated in the source worktree is brought along as it is |
| `fill` brings caches along | Build output is never newer than the source files | A cache with a file whose modification time is in the future is left out; `COWWT_VERBOSE=1` shows the reason |
| The source is being written to | A half-written cache is never brought along | If no other source has that cache, the new worktree goes without it |

## Three layers of integration

| Layer | Covers | Result |
| --- | --- | --- |
| `git` shim | Every tool that calls git through `PATH` | Copy-on-write for both source files and caches |
| Config-based `post-checkout` hook | Tools that call git by a fixed path | Normal checkout for source files, copy-on-write for caches |
| `cowwt compact` | Clients that do not run hooks, and worktrees created earlier | Sharing after the fact |

The shim and `cowwt` are the same program, which tells its roles apart by the name it was called with. On Unix the shim is a symbolic link: it follows program upgrades automatically, and if the program is deleted, the shell skips the dead link and finds the real git.

With an npm install, the program lives in `node_modules` and disappears when you switch Node versions. `setup` therefore keeps an independent copy at `~/.cowwt/bin/git-cow`, points the shim at it, and records where it came from in `~/.cowwt/npm.json`. Each time cowwt handles `git worktree` or you run `cowwt`, it compares versions. After an upgrade, it first checks that the new program runs and then replaces the copy atomically. Other git commands skip this check.

The shim recognizes only `worktree add / remove / prune` written directly on the command line. Commands triggered through a git alias are expanded inside the git process and are covered by the second layer.

## Cache relocation

| Cache | Handling |
| --- | --- |
| Python virtual environments | Shebangs, activation scripts, `.pth`, `direct_url.json`, `RECORD`, loaders of editable installs, Windows launchers |
| Cargo `target` | Rewrites dep-info. For units that would make a program use the source worktree, the fingerprint is deleted to trigger a rebuild, and the programs and dynamic libraries concerned are deleted too; all other units stay fresh. These are units that read the source worktree's path at compile time (for example through `env!("CARGO_MANIFEST_DIR")`); units with a constant into which a procedural macro wrote that path, which only the build output shows (paths in debug information do not count; builds with link-time optimization hold only bitcode, which does not show it, so all units of the workspace itself are rebuilt); and, on macOS, programs and libraries whose dynamic libraries are recorded as being in the source worktree. If the source has files that are not brought along, the build scripts of the workspace itself run again too, because they may have generated files next to the source code |
| `node_modules` | `.bin` scripts and state files of package managers; relative paths in the scripts that start from their own directory and leave the worktree; incremental records of TypeScript (`tsbuildinfo`) are deleted, because they say that the output has been written while the output directory was not brought along |
| `.next` of Next.js | `BUILD_ID` is deleted from the copy: `next start` only looks for it and does not check that the build came from the present source files and environment variables. The other caches stay, and `next build` creates it again |
| Any cache | Absolute symbolic links and Windows junctions into the source worktree; relative links that leave the worktree keep pointing to the same place, such as the global virtual store of pnpm |

The source worktree can be spelled in several ways: when a project is entered through a link, or typed in another case than on disk, tools record that spelling. While capturing, cowwt looks for spellings of the same directory in links, launchers, activation scripts and dep-info, and corrects them all. It does not look at network volumes while doing so, because a server that does not answer would make it wait forever. On Windows only the real path and the one registered with git are recognized. Single files such as `.env` that are links are corrected by the same rules.

Debug information of programs still names the source worktree. This does not affect how they run, but once `target` of the source worktree is deleted, backtraces may lack line numbers for the parts that were not recompiled.

Rewritten files keep their original mtime. A `target` that is being built (cargo holds its lock) is not brought along.

To support another ecosystem, implement `Relocator` and register it in `RELOCATORS`.

## Code layout

```text
crates/
├── cowwt-git-shim/    No dependencies: argument scanning, locating the real git, exec
├── cowwt-decide/      no_std: types of facts, ranking and conditions, deciding again, judgements of the concurrency protocol
├── cowwt-core/
│   ├── ops/           add, rollback, fill, remove, baseline, compact, recover, stats; they only chain the five steps
│   ├── facts/         Observe: sources, states of caches, times, lock files, the target and what fits
│   ├── capture/       Capture: listing, caches, source files, confirming, holding a baseline generation
│   ├── compose/       Compose: placing source files, letting git write the rest, correcting paths
│   ├── commit/        Commit: installing into a worktree, switching and cleaning up the warm baseline
│   ├── fs/            Copies, scans and gaps, clone engines for three platforms, file identity, non-overwriting rename, metadata, overlay mounts
│   ├── evidence/      Content checks and their records
│   ├── txn/           Staging, installing, moving out, journal, kept files, ownership of registrations, removal markers, exclusion with uninstall
│   ├── share/         Sharing after the fact on three platforms
│   ├── sched/         Concurrency, priority, cross-process quota
│   ├── git/           Command wrapper, argument parsing, index, checking source files, filters, hooks
│   ├── relocate/      Relocation rules for each kind of cache
│   ├── pattern.rs     Cache path matching
│   ├── config.rs      Configuration merging
│   ├── lock.rs        Cross-process file locks with three outcomes
│   ├── repos.rs       List of repositories that use cowwt
│   ├── origin.rs      Finds the directory of the git command that triggered a hook
│   └── interrupt.rs   Signal handling
└── cowwt-cli/         Command line, setup / uninstall, doctor, tool hook protocols
```

Primitives such as delete and rename may be used only in the low-level modules. Clippy rejects direct calls from `ops/` and `relocate/`. Only `fs/replica.rs` may use `std::fs::copy`, and only `facts/`, `capture/` and `commit/` can reach the directories of the warm baseline (see `crates/cowwt-core/clippy.toml`).

The `checkpoints` feature adds pause points between key steps for the concurrency, crash and sequence tests. Release builds do not contain them.

`crates/cowwt-cli/tests/model.rs` runs sequences of operations on real repositories and checks every invariant after each step. On failure it prints the seed and the shortest failing sequence, which `COWWT_MODEL_REPLAY` replays.

## What it deliberately does not do

- **No mixing of caches from several sources**: there is no way to tell whether a given cache depends on the modification times of source files, so mixing would mean changing those times.
- **No reliance on cloning a directory atomically**: on macOS, `clonefile` on a directory may behave like a snapshot, but the manual advises against using it that way, and Linux and Windows have no equivalent.
- **No choice between several generations of the warm baseline**: old ones would keep occupying disk blocks. They exist only briefly, while still being read or mounted.
- **No judging whether the content of a cache is complete**: a few missing packages may have been deleted on purpose, and a general rule would only guess wrong.
- **No expiry of the warm baseline by age**: "the project no longer uses it" cannot be told apart from "only the baseline still has it".
- **No permanent background process**: file locks and markers in the registration directory are enough.
- **No hard links on NTFS**: several worktrees would share one file, and a write in any of them would corrupt the others.
- **No overlay mounts for source files**: mounts disappear after a reboot, and the source files would look as if they had all been deleted. Overlays are used only for caches that can be regenerated.
- **No Windows Projected File System**: it needs an administrator to enable a system component and a permanent background process, which contradicts the goal of being unnoticeable.
- **No full check of cloned content by default**: it costs about one extra second of CPU time for 30,000 files, and the identity check already covers everything except memory maps.
- **No automatic check of worktrees created by older versions**: there are no records to judge by, and an automatic repair would overwrite your changes. `cowwt doctor --verify-content` lists, read-only, files that git considers unchanged but whose content differs.
- **No takeover of `core.hooksPath`**: it would disable all of the repository's own hooks and make some hook managers refuse to work.
