//! Deadlock detection based on the bank algorithm
//!
//! Every process keeps a resource-request table: for each resource type
//! (mutex or semaphore) it knows how many instances exist and which thread holds
//! or waits for them. Before a thread actually blocks on a request, the kernel
//! asks this module whether granting it would leave the system in an unsafe
//! state; if it would, the request is rejected with [`DEADLOCK_ERROR`] instead
//! of blocking forever.
//!
//! Resource types are indexed by `ResourceType`, which maps a mutex `id` or a
//! semaphore `id` to a distinct slot so that a mutex and a semaphore with the
//! same numeric id are never confused.

use crate::config::DEADLOCK_ERROR;
use alloc::vec;
use alloc::vec::Vec;

/// Which kind of object a resource id refers to.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ResourceType {
    /// A blocking mutex, always has exactly one instance.
    Mutex,
    /// A semaphore, whose instance count is decided at creation.
    Semaphore,
}

/// Per-process view of a single resource type.
pub struct ResourceInfo {
    /// Total instances of this resource (1 for a mutex).
    pub total: usize,
    /// How many instances each thread currently holds, indexed by tid.
    pub allocated: Vec<usize>,
}

/// The whole resource state of one process.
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

impl ProcessDeadlockInfo {
    /// Create an empty table.
    pub fn new() -> Self {
        Self {
            enabled: false,
            mutexes: Vec::new(),
            semaphores: Vec::new(),
            requests: Vec::new(),
        }
    }

    /// Ensure the per-resource vectors can hold `tid` and resource `id`.
    fn grow(&mut self, tid: usize, id: usize) {
        while self.requests.len() <= tid {
            self.requests.push(None);
        }
        for table in [&mut self.mutexes, &mut self.semaphores] {
            while table.len() <= id {
                table.push(None);
            }
        }
    }

    /// Register a newly created resource type.
    pub fn register(&mut self, kind: ResourceType, id: usize, total: usize) {
        self.grow(0, id);
        let info = ResourceInfo {
            total,
            allocated: Vec::new(),
        };
        match kind {
            ResourceType::Mutex => self.mutexes[id] = Some(info),
            ResourceType::Semaphore => self.semaphores[id] = Some(info),
        }
    }

    /// Record that thread `tid` now holds one instance of the resource.
    pub fn acquire(&mut self, kind: ResourceType, id: usize, tid: usize) {
        self.grow(tid, id);
        let table = match kind {
            ResourceType::Mutex => &mut self.mutexes,
            ResourceType::Semaphore => &mut self.semaphores,
        };
        if let Some(info) = table[id].as_mut() {
            while info.allocated.len() <= tid {
                info.allocated.push(0);
            }
            info.allocated[tid] += 1;
        }
        self.clear_request(tid);
    }

    /// Record that thread `tid` released one instance of the resource.
    pub fn release(&mut self, kind: ResourceType, id: usize, tid: usize) {
        let table = match kind {
            ResourceType::Mutex => &mut self.mutexes,
            ResourceType::Semaphore => &mut self.semaphores,
        };
        if let Some(Some(info)) = table.get_mut(id) {
            if let Some(count) = info.allocated.get_mut(tid) {
                if *count > 0 {
                    *count -= 1;
                }
            }
        }
    }

    /// Note that thread `tid` is about to wait for a resource.
    pub fn set_request(&mut self, kind: ResourceType, id: usize, tid: usize) {
        self.grow(tid, id);
        self.requests[tid] = Some((kind, id));
    }

    /// Clear the pending request of thread `tid`.
    pub fn clear_request(&mut self, tid: usize) {
        if let Some(slot) = self.requests.get_mut(tid) {
            *slot = None;
        }
    }

    /// Is it safe to let thread `tid` block on one more instance of this resource?
    ///
    /// Two situations are rejected:
    ///
    /// 1. **Self deadlock**: a mutex has a single instance, so if the same thread
    ///    already holds it, waiting can never succeed.
    /// 2. **A wait that can never be satisfied.** The check simulates only the
    ///    requests threads really have pending, not "every thread may want every
    ///    resource": assuming the latter would reject the four-thread case where
    ///    two threads never ask for anything and therefore always release what
    ///    they hold. A cycle that runs through several resources is still caught,
    ///    because a thread whose pending request cannot be satisfied is treated
    ///    as stuck rather than as able to finish.
    pub fn is_safe(&self, kind: ResourceType, id: usize, tid: usize) -> bool {
        let requested = match kind {
            ResourceType::Mutex => &self.mutexes,
            ResourceType::Semaphore => &self.semaphores,
        };
        let Some(Some(info)) = requested.get(id) else {
            // not tracked, nothing to check
            return true;
        };
        // a mutex has one instance: holding it and waiting for it is a self
        // deadlock that no amount of scheduling can resolve
        if kind == ResourceType::Mutex && info.allocated.get(tid).copied().unwrap_or(0) > 0 {
            return false;
        }

        // Flatten every tracked resource into (total, per-thread allocation),
        // remembering where the requested resource landed.
        let mut resources: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut requested_idx = 0usize;
        for (table_kind, table) in [
            (ResourceType::Mutex, &self.mutexes),
            (ResourceType::Semaphore, &self.semaphores),
        ] {
            for (entry_id, entry) in table.iter().enumerate() {
                if let Some(entry) = entry {
                    if table_kind == kind && entry_id == id {
                        requested_idx = resources.len();
                    }
                    resources.push((entry.total, entry.allocated.clone()));
                }
            }
        }
        if resources.is_empty() {
            return true;
        }
        // The table is grown on demand, so a thread that holds nothing yet may have a
        // tid at or beyond the recorded length; size the vectors to cover it.
        let thread_count = resources
            .iter()
            .map(|(_, alloc)| alloc.len())
            .max()
            .unwrap_or(0)
            .max(tid + 1)
            .max(self.requests.len());
        if thread_count == 0 {
            return true;
        }

        // Map each thread's pending request to a flat resource index. Threads
        // without a pending request can run to completion and release holdings.
        let flat_index = |requested_kind: ResourceType, requested_id: usize| -> Option<usize> {
            let mut idx = 0usize;
            for (table_kind, table) in [
                (ResourceType::Mutex, &self.mutexes),
                (ResourceType::Semaphore, &self.semaphores),
            ] {
                for (entry_id, entry) in table.iter().enumerate() {
                    if entry.is_some() {
                        if table_kind == requested_kind && entry_id == requested_id {
                            return Some(idx);
                        }
                        idx += 1;
                    }
                }
            }
            None
        };
        let mut pending: Vec<Option<usize>> = (0..thread_count)
            .map(|t| {
                self.requests
                    .get(t)
                    .copied()
                    .flatten()
                    .and_then(|(k, i)| flat_index(k, i))
            })
            .collect();
        // the caller is about to wait for this resource
        pending[tid] = Some(requested_idx);

        // Free instances of each resource, with one reserved for the caller.
        let mut available: Vec<usize> = resources
            .iter()
            .map(|(total, alloc)| total.saturating_sub(alloc.iter().sum::<usize>()))
            .collect();
        available[requested_idx] = available[requested_idx].saturating_sub(1);

        let mut finished = vec![false; thread_count];
        // Hold the caller out of the round: it is the one that will block, so what
        // matters is whether the others can run and free what it waits for.
        finished[tid] = true;
        loop {
            let mut progressed = false;
            for t in 0..thread_count {
                if finished[t] {
                    continue;
                }
                // a thread can finish when it is not waiting, or when the single
                // resource it waits for has a free instance right now
                let can_finish = match pending[t] {
                    None => true,
                    Some(res) => available[res] > 0,
                };
                if can_finish {
                    if let Some(res) = pending[t] {
                        // consume the instance it was waiting for
                        available[res] -= 1;
                    }
                    for ((_, alloc), avail) in resources.iter().zip(available.iter_mut()) {
                        *avail += alloc.get(t).copied().unwrap_or(0);
                    }
                    finished[t] = true;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        // Safe when every other thread can drain, so the caller's wait is bounded:
        // the freed instances include the one it asked for.
        finished.iter().all(|f| *f)
    }
}

impl Default for ProcessDeadlockInfo {
    fn default() -> Self {
        Self::new()
    }
}

/// The error returned to user space when a request is rejected.
pub const REJECT: isize = DEADLOCK_ERROR;