// Durable blocks and closures can hold references like functions, also to what they capture.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next opt
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[old] compile-flags: -Zvalidate-mir
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@[opt] compile-flags: -Zvalidate-mir -Copt-level=3 -Cdebuginfo=2
//@ run-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use std::sync::atomic::{AtomicU32, Ordering};

use durable_rt::*;

#[durable]
async fn push(list: &mut String, n: u32) {
    yield_now().await;
    list.push_str(&n.to_string());
}

#[durable]
async fn outer(prefix: String) -> String {
    let mut list = String::new();
    let text = prefix.clone();
    let block = #[durable]
    async move {
        yield_now().await;
        text.len() as u32
    };
    push(&mut list, 1).await;
    let r = &mut list;
    let len = block.await;
    push(r, len).await;
    let closure = #[durable]
    async move |x: u32| {
        yield_now().await;
        x + len
    };
    let future = closure(4);
    let n = future.await;
    push(r, n).await;
    format!("{prefix}{list}")
}

#[durable]
async fn len(text: &String) -> u32 {
    yield_now().await;
    text.len() as u32
}

// What is captured by value is saved, so borrows of it are restored like those of other variables.
fn own_captures() {
    let make = || {
        let text = "abc".to_owned();
        let mut list = vec![1u32];
        #[durable]
        async move {
            let first = &text;
            let all = &mut list;
            all.push(len(first).await);
            yield_now().await;
            all.push(len(&text).await);
            list
        }
    };
    assert_eq!(check_round_trips(make), 3);
    assert_eq!(finish(make()), [1, 3, 3]);
}

/// This is not durable, and does not have to be.
struct Shop {
    price: u32,
    calls: AtomicU32,
}

static SHOP: Shop = Shop { price: 5, calls: AtomicU32::new(0) };

// A captured reference is not saved. This does not depend on how it has been captured.
#[durable]
async fn by_reference(text: String) -> u32 {
    let shop = &SHOP;
    (#[durable]
    async {
        shop.calls.fetch_add(1, Ordering::Relaxed);
        let price = &shop.price;
        yield_now().await;
        *price + len(&text).await
    })
    .await
}

#[durable]
async fn by_moved_reference(text: String) -> u32 {
    let shop = &SHOP;
    let text = &text;
    let count = 2u32;
    (#[durable]
    async move {
        let mut current = text;
        let sum = len(current).await * count;
        let other = "a".to_owned();
        current = &other;
        sum + len(current).await * shop.price
    })
    .await
}

fn outer_references() {
    let text = || "abcd".to_owned();
    assert_eq!(check_round_trips(|| by_reference(text())), 2);
    assert_eq!(check_round_trips(|| by_moved_reference(text())), 2);
    assert_eq!(finish(by_moved_reference(text())), 8 + 5);
}

// A block that is created in a durable future can borrow from its variables.
#[durable]
async fn block_in_function(external: String) -> String {
    let mut list = vec![1u32];
    let text = "ab".to_owned();
    let length = (#[durable]
    async { len(&text).await + len(&external).await })
    .await;
    let push = #[durable]
    async {
        list.push(length);
        yield_now().await;
        let last = &mut list;
        yield_now().await;
        last.push(text.len() as u32);
    };
    yield_now().await;
    push.await;
    format!("{list:?}")
}

// The future of a closure takes what the closure has captured, and can have references to that.
fn closures() {
    let own = "ab".to_owned();
    let number = 7u32;
    let closure = #[durable]
    async move |x: u32| {
        let a = &own;
        let b = &number;
        let sum = x + len(a).await;
        sum + *b
    };
    assert_eq!(check_round_trips(|| closure.clone()(1)), 1);
    assert_eq!(finish(closure(1)), 1 + 2 + 7);
}

fn main() {
    assert_eq!(check_round_trips(|| outer("ab".to_owned())), 5);
    own_captures();
    outer_references();
    assert_eq!(check_round_trips(|| block_in_function("ab".to_owned())), 5);
    closures();
}
