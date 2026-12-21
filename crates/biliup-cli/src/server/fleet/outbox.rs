//! 有界折叠队列：控制面出站、节点出站与 HA `ha_sessions` 落盘写入共用。

use std::collections::VecDeque;

pub(crate) struct CoalescingDeque<T> {
    entries: VecDeque<T>,
    capacity: usize,
}

impl<T> CoalescingDeque<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            entries: VecDeque::with_capacity(cap.min(64)),
            capacity: cap,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn pop_front(&mut self) -> Option<T> {
        self.entries.pop_front()
    }

    pub(crate) fn push_back_unbounded(&mut self, item: T) {
        self.entries.push_back(item);
    }

    pub(crate) fn rposition(&self, predicate: impl FnMut(&T) -> bool) -> Option<usize> {
        self.entries.iter().rposition(predicate)
    }

    /// 在 `start..` 范围内尝试原地折叠；找不到匹配项且未满时追加到队尾，满时返回 `Err(item)`。
    pub(crate) fn push_coalescing(
        &mut self,
        start: usize,
        item: T,
        matches: impl Fn(&T, &T) -> bool,
    ) -> Result<(), T> {
        if let Some(slot) = self
            .entries
            .range_mut(start..)
            .find(|existing| matches(existing, &item))
        {
            *slot = item;
            return Ok(());
        }
        if self.entries.len() >= self.capacity {
            return Err(item);
        }
        self.entries.push_back(item);
        Ok(())
    }

    /// 折叠写入，满时淘汰最早一条满足 `evictable` 的条目；返回是否发生了淘汰。
    pub(crate) fn push_or_evict(
        &mut self,
        start: usize,
        item: T,
        matches: impl Fn(&T, &T) -> bool,
        evictable: impl Fn(&T) -> bool,
    ) -> bool {
        if let Some(slot) = self
            .entries
            .range_mut(start..)
            .find(|existing| matches(existing, &item))
        {
            *slot = item;
            return false;
        }
        let mut evicted = false;
        if self.entries.len() >= self.capacity
            && let Some(drop_idx) = self.entries.iter().position(evictable)
        {
            self.entries.remove(drop_idx);
            evicted = true;
        }
        if self.entries.len() < self.capacity {
            self.entries.push_back(item);
        }
        evicted
    }
}
