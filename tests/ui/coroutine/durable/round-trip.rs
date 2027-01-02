// A future that is saved, destroyed and restored at any suspension point has the same result as one
// that was never interrupted.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ aux-build: durable_dep.rs
//@ revisions: old next opt
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[old] compile-flags: -Zvalidate-mir
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@[opt] compile-flags: -Zvalidate-mir -Copt-level=3 -Cdebuginfo=2
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_dep;
extern crate durable_rt;

use std::task::Poll;

use durable_rt::*;

#[durable]
async fn add(x: u32, y: u32) -> u32 {
    yield_now().await;
    x + y
}

#[durable]
async fn nested(name: String, count: u32) -> String {
    let mut result = name.clone();
    let mut sum = 0;
    for i in RangeIter(0, count) {
        sum = add(sum, i).await;
        if sum % 2 == 0 {
            let note = format!("[{sum}]");
            yield_now().await;
            result.push_str(&note);
        }
    }
    format!("{name}: {result} {sum}")
}

/// `std::ops::Range` is not durable.
struct RangeIter(u32, u32);

impl Iterator for RangeIter {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        (self.0 < self.1).then(|| {
            self.0 += 1;
            self.0 - 1
        })
    }
}

unsafe impl Durable for RangeIter {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut dyn Sink) -> Result<(), Error> {
        unsafe {
            Durable::save(&raw const (*this).0, out)?;
            Durable::save(&raw const (*this).1, out)
        }
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            Durable::restore(&raw mut (*slot).0, src)?;
            Durable::restore(&raw mut (*slot).1, src)
        }
    }
}

trait Ext: Sized {
    type Assoc: Durable<Refs = Owned>;
    fn assoc(self) -> Self::Assoc;
}

impl Ext for u32 {
    type Assoc = String;
    fn assoc(self) -> String {
        self.to_string()
    }
}

#[durable]
async fn projection<T: Ext + Durable<Refs = Owned> + Copy>(x: T) -> T::Assoc {
    let assoc = x.assoc();
    yield_now().await;
    drop(assoc);
    let assoc = x.assoc();
    yield_now().await;
    assoc
}

#[durable]
async fn no_await(x: u32) -> u32 {
    x
}

fn main() {
    assert_eq!(check_round_trips(|| add(1, 2)), 1);
    assert_eq!(check_round_trips(|| nested("a".to_owned(), 6)), 6 + 3);
    assert_eq!(check_round_trips(|| projection(5u32)), 2);
    assert_eq!(check_round_trips(|| no_await(5)), 0);
    assert_eq!(check_round_trips(|| durable_dep::twice("a".to_owned())), 1);

    // A future that has returned can be restored as well. It must not drop anything.
    let mut future = Box::pin(nested("a".to_owned(), 0));
    assert_eq!(poll(&mut future), Poll::Ready("a: a 0".to_owned()));
    let tokens = save(&mut future).unwrap();
    assert_eq!(tokens.len(), 2);
    drop(restore(nested(String::new(), 0), tokens).unwrap());
}
