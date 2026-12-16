use std::ops::{Deref, DerefMut, RangeBounds};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{frame_clock, UiItem};

static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

fn fresh() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
pub(super) struct Items {
    list: Vec<UiItem>,
    revisions: Vec<u64>,
    stale: bool,
}

impl From<Vec<UiItem>> for Items {
    fn from(list: Vec<UiItem>) -> Items {
        frame_clock::changed();
        let revisions = list.iter().map(|_| fresh()).collect();
        Items { list, revisions, stale: false }
    }
}

impl Deref for Items {
    type Target = Vec<UiItem>;

    fn deref(&self) -> &Vec<UiItem> {
        &self.list
    }
}

impl DerefMut for Items {
    fn deref_mut(&mut self) -> &mut Vec<UiItem> {
        self.stale = true;
        frame_clock::changed();
        &mut self.list
    }
}

impl<'a> IntoIterator for &'a Items {
    type Item = &'a UiItem;
    type IntoIter = std::slice::Iter<'a, UiItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

pub(super) type IterMut<'a> =
    std::iter::Map<std::iter::Zip<std::slice::IterMut<'a, UiItem>, std::slice::IterMut<'a, u64>>, fn((&'a mut UiItem, &'a mut u64)) -> &'a mut UiItem>;

impl<'a> IntoIterator for &'a mut Items {
    type Item = &'a mut UiItem;
    type IntoIter = IterMut<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl Items {
    pub(super) fn revision(&self, index: usize) -> Option<u64> {
        if self.stale {
            return None;
        }
        self.revisions.get(index).copied()
    }

    pub(super) fn settle(&mut self) {
        if self.stale {
            self.revisions = self.list.iter().map(|_| fresh()).collect();
            self.stale = false;
        }
    }

    fn touch(&mut self) {
        self.settle();
        frame_clock::changed();
    }

    pub(super) fn push(&mut self, item: UiItem) {
        self.touch();
        self.list.push(item);
        self.revisions.push(fresh());
    }

    pub(super) fn insert(&mut self, index: usize, item: UiItem) {
        self.touch();
        self.list.insert(index, item);
        self.revisions.insert(index, fresh());
    }

    pub(super) fn extend(&mut self, items: impl IntoIterator<Item = UiItem>) {
        self.touch();
        for item in items {
            self.list.push(item);
            self.revisions.push(fresh());
        }
    }

    pub(super) fn remove(&mut self, index: usize) -> UiItem {
        self.touch();
        self.revisions.remove(index);
        self.list.remove(index)
    }

    pub(super) fn pop(&mut self) -> Option<UiItem> {
        self.touch();
        self.revisions.pop();
        self.list.pop()
    }

    pub(super) fn truncate(&mut self, len: usize) {
        self.touch();
        self.revisions.truncate(len);
        self.list.truncate(len);
    }

    pub(super) fn clear(&mut self) {
        self.touch();
        self.revisions.clear();
        self.list.clear();
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&UiItem) -> bool) {
        self.touch();
        let mut kept = Vec::with_capacity(self.list.len());
        self.list.retain(|item| {
            let keep = keep(item);
            kept.push(keep);
            keep
        });
        let mut index = 0;
        self.revisions.retain(|_| {
            index += 1;
            kept[index - 1]
        });
    }

    pub(super) fn drain(&mut self, range: impl RangeBounds<usize> + Clone) -> std::vec::Drain<'_, UiItem> {
        self.touch();
        self.revisions.drain(range.clone());
        self.list.drain(range)
    }

    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut UiItem> {
        self.touch();
        if let Some(revision) = self.revisions.get_mut(index) {
            *revision = fresh();
        }
        self.list.get_mut(index)
    }

    pub(super) fn last_mut(&mut self) -> Option<&mut UiItem> {
        self.touch();
        if let Some(revision) = self.revisions.last_mut() {
            *revision = fresh();
        }
        self.list.last_mut()
    }

    pub(super) fn first_mut(&mut self) -> Option<&mut UiItem> {
        self.touch();
        if let Some(revision) = self.revisions.first_mut() {
            *revision = fresh();
        }
        self.list.first_mut()
    }

    pub(super) fn find_mut(&mut self, matches: impl FnMut(&UiItem) -> bool) -> Option<&mut UiItem> {
        let index = self.list.iter().position(matches)?;
        self.get_mut(index)
    }

    pub(super) fn find_mut_rev(&mut self, matches: impl FnMut(&UiItem) -> bool) -> Option<&mut UiItem> {
        let index = self.list.iter().rposition(matches)?;
        self.get_mut(index)
    }

    pub(super) fn iter_mut<'a>(&'a mut self) -> IterMut<'a> {
        self.touch();
        fn renew<'b>((item, revision): (&'b mut UiItem, &'b mut u64)) -> &'b mut UiItem {
            *revision = fresh();
            item
        }
        self.list.iter_mut().zip(self.revisions.iter_mut()).map(renew as fn((&'a mut UiItem, &'a mut u64)) -> &'a mut UiItem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(text: &str) -> UiItem {
        UiItem::System(text.to_string())
    }

    #[test]
    fn a_change_renews_only_the_items_it_reaches() {
        let mut items = Items::from(vec![note("a"), note("b"), note("c")]);
        let before: Vec<_> = (0..3).map(|index| items.revision(index)).collect();
        items.push(note("d"));
        assert_eq!((0..3).map(|index| items.revision(index)).collect::<Vec<_>>(), before);
        let _ = items.get_mut(1);
        assert_eq!(items.revision(0), before[0]);
        assert_ne!(items.revision(1), before[1]);
        assert_eq!(items.revision(2), before[2]);
        items.remove(0);
        assert_eq!(items.revision(1), before[2]);
        let first = items.revision(0);
        let _ = items.iter_mut().rev().next();
        assert_eq!(items.revision(0), first);
        assert_ne!(items.revision(2), None);
    }

    #[test]
    fn a_wholesale_change_renews_every_revision() {
        let mut items = Items::from(vec![note("a"), note("b")]);
        let before = (items.revision(0), items.revision(1));
        items.swap(0, 1);
        assert_eq!(items.revision(0), None);
        items.settle();
        assert!(items.revision(0).is_some() && items.revision(0) != before.0 && items.revision(0) != before.1);
        assert!(items.revision(1).is_some() && items.revision(1) != before.0 && items.revision(1) != before.1);
    }

    #[test]
    fn finding_an_item_marks_only_that_item() {
        let mut items = Items::from(vec![note("call"), note("a"), note("b"), note("call"), note("c")]);
        let before: Vec<_> = (0..5).map(|index| items.revision(index)).collect();
        let found = items.find_mut_rev(|item| matches!(item, UiItem::System(text) if text == "call"));
        assert!(found.is_some());
        assert_ne!(items.revision(3), before[3]);
        for index in [0, 1, 2, 4] {
            assert_eq!(items.revision(index), before[index], "item {index}");
        }
        let after: Vec<_> = (0..5).map(|index| items.revision(index)).collect();
        let _ = items.find_mut(|item| matches!(item, UiItem::System(text) if text == "call"));
        assert_ne!(items.revision(0), after[0]);
        for index in 1..5 {
            assert_eq!(items.revision(index), after[index], "item {index}");
        }
        let settled: Vec<_> = (0..5).map(|index| items.revision(index)).collect();
        assert!(items.find_mut_rev(|item| matches!(item, UiItem::System(text) if text == "none")).is_none());
        assert_eq!((0..5).map(|index| items.revision(index)).collect::<Vec<_>>(), settled);
    }
}
