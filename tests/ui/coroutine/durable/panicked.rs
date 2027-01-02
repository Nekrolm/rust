// There is no state to save after a panic.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass
//@ needs-unwind

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::panic::{AssertUnwindSafe, catch_unwind};

use durable_rt::*;

#[durable]
async fn panics(name: String) -> String {
    yield_now().await;
    assert!(name.is_empty());
    name
}

fn main() {
    let mut future = Box::pin(panics("a".to_owned()));
    assert!(poll(&mut future).is_pending());
    assert!(catch_unwind(AssertUnwindSafe(|| poll(&mut future))).is_err());
    assert_eq!(save(&mut future), Err(Error::Panicked));
}
