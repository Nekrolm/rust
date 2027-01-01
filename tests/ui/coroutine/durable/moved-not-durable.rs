// A value that has been moved on all paths does not have to be `Durable`, even if it is stored.
//@ edition: 2024
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver
//@ aux-build: durable_rt.rs
//@ run-pass
//@ compile-flags: -Zvalidate-mir

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::rc::Rc;

use durable_rt::*;

struct NotDurable(Rc<String>);

fn new() -> NotDurable {
    NotDurable(Rc::new("value".to_owned()))
}

#[durable]
async fn borrowed_then_moved() -> usize {
    let value = new();
    let len = value.0.len();
    drop(value);
    yield_now().await;
    len
}

#[durable]
async fn destructured() -> usize {
    let pair = (new(), new());
    let len = pair.0.0.len();
    let (a, b) = pair;
    let len = len + a.0.len();
    drop(a);
    drop(b);
    yield_now().await;
    len
}

#[durable]
async fn in_loop(count: u32) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < count {
        let value = new();
        len += value.0.len();
        if i % 2 == 0 {
            drop(value);
            yield_now().await;
        } else {
            let _moved = { value };
        }
        yield_now().await;
        i += 1;
    }
    len
}

// `Rc` is not stored, so this is `Send` as well.
fn is_send<T: Send>(value: T) -> T {
    value
}

fn main() {
    assert_eq!(check_round_trips(|| is_send(borrowed_then_moved())), 1);
    assert_eq!(check_round_trips(destructured), 1);
    assert_eq!(check_round_trips(|| in_loop(3)), 5);
}
