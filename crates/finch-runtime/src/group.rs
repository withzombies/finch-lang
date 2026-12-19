//! A small structured group for borrowed or thread-local Rust futures.

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
};

type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Run local child futures cooperatively within the caller's Finch task.
/// A group can borrow inputs and use non-Send types. Children start when
/// `join` is polled. Dropping the group drops all unfinished children.
/// Use Finch `par let` to schedule work on separate Finch tasks.
#[must_use = "call join().await to run the group"]
pub struct TaskGroup<'a, T> {
    children: Vec<LocalFuture<'a, T>>,
}

impl<'a, T> TaskGroup<'a, T> {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    /// Add a child. An async block may capture data valid for this group.
    pub fn spawn(&mut self, future: impl Future<Output = T> + 'a) {
        self.children.push(Box::pin(future));
    }

    /// Poll each unfinished child at most once per pass. A child that
    /// wakes itself cannot starve its peers. Return values in spawn order.
    pub async fn join(self) -> Vec<T> {
        let mut active: Vec<_> = self.children.into_iter().enumerate().collect();
        let mut done = Vec::with_capacity(active.len());
        poll_fn(|cx| {
            active.retain_mut(|(index, child)| match child.as_mut().poll(cx) {
                Poll::Pending => true,
                Poll::Ready(value) => {
                    done.push((*index, value));
                    false
                }
            });
            if active.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        done.sort_unstable_by_key(|(index, _)| *index);
        done.into_iter().map(|(_, value)| value).collect()
    }
}

impl<T> Default for TaskGroup<'_, T> {
    fn default() -> Self {
        Self::new()
    }
}
