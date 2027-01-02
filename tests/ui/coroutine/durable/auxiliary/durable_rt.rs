//@ edition: 2024
//@ no-prefer-dynamic

//! A minimal library side of `#[durable] async fn`: the lang items that the compiler needs, and
//! a few types to test it with. The state is a list of tokens, so that tests can look at it.

#![crate_type = "rlib"]
#![feature(array_try_from_fn, lang_items)]

use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Header { function: String, source: u128, state: String },
    Field(String),
    Moved(String),
    Reference { name: String, path: String },
    End,
    Int(u64),
    Str(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    FunctionMismatch(String),
    SourceMismatch,
    UnknownState(String),
    MissingField(&'static str),
    ReferenceChanged(String),
    Panicked,
    UnexpectedToken(Option<Token>),
    Custom(&'static str),
}

pub trait Sink {
    fn put(&mut self, token: Token) -> Result<(), Error>;
}

pub trait Source {
    fn take(&mut self) -> Option<Token>;
    /// Starts to read the fields of a future in the given state.
    fn enter(&mut self, state: String);
    fn state(&self) -> &str;
    /// Continues after the field with this name, if there is one.
    fn find(&mut self, name: &str) -> Result<bool, Error>;
    fn is_moved(&mut self, name: &str) -> Result<bool, Error>;
    fn has_reference(&mut self, name: &str, path: &str) -> Result<bool, Error>;
    /// Continues after the end of the fields.
    fn leave(&mut self) -> Result<(), Error>;
}

#[lang = "durable"]
pub unsafe trait Durable: Sized {
    #[lang = "durable_save"]
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error>;

    #[lang = "durable_restore"]
    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error>;
}

/// The future of a `#[durable(pinned)] async fn`, or anything else that can be stored in one.
#[lang = "durable_pinned"]
pub unsafe trait DurablePinned: Sized {
    #[lang = "durable_pinned_save"]
    unsafe fn save_pinned(this: *const Self, out: &mut dyn Sink) -> Result<(), Error>;

    #[lang = "durable_pinned_restore"]
    unsafe fn restore_pinned(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error>;

    /// Borrows everything again that references in this value point to.
    #[lang = "durable_pinned_attach"]
    unsafe fn attach(this: *mut Self) -> Result<(), Error>;
}

/// A `DurablePinned` type that does not need references from outside.
#[lang = "durable_owned"]
pub unsafe trait DurableOwned: DurablePinned {}

unsafe impl<T: Durable> DurablePinned for T {
    unsafe fn save_pinned(this: *const Self, out: &mut dyn Sink) -> Result<(), Error> {
        unsafe { (*this).save(out) }
    }

    unsafe fn restore_pinned(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe { T::restore(slot, src) }
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }
}

unsafe impl<T: Durable> DurableOwned for T {}

#[lang = "durable_save_reference"]
fn save_reference(
    out: &mut dyn Sink,
    name: &'static str,
    path: &'static str,
) -> Result<(), Error> {
    out.put(Token::Reference { name: name.to_owned(), path: path.to_owned() })
}

#[lang = "durable_restore_reference"]
fn restore_reference(
    src: &mut dyn Source,
    name: &'static str,
    path: &'static str,
) -> Result<(), Error> {
    if src.has_reference(name, path)? { Ok(()) } else { Err(reference_changed(path)) }
}

#[lang = "durable_reference_changed"]
fn reference_changed(path: &'static str) -> Error {
    Error::ReferenceChanged(path.to_owned())
}

#[lang = "durable_save_header"]
fn save_header(
    out: &mut dyn Sink,
    function: &'static str,
    source: u128,
    state: &'static str,
) -> Result<(), Error> {
    out.put(Token::Header { function: function.to_owned(), source, state: state.to_owned() })
}

#[lang = "durable_save_field"]
fn save_field(out: &mut dyn Sink, name: &'static str) -> Result<(), Error> {
    out.put(Token::Field(name.to_owned()))
}

#[lang = "durable_save_moved"]
fn save_moved(out: &mut dyn Sink, name: &'static str) -> Result<(), Error> {
    out.put(Token::Moved(name.to_owned()))
}

#[lang = "durable_save_end"]
fn save_end(out: &mut dyn Sink) -> Result<(), Error> {
    out.put(Token::End)
}

#[lang = "durable_panicked"]
fn panicked() -> Error {
    Error::Panicked
}

#[lang = "durable_restore_header"]
fn restore_header(
    src: &mut dyn Source,
    expected_function: &'static str,
    expected_source: u128,
) -> Result<(), Error> {
    match src.take() {
        Some(Token::Header { function, source, state }) => {
            if function != expected_function {
                return Err(Error::FunctionMismatch(function));
            }
            if source != expected_source {
                return Err(Error::SourceMismatch);
            }
            src.enter(state);
            Ok(())
        }
        token => Err(Error::UnexpectedToken(token)),
    }
}

#[lang = "durable_restore_state"]
fn restore_state(src: &mut dyn Source, state: &'static str) -> Result<bool, Error> {
    Ok(src.state() == state)
}

#[lang = "durable_restore_field"]
fn restore_field(src: &mut dyn Source, name: &'static str) -> Result<(), Error> {
    if src.find(name)? { Ok(()) } else { Err(Error::MissingField(name)) }
}

#[lang = "durable_restore_optional_field"]
fn restore_optional_field(src: &mut dyn Source, name: &'static str) -> Result<bool, Error> {
    if src.is_moved(name)? {
        return Ok(false);
    }
    restore_field(src, name)?;
    Ok(true)
}

#[lang = "durable_restore_end"]
fn restore_end(src: &mut dyn Source) -> Result<(), Error> {
    src.leave()
}

#[lang = "durable_unknown_state"]
fn unknown_state(src: &mut dyn Source) -> Error {
    Error::UnknownState(src.state().to_owned())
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

pub unsafe fn restore_value<T: Durable>(src: &mut dyn Source) -> Result<T, Error> {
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

struct Cursor {
    tokens: Vec<Token>,
    position: usize,
    /// For each future its state and the position of its first field.
    futures: Vec<(String, usize)>,
}

impl Cursor {
    /// Searches the tokens of the current future, without those of futures in it. Continues after
    /// the first one that matches, or after the end.
    fn search(&mut self, is_match: impl Fn(&Token) -> bool) -> Result<bool, Error> {
        let mut depth = 0;
        for position in self.futures.last().unwrap().1.. {
            self.position = position + 1;
            match self.tokens.get(position) {
                Some(Token::Header { .. }) => depth += 1,
                Some(Token::End) if depth == 0 => return Ok(false),
                Some(Token::End) => depth -= 1,
                Some(token) if depth == 0 && is_match(token) => return Ok(true),
                Some(_) => {}
                None => return Err(Error::UnexpectedToken(None)),
            }
        }
        unreachable!()
    }
}

impl Source for Cursor {
    fn take(&mut self) -> Option<Token> {
        self.position += 1;
        self.tokens.get(self.position - 1).cloned()
    }

    fn enter(&mut self, state: String) {
        self.futures.push((state, self.position));
    }

    fn state(&self) -> &str {
        &self.futures.last().unwrap().0
    }

    fn find(&mut self, name: &str) -> Result<bool, Error> {
        self.search(|token| matches!(token, Token::Field(other) if other == name))
    }

    fn is_moved(&mut self, name: &str) -> Result<bool, Error> {
        self.search(|token| matches!(token, Token::Moved(other) if other == name))
    }

    fn has_reference(&mut self, name: &str, path: &str) -> Result<bool, Error> {
        self.search(|token| {
            matches!(token, Token::Reference { name: n, path: p } if n == name && p == path)
        })
    }

    fn leave(&mut self) -> Result<(), Error> {
        self.search(|_| false)?;
        self.futures.pop();
        Ok(())
    }
}

pub fn save<F: Durable>(future: &F) -> Result<Vec<Token>, Error> {
    let mut tokens = Tokens::default();
    future.save(&mut tokens)?;
    Ok(tokens.0)
}

/// Like `save`, but without the hashes of the source.
pub fn save_tokens<F: Durable>(future: &F) -> Vec<Token> {
    without_hashes(save(future).unwrap())
}

fn without_hashes(mut tokens: Vec<Token>) -> Vec<Token> {
    for token in &mut tokens {
        if let Token::Header { source, .. } = token {
            *source = 0;
        }
    }
    tokens
}

/// Saves a pinned future. It can be polled further.
pub fn save_pinned<F: DurablePinned>(future: Pin<&mut F>) -> Result<Vec<Token>, Error> {
    let mut tokens = Tokens::default();
    unsafe {
        let future: *mut F = future.get_unchecked_mut();
        let result = F::save_pinned(future, &mut tokens);
        F::attach(future).unwrap();
        result?;
    }
    Ok(tokens.0)
}

/// Like `save_pinned`, but without the hashes of the source.
pub fn save_pinned_tokens<F: DurablePinned>(future: Pin<&mut F>) -> Vec<Token> {
    without_hashes(save_pinned(future).unwrap())
}

/// Turns `future`, which has not been started, into the one that has been saved. It keeps the
/// references among its arguments.
pub fn restore_pinned<F: DurablePinned>(
    future: F,
    tokens: Vec<Token>,
) -> Result<Pin<Box<F>>, Error> {
    let len = tokens.len();
    let mut source = Cursor { tokens, position: 0, futures: Vec::new() };
    let mut slot = Box::new(MaybeUninit::new(future));
    unsafe {
        let ptr = slot.as_mut_ptr();
        ptr.drop_in_place();
        F::restore_pinned(ptr, &mut source)?;
        assert_eq!(source.position, len);
        if let Err(error) = F::attach(ptr) {
            ptr.drop_in_place();
            return Err(error);
        }
        Ok(Box::into_pin(slot.assume_init()))
    }
}

pub fn header(function: &str, state: &str) -> Token {
    Token::Header { function: function.to_owned(), source: 0, state: state.to_owned() }
}

pub fn field(name: &str) -> Token {
    Token::Field(name.to_owned())
}

pub fn reference(name: &str, path: &str) -> Token {
    Token::Reference { name: name.to_owned(), path: path.to_owned() }
}

pub fn str(s: &str) -> Token {
    Token::Str(s.to_owned())
}

/// The names of the state and of all fields, without those of inner futures.
pub fn names<F: Durable>(future: &F) -> (String, Vec<String>) {
    let mut tokens = save(future).unwrap().into_iter();
    let Some(Token::Header { state, .. }) = tokens.next() else { panic!("not a future") };
    let mut depth = 0;
    let mut names = Vec::new();
    for token in tokens {
        match token {
            Token::Header { .. } => depth += 1,
            Token::End => depth -= 1,
            Token::Field(name) if depth == 0 => names.push(name),
            _ => {}
        }
    }
    (state, names)
}

/// Restores a future of the type that `_like` returns.
pub fn restore<F: Durable>(_like: impl FnOnce() -> F, tokens: Vec<Token>) -> Result<F, Error> {
    let mut slot = Box::<F>::new_uninit();
    let len = tokens.len();
    let mut source = Cursor { tokens, position: 0, futures: Vec::new() };
    unsafe {
        F::restore(slot.as_mut_ptr(), &mut source)?;
        assert_eq!(source.position, len);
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

pub fn poll_pinned<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

pub fn finish_pinned<F: Future>(mut future: Pin<&mut F>) -> F::Output {
    loop {
        if let Poll::Ready(output) = poll_pinned(future.as_mut()) {
            return output;
        }
    }
}

/// Like `check_round_trips` for pinned futures. This also continues the original future after it
/// has been saved. `make` has to return a new future with the same references.
pub fn check_pinned_round_trips<F>(mut make: impl FnMut() -> F) -> usize
where
    F: Future<Output: PartialEq + std::fmt::Debug> + DurablePinned,
{
    let expected = finish_pinned(pin!(make()));
    for polls in 0.. {
        let mut future = Box::pin(make());
        for _ in 0..polls {
            if let Poll::Ready(output) = poll_pinned(future.as_mut()) {
                assert_eq!(output, expected);
                return polls - 1;
            }
        }
        let tokens = save_pinned(future.as_mut()).unwrap();
        assert_eq!(finish_pinned(future.as_mut()), expected);
        drop(future);

        let mut future = restore_pinned(make(), tokens.clone()).unwrap();
        assert_eq!(save_pinned(future.as_mut()).unwrap(), tokens);
        assert_eq!(finish_pinned(future.as_mut()), expected);
    }
    unreachable!()
}
