// Everything that is stored while the future is suspended has to be durable. The error points to
// the value as well as to the `.await`.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

struct NotDurable;

#[durable]
async fn local() {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    let value = NotDurable;
    yield_now().await;
    drop(value);
}

#[durable]
async fn upvar(value: NotDurable) {
    //~^ ERROR the trait bound `NotDurable: durable_rt::Durable` is not satisfied
    drop(value);
}

#[durable]
async fn awaits_other_future() {
    //~^ ERROR is not satisfied
    async fn other() {}
    other().await;
}

#[durable]
async fn generic<T>(x: T) {
    //~^ ERROR the trait bound `T: durable_rt::Durable` is not satisfied
    yield_now().await;
    drop(x);
}

async fn without_attribute() {}

fn durable<T: Durable>(_: T) {}

fn main() {
    durable(without_attribute()); //~ ERROR is not satisfied
}
