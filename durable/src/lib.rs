//! Save the state of an `async fn` or an async block between two polls, and restore it in another process, possibly on
//! another platform.
//!
//! ```
//! #![feature(durable_coroutines)]
//!
//! use std::time::Duration;
//!
//! #[durable]
//! async fn greet(name: String) -> String {
//!     durable::sleep(Duration::from_millis(10)).await;
//!     format!("Hello, {name}!")
//! }
//!
//! # fn main() -> Result<(), durable::Error> {
//! let mut future = Box::pin(greet("world".to_owned()));
//! assert!(durable::poll_once(&mut future).is_pending());
//! let snapshot = durable::save(future.as_mut())?;
//! drop(future);
//!
//! // Typically in another process.
//! let future = unsafe { durable::restore_like(greet, &snapshot)? };
//! assert_eq!(durable::block_on(future), "Hello, world!");
//! # Ok(())
//! # }
//! ```
//!
//! # What can be saved
//!
//! The compiler implements [`Durable`] for the future of a `#[durable] async fn` if everything that
//! it stores is `Durable`, apart from references: its arguments, and all values that are alive across
//! an `.await`, including the awaited futures. That applies to everything that implements both
//! `Serialize` and `DeserializeOwned`, and to the futures of other durable functions.
//!
//! Like the future of any other `async fn`, it has to be pinned before it is polled.
//!
//! # References
//!
//! References are not saved. A future that is restored borrows everything again instead. If the
//! arguments contain references, then somebody has to provide them: [`restore`] takes them from a new
//! future of the same function.
//!
//! ```
//! #![feature(durable_coroutines)]
//!
//! use std::pin::pin;
//!
//! struct Shop { price: u32 }
//!
//! impl Shop {
//!     #[durable]
//!     async fn total(&self, counts: Vec<u32>) -> Vec<u32> {
//!         let mut totals = Vec::new();
//!         let mut i = 0;
//!         while i < counts.len() {
//!             totals.push(self.cost(&counts, i).await);
//!             i += 1;
//!         }
//!         totals
//!     }
//!
//!     #[durable]
//!     async fn cost(&self, counts: &Vec<u32>, i: usize) -> u32 {
//!         durable::sleep(std::time::Duration::from_millis(1)).await;
//!         self.price * counts[i]
//!     }
//! }
//!
//! # fn main() -> Result<(), durable::Error> {
//! let shop = Shop { price: 5 };
//! let mut future = pin!(shop.total(vec![1, 2]));
//! assert!(durable::poll_once(&mut future).is_pending());
//! let snapshot = durable::save(future)?;
//!
//! // `Shop` is not saved, so it has to be there again. The `Vec` is part of the snapshot.
//! let future = unsafe { durable::restore(shop.total(Vec::new()), &snapshot)? };
//! assert_eq!(durable::block_on(future), [5, 10]);
//! # Ok(())
//! # }
//! ```
//!
//! What a reference points to has to be known from the code, so only the following ones are possible:
//!
//! - to a variable or a part of it, like `&order.items`, also in `totals.push(other().await)`;
//! - from an argument, or to a part of what it refers to, like `self` and `&self.config`;
//! - to a constant or a `static`.
//!
//! All of them can be passed to another durable function that is awaited. What a function returns is
//! not possible, including `&items[0]` and `items.iter()` for a `Vec`.
//!
//! The associated type [`Durable::Refs`] tells if a future needs references from outside. If it does,
//! then it can only be awaited by a durable function that creates it itself. Everything else has to be
//! `Durable<Refs = Owned>`. For instance, a generic function needs `F: Future + Durable<Refs = Owned>`
//! to await an argument. Bounds like `T: Serialize + DeserializeOwned` imply that.
//!
//! Containers of futures, like `Pin<Box<F>>` and `Vec<F>`, are not serializable. Use [`boxed`],
//! [`join`] and [`join_all`] instead.
//!
//! # Async blocks and closures
//!
//! `#[durable]` also works for async blocks and async closures. What they capture is treated like the
//! arguments of a function: values are saved, and references have to be provided again. So they usually
//! need `move`, as they capture references otherwise. Attributes on expressions need
//! `#![feature(stmt_expr_attributes)]`.
//!
//! ```
//! #![feature(durable_coroutines, stmt_expr_attributes)]
//! # use std::time::Duration;
//! use durable::{Durable, Owned};
//!
//! fn greet(name: String) -> impl Future<Output = String> + Durable<Refs = Owned> {
//!     let greeting = format!("Hello, {name}!");
//!     #[durable(name = "greet")]
//!     async move {
//!         durable::sleep(Duration::from_millis(10)).await;
//!         greeting
//!     }
//! }
//!
//! # fn main() -> Result<(), durable::Error> {
//! let mut future = Box::pin(greet("world".to_owned()));
//! assert!(durable::poll_once(&mut future).is_pending());
//! let snapshot = durable::save(future.as_mut())?;
//!
//! let future = unsafe { durable::restore_like(greet, &snapshot)? };
//! assert_eq!(durable::block_on(future), "Hello, world!");
//! # Ok(())
//! # }
//! ```
//!
//! The future of a durable `async move` closure takes what the closure has captured. So if that is not
//! `Copy`, then the closure can only be called once. If it implements `Clone`, call a clone of it
//! instead. What is `Copy` is copied into each future, so changes are not visible to the next one.
//!
//! Without a name, they are called after the function that they are in: `greet::{async block}`, with a
//! number if there is more than one.
//!
//! # What a snapshot is good for
//!
//! A snapshot refers to functions, suspension points and variables by name. So any program that
//! contains the same functions can restore it: another build, one for another platform or one from
//! another compiler. By default the source of the functions has to be the same, see
//! [`restore_compatible`] for changed ones. Use `#[durable(name = "...")]` to give a function a name
//! that does not change when it is moved or renamed.
//!
//! Values are stored with the names of their fields. So what is possible after a change of their types
//! is up to serde, for instance `#[serde(default)]` for new fields.
//!
//! The hash of the source covers nothing that a function calls, and not what the values mean. A number
//! that does not fit into `usize` on the other platform is an error.
//!
//! Everything that happened after the snapshot was taken will happen again when it is restored. So
//! side effects between two suspension points have to be idempotent.

#![feature(lang_items, rustc_attrs, tuple_trait, unboxed_closures)]
#![allow(internal_features)]

use std::future::Future;
use std::marker::Tuple;
use std::mem::MaybeUninit;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::{fmt, thread};

use serde::Serialize;
use serde::de::DeserializeOwned;

mod combinators;
mod format;
mod time;

pub use combinators::{Boxed, Join, JoinAll, boxed, join, join_all};
pub use format::{Reader, Writer};
pub use time::{Sleep, sleep, sleep_until};

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The snapshot belongs to another function, or to other generic arguments.
    FunctionMismatch { expected: String, found: String },
    /// The source of the function has changed since. See [`restore_compatible`].
    SourceChanged { function: String },
    /// The source of the function has changed, and the name is not unique. So it may mean something
    /// else now.
    AmbiguousName { function: String, name: String },
    /// The function is not suspended in this state anymore.
    UnknownState { function: String, state: String },
    /// A variable has to have a value in this state, but the snapshot has none.
    MissingValue { function: String, state: String, name: String },
    /// A variable refers to something else now, or it was not a reference before.
    ReferenceChanged { function: String, name: String, expected: String, found: Option<String> },
    /// A reference to the contents of an enum cannot be restored, because this is a different variant
    /// now.
    VariantChanged { target: String },
    /// A value could not be serialized or deserialized.
    Value { name: Option<String>, message: String },
    /// The future has panicked.
    Panicked,
    /// The snapshot was written by another version of this crate.
    UnsupportedVersion(u64),
    /// The snapshot is corrupt.
    Malformed,
    /// The snapshot is too short.
    UnexpectedEnd,
    /// The snapshot is too long.
    TrailingBytes(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::FunctionMismatch { expected, found } => {
                write!(f, "the snapshot is from `{found}`, not from `{expected}`")
            }
            Error::SourceChanged { function } => {
                write!(f, "`{function}` has been changed since the snapshot was taken")
            }
            Error::AmbiguousName { function, name } => write!(
                f,
                "`{function}` has been changed since the snapshot was taken, and `{name}` is ambiguous"
            ),
            Error::UnknownState { function, state } => {
                write!(f, "`{function}` is not suspended at `{state}` anymore")
            }
            Error::MissingValue { function, state, name } => {
                write!(f, "`{function}` needs a value of `{name}` at `{state}`")
            }
            Error::ReferenceChanged { function, name, expected, found: Some(found) } => {
                write!(f, "`{name}` in `{function}` refers to `{expected}` now, not to `{found}`")
            }
            Error::ReferenceChanged { function, name, expected, found: None } => {
                write!(f, "`{name}` in `{function}` is a reference to `{expected}` now")
            }
            Error::VariantChanged { target } => {
                write!(f, "there is nothing at `{target}`, because this is another variant now")
            }
            Error::Value { name: Some(name), message } => {
                write!(f, "invalid value of `{name}`: {message}")
            }
            Error::Value { name: None, message } => write!(f, "invalid value: {message}"),
            Error::Panicked => write!(f, "the future has panicked"),
            Error::UnsupportedVersion(version) => {
                write!(f, "version {version} of the snapshot format is not supported")
            }
            Error::Malformed => write!(f, "the snapshot is corrupt"),
            Error::UnexpectedEnd => write!(f, "unexpected end of the snapshot"),
            Error::TrailingBytes(len) => write!(f, "{len} unexpected bytes in the snapshot"),
        }
    }
}

impl std::error::Error for Error {}

/// Types whose values can be stored in a durable future.
///
/// The compiler implements this for the futures of everything that is `#[durable]`.
///
/// # Safety
///
/// - If `restore` returns `Ok`, it must have initialized everything but references, such that the value
///   can be dropped.
/// - If `attach` returns `Ok` after that, then the value must be complete.
/// - If `Refs` is [`Owned`], then `attach` must not need anything but the value itself.
#[rustc_coinductive]
#[lang = "durable"]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be saved in a durable future",
    note = "values that are alive across an `.await` of a durable future have to implement \
            `Serialize` and `DeserializeOwned`, or be a `#[durable]` future themselves"
)]
pub unsafe trait Durable: Sized {
    /// Whether the value depends on references from outside: [`Owned`] or [`External`].
    #[lang = "durable_refs"]
    type Refs;

    /// This may invalidate mutable references to parts of `this`. So `attach` has to be called before
    /// the value is used again.
    ///
    /// # Safety
    ///
    /// `this` must point to a valid value, and nothing else may access it in the meantime.
    #[lang = "durable_save"]
    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error>;

    /// Reads a value and writes it to `slot`, without references. If this fails or panics, then `slot`
    /// is left uninitialized.
    ///
    /// # Safety
    ///
    /// - `slot` must be valid for writes and aligned.
    /// - What is read from `src` must have been written by `save` for the same type, or for one that
    ///   is compatible with it.
    #[lang = "durable_restore"]
    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error>;

    /// Borrows everything again that references in this value point to.
    ///
    /// # Safety
    ///
    /// `this` must point to a value for which one of the other functions has been called. It must not
    /// be moved after this. If `Refs` is [`External`], then the value is a future, and the references
    /// among its arguments must be in the same place as in a future that has not been polled, and they
    /// must be valid.
    #[lang = "durable_attach"]
    unsafe fn attach(this: *mut Self) -> Result<(), Error>;
}

/// [`Durable::Refs`] of values that do not depend on references from outside. They can be passed around
/// like others that are saved.
#[lang = "durable_refs_owned"]
pub struct Owned;

/// [`Durable::Refs`] of futures of functions with references as arguments, and of blocks and closures
/// that capture references.
#[lang = "durable_refs_external"]
pub struct External;

#[diagnostic::do_not_recommend]
unsafe impl<T: Serialize + DeserializeOwned> Durable for T {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        out.write(unsafe { &*this })
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        let value = src.read()?;
        // SAFETY: Guaranteed by the caller.
        unsafe { slot.write(value) };
        Ok(())
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }
}

/// Reads a value that implements [`Durable`]. Its `attach` has to be called once it is in its place.
///
/// # Safety
///
/// See [`Durable::restore`].
unsafe fn restore_value<T: Durable>(src: &mut Reader<'_>) -> Result<T, Error> {
    let mut slot = MaybeUninit::uninit();
    // SAFETY: The slot is valid, and it is initialized if this succeeds.
    unsafe {
        T::restore(slot.as_mut_ptr(), src)?;
        Ok(slot.assume_init())
    }
}

/// Takes a snapshot of a future, which can be polled further.
pub fn save<F: Future + Durable>(future: Pin<&mut F>) -> Result<Vec<u8>, Error> {
    struct Attach<F: Durable>(*mut F);

    impl<F: Durable> Drop for Attach<F> {
        fn drop(&mut self) {
            // SAFETY: The future is pinned and valid, and so are its arguments.
            unsafe { F::attach(self.0) }.expect("borrowed values cannot have changed");
        }
    }

    let mut out = Writer::new();
    // SAFETY: The future is not moved. Its references are valid again at the end, even if this panics.
    unsafe {
        let future = Attach(future.get_unchecked_mut());
        F::save(future.0, &mut out)?;
    }
    Ok(out.finish())
}

/// Restores a future from a snapshot. The source of all durable functions in it must not have
/// changed, apart from comments and formatting.
///
/// References are not part of a snapshot. They are taken from `future`, which has to be a new future of
/// the same function, like `process(&db, Order::default())`. All of its other arguments are dropped.
/// If there are no references among the arguments, then [`restore_like`] is simpler.
///
/// # Safety
///
/// - The snapshot must have been returned by [`save`], and it must not have been changed since. It
///   tells where to continue in the code of the future and what its variables contain, so one from an
///   untrusted source can put the future into a state that is impossible otherwise.
/// - References in `future` must point to something that is equivalent to what the original ones
///   referred to, as the code may rely on what it has seen there before.
pub unsafe fn restore<F: Future + Durable>(
    future: F,
    snapshot: &[u8],
) -> Result<Pin<Box<F>>, Error> {
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_boxed(future, Reader::new(snapshot, false)?) }
}

/// Like [`restore`], but the durable functions may have been changed since the snapshot was taken.
///
/// This succeeds if each function still has a suspension point with the same name, and if the
/// snapshot has a value for everything that the function now needs there. Variables that do not exist
/// anymore are ignored. A reference always gets the target that it has in the current version of the
/// function. It is an error if it used to be a different one.
///
/// A suspension point has the name of what is awaited: `price` for `price(item).await`, and also for
/// `let price = fetch(item); price.await`. If a name is not unique in the function then snapshots at
/// this point, or with values of this variable, are rejected after a change. The same is true for an
/// async block if there are others in the same function, unless it has a name.
///
/// # Safety
///
/// See [`restore`]. In addition, the changed function has to work with the values that the previous
/// version has computed. Nobody checks what they mean.
pub unsafe fn restore_compatible<F: Future + Durable>(
    future: F,
    snapshot: &[u8],
) -> Result<Pin<Box<F>>, Error> {
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_boxed(future, Reader::new(snapshot, true)?) }
}

/// [`restore`] for a place that is chosen by the caller, for instance on the stack or in an arena.
/// Whatever `slot` contains is overwritten. If this succeeds, then the caller is responsible for
/// dropping the future, as `MaybeUninit` does not do that.
///
/// # Safety
///
/// See [`restore`]. In addition, the future must be dropped before the memory is reused.
pub unsafe fn restore_in_place<'a, F: Future + Durable>(
    slot: Pin<&'a mut MaybeUninit<F>>,
    future: F,
    snapshot: &[u8],
) -> Result<Pin<&'a mut F>, Error> {
    // SAFETY: Guaranteed by the caller. The slot is only used as a pinned future after that.
    unsafe {
        let slot = slot.get_unchecked_mut();
        replace_restored(slot, future, Reader::new(snapshot, false)?)?;
        Ok(Pin::new_unchecked(slot.assume_init_mut()))
    }
}

/// [`restore`] for a future of the type that `_like` returns, if it does not depend on references from
/// outside. The function is not called.
///
/// # Safety
///
/// See [`restore`].
pub unsafe fn restore_like<Args, F>(_like: F, snapshot: &[u8]) -> Result<Pin<Box<F::Output>>, Error>
where
    Args: Tuple,
    F: FnOnce<Args, Output: Future + Durable<Refs = Owned>>,
{
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_owned(Reader::new(snapshot, false)?) }
}

/// [`restore_compatible`] for a future of the type that `_like` returns, see [`restore_like`].
///
/// # Safety
///
/// See [`restore_compatible`].
pub unsafe fn restore_compatible_like<Args, F>(
    _like: F,
    snapshot: &[u8],
) -> Result<Pin<Box<F::Output>>, Error>
where
    Args: Tuple,
    F: FnOnce<Args, Output: Future + Durable<Refs = Owned>>,
{
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_owned(Reader::new(snapshot, true)?) }
}

unsafe fn restore_boxed<F: Durable>(future: F, src: Reader<'_>) -> Result<Pin<Box<F>>, Error> {
    let mut slot = Box::new_uninit();
    // SAFETY: Guaranteed by the caller. The slot is initialized if this succeeds.
    unsafe {
        replace_restored(&mut slot, future, src)?;
        Ok(Box::into_pin(slot.assume_init()))
    }
}

unsafe fn restore_owned<F: Durable<Refs = Owned>>(src: Reader<'_>) -> Result<Pin<Box<F>>, Error> {
    let mut slot = Box::new_uninit();
    // SAFETY: Guaranteed by the caller. There are no references that would have to be there already.
    // The slot is initialized if this succeeds.
    unsafe {
        write_restored(&mut slot, src)?;
        Ok(Box::into_pin(slot.assume_init()))
    }
}

/// Initializes `slot` if it returns `Ok`. References from outside are taken from `future`.
unsafe fn replace_restored<F: Durable>(
    slot: &mut MaybeUninit<F>,
    future: F,
    src: Reader<'_>,
) -> Result<(), Error> {
    slot.write(future);
    // SAFETY: Dropping a future does not change references in it, so they are still there for
    // `attach`. Nothing drops the slot if one of these panics.
    unsafe {
        slot.assume_init_drop();
        write_restored(slot, src)
    }
}

/// Initializes `slot` if it returns `Ok`. It must already contain all references from outside.
unsafe fn write_restored<F: Durable>(
    slot: &mut MaybeUninit<F>,
    mut src: Reader<'_>,
) -> Result<(), Error> {
    let future = slot.as_mut_ptr();
    // SAFETY: Guaranteed by the caller. The future is complete enough to be dropped once `restore`
    // has succeeded.
    unsafe {
        F::restore(future, &mut src)?;
        let result = src.finish().and_then(|()| F::attach(future));
        if result.is_err() {
            future.drop_in_place();
        }
        result
    }
}

/// Polls a future without a way to be woken up.
pub fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
    pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

/// Runs a future to completion on the current thread.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    block_on_steps(|cx| future.as_mut().poll(cx))
}

/// Like [`block_on`], but passes a snapshot to `checkpoint` whenever the future is suspended.
pub fn block_on_with_checkpoints<F, E>(
    mut future: Pin<&mut F>,
    mut checkpoint: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<F::Output, E>
where
    F: Future + Durable,
    E: From<Error>,
{
    block_on_steps(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => {
            let snapshot = save(future.as_mut()).map_err(E::from);
            match snapshot.and_then(|snapshot| checkpoint(&snapshot)) {
                Ok(()) => Poll::Pending,
                Err(error) => Poll::Ready(Err(error)),
            }
        }
    })
}

fn block_on_steps<T>(mut step: impl FnMut(&mut Context<'_>) -> Poll<T>) -> T {
    struct Unpark(thread::Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = step(&mut cx) {
            return output;
        }
        thread::park();
    }
}
