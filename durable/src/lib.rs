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
//! let mut future = greet("world".to_owned());
//! assert!(durable::poll_once(&mut future).is_pending());
//! let snapshot = durable::save(&future)?;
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
//! it stores is `Durable`: its arguments, and all values that are alive across an `.await`, including
//! the awaited futures. That applies to everything that implements both `Serialize` and
//! `DeserializeOwned`, and to the futures of other durable functions. Borrows across an `.await` are
//! an error.
//!
//! Containers of futures, like `Pin<Box<F>>` and `Vec<F>`, are not serializable. Use [`boxed`],
//! [`join`] and [`join_all`] instead.
//!
//! # Async blocks and closures
//!
//! `#[durable]` also works for async blocks and async closures. What they capture is saved like the
//! arguments of a function. It has to be moved into them, so they usually need `move`. Attributes on
//! expressions need `#![feature(stmt_expr_attributes)]`.
//!
//! ```
//! #![feature(durable_coroutines, stmt_expr_attributes)]
//! # use std::time::Duration;
//! use durable::Durable;
//!
//! fn greet(name: String) -> impl Future<Output = String> + Durable + Unpin {
//!     let greeting = format!("Hello, {name}!");
//!     #[durable(name = "greet")]
//!     async move {
//!         durable::sleep(Duration::from_millis(10)).await;
//!         greeting
//!     }
//! }
//!
//! # fn main() -> Result<(), durable::Error> {
//! let mut future = greet("world".to_owned());
//! assert!(durable::poll_once(&mut future).is_pending());
//! let snapshot = durable::save(&future)?;
//!
//! let future = unsafe { durable::restore_like(greet, &snapshot)? };
//! assert_eq!(durable::block_on(future), "Hello, world!");
//! # Ok(())
//! # }
//! ```
//!
//! The future of an async closure owns everything that it uses. So a closure that captures something
//! which is not `Copy` can only be called once. If it implements `Clone`, call a clone of it instead.
//! What is `Copy` is copied into each future, so changes are not visible to the next one.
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
use std::pin::pin;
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
/// If `restore` returns `Ok`, it must have initialized the slot.
#[rustc_coinductive]
#[lang = "durable"]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be saved in a durable future",
    note = "values that are alive across an `.await` of a durable future have to implement \
            `Serialize` and `DeserializeOwned`, or be a `#[durable]` future themselves",
    note = "references cannot be saved, so a borrow has to end before the `.await`, and async blocks \
            and closures have to be `move` to own what they capture"
)]
pub unsafe trait Durable: Sized {
    #[lang = "durable_save"]
    fn save(&self, out: &mut Writer) -> Result<(), Error>;

    /// Reads a value and writes it to `slot`. If this fails or panics, then `slot` is left
    /// uninitialized.
    ///
    /// # Safety
    ///
    /// - `slot` must be valid for writes and aligned.
    /// - What is read from `src` must have been written by `save` for the same type, or for one that
    ///   is compatible with it.
    #[lang = "durable_restore"]
    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error>;
}

#[diagnostic::do_not_recommend]
unsafe impl<T: Serialize + DeserializeOwned> Durable for T {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.write(self)
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        let value = src.read()?;
        // SAFETY: Guaranteed by the caller.
        unsafe { slot.write(value) };
        Ok(())
    }
}

/// Reads a value that implements [`Durable`].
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

/// Takes a snapshot of a future. The future is not changed and can be polled further.
pub fn save<F: Future + Durable>(future: &F) -> Result<Vec<u8>, Error> {
    let mut out = Writer::new();
    future.save(&mut out)?;
    Ok(out.finish())
}

/// Restores a future from a snapshot. The source of all durable functions in it must not have
/// changed, apart from comments and formatting.
///
/// The type of the future cannot be named in most cases. See [`restore_like`] for that.
///
/// # Safety
///
/// The snapshot must have been returned by [`save`], and it must not have been changed since. It
/// tells where to continue in the code of the future and what its variables contain, so one from an
/// untrusted source can put the future into a state that is impossible otherwise.
pub unsafe fn restore<F: Future + Durable>(snapshot: &[u8]) -> Result<F, Error> {
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_from(Reader::new(snapshot, false)?) }
}

/// Like [`restore`], but the durable functions may have been changed since the snapshot was taken.
///
/// This succeeds if each function still has a suspension point with the same name, and if the
/// snapshot has a value for everything that the function now needs there. Variables that do not exist
/// anymore are ignored.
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
pub unsafe fn restore_compatible<F: Future + Durable>(snapshot: &[u8]) -> Result<F, Error> {
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_from(Reader::new(snapshot, true)?) }
}

unsafe fn restore_from<F: Durable>(mut src: Reader<'_>) -> Result<F, Error> {
    let mut slot = Box::<F>::new_uninit();
    // SAFETY: The slot is valid, and it is initialized if this succeeds.
    let future = unsafe {
        F::restore(slot.as_mut_ptr(), &mut src)?;
        *slot.assume_init()
    };
    src.finish()?;
    Ok(future)
}

/// Restores a future of the type that `_like` returns. The function is not called.
///
/// # Safety
///
/// See [`restore`].
pub unsafe fn restore_like<Args, F>(_like: F, snapshot: &[u8]) -> Result<F::Output, Error>
where
    Args: Tuple,
    F: FnOnce<Args, Output: Future + Durable>,
{
    // SAFETY: Guaranteed by the caller.
    unsafe { restore(snapshot) }
}

/// [`restore_compatible`] for a future of the type that `_like` returns. The function is not called.
///
/// # Safety
///
/// See [`restore_compatible`].
pub unsafe fn restore_compatible_like<Args, F>(
    _like: F,
    snapshot: &[u8],
) -> Result<F::Output, Error>
where
    Args: Tuple,
    F: FnOnce<Args, Output: Future + Durable>,
{
    // SAFETY: Guaranteed by the caller.
    unsafe { restore_compatible(snapshot) }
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
    mut future: F,
    mut checkpoint: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<F::Output, E>
where
    F: Future + Durable + Unpin,
    E: From<Error>,
{
    block_on_steps(|cx| match pin!(&mut future).poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => match save(&future).map_err(E::from).and_then(|s| checkpoint(&s)) {
            Ok(()) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        },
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
