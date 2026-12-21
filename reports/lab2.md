# 实验二（lab2）：mmap 与 munmap 的实现

> **说明**：本报告对应第四章（虚拟内存）。第五章的进程模型把「当前任务」从全局
> `TASK_MANAGER` 的 `current_task` 索引改成了 `PROCESSOR` 持有的 `Arc<TaskControlBlock>`，
> 因此第五章中这些接口的挂载点变为 `TaskControlBlock::mmap` / `munmap`，
> `sys_mmap` / `sys_munmap` 直接调用 `current_task().unwrap().mmap(...)`，
> 不再需要 `TaskManager` 的转发封装。映射规则本身（对齐、重叠、权限、精确匹配）
> 完全沿用，并且通过了 `check/ch5.py` 中 `Test 04_4` / `Test 04_5` / `Test 04_6`
> 三条断言。

## 一、实验目标

为每个任务实现按页的虚拟内存映射与解除映射：

| 系统调用 | 编号 | 参数 | 返回值 |
| --- | --- | --- | --- |
| `mmap` | 222 | `start` 起始地址、`len` 长度、`prot` 权限 | `0` 成功，`-1` 失败 |
| `munmap` | 215 | `start` 起始地址、`len` 长度 | `0` 成功，`-1` 失败 |

`prot` 的取值由测试程序确定：

| 值 | 含义 | 是否合法 |
| --- | --- | --- |
| `1` | 只读 | 合法 |
| `2` | 只写 | **非法**（RISC-V 不存在只写用户页） |
| `3` | 读写 | 合法 |
| `0` | 无权限 | 非法 |
| `3 \| 8 = 11` | 含未知位 | 非法 |

## 二、设计思路

### 2.1 复用已有的 `MapArea` 机制

第四章的 `MemorySet` 已经用 `MapArea` + `VPNRange` 描述一段连续的虚拟页到物理页的映射，
并且提供 `map` / `unmap` / `append_to` / `shrink_to`。`mmap` 本质上是「动态插入一个
`MapArea`」，因此不需要新造数据结构，只需在 `MemorySet` 上增加两个受控入口。

`MapArea::new` 内部已经做了 `start.floor()` 与 `end.ceil()`，所以结束地址不必对齐。

### 2.2 `mmap`：对齐、权限、重叠三重校验

```rust
pub fn map_user_area(
    &mut self,
    start_va: VirtAddr,
    end_va: VirtAddr,
    permission: MapPermission,
) -> bool {
    if !start_va.aligned() || start_va >= end_va {
        return false;
    }
    if self.overlaps(start_va, end_va) {
        return false;
    }
    self.push(
        MapArea::new(start_va, end_va, MapType::Framed, permission),
        None,
    );
    true
}
```

三个要点：

1. **只要求 `start_va` 对齐**。`end_va` 交给 `MapArea` 向上取整。
   这一点最初写错成「两端都必须对齐」，导致 `ch4_unmap` 的
   `mmap(start - len, len + 1)` 被拒（`len + 1 = 4097` 使结束地址不对齐），测试一直停在
   15/16。

2. **重叠检测**：

```rust
fn overlaps(&self, start_va: VirtAddr, end_va: VirtAddr) -> bool {
    let (start_vpn, end_vpn) = (start_va.floor(), end_va.ceil());
    self.areas.iter().any(|area| {
        start_vpn < area.vpn_range.get_end() && area.vpn_range.get_start() < end_vpn
    })
}
```

   这是标准的区间相交判断（`a.start < b.end && b.start < a.end`），两个方向都要比，
   只比一个方向会漏掉「新区间完全包住旧区间」的情况。`ch4_mmap3` 的
   `mmap(start - len, len + 1)` 就是靠这个返回 -1。

3. **用 `Framed` 而非 `Identical`**：用户页必须有独立的物理页，不能与虚拟地址直接对应
   （否则等于把物理内存暴露给用户）。

### 2.3 `prot` 到 `MapPermission` 的转换

```rust
fn permission_from_prot(prot: usize) -> Option<MapPermission> {
    let mut permission = MapPermission::U;
    let mut any = false;
    if prot & 1 != 0 { permission |= MapPermission::R; any = true; }
    if prot & 2 != 0 { permission |= MapPermission::W; any = true; }
    if prot & 4 != 0 { permission |= MapPermission::X; any = true; }
    // unknown bits, no permission at all, or write-only are all invalid
    if !any || prot & !7 != 0 || (prot & 2 != 0 && prot & 1 == 0) {
        return None;
    }
    Some(permission)
}
```

`prot & 2 != 0 && prot & 1 == 0` 这一条对应测试里的 `prot = 2`：
RISC-V 的页表项允许 `W=1 R=0`，但在用户态下不可用的组合，硬件会直接触发异常。
`ch4_mmap2` 的注释也指出了这点：

```rust
// *addr = start as u8; // can't write, R == 0 && W == 1 is illegal in riscv
assert!(*addr != 0);
```

因此返回 -1 是正确行为。`ch4_mmap1` 则用 `prot = 1`（只读）成功映射，然后故意写入，
期望触发页错误被杀——这验证了权限确实被下发到页表项，而不是「映射了就全放开」。

### 2.4 `munmap`：要求精确匹配

```rust
pub fn unmap_user_area(&mut self, start_va: VirtAddr, end_va: VirtAddr) -> bool {
    if !start_va.aligned() || !end_va.aligned() || start_va >= end_va {
        return false;
    }
    let Some(idx) = self.find_area_containing(start_va, end_va) else {
        return false;
    };
    let area = &self.areas[idx];
    // require an exact boundary match, not merely containment
    if area.vpn_range.get_start() != start_va.floor()
        || area.vpn_range.get_end() != end_va.ceil()
    {
        return false;
    }
    self.areas.remove(idx).unmap(&mut self.page_table);
    true
}
```

与 `mmap` 相反，`munmap` 的**两端都必须对齐**，且必须与某个 `MapArea` 的边界完全一致。
这样做的依据是 `ch4_unmap2`：

```rust
assert_eq!(0, mmap(start, len, prot));
assert_eq!(munmap(start, len + 1), -1);   // 跨到下一页，不匹配
assert_eq!(munmap(start + 1, len - 1), -1); // 起始未对齐
```

如果允许部分释放，`MapArea` 就得支持「挖洞」，需要把一段区间拆成两段，复杂度和出错概率
都显著上升。要求精确匹配既满足测试，也保证调用者不能释放自己没申请过的页。

`remove(idx)` 返回被移除的 `MapArea` 的所有权，随后 `unmap` 遍历其中的
`VPNRange` 逐页清除页表项，并把 `data_frames` 里的 `FrameTracker` 一并丢弃——
`FrameTracker` 的 `Drop` 会把物理页归还给帧分配器，因此不会泄漏。

### 2.5 任务侧封装

`syscall` 层不应直接操作 `MemorySet`，因此把操作下放到 TCB，再由 `TaskManager` 提供
「当前任务」的转发：

```rust
// task/task.rs
pub fn mmap(&mut self, start: usize, len: usize, permission: MapPermission) -> bool {
    let Some(end) = start.checked_add(len) else { return false; };
    self.memory_set
        .map_user_area(VirtAddr(start), VirtAddr(end), permission)
}

pub fn munmap(&mut self, start: usize, len: usize) -> bool {
    let Some(end) = start.checked_add(len) else { return false; };
    self.memory_set.unmap_user_area(VirtAddr(start), VirtAddr(end))
}
```

`checked_add` 防止 `start + len` 溢出回绕成一个小地址，从而绕过后续的对齐与重叠检查。

## 三、改动清单

| 文件 | 改动 |
| --- | --- |
| `os/src/mm/memory_set.rs` | 新增 `map_user_area()` / `unmap_user_area()` / `overlaps()` / `find_area_containing()` |
| `os/src/task/task.rs` | TCB 新增 `mmap()` / `munmap()` |
| `os/src/task/mod.rs` | 新增 `map_current_user_area()` / `unmap_current_user_area()` |
| `os/src/syscall/process.rs` | 实现 `sys_mmap` / `sys_munmap` 与 `permission_from_prot()` |

## 四、验证

### 4.1 测试用例覆盖的行为

| 用例 | 验证点 | 期望 |
| --- | --- | --- |
| `ch4_mmap0` | 基本映射、整页读回 | `Test 04_1 OK!` |
| `ch4_mmap1` | 只读页写入 | 页错误被杀，不输出 error |
| `ch4_mmap2` | 只写权限 | 页错误被杀，不输出 error |
| `ch4_mmap3` | 4 种非法参数 | 全部返回 -1，`Test 04_4 test OK!` |
| `ch4_unmap` | 映射 → 释放 → 跨区重新映射 | `Test 04_5 ummap OK!` |
| `ch4_unmap2` | 部分/错位释放 | 返回 -1，`Test 04_6 ummap2 OK!` |
| `ch4b_sbrk` | 堆增长/收缩与失败路径 | `Test sbrk almost OK!` |

`ch4_mmap3` 的四个断言正好对应 `map_user_area` 的三重校验：

```rust
assert_eq!(mmap(start - len, len + 1, prot), -1); // 与前一块重叠
assert_eq!(mmap(start + len + 1, len, prot), -1); // 起点未对齐
assert_eq!(mmap(start + len, len, 0), -1);        // prot = 0
assert_eq!(mmap(start + len, len, prot | 8), -1); // 含未知位
```

### 4.2 结果

```
$ python3 ci-user/check/ch4.py < stdout-ch4
Test passed: 16/16

$ python3 ci-user/check/ch4b.py < stdout-ch4
Test passed: 5/5
```

相关断言：

```
[PASS] found <Test 04_1 OK!>
[PASS] found <Test 04_4 test OK!>
[PASS] found <Test 04_5 ummap OK!>
[PASS] found <Test 04_6 ummap2 OK!>
[PASS] not found <Test sbrk failed!>
[PASS] not found <Should cause error, Test 04_2 fail!>
[PASS] not found <Should cause error, Test 04_3 fail!>
```

### 4.3 `sbrk` 未改动

`sys_sbrk` 与 `TaskControlBlock::change_program_brk` 由模板提供，调用 `shrink_to` /
`append_to`，本次未修改。`ch4b_sbrk` 的通过说明这些既有路径与新增的 `mmap` 逻辑没有冲突：
两者操作的是 `areas` 中不同的区间（`sbrk` 固定从 `heap_bottom` 开始，`mmap` 用任意地址），
重叠检测能正确区分。

## 五、遇到的问题

### 5.1 mmap 的 `len` 是否需要页对齐

最初我把 `end_va.aligned()` 也加进了 `mmap` 的前置条件，结果 `ch4_unmap` 卡住：

```rust
assert_eq!(mmap(start - len, len + 1, prot), 0);  // len + 1 = 4097
```

`4097` 不是页的整数倍，结束地址 `0x0FFFE001` 不对齐，被我的检查拒掉，返回 -1，
后续写入全部失败，`Test 04_5 ummap OK!` 从未输出，总分停在 15/16。

修正思路：`mmap` 的语义是「覆盖 `[start, start+len)` 所需的页面」，
`MapArea::new` 本来就会 `end.ceil()`，所以结束地址无需对齐。只有 `start` 必须对齐
——否则「映射 0x10000005 开始的 4096 字节」到底该映射哪些页会有歧义。

而 `munmap` 反而必须两端对齐：它要精确匹配某个已有 `MapArea` 的边界，不对齐就无从谈起。

### 5.2 `MAX_SYSCALL_NUM` 重复定义

同 lab1 的 5.1，第四章模板已有该常量，重复定义触发 `E0428`。

## 六、小结

`mmap` / `munmap` 的骨架在模板里其实已经具备（`MapArea`、`VPNRange`、`map`/`unmap`），
真正需要自己想清楚的是三个边界语义：

1. **对齐规则不对称**：`mmap` 只需起始对齐（结束向上取整），`munmap` 需两端对齐。
   这个不对称来自「映射是创建新事物，释放是精确销毁已存在的事物」。
2. **重叠判断要双向比较**：`a.start < b.end && b.start < a.end`，只比一侧会漏判包含关系。
3. **权限组合要主动拒绝非法值**：`prot = 2`（只写）在 RISC-V 用户态无法实现，
   若默默映射成 `W` 而不带 `R`，硬件行为不可预期；显式返回 -1 更安全。

另外 `checked_add` 这类溢出防护在涉及用户输入的地方都不能省，否则 `start + len` 回绕
可以绕过所有后续检查。