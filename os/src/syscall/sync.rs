use crate::sync::{Condvar, Mutex, MutexBlocking, MutexSpin, ResourceType, Semaphore, REJECT};
use crate::task::{block_current_and_run_next, current_process, current_task};
use crate::timer::{add_timer, get_time_ms};
use alloc::sync::Arc;

/// Read the tid of the running thread.
fn current_tid() -> usize {
    current_task()
        .unwrap()
        .inner_exclusive_access()
        .res
        .as_ref()
        .unwrap()
        .tid
}

/// sleep syscall
pub fn sys_sleep(ms: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_sleep",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_tid()
    );
    let expire_ms = get_time_ms() + ms;
    let task = current_task().unwrap();
    add_timer(expire_ms, task);
    block_current_and_run_next();
    0
}
/// mutex create syscall
pub fn sys_mutex_create(blocking: bool) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_mutex_create",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let mutex: Option<Arc<dyn Mutex>> = if !blocking {
        Some(Arc::new(MutexSpin::new()))
    } else {
        Some(Arc::new(MutexBlocking::new()))
    };
    let mut process_inner = process.inner_exclusive_access();
    let id = if let Some(id) = process_inner
        .mutex_list
        .iter()
        .enumerate()
        .find(|(_, item)| item.is_none())
        .map(|(id, _)| id)
    {
        process_inner.mutex_list[id] = mutex;
        id
    } else {
        process_inner.mutex_list.push(mutex);
        process_inner.mutex_list.len() - 1
    };
    // a mutex always has exactly one instance
    process_inner
        .deadlock
        .register(ResourceType::Mutex, id, 1);
    id as isize
}
/// mutex lock syscall
pub fn sys_mutex_lock(mutex_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_mutex_lock",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    let mutex = Arc::clone(process_inner.mutex_list[mutex_id].as_ref().unwrap());
    let tid = current_tid();
    // Reject the request instead of blocking forever when it would deadlock.
    // `is_safe` accounts for the case of re-locking a mutex this thread holds.
    if process_inner.deadlock.enabled
        && !process_inner
            .deadlock
            .is_safe(ResourceType::Mutex, mutex_id, tid)
    {
        return REJECT;
    }
    // Publish the wait before blocking: while this thread sleeps inside `lock`,
    // another thread's safety check has to see what we are waiting for.
    let tracked = process_inner.deadlock.enabled;
    if tracked {
        process_inner
            .deadlock
            .set_request(ResourceType::Mutex, mutex_id, tid);
    }
    drop(process_inner);
    drop(process);
    mutex.lock();
    // record the acquisition after the lock actually succeeded, so the table
    // reflects what this thread really holds
    {
        let process = current_process();
        let mut process_inner = process.inner_exclusive_access();
        if tracked {
            process_inner.deadlock.clear_request(tid);
        }
        process_inner
            .deadlock
            .acquire(ResourceType::Mutex, mutex_id, tid);
    }
    0
}
/// mutex unlock syscall
pub fn sys_mutex_unlock(mutex_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_mutex_unlock",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let process_inner = process.inner_exclusive_access();
    let mutex = Arc::clone(process_inner.mutex_list[mutex_id].as_ref().unwrap());
    drop(process_inner);
    drop(process);
    mutex.unlock();
    // the caller no longer holds this mutex
    {
        let process = current_process();
        let mut process_inner = process.inner_exclusive_access();
        process_inner
            .deadlock
            .release(ResourceType::Mutex, mutex_id, current_tid());
    }
    0
}
/// semaphore create syscall
pub fn sys_semaphore_create(res_count: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_semaphore_create",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    let id = if let Some(id) = process_inner
        .semaphore_list
        .iter()
        .enumerate()
        .find(|(_, item)| item.is_none())
        .map(|(id, _)| id)
    {
        process_inner.semaphore_list[id] = Some(Arc::new(Semaphore::new(res_count)));
        id
    } else {
        process_inner
            .semaphore_list
            .push(Some(Arc::new(Semaphore::new(res_count))));
        process_inner.semaphore_list.len() - 1
    };
    // a semaphore's instance count is decided here and never changes
    process_inner
        .deadlock
        .register(ResourceType::Semaphore, id, res_count);
    id as isize
}
/// semaphore up syscall
pub fn sys_semaphore_up(sem_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_semaphore_up",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let process_inner = process.inner_exclusive_access();
    let sem = Arc::clone(process_inner.semaphore_list[sem_id].as_ref().unwrap());
    drop(process_inner);
    sem.up();
    // whoever was woken by this up now holds an instance; the releasing thread
    // also gives one back, so only the holder bookkeeping of the woken thread
    // changes. Record the release for the caller.
    {
        let process = current_process();
        let mut process_inner = process.inner_exclusive_access();
        process_inner
            .deadlock
            .release(ResourceType::Semaphore, sem_id, current_tid());
    }
    0
}
/// semaphore down syscall
pub fn sys_semaphore_down(sem_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_semaphore_down",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_tid()
    );
    let tid = current_tid();
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    let sem = Arc::clone(process_inner.semaphore_list[sem_id].as_ref().unwrap());
    // Reject instead of blocking forever when the request would deadlock.
    if process_inner.deadlock.enabled
        && !process_inner
            .deadlock
            .is_safe(ResourceType::Semaphore, sem_id, tid)
    {
        return REJECT;
    }
    // Publish the wait before blocking: while this thread sleeps inside `down`,
    // another thread's safety check has to see that we are waiting for `sem_id`.
    let tracked = process_inner.deadlock.enabled;
    if tracked {
        process_inner
            .deadlock
            .set_request(ResourceType::Semaphore, sem_id, tid);
    }
    drop(process_inner);
    drop(process);
    sem.down();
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
    0
}
/// condvar create syscall
pub fn sys_condvar_create() -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_condvar_create",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    let id = if let Some(id) = process_inner
        .condvar_list
        .iter()
        .enumerate()
        .find(|(_, item)| item.is_none())
        .map(|(id, _)| id)
    {
        process_inner.condvar_list[id] = Some(Arc::new(Condvar::new()));
        id
    } else {
        process_inner
            .condvar_list
            .push(Some(Arc::new(Condvar::new())));
        process_inner.condvar_list.len() - 1
    };
    id as isize
}
/// condvar signal syscall
pub fn sys_condvar_signal(condvar_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_condvar_signal",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let process_inner = process.inner_exclusive_access();
    let condvar = Arc::clone(process_inner.condvar_list[condvar_id].as_ref().unwrap());
    drop(process_inner);
    condvar.signal();
    0
}
/// condvar wait syscall
pub fn sys_condvar_wait(condvar_id: usize, mutex_id: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_condvar_wait",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_task()
            .unwrap()
            .inner_exclusive_access()
            .res
            .as_ref()
            .unwrap()
            .tid
    );
    let process = current_process();
    let process_inner = process.inner_exclusive_access();
    let condvar = Arc::clone(process_inner.condvar_list[condvar_id].as_ref().unwrap());
    let mutex = Arc::clone(process_inner.mutex_list[mutex_id].as_ref().unwrap());
    drop(process_inner);
    condvar.wait(mutex);
    0
}
/// enable deadlock detection syscall
///
/// Turning detection on makes `mutex_lock` and `semaphore_down` check whether the
/// request can safely block before it does; an unsafe request returns
/// `-0xdead` immediately instead of hanging. Turning it off restores the plain
/// blocking behaviour.
pub fn sys_enable_deadlock_detect(enabled: usize) -> isize {
    trace!(
        "kernel:pid[{}] tid[{}] sys_enable_deadlock_detect [{}]",
        current_task().unwrap().process.upgrade().unwrap().getpid(),
        current_tid(),
        enabled
    );
    let process = current_process();
    let mut process_inner = process.inner_exclusive_access();
    process_inner.deadlock.enabled = enabled != 0;
    0
}
