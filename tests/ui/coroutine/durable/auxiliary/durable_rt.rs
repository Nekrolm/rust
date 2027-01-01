//@ edition: 2024

//! A minimal library side of `#[durable] async fn`: the lang items that the compiler needs, and
//! a few types to test it with. The state is a list of tokens, so that tests can look at it.

#![feature(array_try_from_fn, lang_items)]

use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    /// Only the first field of the header is an implementation detail of the compiler.
    Header(u128, u32),
    Flag(bool),
    Int(u64),
    Str(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    HashMismatch,
    InvalidState(u32),
    UnexpectedToken(Option<Token>),
    Custom(&'static str),
}

pub trait Sink {
    fn put(&mut self, token: Token) -> Result<(), Error>;
}

pub trait Source {
    fn take(&mut self) -> Option<Token>;
}

#[lang = "durable"]
pub unsafe trait Durable: Sized {
    #[lang = "durable_save"]
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error>;

    #[lang = "durable_restore"]
    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error>;
}

#[lang = "durable_save_header"]
fn save_header(out: &mut dyn Sink, hash: u128, state: u32) -> Result<(), Error> {
    out.put(Token::Header(hash, state))
}

#[lang = "durable_save_flag"]
fn save_flag(out: &mut dyn Sink, flag: bool) -> Result<(), Error> {
    out.put(Token::Flag(flag))
}

#[lang = "durable_restore_header"]
fn restore_header(src: &mut dyn Source, expected: u128) -> Result<u32, Error> {
    match src.take() {
        Some(Token::Header(hash, state)) if hash == expected => Ok(state),
        Some(Token::Header(..)) => Err(Error::HashMismatch),
        token => Err(Error::UnexpectedToken(token)),
    }
}

#[lang = "durable_restore_flag"]
fn restore_flag(src: &mut dyn Source) -> Result<bool, Error> {
    match src.take() {
        Some(Token::Flag(flag)) => Ok(flag),
        token => Err(Error::UnexpectedToken(token)),
    }
}

#[lang = "durable_invalid_state"]
fn invalid_state(state: u32) -> Error {
    Error::InvalidState(state)
}

macro_rules! impl_int {
    ($($ty:ty)*) => {$(
        unsafe impl Durable for $ty {
            fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
                out.put(Token::Int(*self as u64))
            }

            unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
                match src.take() {
                    Some(Token::Int(value)) => Ok(unsafe { slot.write(value as $ty) }),
                    token => Err(Error::UnexpectedToken(token)),
                }
            }
        }
    )*};
}
impl_int!(u8 u32 u64 usize i32);

unsafe impl Durable for bool {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        out.put(Token::Int(*self as u64))
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        match src.take() {
            Some(Token::Int(value)) => Ok(unsafe { slot.write(value != 0) }),
            token => Err(Error::UnexpectedToken(token)),
        }
    }
}

unsafe impl Durable for String {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        out.put(Token::Str(self.clone()))
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        match src.take() {
            Some(Token::Str(value)) => Ok(unsafe { slot.write(value) }),
            token => Err(Error::UnexpectedToken(token)),
        }
    }
}

// The compiler has no implementations for these, unlike for `Clone`.
unsafe impl<A: Durable, B: Durable> Durable for (A, B) {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.0.save(out)?;
        self.1.save(out)
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe { slot.write((restore_value(src)?, restore_value(src)?)) };
        Ok(())
    }
}

unsafe impl<T: Durable, const N: usize> Durable for [T; N] {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.iter().try_for_each(|value| value.save(out))
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe { slot.write(std::array::try_from_fn(|_| restore_value(src))?) };
        Ok(())
    }
}

unsafe impl<T: Durable> Durable for Vec<T> {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.len().save(out)?;
        self.iter().try_for_each(|value| value.save(out))
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            let len: usize = restore_value(src)?;
            let values: Result<_, _> = (0..len).map(|_| restore_value(src)).collect();
            slot.write(values?);
        }
        Ok(())
    }
}

unsafe impl<T: Durable> Durable for Option<T> {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.is_some().save(out)?;
        self.as_ref().map_or(Ok(()), |value| value.save(out))
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            let is_some: bool = restore_value(src)?;
            slot.write(if is_some { Some(restore_value(src)?) } else { None });
        }
        Ok(())
    }
}

unsafe impl<T: Durable, E: Durable> Durable for Result<T, E> {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.is_ok().save(out)?;
        match self {
            Ok(value) => value.save(out),
            Err(error) => error.save(out),
        }
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            let is_ok: bool = restore_value(src)?;
            slot.write(if is_ok { Ok(restore_value(src)?) } else { Err(restore_value(src)?) });
        }
        Ok(())
    }
}

unsafe fn restore_value<T: Durable>(src: &mut dyn Source) -> Result<T, Error> {
    let mut slot = MaybeUninit::uninit();
    unsafe {
        T::restore(slot.as_mut_ptr(), src)?;
        Ok(slot.assume_init())
    }
}

/// A future that is ready when it is polled for the second time.
pub struct Yield(bool);

pub fn yield_now() -> Yield {
    Yield(false)
}

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        Poll::Pending
    }
}

unsafe impl Durable for Yield {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.0.save(out)
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe { Durable::restore(&raw mut (*slot).0, src) }
    }
}

#[derive(Default)]
pub struct Tokens(pub Vec<Token>);

impl Sink for Tokens {
    fn put(&mut self, token: Token) -> Result<(), Error> {
        self.0.push(token);
        Ok(())
    }
}

impl Source for std::vec::IntoIter<Token> {
    fn take(&mut self) -> Option<Token> {
        self.next()
    }
}

pub fn save<F: Durable>(future: &F) -> Result<Vec<Token>, Error> {
    let mut tokens = Tokens::default();
    future.save(&mut tokens)?;
    Ok(tokens.0)
}

/// Like `save`, but without the hashes.
pub fn save_tokens<F: Durable>(future: &F) -> Vec<Token> {
    let mut tokens = save(future).unwrap();
    for token in &mut tokens {
        if let Token::Header(hash, _) = token {
            *hash = 0;
        }
    }
    tokens
}

/// Restores a future of the type that `_like` returns.
pub fn restore<F: Durable>(_like: impl FnOnce() -> F, tokens: Vec<Token>) -> Result<F, Error> {
    let mut slot = Box::<F>::new_uninit();
    let mut source = tokens.into_iter();
    unsafe {
        F::restore(slot.as_mut_ptr(), &mut source)?;
        assert_eq!(source.as_slice(), []);
        Ok(*slot.assume_init())
    }
}

pub fn poll<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
    pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

pub fn finish<F: Future + Unpin>(mut future: F) -> F::Output {
    loop {
        if let Poll::Ready(output) = poll(&mut future) {
            return output;
        }
    }
}

/// Runs the future that `make` returns to completion, for each suspension point once without and
/// once with being saved, destroyed and restored there. Returns the number of suspension points.
pub fn check_round_trips<F>(make: impl Fn() -> F) -> usize
where
    F: Future<Output: PartialEq + std::fmt::Debug> + Durable + Unpin,
{
    let expected = finish(make());
    for polls in 0.. {
        let mut future = make();
        for _ in 0..polls {
            if let Poll::Ready(output) = poll(&mut future) {
                assert_eq!(output, expected);
                return polls - 1;
            }
        }
        let tokens = save(&future).unwrap();
        drop(future);
        let future = restore(&make, tokens.clone()).unwrap();
        assert_eq!(save(&future).unwrap(), tokens);
        assert_eq!(finish(future), expected);
    }
    unreachable!()
}
