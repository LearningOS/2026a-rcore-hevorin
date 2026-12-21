# 实验一（lab1）：系统调用 trace 的实现

> **说明**：本报告对应第四章（虚拟内存）。第五章把内核升级为完整进程模型后，
> `trace` 系统调用被移出课程要求——第五章的 `os/src/syscall/mod.rs` 不再注册 410 号，
> `check/ch5.py` 也显式移除了 `Test trace OK!` 与 `Test trace_1 OK!` 两条断言：
>
> ```python
> EXPECTED_5 = list(set(EXPECTED_5) - set([
>     "string from task trace test",
>     "Test trace OK!",
>     "Test trace_1 OK!",
> ]))
> ```
>
> 因此第五章的代码中不再包含 `sys_trace` 与 syscall 计数表，本文保留第四章的实现记录，
> 其中「用户内存必须查页表」这一结论在第五章同样适用，并被 `sys_get_time` /
> `sys_mmap` 继续沿用。

## 一、实验目标

实现 `trace` 系统调用，提供三种能力：

| `trace_request` | 含义 | 参数 | 返回值 |
| --- | --- | --- | --- |
| `Read` (0) | 读取用户内存中的一个字节 | `id` = 用户地址 | 读到的字节；失败返回 `-1` |
| `Write` (1) | 向用户内存写入一个字节 | `id` = 用户地址，`data` = 待写字节 | `0`；失败返回 `-1` |
| `Syscall` (2) | 查询某系统调用被当前任务调用的次数 | `id` = 系统调用号 | 调用次数 |

系统调用号 `SYS_TRACE = 410`，定义在 `os/src/syscall/mod.rs`。

第三章已经在物理地址空间下实现过一版；本章内核启用了 SV39 虚拟内存，每个任务拥有独立的
页表，因此**核心变化在于「用户地址」不再是物理地址**，访问前必须查页表。

## 二、设计思路

### 2.1 按任务隔离的计数器

`count_syscall` 查询的是「当前任务」的调用次数，计数表必须随任务走。第四章的 TCB 位于
`os/src/task/task.rs`：

```rust
pub struct TaskControlBlock {
    pub task_cx: TaskContext,
    pub task_status: TaskStatus,
    pub memory_set: MemorySet,
    pub trap_cx_ppn: PhysPageNum,
    pub base_size: usize,
    pub heap_bottom: usize,
    pub program_brk: usize,
    /// Per-task table recording how many times each syscall was requested,
    /// indexed by syscall id.
    pub syscall_times: [u32; MAX_SYSCALL_NUM],
}
```

`MAX_SYSCALL_NUM` 由模板在 `os/src/config.rs` 中给出（500），够覆盖当前所有系统调用号
（最大 410）。访问方法：

```rust
pub fn record_syscall(&mut self, syscall_id: usize) {
    if syscall_id < MAX_SYSCALL_NUM {
        self.syscall_times[syscall_id] += 1;
    }
}

pub fn syscall_count(&self, syscall_id: usize) -> usize {
    if syscall_id < MAX_SYSCALL_NUM {
        self.syscall_times[syscall_id] as usize
    } else {
        0
    }
}
```

### 2.2 计数时机：必须在分发之前

`ch3_trace` 有断言 `count_syscall(SYSCALL_TRACE) == 2`，注释写明「这次 sys_trace 调用本身也计入」。
所以记账放在 `syscall()` 分发入口：

```rust
pub fn syscall(syscall_id: usize, args: [usize; 3]) -> isize {
    // Count the request before dispatch so that a syscall counting itself
    // (i.e. `sys_trace` with `TraceRequest::Syscall`) sees its own invocation.
    record_current_syscall(syscall_id);
    match syscall_id { ... }
}
```

若放在 `sys_trace()` 内部或分发之后，第二次查询会得到 1 而非 2。

### 2.3 用户内存访问：改查页表（本章的关键变化）

第三章用「应用区 + 用户栈」的物理地址范围来判断合法性。虚拟内存启用后这种做法失效：
用户程序的地址（如 `0x10000000`）是虚拟地址，与物理地址无关。

改为通过页表翻译。模板提供的 `translated_byte_buffer` 会沿页表把虚拟地址区间映射为
物理页切片，但它在页未映射时 `unwrap()` 会 panic，无法满足「返回 -1」的要求。因此新增
一个可失败版本 `os/src/mm/page_table.rs::translated_byte_buffer_checked`：

```rust
pub fn translated_byte_buffer_checked(
    token: usize,
    ptr: *const u8,
    len: usize,
    require_write: bool,
) -> Option<Vec<&'static mut [u8]>> {
    let page_table = PageTable::from_token(token);
    let end = (ptr as usize).checked_add(len)?;
    let mut start = ptr as usize;
    let mut v = Vec::new();
    while start < end {
        let start_va = VirtAddr::from(start);
        let mut vpn = start_va.floor();
        let pte = page_table.translate(vpn)?;          // 未映射 -> None
        if !pte.readable() || (require_write && !pte.writable()) {
            return None;                                // 权限不足 -> None
        }
        let ppn = pte.ppn();
        vpn.step();
        let mut end_va: VirtAddr = vpn.into();
        end_va = end_va.min(VirtAddr::from(end));
        let next = end_va.into();
        if next <= start {                              // 防零推进死循环
            return None;
        }
        if end_va.page_offset() == 0 {
            v.push(&mut ppn.get_bytes_array()[start_va.page_offset()..]);
        } else {
            v.push(&mut ppn.get_bytes_array()[start_va.page_offset()..end_va.page_offset()]);
        }
        start = next;
    }
    Some(v)
}
```

相比模板版本，它多了三点：页未映射返回 `None`；校验 `R`/`W` 权限；`next <= start` 的
零推进保护。

> **零推进保护是调试中发现的真实 bug**：最初版本照抄模板逻辑，`ch4_trace1` 在
> `trace_read(isize::MAX)` 之后内核堆溢出 panic。定位方式是把日志级别调到 `TRACE`，
> 看到崩溃前是连续的 `sys_trace`，再检查循环推进条件。加上该保护后问题消失。

### 2.4 `sys_trace` 的三路分支

```rust
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    match trace_request {
        TRACE_READ => match user_read_byte(id) {
            Some(byte) => byte as isize,
            None => -1,
        },
        TRACE_WRITE => if user_write_byte(id, data as u8) { 0 } else { -1 },
        TRACE_SYSCALL => current_syscall_count(id) as isize,
        _ => -1,
    }
}
```

`user_read_byte` / `user_write_byte` 分别以 `require_write = false / true` 调用上面的
检查版翻译函数。这正好满足 `ch4_trace1` 的要求：

```rust
assert_eq!(0, mmap(start, len, 1));                 // 只读映射
assert!(None != trace_read(start as *const u8));    // 可读 -> Some
assert_eq!(-1, trace_write(start as *const u8, 0)); // 不可写 -> -1
assert_eq!(0, munmap(start, len));
assert_eq!(None, trace_read(start as *const u8));   // 已释放 -> None
```

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `os/src/task/task.rs` | TCB 增加 `syscall_times`；新增 `record_syscall()` / `syscall_count()` |
| `os/src/task/mod.rs` | 新增 `record_current_syscall()` / `current_syscall_count()` 封装 |
| `os/src/syscall/mod.rs` | 分发入口调用 `record_current_syscall(syscall_id)` |
| `os/src/syscall/process.rs` | 实现 `sys_trace` 三分支与 `user_read_byte` / `user_write_byte` |
| `os/src/mm/page_table.rs` | 新增 `translated_byte_buffer_checked`（可失败翻译） |
| `os/src/mm/mod.rs` | 导出新函数 |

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
$ make -C ci-user/user build BASE=2 TEST=4 CHAPTER=4
$ make -C os run | tee stdout-ch4
$ python3 ci-user/check/ch4.py < stdout-ch4
```

`ch4.py` 中与 trace 相关的断言：

```
[PASS] found <string from task trace test>
[PASS] found <Test trace OK!>
[PASS] found <Test trace_1 OK!>
```

`Test trace OK!` 来自 `ch3_trace`（验证 syscall 计数语义），`Test trace_1 OK!` 来自
`ch4_trace1`（验证虚拟内存下的读写与权限判断）。

### 4.3 关键断言的观察

- `count_syscall(SYSCALL_TRACE) == 2`：第一次查询自身计 1，第二次再加 1，印证计数在分发前。
- `trace_write` 对只读页返回 -1（`ch4_trace1`），说明 `require_write` 的权限校验生效。
- `munmap` 之后 `trace_read` 返回 `None`，说明页表项被真正清除，而非仅从 `areas` 移除。

## 五、遇到的问题

### 5.1 `MAX_SYSCALL_NUM` 重复定义

第四章模板已在 `os/src/config.rs` 定义 `MAX_SYSCALL_NUM = 500`，我按第三章的习惯又加了一个
`512`，编译报 `E0428: the name MAX_SYSCALL_NUM is defined multiple times`。删掉自己加的即可，
直接复用模板值。

### 5.2 内核堆溢出（16MB 申请失败）

现象：`ch4_trace1` 执行到第 4 次 `sys_trace` 后 panic：

```
[kernel] Panicked at src/mm/heap_allocator.rs:12 Heap allocation error,
layout = Layout { size: 16777216, align: 8 (1 << 3) }
```

`16777216` 正好等于 `KERNEL_HEAP_SIZE`（16MB）。定位过程：

1. 把日志级别调到 `TRACE`（`LOG=TRACE make -C os run`），看到崩溃前是四个连续的
   `sys_trace` 调用；
2. 对照 `ch4_trace1` 源码，第四个是 `trace_read(isize::MAX)`；
3. 检查 `translated_byte_buffer_checked` 的循环，发现当 `end_va` 计算出的下一位置
   不前进时（`next <= start`），循环永不退出且不断向 `Vec` push，最终吃光堆。

修复即上文 2.3 的 `if next <= start { return None; }`。

### 5.3 `cargo build` 拉取依赖失败

第四章引入了新依赖（`xmas-elf`、`zero` 等），首次编译报 `failed to unpack` /
`failed to set mtime`。这是本机内核对 `~/.cargo/registry/src/**` 的 utimensat 返回 EPERM
导致的，用 `~/opt/bin/cargo-retry.sh` 循环手动解包后解决。

## 六、小结

从物理地址空间迁移到虚拟地址空间后，`trace` 的难点从「算地址范围」变成了「查页表」。
两个值得记住的点：

1. **不能信任用户的地址**：内核必须查页表确认映射与权限，任何未映射地址都不能让内核
   panic，而要转成错误码返回。
2. **循环推进条件要显式校验**：模板的 `translated_byte_buffer` 隐含假设区间非空且推进
   为正，一旦输入异常（如 `isize::MAX`）就会变成死循环，表现为堆耗尽这种看起来毫不相关
   的报错。加上 `next <= start` 的断言式保护是最省事的防线。