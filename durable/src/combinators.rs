//! Futures that are made of other durable futures.
//!
//! Types like `Pin<Box<F>>` cannot implement [`Durable`] themselves, as that would overlap with the
//! implementation for everything that is serializable.
//!
//! All of these put the futures on the heap. So they can be restored one after another, and it does not
//! matter that what contains them is moved before it has been pinned. Nobody could provide references
//! from outside for the futures in there, so they must be [`Owned`].

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::{Durable, Error, Owned, Reader, Writer, restore_value};

/// A durable future on the heap. Recursive functions need this.
#[must_use = "futures do nothing unless polled"]
pub struct Boxed<F>(Pin<Box<F>>);

/// Puts a durable future on the heap, like `Box::pin`.
pub fn boxed<F: Future + Durable<Refs = Owned>>(future: F) -> Boxed<F> {
    Boxed(Box::pin(future))
}

impl<F: Future> Future for Boxed<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        self.0.as_mut().poll(cx)
    }
}

unsafe impl<F: Durable<Refs = Owned>> Durable for Boxed<F> {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        unsafe { F::save(&*(*this).0, out) }
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        let mut future = Box::<F>::new_uninit();
        // SAFETY: The inner slot is valid, and it is initialized if this succeeds. The rest is
        // guaranteed by the caller.
        unsafe {
            F::restore(future.as_mut_ptr(), src)?;
            slot.write(Boxed(Box::into_pin(future.assume_init())));
        }
        Ok(())
    }

    unsafe fn attach(this: *mut Self) -> Result<(), Error> {
        // SAFETY: The future is not moved. The rest is guaranteed by the caller.
        unsafe { F::attach((*this).0.as_mut().get_unchecked_mut()) }
    }
}

/// A future together with its output, once it has one.
enum MaybeDone<F: Future> {
    Pending(Boxed<F>),
    Done(F::Output),
    /// The output has been taken.
    Gone,
}

impl<F: Future> MaybeDone<F> {
    fn new(future: F) -> Self {
        MaybeDone::Pending(Boxed(Box::pin(future)))
    }

    /// Returns whether the future is done.
    fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        if let MaybeDone::Pending(future) = self {
            match future.0.as_mut().poll(cx) {
                Poll::Ready(output) => *self = MaybeDone::Done(output),
                Poll::Pending => return false,
            }
        }
        true
    }

    fn take(&mut self) -> F::Output {
        match std::mem::replace(self, MaybeDone::Gone) {
            MaybeDone::Done(output) => output,
            _ => panic!("polled after completion"),
        }
    }
}

unsafe impl<F> Durable for MaybeDone<F>
where
    F: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
{
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            match &*this {
                MaybeDone::Pending(future) => {
                    out.write_array(2);
                    out.write("pending")?;
                    Durable::save(future, out)
                }
                MaybeDone::Done(output) => {
                    out.write_array(2);
                    out.write("done")?;
                    Durable::save(output, out)
                }
                MaybeDone::Gone => {
                    out.write_array(1);
                    out.write("gone")
                }
            }
        }
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        let len = src.read_array()?;
        let state: String = src.read()?;
        // SAFETY: Guaranteed by the caller. The output is moved, but not after `attach`.
        unsafe {
            slot.write(match (&*state, len) {
                ("pending", 2) => MaybeDone::Pending(restore_value(src)?),
                ("done", 2) => MaybeDone::Done(restore_value(src)?),
                ("gone", 1) => MaybeDone::Gone,
                _ => return Err(Error::Malformed),
            });
        }
        Ok(())
    }

    unsafe fn attach(this: *mut Self) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            match &mut *this {
                MaybeDone::Pending(future) => Durable::attach(future),
                MaybeDone::Done(output) => Durable::attach(output),
                MaybeDone::Gone => Ok(()),
            }
        }
    }
}

/// See [`join`].
#[must_use = "futures do nothing unless polled"]
pub struct Join<A: Future, B: Future> {
    a: MaybeDone<A>,
    b: MaybeDone<B>,
}

/// Runs two durable futures concurrently and returns both outputs. The outputs have to be durable as
/// well, because one of the futures may be done while the other one is suspended.
pub fn join<A, B>(a: A, b: B) -> Join<A, B>
where
    A: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
    B: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
{
    Join { a: MaybeDone::new(a), b: MaybeDone::new(b) }
}

// The futures are pinned on the heap, and outputs are never pinned.
impl<A: Future, B: Future> Unpin for Join<A, B> {}

impl<A: Future, B: Future> Future for Join<A, B> {
    type Output = (A::Output, B::Output);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        // Both have to be polled, so this must not be short-circuiting.
        if this.a.poll(cx) & this.b.poll(cx) {
            Poll::Ready((this.a.take(), this.b.take()))
        } else {
            Poll::Pending
        }
    }
}

unsafe impl<A, B> Durable for Join<A, B>
where
    A: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
    B: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
{
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error> {
        out.write_array(2);
        // SAFETY: Guaranteed by the caller.
        unsafe {
            Durable::save(&raw const (*this).a, out)?;
            Durable::save(&raw const (*this).b, out)
        }
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        if src.read_array()? != 2 {
            return Err(Error::Malformed);
        }
        // SAFETY: Guaranteed by the caller.
        unsafe { slot.write(Join { a: restore_value(src)?, b: restore_value(src)? }) };
        Ok(())
    }

    unsafe fn attach(this: *mut Self) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            Durable::attach(&raw mut (*this).a)?;
            Durable::attach(&raw mut (*this).b)
        }
    }
}

/// See [`join_all`].
#[must_use = "futures do nothing unless polled"]
pub struct JoinAll<F: Future>(Vec<MaybeDone<F>>);

/// Like [`join`], but for any number of futures of the same type. The outputs are in the order of the
/// futures.
pub fn join_all<F>(futures: impl IntoIterator<Item = F>) -> JoinAll<F>
where
    F: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
{
    JoinAll(futures.into_iter().map(MaybeDone::new).collect())
}

// See `Join`.
impl<F: Future> Unpin for JoinAll<F> {}

impl<F: Future> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut done = true;
        for future in &mut self.0 {
            done &= future.poll(cx);
        }
        if done {
            Poll::Ready(self.0.iter_mut().map(MaybeDone::take).collect())
        } else {
            Poll::Pending
        }
    }
}

unsafe impl<F> Durable for JoinAll<F>
where
    F: Future<Output: Durable<Refs = Owned>> + Durable<Refs = Owned>,
{
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut Writer) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        let futures = unsafe { &(*this).0 };
        out.write_array(futures.len());
        // SAFETY: Guaranteed by the caller.
        futures.iter().try_for_each(|future| unsafe { Durable::save(future, out) })
    }

    unsafe fn restore(slot: *mut Self, src: &mut Reader<'_>) -> Result<(), Error> {
        let len = src.read_array()?;
        // SAFETY: Guaranteed by the caller.
        unsafe {
            let futures: Result<_, _> = (0..len).map(|_| restore_value(src)).collect();
            slot.write(JoinAll(futures?));
        }
        Ok(())
    }

    unsafe fn attach(this: *mut Self) -> Result<(), Error> {
        // SAFETY: Guaranteed by the caller.
        let futures = unsafe { &mut (*this).0 };
        // SAFETY: Guaranteed by the caller.
        futures.iter_mut().try_for_each(|future| unsafe { Durable::attach(future) })
    }
}
