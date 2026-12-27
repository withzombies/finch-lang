//! Task-local traversal of the lazy part of a stream. A Finch loop can add
//! thousands of stages. Neither opening a traversal nor pulling a value nor
//! releasing its cursors should take a native call frame per stage.
//!
//! Each traversal owns a flat tree of frames. A request descends to a leaf,
//! then its result travels back up the parent links. A stage may ask for
//! another input before forwarding a result. Only leaves call other cursors.

use std::sync::Arc;

use finch_abi::{ObjHeader, RtUnaryThunk};

use super::elem_box::ElemBox;
use super::lazy::batch_full;
use super::pipe::{ArrayBuilder, Pull};
use super::thunk::Closure;
use super::{Cursor, OpenCtx, Source, SourceRef, new_stream};
use crate::collections::array::ElemOps;
use crate::sched::worker::interrupted_at_poll;

#[cfg(test)]
mod tests;

pub(super) enum Op {
    Map(Arc<Closure<RtUnaryThunk>>, ElemOps),
    Filter(Arc<Closure<RtUnaryThunk>>),
    Chain(SourceRef),
    Zip(SourceRef, ElemOps, usize),
    Batch(usize, super::lazy::BatchLayout, bool),
}

pub(crate) struct Layer {
    up: SourceRef,
    op: Op,
}

pub(super) fn stage(up: SourceRef, op: Op) -> *mut ObjHeader {
    new_stream(Arc::new(Layer { up, op }))
}

impl Source for Layer {
    fn layer(&self) -> Option<&Layer> {
        Some(self)
    }

    fn depth(&self) -> u32 {
        let depth = self.up.depth();
        match &self.op {
            Op::Chain(other) | Op::Zip(other, ..) => depth.max(other.depth()),
            _ => depth,
        }
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let mut traversal = Traversal {
            ctx: ctx.clone(),
            frames: Vec::new(),
            free: Vec::new(),
        };
        let root = traversal.reserve(None);
        traversal.open(root, self);
        Box::new(traversal)
    }
}

struct Traversal {
    ctx: OpenCtx,
    frames: Vec<Frame>,
    // Reuse the slots of an exhausted chain branch before opening the next.
    free: Vec<usize>,
}

struct Frame {
    parent: Option<usize>,
    step: Step,
}

enum Step {
    Done,
    Leaf(Box<dyn Cursor>),
    Map(usize, Arc<Closure<RtUnaryThunk>>, ElemOps),
    Filter(usize, Arc<Closure<RtUnaryThunk>>),
    Chain(usize, Vec<SourceRef>),
    Zip(usize, Box<Zip>),
    Batch(usize, Box<Batch>),
}

enum Action {
    Request(usize),
    Advance(usize, Option<SourceRef>),
    Emit(Pull),
}

impl Traversal {
    fn reserve(&mut self, parent: Option<usize>) -> usize {
        let frame = Frame {
            parent,
            step: Step::Done,
        };
        if let Some(index) = self.free.pop() {
            self.frames[index] = frame;
            index
        } else {
            self.frames.push(frame);
            self.frames.len() - 1
        }
    }

    fn open(&mut self, root: usize, source: &dyn Source) {
        let mut rights = Vec::new();
        let mut current = Some((root, source));
        while let Some((index, mut source)) = current.take() {
            if let Some(parent) = self.frames[index].parent
                && let Step::Chain(_, tails) = &mut self.frames[parent].step
            {
                source = chain_head(source, tails);
            }
            let Some(layer) = source.layer() else {
                self.frames[index].step = Step::Leaf(source.open(&self.ctx));
                current = rights.pop();
                continue;
            };
            let first = self.reserve(Some(index));
            let step = match &layer.op {
                Op::Map(f, out) => Step::Map(first, Arc::clone(f), *out),
                Op::Filter(f) => Step::Filter(first, Arc::clone(f)),
                Op::Chain(second) => Step::Chain(first, vec![second.clone()]),
                Op::Zip(second, ops, offset) => {
                    let right = self.reserve(Some(index));
                    // Open both branches now, left first. The work list is LIFO.
                    rights.push((right, second.source()));
                    Step::Zip(
                        first,
                        Box::new(Zip {
                            right,
                            ops: *ops,
                            offset: *offset,
                            left: None,
                            done: false,
                        }),
                    )
                }
                Op::Batch(max, layout, cyclic) => Step::Batch(
                    first,
                    Box::new(Batch {
                        max: *max,
                        ops: layout.ops(),
                        cyclic: *cyclic,
                        items: None,
                        done: false,
                    }),
                ),
            };
            self.frames[index].step = step;
            current = Some((first, layer.up.source()));
        }
    }

    // Retire children before their enclosing transform. Closing never asks
    // for another element or opens an unused chain tail.
    fn close_branch(&mut self, root: usize) {
        // Keep the root slot for a replacement. Most chain branches are
        // single leaves, so retire those without allocating a work list.
        let mut pending = Vec::new();
        let mut current = Some((root, false));
        while let Some((i, visited)) = current.take() {
            if !visited {
                match &mut self.frames[i].step {
                    Step::Leaf(cursor) => cursor.close(),
                    Step::Done => {}
                    Step::Zip(left, zip) => {
                        pending.extend([(i, true), (zip.right, false)]);
                        current = Some((*left, false));
                        continue;
                    }
                    Step::Map(up, ..)
                    | Step::Filter(up, _)
                    | Step::Batch(up, _)
                    | Step::Chain(up, _) => {
                        pending.push((i, true));
                        current = Some((*up, false));
                        continue;
                    }
                }
            }
            self.frames[i].step = Step::Done;
            if i != root {
                self.free.push(i);
            }
            current = pending.pop();
        }
    }
}

/// Consecutive chains can share a frame. Keep their right branches as
/// recipes until the left branch ends, including for right-nested chains.
fn chain_head<'a>(mut src: &'a dyn Source, tails: &mut Vec<SourceRef>) -> &'a dyn Source {
    while let Some(Layer {
        up,
        op: Op::Chain(tail),
    }) = src.layer()
    {
        tails.push(tail.clone());
        src = up.source();
    }
    src
}

impl Cursor for Traversal {
    fn next(&mut self) -> Pull {
        if self.frames.is_empty() {
            return Pull::Eof;
        }
        let mut index = 0;
        let mut input = None;
        loop {
            match self.frames[index].step.resume(input.take()) {
                Action::Request(child) => index = child,
                Action::Emit(result) => {
                    let Some(parent) = self.frames[index].parent else {
                        return result;
                    };
                    index = parent;
                    input = Some(result);
                }
                Action::Advance(child, next) => {
                    self.close_branch(child);
                    if let Some(next) = next {
                        self.open(child, next.source());
                        index = child;
                    } else {
                        self.free.push(child);
                        self.frames[index].step = Step::Done;
                    }
                }
            }
        }
    }

    fn close(&mut self) {
        if !self.frames.is_empty() {
            self.close_branch(0);
            self.frames.clear();
            self.free.clear();
        }
    }
}

impl Step {
    fn resume(&mut self, input: Option<Pull>) -> Action {
        use Action::{Advance, Emit, Request};
        use Pull::{Cancel, Eof, Item};
        match self {
            Self::Done => Emit(Eof),
            Self::Leaf(cursor) => Emit(cursor.next()),
            Self::Map(up, f, ops) => match input {
                None => Request(*up),
                Some(Item(x)) => Emit(f.call1(x, *ops).map_or(Cancel, Item)),
                Some(other) => Emit(other),
            },
            Self::Filter(up, predicate) => {
                match input {
                    Some(Item(x)) => match predicate.call_predicate(x.clone_value()) {
                        Ok(true) => return Emit(Item(x)),
                        Ok(false) => {}
                        Err(_) => return Emit(Cancel),
                    },
                    Some(other) => return Emit(other),
                    None => {}
                }
                if interrupted_at_poll() {
                    Emit(Cancel)
                } else {
                    Request(*up)
                }
            }
            Self::Chain(up, tails) => match input {
                None => Request(*up),
                Some(Eof) => Advance(*up, tails.pop()),
                Some(other) => Emit(other),
            },
            Self::Zip(up, zip) => zip.resume(*up, input),
            Self::Batch(up, batch) => batch.resume(*up, input),
        }
    }
}

struct Zip {
    right: usize,
    ops: ElemOps,
    offset: usize,
    left: Option<ElemBox>,
    done: bool,
}

impl Zip {
    fn resume(&mut self, first: usize, input: Option<Pull>) -> Action {
        match input {
            None if self.done => Action::Emit(Pull::Eof),
            None => Action::Request(first),
            Some(Pull::Item(x)) => match self.left.take() {
                None => {
                    self.left = Some(x);
                    Action::Request(self.right)
                }
                Some(left) => {
                    // SAFETY: rt_stream_zip checked both fields against the
                    // pair layout supplied for these exact source types.
                    // KANI: proof_stream_lazy_sources
                    let pair = unsafe { zip_pair(left, x, self.ops, self.offset) };
                    Action::Emit(Pull::Item(pair))
                }
            },
            Some(other) => {
                self.done = true;
                self.left = None;
                Action::Emit(other)
            }
        }
    }
}

/// # Safety
/// `ops` describes the pair of these exact values, with the first field at
/// offset zero and the second at `offset`, aligned and disjoint.
// KANI: proof_stream_lazy_sources
pub(crate) unsafe fn zip_pair(a: ElemBox, b: ElemBox, ops: ElemOps, offset: usize) -> ElemBox {
    let mut pair = ElemBox::new_uninit(ops);
    let base = pair.as_mut_ptr();
    // SAFETY: Both fields fit by contract. Each owned claim moves once.
    // KANI: proof_stream_lazy_sources
    unsafe {
        a.move_into(base);
        b.move_into(base.add(offset));
        pair.assume_init();
    }
    pair
}

struct Batch {
    max: usize,
    ops: ElemOps,
    cyclic: bool,
    items: Option<(ArrayBuilder, usize)>,
    done: bool,
}

impl Batch {
    fn resume(&mut self, first: usize, input: Option<Pull>) -> Action {
        match input {
            None if self.done => return Action::Emit(Pull::Eof),
            None => {}
            Some(Pull::Item(x)) => {
                let (builder, len) = self
                    .items
                    .get_or_insert_with(|| (ArrayBuilder::new(self.ops, self.cyclic, self.max), 0));
                // SAFETY: The input frame and its operations come from
                // the same rt_stream_batched call, without a transform.
                // KANI: proof_array_builder_publication
                unsafe { builder.push(x) };
                *len += 1;
                if batch_full(*len, self.max) {
                    return self.flush();
                }
            }
            Some(Pull::Eof) => {
                self.done = true;
                return self.flush();
            }
            Some(Pull::Cancel) => return self.cancel(),
        }
        if interrupted_at_poll() {
            self.cancel()
        } else {
            Action::Request(first)
        }
    }

    fn flush(&mut self) -> Action {
        let Some((items, _)) = self.items.take() else {
            return Action::Emit(Pull::Eof);
        };
        Action::Emit(Pull::Item(items.finish_item()))
    }

    fn cancel(&mut self) -> Action {
        self.done = true;
        self.items = None;
        Action::Emit(Pull::Cancel)
    }
}
