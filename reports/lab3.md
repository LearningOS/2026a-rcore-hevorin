# 实验三（lab3）：spawn 与 set_priority

> **说明**：本报告对应第五章（进程管理）。第六章引入文件系统后，`spawn` 获取 ELF 的
> 方式发生了变化——不再从内核数据段用 `get_app_data_by_name` 取，而是通过
> `open_file` + `read_all` 从 `fs.img` 读取（详见 lab4 的 2.7 节）。`spawn` 的核心
> 语义（不复制父进程地址空间、父持有子 `Arc`、子弱引用父）以及 stride 调度、优先级
> 阈值在第六章完全保持不变，并且 `check/ch6.py` 中 `Test spawn0 OK!` / `Test wait OK!`
> 等断言依旧通过。

## 一、实验目标

第五章把「静态装载的多个应用」升级为「动态创建的进程」，需要实现两个新的系统调用：

| 系统调用 | 编号 | 参数 | 返回值 |
| --- | --- | --- | --- |
| `spawn` | 400 | `path` 程序名字符串的用户地址 | 新进程 pid；失败返回 `-1` |
| `set_priority` | 140 | `prio` 新优先级 | 设置后的优先级；非法返回 `-1` |

`set_priority` 的语义由 `ch5_setprio` 确定：

```rust
assert_eq!(set_priority(10), 10);
assert_eq!(set_priority(isize::MAX), isize::MAX);
assert_eq!(set_priority(0), -1);
assert_eq!(set_priority(1), -1);
assert_eq!(set_priority(-10), -1);
```

即 `prio >= 2` 成功并返回该值，`0`/`1`/负数都非法。

## 二、设计思路

### 2.1 `spawn` 为什么不等于 `fork` + `exec`

模板注释直接点出 `HINT: fork + exec =/= spawn`。两者的区别在于：

| 方式 | 地址空间 | 父进程数据 |
| --- | --- | --- |
| `fork` + `exec` | 先完整复制父进程地址空间，再整体替换 | 会复制一遍，浪费 |
| `spawn` | 直接从 ELF 新建，不复制 | 完全不涉及 |

`ch5_spawn0` 一次创建 40 个子进程，如果走 `fork` + `exec`，每次都要
`MemorySet::from_existed_user` 复制父进程的所有页，开销和内存占用都不可接受。
因此给 TCB 增加一个从 ELF 全新构造的入口：

```rust
impl TaskControlBlock {
    /// Build a runnable task from `elf_data` with its own address space.
    pub fn from_elf_new(elf_data: &[u8]) -> Arc<Self> {
        let (memory_set, user_sp, entry_point) = MemorySet::from_elf(elf_data);
        let trap_cx_ppn = memory_set
            .translate(VirtAddr::from(TRAP_CONTEXT_BASE).into())
            .unwrap()
            .ppn();
        let pid_handle = pid_alloc();
        let kernel_stack = kstack_alloc();
        let kernel_stack_top = kernel_stack.get_top();
        let task_control_block = Arc::new(TaskControlBlock {
            pid: pid_handle,
            kernel_stack,
            inner: unsafe {
                UPSafeCell::new(TaskControlBlockInner {
                    trap_cx_ppn,
                    base_size: user_sp,
                    task_cx: TaskContext::goto_trap_return(kernel_stack_top),
                    task_status: TaskStatus::Ready,
                    memory_set,
                    parent: None,
                    children: Vec::new(),
                    exit_code: 0,
                    heap_bottom: user_sp,
                    program_brk: user_sp,
                    syscall_times: [0; MAX_SYSCALL_NUM],
                    priority: DEFAULT_PRIORITY,
                    stride: 0,
                })
            },
        });
        let trap_cx = task_control_block.inner_exclusive_access().get_trap_cx();
        *trap_cx = TrapContext::app_init_context(
            entry_point, user_sp,
            KERNEL_SPACE.exclusive_access().token(),
            kernel_stack_top, trap_handler as usize,
        );
        task_control_block
    }
}
```

注意 `parent: None`——父子关系由 `sys_spawn` 在外面建立，因为只有调用方才知道谁是父进程。

### 2.2 `sys_spawn` 的完整流程

```rust
pub fn sys_spawn(path: *const u8) -> isize {
    let token = current_user_token();
    let path = translated_str(token, path);
    let Some(data) = get_app_data_by_name(path.as_str()) else {
        return -1;
    };
    let new_task: Arc<TaskControlBlock> = TaskControlBlock::from_elf_new(data);
    let new_pid = new_task.pid.0;
    // the child is owned by the caller so that waitpid can collect it
    let parent = current_task().unwrap();
    new_task.inner_exclusive_access().parent = Some(Arc::downgrade(&parent));
    parent.inner_exclusive_access().children.push(new_task.clone());
    add_task(new_task);
    new_pid as isize
}
```

四个要点：

1. **`translated_str` 读路径**：`path` 是用户虚拟地址，必须先经页表翻译成字符串。
2. **`get_app_data_by_name` 查 ELF**：第五章的应用数据由 `build-elf.rs` 编译进内核，
   按名字索引，找不到返回 -1（这样 `spawn` 非法程序名不会崩内核）。
3. **建立父子关系**：父进程用 `Weak` 指向自己的方式挂在子进程上（避免循环引用），
   父进程的 `children` 用 `Arc` 持有子进程，这样 `waitpid` 能在里面找到僵尸子进程。
4. **`add_task` 入调度队列**：入队后由 `run_tasks` 的调度循环取走。

`Arc::downgrade(&parent)` 的方向很重要：子 → 父用 `Weak`，父 → 子用 `Arc`。
若两边都用 `Arc`，父子会互相持有、永不释放。

### 2.3 `set_priority` 与 stride 调度

优先级不能只是存着不用，必须让调度器真的按它分配 CPU。第五章的调度器原本是简单
FIFO（`ready_queue.pop_front()`），我改成了 stride 调度。

**为什么选 stride 而不是简单优先级队列**：简单优先级队列会让高优先级进程饿死低优先级
进程。stride 调度用「累计步长」保证长期 CPU 占比精确等于优先级比例，且不会饿死。

核心公式：

```
每个时间片后，正在运行的进程 stride += BIG_STRIDE / priority
每次调度，选 stride 最小的进程
```

优先级越大 → 每次加的步长越小 → 越容易被选中 → 获得的 CPU 比例越大。

TCB 增加两个字段：

```rust
/// Priority of the task, used by the stride scheduler.
pub priority: usize,
/// Stride accumulated so far: the smaller it is, the more the task
/// deserves the CPU. A tick adds `BIG_STRIDE / priority` to it.
pub stride: usize,
```

调度器改动只有 `fetch`：

```rust
/// Take the task with the smallest stride out of the ready queue
pub fn fetch(&mut self) -> Option<Arc<TaskControlBlock>> {
    let (idx, _) = self
        .ready_queue
        .iter()
        .enumerate()
        .min_by_key(|(_, task)| task.get_stride())?;
    let task = self.ready_queue.remove(idx)?;
    task.add_stride();
    Some(task)
}
```

`min_by_key` 取 stride 最小者，取出后立刻 `add_stride()` 记账——注意是在**取出时**而不是
在**放回时**记账，这保证了每个进程每获得一个时间片就恰好记一次账。

`sys_set_priority` 只做校验与赋值：

```rust
pub fn sys_set_priority(prio: isize) -> isize {
    match current_task().unwrap().set_priority(prio) {
        Some(new_prio) => new_prio as isize,
        None => -1,
    }
}
```

阈值取 `MIN_PRIORITY = 2`，因为 `BIG_STRIDE / priority` 若 priority 为 0 会除零，
为 1 则步长等于 `BIG_STRIDE`，粒度太粗；`2` 是能合理分配的最小值。

### 2.4 沿用 ch4 的 mmap / munmap / get_time

第五章的 `mm` 模块没有携带第四章新增的映射接口，因此把 ch4 的实现移植过来：

- `MemorySet::map_user_area` / `unmap_user_area` / `overlaps` / `find_area_containing`
- `PageTable::translated_byte_buffer_checked`（可失败翻译，含零推进保护）
- `TaskControlBlock::mmap` / `munmap`
- `sys_mmap` / `sys_munmap` / `permission_from_prot` / `sys_get_time`

其中 `translated_byte_buffer_checked` 的零推进保护是 ch4 调试中发现的真实 bug：
`trace_read(isize::MAX)` 会让翻译循环零推进、无限 push 直到耗尽 16MB 内核堆。
这次直接带着修复移植。

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `os/src/config.rs` | 新增 `MAX_SYSCALL_NUM` / `MIN_PRIORITY` / `DEFAULT_PRIORITY` / `BIG_STRIDE` |
| `os/src/task/task.rs` | TCB 增加 `syscall_times` / `priority` / `stride`；新增 `from_elf_new()`、`mmap()`、`munmap()`、`set_priority()`、`get_stride()`、`add_stride()` |
| `os/src/task/manager.rs` | `fetch()` 改为按 stride 最小者出队；补 `Default` |
| `os/src/mm/memory_set.rs` | 移植 `map_user_area` / `unmap_user_area` / `overlaps` / `find_area_containing` |
| `os/src/mm/page_table.rs` | 移植 `translated_byte_buffer_checked` |
| `os/src/mm/mod.rs` | 导出新函数 |
| `os/src/syscall/process.rs` | 实现 `sys_spawn` / `sys_set_priority`，并移植 `sys_mmap` / `sys_munmap` / `sys_get_time` |

## 四、验证

### 4.1 环境

| 组件 | 版本 |
| --- | --- |
| Rust | nightly-2024-05-02（rustc 1.80.0-nightly） |
| 目标 | riscv64gc-unknown-none-elf |
| cargo-binutils | 0.4.0 |
| QEMU | 8.2.2 |
| RustSBI | 0.4.1 |

### 4.2 结果

使用固定版本 checker（`7d61ec5`）与测试集（`a059366`，`BASE=2`）：

```
$ python3 ci-user/check/ch5.py < stdout-ch5
Test passed: 15/15

$ python3 ci-user/check/ch5b.py < stdout-ch5b
Test passed: 17/17
```

本章新增的断言：

```
[PASS] found <Test spawn0 OK!>
[PASS] found <Test wait OK!>
[PASS] found <Test waitpid OK!>
[PASS] found <Test set_priority OK!>
```

`ch5b.py` 新增（fork 家族）：

```
[PASS] found <exit pass.>
[PASS] found <hello child process!>
[PASS] found <child process pid = (\d+), exit code = (\d+)>
[PASS] found <forktest pass.>
```

### 4.3 stride 调度的实际效果

`ch5_stride` 虽然是辅助测例（未计入 `ch5.py` 的断言），但它能直接验证调度器是否正确。
6 个进程分别设为优先级 5–10，各跑 4 秒，统计自旋次数：

```
priority = 5, count = 2320000, ratio = 464000
priority = 6, count = 2772800, ratio = 462133
priority = 7, count = 3264000, ratio = 466285
priority = 8, count = 3686800, ratio = 460850
priority = 9, count = 4192800, ratio = 465866
priority = 10, count = 4655200, ratio = 465520
```

`ratio = count / priority` 稳定在 **460850–466285**（波动 < 1.2%），说明各进程获得的
CPU 时间严格正比于优先级，stride 调度按预期工作。如果调度器仍是 FIFO，这个比值会随
优先级线性增长而不是持平。

### 4.4 `spawn` 与 `fork` 的区分验证

`ch5_spawn0` 创建 40 个子进程并全部 `wait` 回收，`ch5b_forktest` 用 `fork` 生成子进程
树，两者都通过，说明两条创建路径互不干扰：

- `spawn` 路径的 `parent` 由 `sys_spawn` 显式设置，`children` 由父进程 push；
- `fork` 路径的 `parent` 在 `TaskControlBlock::fork` 内部设置，同时把自己 push 进父的
  `children`。

两条路径最终都产生「父持有子 Arc、子弱引用父」的结构，`waitpid` 用同一套逻辑处理。

## 五、遇到的问题

### 5.1 `#![deny(missing_docs)]` 要求每个公开函数都有文档

新增 `from_elf_new` 时我把说明写在 `impl` 块上方，函数本身没有 `///` 注释，编译报：

```
error: missing documentation for an associated function
   --> src/task/task.rs:325:5
```

内核的 `main.rs` 有 `#![deny(missing_docs)]`，所有 `pub` 项都必须有文档注释，
且注释要**紧贴在该项上方**，写在 `impl` 外层不算。

### 5.2 `TaskManager::fetch` 改造触发 `new_without_default`

原来 `TaskManager::new()` 只是构造空 `VecDeque`，clippy 不报；改为 stride 逻辑后
clippy 开始提示 `you should consider adding a Default implementation`（`new_without_default`），
补一个 `impl Default` 即可。

### 5.3 本地复现 checker 流程时 initproc 被覆盖

`make run` 后内核启动的是 `Rust user shell` 而不是测试集，原因是
`ch5b_initproc.rs` 本身就是一个「fork 出 shell」的程序。checker 在跑测试前会执行：

```make
ifdef INITPROC
	cp -f user/build/elf/ch$(CHAPTER)$(BASE_CHAR)_usertest.elf \
	      user/build/elf/ch$(CHAPTER)b_initproc.elf
endif
```

即用 `usertest` 的 ELF 覆盖 `initproc`，这样内核加载的 initproc 才会去跑全部测例。
手动复现时必须补上这一步，并且注意 `BASE_CHAR` 在 `BASE=2`（学员模式）时为空，
所以是 `ch5_usertest.elf` → `ch5b_initproc.elf`；验证 `ch5b.py` 时则要换成
`ch5b_usertest.elf`。

### 5.4 新依赖拉取失败

第五章引入的依赖（`xmas-elf` 等）在本机首次编译报 `failed to unpack` / `failed to set mtime`。
这是内核对 `~/.cargo/registry/src/**` 的 utimensat 返回 EPERM 所致，用
`~/opt/bin/cargo-retry.sh . 40 build --release` 循环手动解包解决。

## 六、小结

本章的重点不是「再加两个系统调用」，而是体会进程模型带来的两个变化：

1. **`spawn` 揭示 `fork` + `exec` 的冗余**：`fork` 复制整个地址空间只是为了立刻被 `exec`
   丢掉，`spawn` 直接从 ELF 构造，省掉这一次无用的复制。`ch5_spawn0` 一次 40 个子进程
   正是为了把这个差别放大出来。
2. **优先级必须落到调度器上**：`set_priority` 只把数字存进 TCB 是没有意义的，
   真正决定 CPU 分配的是 `fetch` 的选取策略。stride 调度的设计意图——用累计步长让
   长期 CPU 占比严格等于优先级比例，同时不饿死低优先级——在 `ch5_stride` 的
   `ratio` 数据里得到了直接验证（波动 < 1.2%）。

另外父子关系的引用方向（父 → 子 `Arc`、子 → 父 `Weak`）是个容易忽略但必须正确的细节：
用错了会导致进程永不释放，`waitpid` 的 `assert_eq!(Arc::strong_count(&child), 1)` 也会失败。