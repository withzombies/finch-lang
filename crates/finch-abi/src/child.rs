//! Child tasks: the functions that the compiler writes for one, and the call
//! that generated code makes when a parent runs a child itself.

/// Runs the initializer of a `par let` and stores the address of its outcome.
/// `S` is the scope of the runtime.
pub type ChildEntry<S> =
    unsafe extern "C" fn(context: *mut u8, scope: *mut S, child: u64, outcome: *mut usize) -> u8;

/// Releases the captures of a child that never starts.
pub type Abandon = unsafe extern "C" fn(context: *mut u8);

/// Releases an outcome or an error that nobody reads. It gets the address.
pub type Discard = extern "C" fn(outcome: usize);

/// The start of a claimed child's frame. Generated code loads these words and
/// calls `entry` with the others in this order. The entry is a [`ChildEntry`]
/// or the code of a closure, a [`crate::RtNullaryThunk`]. The closure reads
/// only the first two, which hold its outcome and its captures.
#[repr(C)]
pub struct ChildCall {
    pub entry: *const (),
    pub first: *mut u8,
    pub second: *mut u8,
    pub child: u64,
    pub word: *mut usize,
}
