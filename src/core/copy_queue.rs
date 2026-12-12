//! A copy session preserves order, duplicates and the original payload snapshots.
pub struct CopyQueue<T> {
    pub recording: bool,
    pub visible: bool,
    pub items: Vec<T>,
    pub cursor: usize,
    pub pasted_count: usize,
    started: Option<i64>,
    stopped: Option<i64>,
    times: Vec<i64>,
}
impl<T> Default for CopyQueue<T> {
    fn default() -> Self {
        Self {
            recording: false,
            visible: false,
            items: Vec::new(),
            cursor: 0,
            pasted_count: 0,
            started: None,
            stopped: None,
            times: Vec::new(),
        }
    }
}
impl<T> CopyQueue<T> {
    pub fn accepts(&self, at: i64) -> bool {
        self.started.is_some_and(|start| at >= start)
            && self.stopped.is_none_or(|stop| at <= stop)
    }

    pub fn start(&mut self, at: i64) {
        self.items.clear();
        self.times.clear();
        self.started = Some(at);
        self.stopped = None;
        self.cursor = 0;
        self.pasted_count = 0;
        self.visible = true;
        self.recording = true;
    }
    pub fn stop(&mut self, at: i64) {
        self.stopped = Some(at);
        self.recording = false;
        self.visible = !self.items.is_empty();
    }
    pub fn push(&mut self, item: T, at: i64) {
        if self.accepts(at) {
            let index = self.times.partition_point(|time| *time <= at);
            self.times.insert(index, at);
            self.items.insert(index, item);
            if !self.recording {
                self.visible = true;
            }
        }
    }
    pub fn next(&self, now: i64) -> Option<&T> {
        if self.stopped.is_some_and(|stop| now < stop + 250_000) {
            None
        } else {
            self.items.get(self.cursor)
        }
    }
    pub fn advance(&mut self) {
        if self.cursor < self.items.len() {
            self.cursor += 1;
            self.pasted_count += 1;
        }
    }
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return false;
        }
        let item = self.items.remove(from);
        let at = self.times.remove(from);
        self.items.insert(to, item);
        self.times.insert(to, at);
        if self.cursor == from {
            self.cursor = to;
        } else if from < self.cursor && to >= self.cursor {
            self.cursor -= 1;
        } else if from > self.cursor && to <= self.cursor {
            self.cursor += 1;
        }
        true
    }
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_acceptance_tracks_capture_window_without_cloning_items() {
        let mut queue = CopyQueue::<String>::default();
        assert!(!queue.accepts(10));
        queue.start(10);
        assert!(!queue.accepts(9));
        assert!(queue.accepts(10));
        queue.stop(20);
        assert!(queue.accepts(20));
        assert!(!queue.accepts(21));
    }
    #[test]
    fn capturing_and_pasting_can_continue_in_the_same_session() {
        let mut queue = CopyQueue::default();
        queue.start(0);
        queue.push("first", 1);
        assert_eq!(queue.next(2), Some(&"first"));
        queue.advance();
        assert!(queue.recording);
        assert_eq!(queue.pasted_count, 1);
        assert_eq!(queue.next(3), None);
        queue.push("second", 4);
        assert_eq!(queue.next(5), Some(&"second"));
        queue.advance();
        assert_eq!(queue.pasted_count, 2);
        assert!(queue.recording);
    }

    #[test]
    fn delayed_images_are_inserted_in_capture_order_and_outside_copies_are_excluded() {
        let mut queue = CopyQueue::default();
        queue.start(100);
        queue.push("text after image", 160);
        queue.stop(200);
        queue.push("earlier image completed later", 120);
        queue.push("after stop", 210);
        queue.push("before start", 90);
        assert_eq!(
            queue.items,
            ["earlier image completed later", "text after image"]
        );
        assert_eq!(queue.next(249_999), None);
        assert_eq!(queue.next(250_200), Some(&"earlier image completed later"));
    }
    #[test]
    fn recording_stops_before_pasting_and_keeps_copy_order_and_duplicates() {
        let mut queue = CopyQueue::default();
        queue.push("ignored", 0);
        assert!(queue.items.is_empty());
        queue.start(0);
        queue.push("first", 1);
        queue.push("first", 1);
        queue.push("last", 2);
        assert_eq!(queue.next(1_000_000), Some(&"first"));
        queue.stop(10);
        assert!(queue.visible);
        for expected in ["first", "first", "last"] {
            assert_eq!(queue.next(1_000_000), Some(&expected));
            queue.advance();
        }
        assert_eq!(queue.next(1_000_000), None);
        assert_eq!(queue.cursor, 3);
    }
    #[test]
    fn a_failed_paste_does_not_consume_an_item_and_a_new_session_resets_it() {
        let mut queue = CopyQueue::default();
        queue.start(0);
        queue.push("one", 1);
        queue.stop(10);
        assert_eq!(queue.next(1_000_000), Some(&"one"));
        assert_eq!(queue.next(1_000_000), Some(&"one"));
        queue.start(0);
        assert_eq!(queue.cursor, 0);
        assert!(queue.items.is_empty());
        assert!(queue.visible);
        queue.stop(10);
        assert!(!queue.visible);
    }

    #[test]
    fn dragging_a_row_reorders_items_and_keeps_the_active_cursor_on_the_same_item() {
        let mut queue = CopyQueue::default();
        queue.start(0);
        for (at, item) in [(1, "one"), (2, "two"), (3, "three")] {
            queue.push(item, at);
        }
        queue.advance();
        assert!(queue.move_item(2, 0));
        assert_eq!(queue.items, ["three", "one", "two"]);
        assert_eq!(queue.cursor, 2);
        assert!(!queue.move_item(0, 3));
    }
}

