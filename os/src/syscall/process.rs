//! Process management syscalls
use crate::{
    task::{current_syscall_count, exit_current_and_run_next, suspend_current_and_run_next},
    timer::get_time_us,
};

/// `trace_request` value of `sys_trace`: read one byte from user memory
const TRACE_READ: usize = 0;
/// `trace_request` value of `sys_trace`: write one byte to user memory
const TRACE_WRITE: usize = 1;
/// `trace_request` value of `sys_trace`: how many times a syscall was requested
const TRACE_SYSCALL: usize = 2;

#[repr(C)]
#[derive(Debug)]
pub struct TimeVal {
    pub sec: usize,
    pub usec: usize,
}

/// task exits and submit an exit code
pub fn sys_exit(exit_code: i32) -> ! {
    trace!("[kernel] Application exited with code {}", exit_code);
    exit_current_and_run_next();
    panic!("Unreachable in sys_exit!");
}

/// current task gives up resources for other tasks
pub fn sys_yield() -> isize {
    trace!("kernel: sys_yield");
    suspend_current_and_run_next();
    0
}

/// get time with second and microsecond
pub fn sys_get_time(ts: *mut TimeVal, _tz: usize) -> isize {
    trace!("kernel: sys_get_time");
    let us = get_time_us();
    unsafe {
        *ts = TimeVal {
            sec: us / 1_000_000,
            usec: us % 1_000_000,
        };
    }
    0
}

/// Trace the running task.
///
/// `trace_request` selects the sub-request:
/// - `TRACE_READ`: read the byte at user address `id` and return it.
/// - `TRACE_WRITE`: write the low byte of `data` to user address `id`.
/// - `TRACE_SYSCALL`: return how many times syscall `id` was requested by this
///   task, including the `sys_trace` request being served right now.
///
/// Returns `-1` when the address is not accessible or the request is unknown.
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    trace!("kernel: sys_trace");
    match trace_request {
        TRACE_READ => {
            if !user_range_accessible(id, 1) {
                return -1;
            }
            unsafe { (id as *const u8).read_volatile() as isize }
        }
        TRACE_WRITE => {
            if !user_range_accessible(id, 1) {
                return -1;
            }
            unsafe { (id as *mut u8).write_volatile(data as u8) };
            0
        }
        // The dispatcher already counted this very syscall before calling us,
        // so the returned number naturally includes the current request.
        TRACE_SYSCALL => current_syscall_count(id) as isize,
        _ => -1,
    }
}

/// Whether `[addr, addr + len)` lies in user memory of the running task.
///
/// In chapter 3 each app is loaded into a fixed slot of the app area and gets a
/// dedicated static user stack, so the user address space of the running task is
/// just a couple of regions that can be validated by address range alone.
fn user_range_accessible(addr: usize, len: usize) -> bool {
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let apps_start = crate::config::APP_BASE_ADDRESS;
    let apps_end = apps_start + crate::config::APP_SIZE_LIMIT * crate::config::MAX_APP_NUM;
    let (stacks_start, stacks_end) = crate::loader::user_stack_range();
    (addr >= apps_start && end <= apps_end) || (addr >= stacks_start && end <= stacks_end)
}