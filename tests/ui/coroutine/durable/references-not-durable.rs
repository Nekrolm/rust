// What is not a reference has to be durable. This is checked where the function is defined.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

struct NotDurable;

#[durable]
async fn local() {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    let value = NotDurable;
    let r = &value;
    yield_now().await;
    drop::<&NotDurable>(r);
}

#[durable]
async fn argument(value: NotDurable) {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    yield_now().await;
    drop(value);
}

#[durable]
async fn by_ref(value: &NotDurable) -> u32 {
    yield_now().await;
    let _ = value;
    0
}

// A value of a generic type may depend on references from outside, unless the bound rules that out.
// Nobody would provide them when this future is restored.
#[durable]
async fn generic<T: Durable>(value: T) { //~ ERROR `T` may depend on references from outside
    yield_now().await;
    drop(value);
}

#[durable]
async fn never_suspended<T: Durable>(value: T) { //~ ERROR `T` may depend on references from outside
    drop(value);
}

#[durable]
async fn owned() {
    yield_now().await;
}

fn assert_durable<T: Durable>(_: T) {}
fn assert_owned<T: Durable<Refs = Owned>>(_: T) {}

fn main() {
    assert_durable(owned());
    assert_owned(owned());

    // This is fine, even though `NotDurable` is not durable.
    assert_durable(by_ref(&NotDurable));
    assert_owned(by_ref(&NotDurable)); //~ ERROR type mismatch
}

fn blocks(value: NotDurable) {
    assert_durable(#[durable] async { drop(&value) });
    assert_owned(#[durable] async { drop(&value) }); //~ ERROR type mismatch
}

// Here the future is a value in another one.
fn captured_future(value: NotDurable) {
    let future = by_ref(&value); //~ ERROR may depend on references from outside
    let _ = #[durable]
    async move { future.await };
}
