# 实验一（lab1）：系统调用 trace 的实现

## 一、实验目标

在第三章「多道程序与分时多任务」的内核上实现 `trace` 系统调用。该系统调用提供三种能力：

| `trace_request` | 含义 | 参数 | 返回值 |
| --- | --- | --- | --- |
| `Read` (0) | 读取用户内存中的一个字节 | `id` = 用户地址 | 读到的字节；失败返回 `-1` |
| `Write` (1) | 向用户内存写入一个字节 | `id` = 用户地址，`data` = 待写字节 | `0`；失败返回 `-1` |
| `Syscall` (2) | 查询某系统调用被当前任务调用的次数 | `id` = 系统调用号 | 调用次数 |

系统调用号：`SYS_TRACE = 410`，定义在 `os/src/syscall/mod.rs`。

## 二、设计思路

### 2.1 需要按任务隔离的计数器

`count_syscall` 查询的是「当前任务」调用某个系统调用的次数，因此计数表必须放在任务控制块（TCB）里，而不能放在全局。第三章的 TCB 位于 `os/src/task/task.rs`：

```rust
pub struct TaskControlBlock {
    pub task_status: TaskStatus,
    pub task_cx: TaskContext,
    /// Per-task table recording how many times each syscall was requested,
    /// indexed by syscall id.
    pub syscall_times: [u32; MAX_SYSCALL_NUM],
}
```

选择固定长度数组而非 `BTreeMap` 的理由：

- 内核目前只支持 5 个系统调用，编号最大 410，故取 `MAX_SYSCALL_NUM = 512`
  （`os/src/config.rs`），一张 `512 × 4 B = 2 KiB` 的表足够覆盖，且 `[u32; 512]`
  可以被 `Copy`，让 `[TaskControlBlock::new(); MAX_APP_NUM]` 这种数组初始化写法继续可用。
- 数组下标访问是 O(1)，查询与记录都不需要动态内存分配，避开了堆管理带来的失败路径。
- 只有在通道 `syscall_id >= MAX_SYSCALL_NUM` 时才丢弃计数，这正是本实验不关心的边界情形。

### 2.2 计数的时机：必须在分发之前

`ch3_trace` 里有一处关键注释：

```rust
// 注意这次 sys_trace 调用本身也计入
assert_eq!(2, count_syscall(SYSCALL_TRACE));
```

它要求「查询 trace 调用次数」这一次 `sys_trace` 自身也被计入。因此记账必须发生在
`syscall()` 分发的**入口**，而不是在 `sys_trace()` 内部：

```rust
pub fn syscall(syscall_id: usize, args: [usize; 3]) -> isize {
    // Count the request before dispatch so that a syscall counting itself
    // (i.e. `sys_trace` with `TraceRequest::Syscall`) sees its own invocation.
    record_current_syscall(syscall_id);
    match syscall_id {
        ...
        SYSCALL_TRACE => sys_trace(args[0], args[1], args[2]),
        ...
    }
}
```

如果放在分发之后（或只对非 trace 调用计数），第二次 `count_syscall(SYSCALL_TRACE)`
会得到 1 而不是 2，断言失败。

调用链：`trap_handler` → `syscall()` → `record_current_syscall()` →
`TaskManager::record_current_syscall()` → `TaskControlBlock::record_syscall()`。
`TaskManager` 通过 `UPSafeCell::exclusive_access()` 拿到 `current_task` 后对相应 TCB 自增。

### 2.3 用户内存的合法性检查

`trace_read` / `trace_write` 直接解引用用户地址。如果地址非法，内核会触发页错误并把整个
应用杀掉；`ch3_trace` 通过 `assert!(None != trace_read(main as *const _))` 要求对**合法**
地址返回 `Some`，而非法地址应返回 `-1` 而不是崩溃。因此需要先做范围校验：

```rust
fn user_range_accessible(addr: usize, len: usize) -> bool {
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let apps_start = crate::config::APP_BASE_ADDRESS;
    let apps_end = apps_start + crate::config::APP_SIZE_LIMIT * crate::config::MAX_APP_NUM;
    let (stacks_start, stacks_end) = crate::loader::user_stack_range();
    (addr >= apps_start && end <= apps_end) || (addr >= stacks_start && end <= stacks_end)
}
```

两段地址的来源：

1. **应用区**：第三章每个应用被装载到 `APP_BASE_ADDRESS + id * APP_SIZE_LIMIT`，
   共 `MAX_APP_NUM` 个槽位，整段是 `[0x80400000, 0x80400000 + 0x20000 × 16)`。
2. **用户栈**：`loader.rs` 中的 `static USER_STACK: [UserStack; MAX_APP_NUM]`。
   为避免猜测链接器布局，用 `addr_of!` 取出数组自身地址并配合 `size_of`
   计算真实边界（`user_stack_range()`），只取地址值、不解引用 `static`：

```rust
pub fn user_stack_range() -> (usize, usize) {
    let lower = core::ptr::addr_of!(USER_STACK) as usize;
    let len = core::mem::size_of::<[UserStack; MAX_APP_NUM]>();
    (lower, lower + len)
}
```

`checked_add` 用来防止 `addr + len` 溢出绕过比较（`usize::MAX` 附近相加会回绕）。

### 2.4 `sys_trace` 的三路分支

```rust
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    match trace_request {
        TRACE_READ => {
            if !user_range_accessible(id, 1) { return -1; }
            unsafe { (id as *const u8).read_volatile() as isize }
        }
        TRACE_WRITE => {
            if !user_range_accessible(id, 1) { return -1; }
            unsafe { (id as *mut u8).write_volatile(data as u8) };
            0
        }
        TRACE_SYSCALL => current_syscall_count(id) as isize,
        _ => -1,
    }
}
```

`read_volatile` / `write_volatile` 的使用是必要的：编译器无法感知用户程序通过别的路径
改写了同一块内存，普通读写可能被优化掉或缓存在寄存器中。

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `os/src/config.rs` | 新增 `MAX_SYSCALL_NUM = 512` |
| `os/src/task/task.rs` | TCB 增加 `syscall_times` 字段；新增 `new()`、`record_syscall()`、`syscall_count()` |
| `os/src/task/mod.rs` | 用 `TaskControlBlock::new()` 初始化任务数组；新增 `record_current_syscall()` / `current_syscall_count()` 的 Manager 方法与模块级封装 |
| `os/src/syscall/mod.rs` | 分发入口调用 `record_current_syscall(syscall_id)` |
| `os/src/syscall/process.rs` | 实现 `sys_trace` 三个分支与 `user_range_accessible` |
| `os/src/loader.rs` | 新增 `user_stack_range()`，暴露用户栈真实边界 |
| `reports/lab1.md` | 本报告 |

## 四、验证

### 4.1 环境

| 组件 | 版本 |
| --- | --- |
| Rust | nightly-2024-05-02（rustc 1.80.0-nightly） |
| 目标 | riscv64gc-unknown-none-elf |
| cargo-binutils | 0.4.0 |
| QEMU | 8.2.2 |
| RustSBI | 0.4.1（仓库自带 `bootloader/rustsbi-qemu.bin`） |

### 4.2 官方 checker 结果

使用 `rCore-Tutorial-Checker`（commit `7d61ec5`）与 `rCore-Tutorial-Test`
（commit `a059366`，`BASE=2` 完整测试集）在本地运行：

```
$ make -C ci-user/user build BASE=2 TEST=3 CHAPTER=3
$ make -C os run | tee stdout-ch3
$ python3 ci-user/check/ch3.py < stdout-ch3
```

`ch3.py` 共 7 项断言，全部通过：

```
[PASS] found <get_time OK! (\d+)>
[PASS] found <Test sleep OK!>
[PASS] found <current time_msec = (\d+)>
[PASS] found <time_msec = (\d+) after sleeping (\d+) ticks, delta = (\d+)ms!>
[PASS] found <Test sleep1 passed!>
[PASS] found <string from task trace test>
[PASS] found <Test trace OK!>

Test passed: 7/7
```

`ch3b.py` 共 4 项，全部通过：

```
[PASS] found <Test write A OK!>
[PASS] found <Test write B OK!>
[PASS] found <Test write C OK!>
[PASS] not found <FAIL: T.T>

Test passed: 4/4
```

### 4.3 关键断言的实际观察

`ch3_trace` 中的断言全部成立，说明计数语义正确：

- `count_syscall(SYSCALL_GETTIMEOFDAY) >= 3`：`get_time()` 内部两次、`sleep()`
  循环内的多次 `get_time()` 都会被计入。
- `count_syscall(SYSCALL_TRACE) == 2`：第一次查询自身计 1，第二次查询自身再加 1，
  印证「计数在分发前发生」。
- `count_syscall(SYSCALL_WRITE) == 0`：`println!` 走用户态缓冲，只有遇到 `\n`
  才真正触发一次 `sys_write`；断言时期缓冲尚未刷新。
- `count_syscall(SYSCALL_YIELD) > 0`：`sleep()` 在等待期间反复调用 `sys_yield`。
- `count_syscall(SYSCALL_EXIT) == 0`：`exit` 从未返回，其计数在进程退出后才可能可见，
  断言时尚为 0。

`trace_read` / `trace_write` 的正确性由 `var = 111 → 异或写入 → 读回相等` 的
往返测试覆盖；`trace_read(main as *const _)` 返回 `Some`，说明代码段地址被正确认作
用户内存。

## 五、遇到的问题

### 5.1 直接 `cargo build --manifest-path os/Cargo.toml` 编译失败

现象：报错 `invalid register 'a6': unknown register`，共 10 处，全部集中在
`sbi.rs` 的内联汇编。

原因：`--manifest-path` 不会把 `os/` 当作工作目录，因此 `os/.cargo/config.toml`
里的 `[build] target = "riscv64gc-unknown-none-elf"` 不生效，编译器按宿主机
`x86_64` 目标编译，自然认不出 RISC-V 的寄存器名 `a0`/`a1`/`a6`。

解决：进入 `os/` 目录后再执行 `cargo build --release`，或直接使用
`make -C os build`。

### 5.2 本地 checker 的 `randomize` 目标无法执行

现象：`make -C ci-user test CHAPTER=3` 在 `randomize` 阶段失败。

原因：该目标用 `xargs -I {} sh -c 'sed ... && rm -rf {}.bak'` 批量改写并删除
一百多个 `.bak` 文件，触发宿主机的批量删除保护。

影响：`randomize` 的目的只是把 `OK`/`passed` 标记随机化，防止硬编码输出作弊；
但它在中途被打断会留下「用户程序已改写、检查脚本未改写」的不一致状态，
导致 `Test trace OK!` 这类断言查不到。

解决：把流程拆开手动执行等价步骤——`cp overwrite/build-bin.rs` 与
`cp overwrite/Makefile-ch3` 到 `os/`、`make -C ci-user/user build BASE=2 TEST=3`、
`make -C os run`、`python3 check/ch3.py`。若要保留随机化，需在
`user/src/bin` 与 `check/` 两侧同时替换，保证两边标记一致。

## 六、小结

本实验的难点不在于 `trace` 三个分支本身，而在于两个容易被忽略的细节：

1. **计数时机**——计数必须发生在系统调用分发之前，否则 `count_syscall` 无法统计自身。
2. **地址校验**——内核直接解引用用户地址前必须验证范围，否则非法地址会升级为
   内核页错误并杀死整个应用，而不是按要求返回 `-1`。

把计数器放进 TCB 而不是全局，也顺带保证了多任务场景下的语义正确性：每个任务
只看到自己的调用统计，切换任务不会互相污染计数。