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

use std::cell::Cell;

use durable_rt::*;

#[durable]
async fn push(list: &mut String, n: u32) {
    yield_now().await;
    list.push_str(&n.to_string());
}

#[durable]
async fn outer(prefix: &String) -> String {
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
    calls: Cell<u32>,
}

// A captured reference is not saved. This does not depend on how it has been captured.
fn outer_references() {
    let shop = Shop { price: 5, calls: Cell::new(0) };
    let text = "abcd".to_owned();

    let by_reference = || {
        #[durable]
        async {
            shop.calls.set(shop.calls.get() + 1);
            let price = &shop.price;
            yield_now().await;
            *price + len(&text).await
        }
    };
    assert_eq!(check_round_trips(by_reference), 2);

    let moved = || {
        let (shop, text, count) = (&shop, &text, 2u32);
        #[durable]
        async move {
            let mut current = text;
            let sum = len(current).await * count;
            let other = "a".to_owned();
            current = &other;
            sum + len(current).await * shop.price
        }
    };
    assert_eq!(check_round_trips(moved), 2);
    assert_eq!(finish(moved()), 8 + 5);
}

fn with_shop<'a>(shop: &'a Shop, text: &'a String) -> impl Future<Output = u32> + Durable {
    #[durable]
    async move {
        let price = &shop.price;
        yield_now().await;
        *price + len(text).await
    }
}

fn other_references() {
    let shop = Shop { price: 5, calls: Cell::new(0) };
    let text = "abcd".to_owned();
    let mut future = Box::pin(with_shop(&shop, &text));
    assert!(poll(&mut future).is_pending());
    let tokens = save(&mut future).unwrap();
    assert_eq!(finish(future), 9);
    let (other, text) = (Shop { price: 100, calls: Cell::new(0) }, String::new());
    assert_eq!(finish(restore(with_shop(&other, &text), tokens).unwrap()), 100);
}

// A block that is created in a durable future can borrow from its variables.
#[durable]
async fn block_in_function(external: &String) -> String {
    let mut list = vec![1u32];
    let text = "ab".to_owned();
    let length = (#[durable]
    async { len(&text).await + len(external).await })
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

// The future of a closure gets references from its arguments and from what the closure captures.
fn closures() {
    let text = "abc".to_owned();
    let closure = #[durable]
    async |count: &u32, other: &String| {
        let own = other.clone();
        let sum = len(&text).await + len(&own).await;
        sum * *count
    };
    let other = "d".to_owned();
    assert_eq!(check_round_trips(|| closure(&2, &other)), 2);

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

    // The future from a call by value has another type, but it is saved in the same way.
    fn call_once<F: Future>(closure: impl FnOnce(u32) -> F) -> F {
        closure(3)
    }
    let text = &text;
    let closure = #[durable]
    async move |x: u32| {
        let number = &number;
        let sum = len(text).await + *number;
        yield_now().await;
        sum + x + *number
    };
    assert_eq!(check_round_trips(|| closure(3)), 2);
    assert_eq!(check_round_trips(|| call_once(closure)), 2);
    let mut future = Box::pin(call_once(closure));
    assert!(poll(&mut future).is_pending());
    let tokens = save(&mut future).unwrap();
    assert_eq!(finish(restore(closure(0), tokens).unwrap()), 3 + 7 + 3 + 7);
}

fn main() {
    let prefix = "ab".to_owned();
    assert_eq!(check_round_trips(|| outer(&prefix)), 5);
    own_captures();
    outer_references();
    other_references();
    assert_eq!(check_round_trips(|| block_in_function(&prefix)), 5);
    closures();
}
