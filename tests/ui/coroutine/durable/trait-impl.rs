// The future of a durable function implements the lang trait if everything that it stores does.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver
//@ check-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

struct NotDurable;

#[durable]
async fn inner(x: u32) -> u32 {
    yield_now().await;
    x
}

#[durable]
async fn nested(name: String) -> String {
    let x = inner(1).await;
    format!("{name}{x}")
}

#[durable]
async fn generic<T: Durable<Refs = Owned>>(x: T) -> T {
    yield_now().await;
    x
}

// Only what is stored while the future is suspended matters.
#[durable]
async fn not_stored() -> u32 {
    let x = {
        let _not_durable = NotDurable;
        let local = String::from("a");
        let borrow = &local;
        borrow.len() as u32
    };
    yield_now().await;
    x
}

fn durable<T: Durable>(_: T) {}

fn generic_caller<T: Durable<Refs = Owned>>(x: T) {
    durable(generic(generic(x)));
}

trait Trait {
    #[durable]
    async fn method(self) -> u32;
}

impl Trait for u32 {
    #[durable]
    async fn method(self) -> u32 {
        inner(self).await
    }
}

fn through_trait<T: Trait>(x: T) {
    durable(x.method());
}

fn main() {
    durable(inner(0));
    durable(nested(String::new()));
    durable(generic(0u8));
    durable(not_stored());
    generic_caller(0u8);
    through_trait(0u32);
}
