//! Types related to task management

use super::TaskContext;
use crate::config::MAX_SYSCALL_NUM;

/// The task control block (TCB) of a task.
#[derive(Copy, Clone)]
pub struct TaskControlBlock {
    /// The task status in it's lifecycle
    pub task_status: TaskStatus,
    /// The task context
    pub task_cx: TaskContext,
    /// Per-task table recording how many times each syscall was requested,
    /// indexed by syscall id.
    pub syscall_times: [u32; MAX_SYSCALL_NUM],
}

/// The status of a task
#[derive(Copy, Clone, PartialEq)]
pub enum TaskStatus {
    /// uninitialized
    UnInit,
    /// ready to run
    Ready,
    /// running
    Running,
    /// exited
    Exited,
}

impl TaskControlBlock {
    /// Create a task control block whose syscall counters are all zero.
    pub fn new() -> Self {
        Self {
            task_status: TaskStatus::UnInit,
            task_cx: TaskContext::zero_init(),
            syscall_times: [0; MAX_SYSCALL_NUM],
        }
    }

    /// Record one more invocation of the syscall `syscall_id` for this task.
    pub fn record_syscall(&mut self, syscall_id: usize) {
        if syscall_id < MAX_SYSCALL_NUM {
            self.syscall_times[syscall_id] += 1;
        }
    }

    /// How many times this task has requested the syscall `syscall_id`.
    pub fn syscall_count(&self, syscall_id: usize) -> usize {
        if syscall_id < MAX_SYSCALL_NUM {
            self.syscall_times[syscall_id] as usize
        } else {
            0
        }
    }
}

impl Default for TaskControlBlock {
    fn default() -> Self {
        Self::new()
    }
}