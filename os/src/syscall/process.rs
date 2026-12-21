use crate::{
    fs::{open_file, OpenFlags},
    mm::{
        translated_byte_buffer_checked, translated_ref, translated_refmut, translated_str,
        MapPermission, VirtAddr,
    },
    task::{
        current_process, current_task, current_user_token, exit_current_and_run_next, pid2process,
        suspend_current_and_run_next, SignalFlags,
    },
    timer::get_time_us,
};
use alloc::{string::String, sync::Arc, vec::Vec};

#[repr(C)]
#[derive(Debug)]
pub struct TimeVal {
    pub sec: usize,
    pub usec: usize,
}

/// exit syscall
///
/// exit the current task and run the next task in task list
pub fn sys_exit(exit_code: i32) -> ! {
    trace!(
        "kernel:pid[{}] sys_exit",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    exit_current_and_run_next(exit_code);
    panic!("Unreachable in sys_exit!");
}
/// yield syscall
pub fn sys_yield() -> isize {
    //trace!("kernel: sys_yield");
    suspend_current_and_run_next();
    0
}
/// getpid syscall
pub fn sys_getpid() -> isize {
    trace!(
        "kernel: sys_getpid pid:{}",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    current_task().unwrap().process.upgrade().unwrap().getpid() as isize
}
/// fork child process syscall
pub fn sys_fork() -> isize {
    trace!(
        "kernel:pid[{}] sys_fork",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    let current_process = current_process();
    let new_process = current_process.fork();
    let new_pid = new_process.getpid();
    // modify trap context of new_task, because it returns immediately after switching
    let new_process_inner = new_process.inner_exclusive_access();
    let task = new_process_inner.tasks[0].as_ref().unwrap();
    let trap_cx = task.inner_exclusive_access().get_trap_cx();
    // we do not have to move to next instruction since we have done it before
    // for child process, fork returns 0
    trap_cx.x[10] = 0;
    new_pid as isize
}
/// exec syscall
pub fn sys_exec(path: *const u8, mut args: *const usize) -> isize {
    trace!(
        "kernel:pid[{}] sys_exec",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    let token = current_user_token();
    let path = translated_str(token, path);
    let mut args_vec: Vec<String> = Vec::new();
    loop {
        let arg_str_ptr = *translated_ref(token, args);
        if arg_str_ptr == 0 {
            break;
        }
        args_vec.push(translated_str(token, arg_str_ptr as *const u8));
        unsafe {
            args = args.add(1);
        }
    }
    if let Some(app_inode) = open_file(path.as_str(), OpenFlags::RDONLY) {
        let all_data = app_inode.read_all();
        let process = current_process();
        let argc = args_vec.len();
        process.exec(all_data.as_slice(), args_vec);
        // return argc because cx.x[10] will be covered with it later
        argc as isize
    } else {
        -1
    }
}

/// waitpid syscall
///
/// If there is not a child process whose pid is same as given, return -1.
/// Else if there is a child process but it is still running, return -2.
pub fn sys_waitpid(pid: isize, exit_code_ptr: *mut i32) -> isize {
    //trace!("kernel: sys_waitpid");
    let process = current_process();
    // find a child process

    let mut inner = process.inner_exclusive_access();
    if !inner
        .children
        .iter()
        .any(|p| pid == -1 || pid as usize == p.getpid())
    {
        return -1;
        // ---- release current PCB
    }
    let pair = inner.children.iter().enumerate().find(|(_, p)| {
        // ++++ temporarily access child PCB exclusively
        p.inner_exclusive_access().is_zombie && (pid == -1 || pid as usize == p.getpid())
        // ++++ release child PCB
    });
    if let Some((idx, _)) = pair {
        let child = inner.children.remove(idx);
        // confirm that child will be deallocated after being removed from children list
        assert_eq!(Arc::strong_count(&child), 1);
        let found_pid = child.getpid();
        // ++++ temporarily access child PCB exclusively
        let exit_code = child.inner_exclusive_access().exit_code;
        // ++++ release child PCB
        *translated_refmut(inner.memory_set.token(), exit_code_ptr) = exit_code;
        found_pid as isize
    } else {
        -2
    }
    // ---- release current PCB automatically
}

/// kill syscall
pub fn sys_kill(pid: usize, signal: u32) -> isize {
    trace!(
        "kernel:pid[{}] sys_kill",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    if let Some(process) = pid2process(pid) {
        if let Some(flag) = SignalFlags::from_bits(signal) {
            process.inner_exclusive_access().signals |= flag;
            0
        } else {
            -1
        }
    } else {
        -1
    }
}

/// get_time syscall
///
/// `ts` is a user virtual address, so it is written through the page table
/// rather than a plain kernel pointer. `translated_byte_buffer_checked` walks
/// the pages backing the range, which also covers a `TimeVal` whose two fields
/// straddle a page boundary.
pub fn sys_get_time(ts: *mut TimeVal, _tz: usize) -> isize {
    trace!(
        "kernel:pid[{}] sys_get_time",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    let us = get_time_us();
    let time_val = TimeVal {
        sec: us / 1_000_000,
        usec: us % 1_000_000,
    };
    let src = unsafe {
        core::slice::from_raw_parts(
            &time_val as *const TimeVal as *const u8,
            core::mem::size_of::<TimeVal>(),
        )
    };
    let Some(dst) =
        translated_byte_buffer_checked(current_user_token(), ts as *const u8, src.len(), true)
    else {
        return -1;
    };
    let mut written = 0;
    for buf in dst {
        let take = buf.len().min(src.len() - written);
        buf[..take].copy_from_slice(&src[written..written + take]);
        written += take;
        if written == src.len() {
            break;
        }
    }
    0
}

/// Build the map permission from the `prot` bits used by the tests.
///
/// The tests pass `3` for read-write, `1` for read-only and `2` for write-only.
/// `2` is rejected because RISC-V has no write-only user page: a writable page
/// is always readable, so such a mapping cannot be honoured.
fn permission_from_prot(prot: usize) -> Option<MapPermission> {
    let mut permission = MapPermission::U;
    let mut any = false;
    if prot & 1 != 0 {
        permission |= MapPermission::R;
        any = true;
    }
    if prot & 2 != 0 {
        permission |= MapPermission::W;
        any = true;
    }
    if prot & 4 != 0 {
        permission |= MapPermission::X;
        any = true;
    }
    // unknown bits, no permission at all, or write-only are all invalid
    if !any || prot & !7 != 0 || (prot & 2 != 0 && prot & 1 == 0) {
        return None;
    }
    Some(permission)
}

/// mmap syscall
///
/// Map a user area at a page aligned `start` with length `len`.
pub fn sys_mmap(start: usize, len: usize, prot: usize) -> isize {
    trace!(
        "kernel:pid[{}] sys_mmap",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    if !VirtAddr(start).aligned() {
        return -1;
    }
    let Some(permission) = permission_from_prot(prot) else {
        return -1;
    };
    if current_process().mmap(start, len, permission) {
        0
    } else {
        -1
    }
}

/// munmap syscall
///
/// Unmap the user area that exactly covers `[start, start + len)`.
pub fn sys_munmap(start: usize, len: usize) -> isize {
    trace!(
        "kernel:pid[{}] sys_munmap",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    if !VirtAddr(start).aligned() {
        return -1;
    }
    if current_process().munmap(start, len) {
        0
    } else {
        -1
    }
}

/// change data segment size
// pub fn sys_sbrk(size: i32) -> isize {
//     trace!("kernel:pid[{}] sys_sbrk", current_task().unwrap().process.upgrade().unwrap().getpid());
//     if let Some(old_brk) = current_task().unwrap().change_program_brk(size) {
//         old_brk as isize
//     } else {
//     -1
// }

/// spawn syscall
///
/// Create a new process from the named program and make it runnable. Unlike
/// `fork` + `exec`, the child does not inherit the caller's address space: the
/// program image is read from the filesystem and a brand new `MemorySet` is
/// built from it, so no page of the caller is copied.
pub fn sys_spawn(path: *const u8) -> isize {
    trace!(
        "kernel:pid[{}] sys_spawn",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    let token = current_user_token();
    let path = translated_str(token, path);
    let Some(app_inode) = open_file(path.as_str(), OpenFlags::RDONLY) else {
        return -1;
    };
    let all_data = app_inode.read_all();
    let parent = current_process();
    let child = crate::task::ProcessControlBlock::new(all_data.as_slice());
    // link the child into the caller so that waitpid can collect it
    child.inner_exclusive_access().parent = Some(Arc::downgrade(&parent));
    parent
        .inner_exclusive_access()
        .children
        .push(Arc::clone(&child));
    child.getpid() as isize
}

/// set priority syscall
///
/// Set the priority of the calling thread. Returns the new priority, or -1 when
/// `prio` is below the minimum. A larger priority means more CPU time under the
/// stride scheduler.
pub fn sys_set_priority(prio: isize) -> isize {
    trace!(
        "kernel:pid[{}] sys_set_priority",
        current_task().unwrap().process.upgrade().unwrap().getpid()
    );
    match current_task().unwrap().set_priority(prio) {
        Some(new_prio) => new_prio as isize,
        None => -1,
    }
}
