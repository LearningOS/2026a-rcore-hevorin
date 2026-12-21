# 实验五（lab5）：死锁检测

## 一、实验目标

第八章把内核升级为支持线程与同步原语：`Mutex`（自旋与阻塞两种）、`Semaphore`、
`Condvar`。随之而来的是**死锁**问题：当若干线程各自持有资源又互相等待时，系统会永久停滞。

本实验要实现的就是死锁检测：

| 系统调用 | 编号 | 作用 |
| --- | --- | --- |
| `enable_deadlock_detect` | 由 `user_lib` 封装 | 开关死锁检测 |

开启检测后，`mutex_lock` 与 `semaphore_down` 在真正阻塞之前先判断该请求是否安全；
不安全则**立即返回 `-0xdead`** 而不阻塞，让用户程序可以放弃并退出。

三个测试分别验证不同的一面：

| 测试 | 期望 | 场景 |
| --- | --- | --- |
| `ch8_deadlock_mutex1` | 检测到 | 同一线程重复锁同一个 mutex |
| `ch8_deadlock_sem1` | 检测到 | 三个线程循环等待三种信号量 |
| `ch8_deadlock_sem2` | **不误报** | 四个线程、两种资源，实际无死锁 |

## 二、设计思路

### 2.1 为什么需要记录「谁持有什么、谁在等什么」

死锁检测的前提是掌握资源分配的全貌。内核原本只知道「mutex 是否被锁」，
不知道**是哪个线程**持有、**哪些线程**在等。因此新增一个每进程的记账结构：

```rust
pub struct ProcessDeadlockInfo {
    /// Whether the user asked for detection to be enabled.
    pub enabled: bool,
    /// Information for each mutex id.
    pub mutexes: Vec<Option<ResourceInfo>>,
    /// Information for each semaphore id.
    pub semaphores: Vec<Option<ResourceInfo>>,
    /// For each tid, the pending request as `(ResourceType, resource id)`.
    pub requests: Vec<Option<(ResourceType, usize)>>,
}
```

其中 `ResourceInfo` 记录某种资源的总量与按线程的持有量：

```rust
pub struct ResourceInfo {
    /// Total instances of this resource (1 for a mutex).
    pub total: usize,
    /// How many instances each thread currently holds, indexed by tid.
    pub allocated: Vec<usize>,
}
```

这个结构挂在 `ProcessControlBlockInner` 上，因为资源（mutex/semaphore）本身是进程私有的：

```rust
pub struct ProcessControlBlockInner {
    ...
    pub mutex_list: Vec<Option<Arc<dyn Mutex>>>,
    pub semaphore_list: Vec<Option<Arc<Semaphore>>>,
    pub condvar_list: Vec<Option<Arc<Condvar>>>,
    /// deadlock detection bookkeeping
    pub deadlock: ProcessDeadlockInfo,
}
```

### 2.2 记账的三个时机

记账必须与真实的内核状态同步，否则检测结果没有意义。三个关键点：

**创建时注册总量**：

```rust
// sys_mutex_create
process_inner.deadlock.register(ResourceType::Mutex, id, 1);
// sys_semaphore_create
process_inner.deadlock.register(ResourceType::Semaphore, id, res_count);
```

互斥锁恒为 1，信号量的数量由创建参数决定。

**阻塞前公布等待**——这一步最容易漏，也最关键：

```rust
// 在 sem.down() 之前
if tracked {
    process_inner
        .deadlock
        .set_request(ResourceType::Semaphore, sem_id, tid);
}
drop(process_inner);
sem.down();          // 这里可能睡眠很久
```

如果等到 `down()` 返回后才记录，那么在线程睡眠的整段时间里，其它线程的检测都看不到
「它在等这个资源」，循环等待就无法被发现。**必须在阻塞之前公布**。

**成功获取后登记持有、清除等待**：

```rust
{
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    if tracked {
        process_inner.deadlock.clear_request(tid);
    }
    process_inner
        .deadlock
        .acquire(ResourceType::Semaphore, sem_id, tid);
}
```

`up` / `unlock` 时对应 `release`。

### 2.3 检测算法：只模拟真实的 pending 请求

最初我直接套用教科书上的银行家算法：假设每个线程「可能请求所有尚不持有的资源」，
然后看是否存在安全序列。结果是 `sem2` 被误报为死锁。

原因是银行家算法面向的是**未知的将来请求**，而这里的场景完全不同——线程的请求是
**已知且唯一的**：每个线程只会阻塞在一个具体的资源上。用保守假设会把
「有两个线程根本不请求任何东西、因而必然会释放持有物」这种情形误判成不安全。

于是检测改为只模拟真实的 pending 请求：

```rust
// 把每个线程的 pending 请求映射成扁平资源下标
let mut pending: Vec<Option<usize>> = (0..thread_count)
    .map(|t| self.requests.get(t).copied().flatten()
                .and_then(|(k, i)| flat_index(k, i)))
    .collect();
// 调用者即将等待这个资源
pending[tid] = Some(requested_idx);

// 各资源当前空闲量，扣掉一个留给调用者
let mut available: Vec<usize> = resources
    .iter()
    .map(|(total, alloc)| total.saturating_sub(alloc.iter().sum::<usize>()))
    .collect();
available[requested_idx] = available[requested_idx].saturating_sub(1);

let mut finished = vec![false; thread_count];
// 调用者本身要阻塞，不参与这一轮推演
finished[tid] = true;
loop {
    let mut progressed = false;
    for t in 0..thread_count {
        if finished[t] { continue; }
        let can_finish = match pending[t] {
            None => true,                        // 不等待任何资源，可以跑完
            Some(res) => available[res] > 0,     // 它等的资源现在有空闲
        };
        if can_finish {
            if let Some(res) = pending[t] {
                available[res] -= 1;             // 拿走它等待的那个实例
            }
            for ((_, alloc), avail) in resources.iter().zip(available.iter_mut()) {
                *avail += alloc.get(t).copied().unwrap_or(0);   // 释放它持有的
            }
            finished[t] = true;
            progressed = true;
        }
    }
    if !progressed { break; }
}
// 其余线程都能跑完，说明调用者的等待是有界的
finished.iter().all(|f| *f)
```

要点：

1. **调用者不参与推演**（`finished[tid] = true`）。它是即将阻塞的那个，问的不是
   「它能否跑完」而是「其它线程能否让出它需要的资源」。
2. **`None` 表示不等待**，这种线程一定能跑完并释放全部持有物——这是 `sem2` 能通过
   的关键。如果假设它「可能请求任何资源」，就会误报。
3. **只减一个实例**：每次 `down`/`lock` 只申请一个单位，所以 `available[res] -= 1`
   就够了，不需要向量式的需求矩阵。

### 2.4 自死锁要单独识别

`ch8_deadlock_mutex1` 的情形与循环等待不同：

```rust
let mid = mutex_blocking_create();
assert_eq!(mutex_lock(mid), 0);        // 成功
assert_eq!(mutex_lock(mid), -0xdead);  // 同一线程再次锁 → 自死锁
```

互斥锁只有一个实例，线程自己持有它却又等它，任何调度都无法解开。上面的推演能发现它
（`available` 为 0，等待永远不满足），但显式判断更直接、也不必依赖推演的正确性：

```rust
// a mutex has one instance: holding it and waiting for it is a self
// deadlock that no amount of scheduling can resolve
if kind == ResourceType::Mutex && info.allocated.get(tid).copied().unwrap_or(0) > 0 {
    return false;
}
```

### 2.5 一个容易踩的边界：tid 与表长度

`allocated` 是按需增长的，一个「还没持有任何东西」的线程可能 tid 已经超出了当前
`allocated.len()`。最初我用 `thread_count = allocated.len()` 来分配 `pending`，结果：

```
[kernel] Panicked at src/sync/deadlock.rs:213
index out of bounds: the len is 1 but the index is 1
```

修复是把长度取成三者的最大值：

```rust
let thread_count = resources
    .iter()
    .map(|(_, alloc)| alloc.len())
    .max()
    .unwrap_or(0)
    .max(tid + 1)              // 调用者自己的 tid 必须在范围内
    .max(self.requests.len());  // 有 pending 记录的线程也必须在范围内
```

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `os/src/sync/deadlock.rs` | **新增**：`ProcessDeadlockInfo`、`ResourceInfo`、`ResourceType`、`is_safe` 算法 |
| `os/src/sync/mod.rs` | 导出新模块与类型 |
| `os/src/task/process.rs` | `ProcessControlBlockInner` 增加 `deadlock` 字段 |
| `os/src/syscall/sync.rs` | create 时注册、lock/down 前检测并公布等待、成功后登记、up/unlock 释放；实现 `sys_enable_deadlock_detect` |
| `os/src/config.rs` | 新增 `DEADLOCK_ERROR = -0xdead`、优先级与 stride 常量 |
| `os/src/task/task.rs` | TCB 增加 `priority` / `stride` 及访问方法 |
| `os/src/task/manager.rs` | `fetch` 改为 stride 调度 |
| `os/src/mm/*` | 移植 `translated_byte_buffer_checked`、`map_user_area` / `unmap_user_area` |
| `os/src/syscall/process.rs` | 移植 `sys_get_time` / `sys_mmap` / `sys_munmap` / `sys_spawn` / `sys_set_priority` |
| `os/src/syscall/fs.rs` | 实现 `sys_fstat` / `sys_linkat` / `sys_unlinkat` |
| `os/src/fs/mod.rs`、`fs/inode.rs` | `File` trait 增加默认 `stat`；`OSInode` 实现它；导出 `ROOT_INODE` |
| `easy-fs/src/*` | `DiskInode` 增加 `nlink`；`Inode::link` / `unlink`；`dealloc_inode` |

## 四、验证

### 4.1 环境

| 组件 | 版本 |
| --- | --- |
| Rust | nightly-2024-05-02（rustc 1.80.0-nightly） |
| 目标 | riscv64gc-unknown-none-elf |
| cargo-binutils | 0.4.0 |
| QEMU | 8.2.2 |
| RustSBI | 0.4.1 |
| 文件系统镜像 | `easy-fs-fuse`（ch7 版，支持管道与设备文件） |

### 4.2 结果

```
$ python3 ci-user/check/ch8.py < stdout-ch8
Test passed: 25/25

$ python3 ci-user/check/ch8b.py < stdout-ch8
Test passed: 22/22
```

与死锁检测直接相关的三条：

```
[PASS] found <deadlock test mutex 1 OK!>
[PASS] found <deadlock test semaphore 1 OK!>
[PASS] found <deadlock test semaphore 2 OK!>
```

`ch8b.py` 覆盖的同步原语（本章未改动，用于确认没有回归）：

```
[PASS] found <pipetest passed!>
[PASS] found <mpsc_sem passed!>
[PASS] found <philosopher dining problem with mutex test passed!>
[PASS] found <race adder using spin mutex test passed!>
[PASS] found <sync_sem passed!>
[PASS] found <test_condvar passed!>
[PASS] found <threads with arg test passed!>
[PASS] found <threads test passed!>
```

### 4.3 三个场景的判定过程

**mutex1（应检测到）**：单线程，`allocated[tid] == 1` 且请求同一 mutex，
自死锁分支直接返回 `false` → 用户拿到 `-0xdead`。

**sem1（应检测到）**：三个线程分别持有 sem2 / (sem1+sem2) / sem3，又分别请求
sem1 / sem3 / sem2。推演时把调用者排除，剩余两个线程都在等一个没有空闲实例的资源，
`progressed` 始终为假，`finished` 不全会全 → 判为不安全。

**sem2（必须不误报）**：四个线程，两个线程（tid 2、4）**完全不请求任何资源**。
它们的 `pending` 为 `None`，第一轮就判定可完成并释放持有物，于是 `available` 增加，
其余线程随之也能完成 → 判为安全，不返回错误。这正是「只模拟真实请求」与
「假设每线程可能请求一切」的分水岭。

## 五、遇到的问题

### 5.1 第一次只做单资源检查，sem1 检测不到

最初的 `is_safe` 只针对被请求的那一种资源做检查，看不到跨资源的循环等待。
`sem1` 的实际表现是三个线程全部阻塞、无任何检测输出，直到 30 秒超时。
日志里只有：

```
thread 1 running
thread 3 running
thread 2 running
```

之后沉默——典型的全阻塞。这说明检测必须看**整个资源图**，而不是单个资源。

### 5.2 改成跨资源后 sem2 误报

把检查改为跨所有资源、并按银行家算法假设「每线程可能请求所有未持有的资源」后，
`sem1` 通过了，但 `sem2` 开始误报：

```
Panicked at src/bin/ch8_deadlock_sem2.rs:73, assertion `left == right` failed
```

`sem2` 的第 73 行是 `assert_eq!(failed, 0)`——期望没有线程因死锁退出。
误报的根因是保守假设：两个从不请求资源的线程被当成「可能请求一切」，
导致它们也需要资源才能「完成」，而资源恰好不够。

**修复**：不再假设未来的请求，只用真实的 `pending` 请求推演（见 2.3）。
引入 `requests` 表并在阻塞前 `set_request`，正是为此。

### 5.3 索引越界

修好算法后出现内核 panic：

```
[kernel] Panicked at src/sync/deadlock.rs:213
index out of bounds: the len is 1 but the index is 1
```

`pending` 的按 `thread_count = allocated.len()` 分配，而调用者的 tid 可能已经
等于或超过这个值（它还没持有过任何实例，`allocated` 没被扩展到它）。
修复见 2.5。

### 5.4 调用者不该被判为「无法完成」

修完越界后 `mutex1` 反而失败了：

```
Panicked at src/bin/ch8_deadlock_mutex1.rs:17, assertion `left == right` failed
```

第 17 行是 `assert_eq!(mutex_lock(mid), 0)`——首次加锁本应成功，却被判成死锁。
原因是我把调用者自己的 `pending` 也放进推演，它等的资源当时无空闲，
于是「调用者无法完成」→ 整体判为不安全。

但单线程独占资源的场景**本来就是该阻塞一会儿的**，不是死锁。正确语义是：
调用者会阻塞，只要**其它线程能让出它需要的资源**，这次等待就是有界的。
修复即把调用者排除出推演（`finished[tid] = true`），只考察其余线程能否排空。

## 六、小结

死锁检测这部分最值得记住的是**「模拟什么」这个建模选择**：

- 用银行家算法的保守假设（每线程可能请求一切），会把「有线程根本不请求」的合法场景
  误判为死锁——`sem2` 就是这么挂的。
- 只用真实的 pending 请求，则既能抓住 `sem1` 的跨资源循环等待，又不会冤枉 `sem2`。

两者的差别不在于算法复杂度，而在于对「线程接下来会请求什么」的假设。在批处理式的
教学内核里，请求是显式且唯一的，因此后者更贴合实际。

第二个教训是**记账时机**：等待必须在阻塞**之前**公布。若在 `down()` 返回后记录，
线程睡眠期间它对其它线程是「透明的」，循环等待就永远拼不出来。这类「状态发布顺序」
问题在并发代码里很常见，且通常表现为「偶发卡死」而不是明确报错。

第三个是**语义边界**：调用者即将阻塞，不能要求它「能自己完成」。把调用者排除出
推演、只检查其余线程能否排空，才是「这次等待是否有界」的正确问法。