//! Save the state of an `async fn` between two polls, and restore it in another process that runs
//! the same binary.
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
//! it stores is `Durable`: its arguments and all values that are alive across an `.await`, including
//! the awaited futures. That applies to everything that implements both `Serialize` and
//! `DeserializeOwned`, and to the futures of other durable functions. Borrows across an `.await` are
//! an error.
//!
//! Containers of futures, like `Pin<Box<F>>` and `Vec<F>`, are not serializable. Use [`boxed`],
//! [`join`] and [`join_all`] instead.
//!
//! # What a snapshot is good for
//!
//! A snapshot can only be restored by the same binary. It contains a hash that catches different
//! functions, changed functions and other compilers, but it does not cover everything that a function
//! depends on, for instance a change in the meaning of a field in some serialized type.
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
mod time;

pub use combinators::{Boxed, Join, JoinAll, boxed, join, join_all};
pub use time::{Sleep, sleep, sleep_until};

/// Where the state of a future is written to.
pub trait Sink {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error>;
}

impl Sink for Vec<u8> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

/// Where the state of a future is read from.
pub trait Source {
    /// Returns the next `len` bytes.
    fn read(&mut self, len: usize) -> Result<&[u8], Error>;
}

impl Source for &[u8] {
    fn read(&mut self, len: usize) -> Result<&[u8], Error> {
        self.split_off(..len).ok_or(Error::UnexpectedEnd)
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The snapshot belongs to another function, another version of it, or another compiler.
    HashMismatch,
    /// The future has panicked, or the snapshot is corrupt.
    InvalidState(u32),
    /// The snapshot is corrupt.
    InvalidFlag(u8),
    /// The snapshot is too short.
    UnexpectedEnd,
    /// The snapshot is too long.
    TrailingBytes(usize),
    /// A value could not be serialized or deserialized.
    Value(postcard::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::HashMismatch => write!(f, "the snapshot was taken of a different future"),
            Error::InvalidState(2) => write!(f, "the future has panicked"),
            Error::InvalidState(state) => write!(f, "the future has no state {state}"),
            Error::InvalidFlag(flag) => write!(f, "invalid drop flag {flag}"),
            Error::UnexpectedEnd => write!(f, "unexpected end of the snapshot"),
            Error::TrailingBytes(len) => write!(f, "{len} unexpected bytes after the snapshot"),
            Error::Value(error) => write!(f, "invalid value: {error}"),
        }
    }
}

impl std::error::Error for Error {}

/// Types whose values can be stored in a durable future.
///
/// The compiler implements this for the futures of `#[durable] async fn`.
///
/// # Safety
///
/// If `restore` returns `Ok`, it must have initialized the slot.
#[rustc_coinductive]
#[lang = "durable"]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be saved in a durable future",
    note = "values that are alive across an `.await` of a durable future have to implement \
            `Serialize` and `DeserializeOwned`, or be the future of another `#[durable] async fn`",
    note = "references cannot be saved, so a borrow has to end before the `.await`"
)]
pub unsafe trait Durable: Sized {
    #[lang = "durable_save"]
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error>;

    /// Reads a value and writes it to `slot`. If this fails or panics, then `slot` is left
    /// uninitialized.
    ///
    /// # Safety
    ///
    /// - `slot` must be valid for writes and aligned.
    /// - What is read from `src` must have been written by `save` for the same type.
    #[lang = "durable_restore"]
    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error>;
}

/// Values are prefixed with their size.
#[diagnostic::do_not_recommend]
unsafe impl<T: Serialize + DeserializeOwned> Durable for T {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        let bytes = postcard::to_allocvec(self).map_err(Error::Value)?;
        out.write_all(&(bytes.len() as u64).to_le_bytes())?;
        out.write_all(&bytes)
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        let len = usize::try_from(u64::from_le_bytes(read_array(src)?));
        let bytes = src.read(len.map_err(|_| Error::UnexpectedEnd)?)?;
        let (value, rest) = postcard::take_from_bytes(bytes).map_err(Error::Value)?;
        if !rest.is_empty() {
            return Err(Error::TrailingBytes(rest.len()));
        }
        // SAFETY: Guaranteed by the caller.
        unsafe { slot.write(value) };
        Ok(())
    }
}

fn read_array<const N: usize>(src: &mut dyn Source) -> Result<[u8; N], Error> {
    Ok(src.read(N)?.try_into().unwrap())
}

/// Reads a value that implements [`Durable`].
///
/// # Safety
///
/// See [`Durable::restore`].
unsafe fn restore_value<T: Durable>(src: &mut dyn Source) -> Result<T, Error> {
    let mut slot = MaybeUninit::uninit();
    // SAFETY: The slot is valid, and it is initialized if this succeeds.
    unsafe {
        T::restore(slot.as_mut_ptr(), src)?;
        Ok(slot.assume_init())
    }
}

// The following functions are called by the implementations that the compiler generates.

#[lang = "durable_save_header"]
fn save_header(out: &mut dyn Sink, hash: u128, state: u32) -> Result<(), Error> {
    out.write_all(&hash.to_le_bytes())?;
    out.write_all(&state.to_le_bytes())
}

#[lang = "durable_restore_header"]
fn restore_header(src: &mut dyn Source, hash: u128) -> Result<u32, Error> {
    if u128::from_le_bytes(read_array(src)?) != hash {
        return Err(Error::HashMismatch);
    }
    Ok(u32::from_le_bytes(read_array(src)?))
}

#[lang = "durable_save_flag"]
fn save_flag(out: &mut dyn Sink, flag: bool) -> Result<(), Error> {
    out.write_all(&[flag as u8])
}

#[lang = "durable_restore_flag"]
fn restore_flag(src: &mut dyn Source) -> Result<bool, Error> {
    match read_array(src)? {
        [0] => Ok(false),
        [1] => Ok(true),
        [flag] => Err(Error::InvalidFlag(flag)),
    }
}

#[lang = "durable_invalid_state"]
fn invalid_state(state: u32) -> Error {
    Error::InvalidState(state)
}

/// Takes a snapshot of a future. The future is not changed and can be polled further.
pub fn save<F: Future + Durable>(future: &F) -> Result<Vec<u8>, Error> {
    let mut snapshot = Vec::new();
    future.save(&mut snapshot)?;
    Ok(snapshot)
}

/// Restores a future from a snapshot.
///
/// The type of the future cannot be named in most cases. See [`restore_like`] for that.
///
/// # Safety
///
/// The snapshot must have been returned by [`save`], and it must not have been changed since. It
/// tells where to continue in the code of the future and what its variables contain, so one from an
/// untrusted source can put the future into a state that is impossible otherwise.
pub unsafe fn restore<F: Future + Durable>(mut snapshot: &[u8]) -> Result<F, Error> {
    let mut slot = Box::<F>::new_uninit();
    // SAFETY: The slot is valid, and it is initialized if this succeeds.
    let future = unsafe {
        F::restore(slot.as_mut_ptr(), &mut snapshot)?;
        *slot.assume_init()
    };
    match snapshot.len() {
        0 => Ok(future),
        len => Err(Error::TrailingBytes(len)),
    }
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
