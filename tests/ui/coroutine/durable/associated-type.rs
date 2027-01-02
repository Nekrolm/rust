// The associated type of the lang trait tells whether a future depends on references from outside.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ aux-build: durable_dep.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver
//@ check-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_dep;
extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn owned(x: u32) -> u32 {
    yield_now().await;
    x
}

#[durable]
async fn external(x: &u32) -> u32 {
    yield_now().await;
    *x
}

#[derive(Clone, Copy)]
struct Context<'a>(&'a u32);

#[durable]
async fn context(x: Context<'_>) -> u32 {
    yield_now().await;
    *x.0
}

// References to variables of the same future do not come from outside.
#[durable]
async fn own_references() -> u32 {
    let x = 1;
    external(&x).await
}

#[durable]
async fn generic<F: Future<Output = u32> + Durable<Refs = Owned>>(future: F) -> u32 {
    future.await
}

fn assert_owned<T: Durable<Refs = Owned>>(value: T) -> T {
    value
}

fn assert_external<T: Durable<Refs = External>>(value: T) -> T {
    value
}

// This is known for generic code as well, if it is part of a bound.
fn forward<T: Durable<Refs = Owned>>(value: T) -> impl Durable<Refs = Owned> {
    assert_owned(#[durable] async move { value })
}

fn refs<T: Durable>(_: &T) -> Option<T::Refs> {
    None
}

fn functions() {
    assert_owned(owned(1));
    assert_owned(own_references());
    assert_owned(generic(generic(own_references())));
    assert_owned(durable_dep::twice(1u32));
    assert_owned(forward(1u8));
    let _: Option<Owned> = refs(&owned(1));
}

// The opaque type of an `async fn` with references only promises `Durable`, but not which ones it
// needs. The coroutine itself is known to need them.
fn blocks(x: &u32, text: String) {
    assert_owned(#[durable] async { 1 });
    let y = *x;
    let future = #[durable]
    async move { y + external(&y).await };
    assert_owned(future);
    assert_external(#[durable] async { *x });
    assert_external(#[durable] async move { *x });
    let context = Context(x);
    let future = #[durable]
    async move {
        yield_now().await;
        let context = context;
        *context.0
    };
    assert_external(future);

    let closure = #[durable]
    async |x: u32| x;
    assert_owned(closure(1));
    let closure = #[durable]
    async |x: &u32| *x;
    assert_external(closure(x));
    let closure = #[durable]
    async || text.len();
    assert_external(closure());
    let closure = #[durable]
    async move || text.len();
    assert_owned(closure());
}

fn main() {
    functions();
    blocks(&1, String::new());
    drop(context(Context(&1)));
}
