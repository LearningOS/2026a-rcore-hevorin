//! Process management syscalls
use crate::mm::{translated_byte_buffer_checked, MapPermission, VirtAddr};
use crate::task::{
    change_program_brk, current_syscall_count, current_user_token, exit_current_and_run_next,
    map_current_user_area, suspend_current_and_run_next, unmap_current_user_area,
};
use crate::timer::get_time_us;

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
pub fn sys_exit(_exit_code: i32) -> ! {
    trace!("kernel: sys_exit");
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
///
/// `ts` is a user virtual address, so it cannot be written through a plain
/// kernel pointer. `translated_byte_buffer` walks the page table and returns the
/// physical slices backing the range, which also takes care of the case hinted
/// in the template: a `TimeVal` whose two `usize` fields straddle two pages.
pub fn sys_get_time(ts: *mut TimeVal, _tz: usize) -> isize {
    trace!("kernel: sys_get_time");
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
    let Some(dst) = translated_byte_buffer_checked(
        current_user_token(),
        ts as *const u8,
        src.len(),
        true,
    ) else {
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

/// Trace the running task.
///
/// `trace_request` selects the sub-request:
/// - `TRACE_READ`: read the byte at user address `id` and return it.
/// - `TRACE_WRITE`: write the low byte of `data` to user address `id`.
/// - `TRACE_SYSCALL`: return how many times syscall `id` was requested by this
///   task, including the `sys_trace` request being served right now.
///
/// Returns `-1` when the address is not mapped or lacks the needed permission,
/// and the request is unknown.
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    trace!("kernel: sys_trace");
    match trace_request {
        TRACE_READ => match user_read_byte(id) {
            Some(byte) => byte as isize,
            None => -1,
        },
        TRACE_WRITE => {
            if user_write_byte(id, data as u8) {
                0
            } else {
                -1
            }
        }
        // The dispatcher already counted this very syscall before calling us,
        // so the returned number naturally includes the current request.
        TRACE_SYSCALL => current_syscall_count(id) as isize,
        _ => -1,
    }
}

/// Read one byte from user address `addr`, or `None` if it is not readable.
fn user_read_byte(addr: usize) -> Option<u8> {
    let token = current_user_token();
    let bufs = translated_byte_buffer_checked(token, addr as *const u8, 1, false)?;
    bufs.first().map(|buf| buf[0])
}

/// Write one byte to user address `addr`, returning whether it succeeded.
fn user_write_byte(addr: usize, value: u8) -> bool {
    let token = current_user_token();
    match translated_byte_buffer_checked(token, addr as *const u8, 1, true) {
        Some(mut bufs) => match bufs.first_mut() {
            Some(buf) => {
                buf[0] = value;
                true
            }
            None => false,
        },
        None => false,
    }
}

/// Build the map permission from the `prot` bits used by the tests.
///
/// The tests pass `3` for read-write, `1` for read-only and `2` for
/// write-only. `2` is rejected because RISC-V has no write-only user page: a
/// writable page is always readable, so such a mapping cannot be honoured.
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

/// Map a user area at a page aligned `start` with length `len`.
pub fn sys_mmap(start: usize, len: usize, prot: usize) -> isize {
    trace!("kernel: sys_mmap");
    if !VirtAddr(start).aligned() {
        return -1;
    }
    let Some(permission) = permission_from_prot(prot) else {
        return -1;
    };
    if map_current_user_area(start, len, permission) {
        0
    } else {
        -1
    }
}

/// Unmap the user area that exactly covers `[start, start + len)`.
pub fn sys_munmap(start: usize, len: usize) -> isize {
    trace!("kernel: sys_munmap");
    if !VirtAddr(start).aligned() {
        return -1;
    }
    if unmap_current_user_area(start, len) {
        0
    } else {
        -1
    }
}

/// change data segment size
pub fn sys_sbrk(size: i32) -> isize {
    trace!("kernel: sys_sbrk");
    if let Some(old_brk) = change_program_brk(size) {
        old_brk as isize
    } else {
        -1
    }
}