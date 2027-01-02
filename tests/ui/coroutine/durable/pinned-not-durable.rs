// What is not a reference has to be durable. This is checked where the function is defined.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

struct NotDurable;

#[durable(pinned)]
async fn local() {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    let value = NotDurable;
    let r = &value;
    yield_now().await;
    drop::<&NotDurable>(r);
}

#[durable(pinned)]
async fn argument(value: NotDurable) {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    yield_now().await;
    drop(value);
}

#[durable(pinned)]
async fn by_ref(value: &NotDurable) -> u32 {
    yield_now().await;
    let _ = value;
    0
}

// A movable future cannot contain a pinned one.
#[durable]
async fn movable() {
    //~^ ERROR is not satisfied
    pinned().await;
}

#[durable(pinned)]
async fn pinned() {
    yield_now().await;
}

fn assert_durable<T: Durable>(_: T) {}
fn assert_pinned<T: DurablePinned>(_: T) {}
fn assert_owned<T: DurableOwned>(_: T) {}

fn main() {
    assert_pinned(pinned());
    assert_owned(pinned());
    assert_durable(pinned()); //~ ERROR is not satisfied

    // This is fine, even though `NotDurable` is not durable.
    assert_pinned(by_ref(&NotDurable));
    assert_owned(by_ref(&NotDurable)); //~ ERROR is not satisfied
}
