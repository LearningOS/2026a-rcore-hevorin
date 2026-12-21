# 实验四（lab4）：文件系统与硬链接

> **说明**：本报告对应第六章（文件系统）。第八章引入线程模型后，进程控制块从
> `TaskControlBlock` 上升为 `ProcessControlBlock`，因此 `mmap` / `munmap` 的挂载点
> 改为 `ProcessControlBlock`，`sys_fstat` 通过 `current_process()` 取 fd 表。
> `link` / `unlink` 与 `nlink` 的磁盘层实现完全沿用，`check/ch8.py` 中
> `Test link OK!` / `Test mass open/unlink OK!` / `Test fstat OK!` 依旧通过。

## 一、实验目标

第六章引入了基于 EasyFileSystem 的文件系统。在内核侧需要补齐三个系统调用，并在
`easy-fs` 里实现硬链接所需的底层支持：

| 系统调用 | 编号 | 作用 |
| --- | --- | --- |
| `fstat` | 80 | 读取已打开文件的元数据（类型、inode 号、链接数） |
| `linkat` | 37 | 为已存在的 inode 创建一个新名字（硬链接） |
| `unlinkat` | 35 | 删除一个名字，链接数归零时回收 inode 与数据块 |

`easy-fs` 原本只有 `create` / `find` / `ls` / `read_at` / `write_at` / `clear`，
没有链接概念，因此需要：

1. 在 `DiskInode` 上增加 `nlink` 字段；
2. 提供 `Inode::link` / `Inode::unlink` / `Inode::nlink` / `Inode::inode_id`；
3. 提供 `EasyFileSystem::dealloc_inode` 用于回收 inode 槽位。

## 二、设计思路

### 2.1 `nlink` 字段与磁盘布局的取舍

`DiskInode` 原本恰好是 **128 字节**，每块 512 字节放 4 个正好填满：

```rust
pub struct DiskInode {
    pub size: u32,                       // 4
    pub direct: [u32; INODE_DIRECT_COUNT], // 28 * 4 = 112
    pub indirect1: u32,                  // 4
    pub indirect2: u32,                  // 4
    type_: DiskInodeType,                // 1 (+3 pad)
}                                        // = 128
```

直接追加 `nlink: u32` 会让结构变成 132 字节，每块只能放 3 个 inode，等于浪费四分之一的
inode 块。因此把 `INODE_DIRECT_COUNT` 从 28 调到 **27**：

```
4 + 27*4 + 4 + 4 + 1 + 4 = 125 -> 对齐到 128
```

代价是单文件直接块少一个（少 512 字节直接寻址能力），换来 inode 密度不变。由于
`get_disk_inode_pos` 用的是 `size_of::<DiskInode>()` 动态计算，布局变化会自动一致；
`fs.img` 由 `easy-fs-fuse` 每次重新生成，不需要兼容旧镜像。

### 2.2 链接数的生命周期

```rust
pub fn initialize(&mut self, type_: DiskInodeType) {
    ...
    self.nlink = 1;          // 创建即有 1 个名字
}
pub fn increase_nlink(&mut self) { self.nlink += 1; }
pub fn decrease_nlink(&mut self) -> u32 {
    self.nlink -= 1;
    self.nlink
}
```

`ch6_file2` 把这条规则验证得很清楚：

```rust
let fd = open(fname, CREATE | WRONLY);
link(fname, lname0);  fstat(fd) -> nlink == 2
link(fname, lname1);  link(fname, lname2);
                      fstat(fd) -> nlink == 4
unlink(fname);        fstat(fd) -> nlink == 3   // 数据仍可读
unlink(lname1); unlink(lname2);
                      fstat(fd) -> nlink == 1
```

关键点：`unlink(fname)` 之后通过 `lname0` 仍能读到原始内容，且 `st.dev`/`st.ino` 与之前
一致——说明多个名字共享同一个 inode，只有最后一个名字被删除时才回收数据。

### 2.3 `link` 的实现

```rust
pub fn link(&self, name: &str, src: &Arc<Inode>) -> bool {
    let mut fs = self.fs.lock();
    // 同名已存在则失败
    if self.read_disk_inode(|d| self.find_inode_id(name, d)).is_some() {
        return false;
    }
    let src_inode_id = src.inode_id();
    // 先给目标 inode 加一次链接数
    src.modify_disk_inode(|d| d.increase_nlink());
    // 再在目录里追加一个目录项
    self.modify_disk_inode(|dir_inode| {
        let file_count = (dir_inode.size as usize) / DIRENT_SZ;
        let new_size = (file_count + 1) * DIRENT_SZ;
        self.increase_size(new_size as u32, dir_inode, &mut fs);
        let dirent = DirEntry::new(name, src_inode_id);
        dir_inode.write_at(file_count * DIRENT_SZ, dirent.as_bytes(), &self.block_device);
    });
    block_cache_sync_all();
    true
}
```

`link` 只增加一个名字，不复制任何数据块，这是硬链接与「复制文件」的本质区别。

### 2.4 `unlink` 的实现与死锁陷阱

`unlink` 要按顺序做四件事：删目录项、减链接数、链接数归零则回收数据块与 inode、
压缩目录项。

这里遇到了本次实验最隐蔽的 bug。`easy-fs` 的块缓存用**不可重入**的 spin 互斥锁
（`get_block_cache(id).lock()`），最初的实现是这样：

```rust
// 错误版本
let fs_lock = self.fs.lock();
get_block_cache(victim_block_id).lock().modify(offset, |inode| {
    let blocks = inode.clear_size(&self.block_device);
    for block in blocks {
        fs.dealloc_data(block);   // 内部又 get_block_cache(block).lock()
    }
});
```

只要待释放的某个数据块与被操作的 inode 在同一个缓存块上（或者缓存水位刚好命中同一块），
内层 `lock()` 就会自死锁。表现是 `ch6_file2` 直接挂住、直到 QEMU 超时被杀，没有任何
报错输出。

修正后的结构是「先收集、后释放」：

```rust
// 在缓存锁内只收集要释放的块号
let released = get_block_cache(victim_block_id).lock().modify(offset, |inode| {
    let size = inode.size;
    let blocks = inode.clear_size(&self.block_device);
    assert_eq!(blocks.len(), DiskInode::total_blocks(size) as usize);
    blocks
});
// 缓存锁已释放，再归还物理块
for block in released {
    fs.dealloc_data(block);
}
```

原则：**持有块缓存锁的闭包内只做纯内存操作，不做会产生新块访问的动作**（分配、释放、
写别的块）。

### 2.5 `inode_id()` 的第二次死锁

`link` 与 `unlink` 都需要知道「目录项指向的 inode 号」，以便调用
`fs.get_disk_inode_pos(id)`。最初我按反向推导实现：

```rust
// 错误版本
pub fn inode_id(&self) -> u32 {
    let fs = self.fs.lock();               // ！！
    (self.block_id - fs.inode_area_start_block) * per_block + self.block_offset / size
}
```

而调用方 `link` 已经持有 `self.fs.lock()`，再次加锁同样自死锁——现象与上面一致：
`ch6_file2` 卡死。

最终方案是把 inode 号**在构造时算好并存入结构**：

```rust
pub struct Inode {
    inode_id: u32,        // 新增
    block_id: usize,
    block_offset: usize,
    fs: Arc<Mutex<EasyFileSystem>>,
    block_device: Arc<dyn BlockDevice>,
}

pub fn inode_id(&self) -> u32 { self.inode_id }
```

构造 `Inode` 的两个位置（`find`、`create`）都已经持有 `fs` 锁且手上就有 `inode_id`，
直接传进去，运行期不再需要任何加锁。

### 2.6 内核侧：`fstat` 通过 `File` trait

`fstat` 拿到的是 `fd` 对应的 `Arc<dyn File>`，而 `Stat` 的填充逻辑依赖具体文件类型
（普通文件查 inode，stdio 没有 inode）。因此给 `File` trait 增加一个默认方法：

```rust
pub trait File: Send + Sync {
    ...
    /// fill `stat` with the metadata of this file, return 0 on success
    fn stat(&self, stat: &mut Stat) -> isize {
        let _ = stat;
        -1                                  // stdio 等默认不支持
    }
}
```

`OSInode` 覆盖它：

```rust
fn stat(&self, stat: &mut Stat) -> isize {
    let inner = self.inner.exclusive_access();
    stat.dev = 0;                          // 本文件系统不使用设备号
    stat.ino = inner.inode.inode_id() as u64;
    stat.mode = if inner.inode.is_dir() { StatMode::DIR } else { StatMode::FILE };
    stat.nlink = inner.inode.nlink();
    0
}
```

`sys_fstat` 则通过页表写入用户内存：

```rust
pub fn sys_fstat(fd: usize, st: *mut Stat) -> isize {
    ...
    if let Some(file) = &inner.fd_table[fd] {
        let file = file.clone();
        drop(inner);                       // 避免同时持有 TCB 与文件内部锁
        file.stat(&mut *translated_refmut(token, st)) as isize
    } else { -1 }
}
```

### 2.7 `spawn` 在第六章的形态变化

第五章的 `spawn` 用 `get_app_data_by_name` 从内核数据段取 ELF；第六章应用已经放进
`fs.img`，所以要改成从文件系统读：

```rust
pub fn sys_spawn(path: *const u8) -> isize {
    let path = translated_str(current_user_token(), path);
    let Some(app_inode) = open_file(path.as_str(), OpenFlags::RDONLY) else {
        return -1;
    };
    let all_data = app_inode.read_all();
    let new_task = TaskControlBlock::from_elf_new(all_data.as_slice());
    ...
}
```

这也解释了为什么章节目录树里 `loader.rs` 的 `get_app_data_by_name` 在第六章已经用不上了——
用户的程序一律来自文件系统。

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `easy-fs/src/layout.rs` | `INODE_DIRECT_COUNT` 28→27；`DiskInode` 增加 `nlink`；新增 `increase_nlink` / `decrease_nlink` |
| `easy-fs/src/efs.rs` | 新增 `dealloc_inode`；`inode_area_start_block` 改为 `pub`；`root_inode` 传入 inode 号 |
| `easy-fs/src/vfs.rs` | `Inode` 增加 `inode_id` 字段；新增 `link` / `unlink` / `nlink` / `is_dir`；修正 `unlink` 与 `inode_id` 的重入加锁 |
| `os/src/fs/mod.rs` | `File` trait 增加默认 `stat`；导出 `ROOT_INODE` |
| `os/src/fs/inode.rs` | `OSInode` 实现 `stat`；`ROOT_INODE` 补文档 |
| `os/src/syscall/fs.rs` | 实现 `sys_fstat` / `sys_linkat` / `sys_unlinkat` |
| `os/src/config.rs` | 新增 `MAX_SYSCALL_NUM` / `MIN_PRIORITY` / `DEFAULT_PRIORITY` / `BIG_STRIDE` |
| `os/src/task/task.rs` | TCB 增加计数与优先级字段；移植 `from_elf_new` / `mmap` / `munmap` / `set_priority` 等 |
| `os/src/task/manager.rs` | `fetch` 改为 stride 调度 |
| `os/src/mm/*` | 移植 `translated_byte_buffer_checked`、`map_user_area` / `unmap_user_area` |
| `os/src/syscall/process.rs` | 实现 `sys_get_time` / `sys_mmap` / `sys_munmap` / `sys_spawn` / `sys_set_priority` |

## 四、验证

### 4.1 环境

| 组件 | 版本 |
| --- | --- |
| Rust | nightly-2024-05-02（rustc 1.80.0-nightly） |
| 目标 | riscv64gc-unknown-none-elf |
| cargo-binutils | 0.4.0 |
| QEMU | 8.2.2 |
| RustSBI | 0.4.1 |
| 文件系统镜像 | 由 `easy-fs-fuse` 从 `ci-user/user/build/elf` 生成 |

### 4.2 结果

使用固定版本 checker（`7d61ec5`）与测试集（`a059366`，`BASE=2`）：

```
$ python3 ci-user/check/ch6.py < stdout-ch6
Test passed: 31/31

$ python3 ci-user/check/ch6b.py < stdout-ch6
Test passed: 18/18
```

本章新增的断言全部通过：

```
[PASS] found <Test file0 OK!>
[PASS] found <Test fstat OK!>
[PASS] found <Test link OK!>
[PASS] found <Test mass open/unlink OK!>
[PASS] found <file_test passed!>
```

### 4.3 各测试覆盖的行为

| 用例 | 验证点 |
| --- | --- |
| `ch6_file0` | 基本 open/write/close/reopen/read |
| `ch6_file1` | `fstat` 返回 `StatMode::FILE` 且 `nlink == 1` |
| `ch6_file2` | 链接数递增到 4、逐次 unlink、共享 inode 与数据 |
| `ch6_file3` | 10 轮「创建→写 50 次→close→unlink」，验证资源可回收 |
| `ch6b_filetest_simple` | 文件读写正确性 |

`ch6_file3` 特别值得注意：它每轮写入约 50 × 2.5 KB ≈ 125 KB，然后立刻 unlink。
如果 `unlink` 不回收数据块，10 轮之后数据区就会耗尽，`open` 开始失败。它通过说明
回收路径是完整且正确的——这也正是 `unlink` 里「链接数归零才 `dealloc_data` +
`dealloc_inode`」那段逻辑的验证。

## 五、遇到的问题

### 5.1 `ch6_file2` 挂死：块缓存的不可重入锁

**现象**：运行到 `Usertests: Running ch6_file2` 后没有任何输出，QEMU 30 秒超时被杀。

**定位**：把日志级别调到 `TRACE`，看到最后一个进入的系统调用是 `sys_linkat`，
之后没有任何输出，说明内核在某个 `lock()` 上自旋。

**根因**：`easy-fs` 的块缓存是「每块一把 spin 锁」，不可重入。最初 `unlink` 在
`get_block_cache(...).lock().modify(...)` 的闭包里调用 `fs.dealloc_data(block)`，
而 `dealloc_data` 内部又对**另一个块**取缓存锁。当两块相同或缓存命中同一项时，
同一线程重复加锁 → 自旋死锁。

**修复**：闭包内只收集块号，锁释放后再做释放动作（见 2.4）。

### 5.2 同样现象再次出现：`inode_id()` 重复取文件系统锁

修好 5.1 之后 `ch6_file2` 仍然挂死，说明还有第二处重入。

**根因**：`link` / `unlink` 在持有 `self.fs.lock()` 的情况下调用 `src.inode_id()`，
而当时的 `inode_id()` 内部又执行 `self.fs.lock()`。`spin::Mutex` 不可重入，自锁。

**修复**：把 inode 号改为构造时保存的字段，`inode_id()` 直接返回，运行期零加锁（见 2.5）。

**教训**：在一个已经持有 `Mutex` 的函数里，任何被调用者都不能再去拿同一把锁。
`spin::Mutex` 不像 `std::sync::Mutex` 那样会检测重入并 panic，它只会静默自旋，
表现为「程序卡住」而不是报错——这一点在裸机环境下尤其难排查。

### 5.3 `#![deny(missing_docs)]` 与导出的静态变量

把 `ROOT_INODE` 从 `fs::inode` 内部导出到 `fs` 模块供 `syscall/fs.rs` 使用后，编译报：

```
error: missing documentation for a struct
```

`lazy_static!` 生成的类型也需要文档，在宏内部给 `pub static ref` 加 `///` 即可。

### 5.4 磁盘镜像必须重新生成

修改 `DiskInode` 布局后，任何旧的 `fs.img` 都不再兼容（inode 密度从 4/块变成 3/块）。
`os/Makefile` 的 `fsimg` 目标依赖 `easy-fs-fuse` 每次重新生成，所以 `make run` 会自动
处理；但如果手动跑 QEMU 就要注意先重新生成镜像。

## 六、小结

本章真正花时间的地方不是三个系统调用的语义，而是 **`easy-fs` 的并发约定**：

1. **块缓存锁不可重入**：所有 `get_block_cache(...).lock()` 的临界区都要尽量短，
   绝不能在闭包里再做可能触发块访问的操作。我把「收集块号」和「释放块」拆成两步，
   正是为了遵守这一条。
2. **文件系统锁也不可重入**：`Inode` 上任何需要访问 `fs` 的函数都不能假定调用者没持锁。
   把 `inode_id` 从「运行期计算」改成「构造期缓存」，是这个约束下最省事的解法。
3. **硬链接的本质是共享 inode**：`link` 只加一个目录项、给 `nlink` 加一，不复制数据。
   `ch6_file2` 用 `st.ino` 前后一致、`nlink` 逐次递减来验证这一点。

从章节演进的视角看，第六章还带来一个结构性变化：用户程序不再编译进内核，而是放在
`fs.img` 里，于是 `spawn` / `exec` 都改为通过文件系统读取 ELF。这让「内核如何获得
下一个可执行程序」从数据段索引变成了文件查找，也为后续章节的 shell 与管道打下基础。