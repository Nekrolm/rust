// Like other futures of `async fn`, durable ones are never `Unpin`. That references are not saved
// does not matter for other traits.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::cell::Cell;

use durable_rt::*;

#[durable]
async fn plain(x: u32) -> u32 {
    x
}

#[durable]
async fn by_ref(x: &Cell<u32>) -> u32 {
    yield_now().await;
    x.get()
}

fn assert_unpin<T: Unpin>(_: T) {}
fn assert_send<T: Send>(_: T) {}

fn main() {
    assert_send(plain(1));
    assert_unpin(plain(1)); //~ ERROR cannot be unpinned
    let x = Cell::new(1);
    assert_send(by_ref(&x)); //~ ERROR future cannot be sent between threads safely
}
