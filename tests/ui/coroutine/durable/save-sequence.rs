// What is saved in each state of a durable future, and in which order.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::task::Poll;

use Token::{Flag, Header, Int, Str};
use durable_rt::*;

const UNRESUMED: Token = Header(0, 0);
const RETURNED: Token = Header(0, 1);
const SUSPENDED_0: Token = Header(0, 3);
const SUSPENDED_1: Token = Header(0, 4);

fn str(s: &str) -> Token {
    Str(s.to_owned())
}

#[durable]
async fn inner(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

#[durable]
async fn outer(name: String, x: u32) -> String {
    let first = inner(x).await;
    let owned = format!("{name}{first}");
    yield_now().await;
    format!("{owned}{x}")
}

#[durable]
async fn conditional(name: String, consume: bool) -> usize {
    if consume {
        drop(name);
    }
    yield_now().await;
    0
}

fn main() {
    let mut future = outer("a".to_owned(), 7);
    assert_eq!(save_tokens(&future), [UNRESUMED, str("a"), Int(7)]);
    // Saving does not change anything.
    assert_eq!(save_tokens(&future), [UNRESUMED, str("a"), Int(7)]);

    // `name` and `x`, then the state of `inner`.
    assert!(poll(&mut future).is_pending());
    let inner_state = [SUSPENDED_0, Int(7), Int(1)];
    let tokens = save_tokens(&future);
    assert_eq!(tokens[0], SUSPENDED_0);
    assert_eq!(tokens.len(), 1 + 2 + inner_state.len());
    assert!(tokens.contains(&str("a")));
    assert!(tokens.windows(inner_state.len()).any(|window| window == inner_state));

    // `name` is not needed anymore, but it is still dropped later.
    assert!(poll(&mut future).is_pending());
    let tokens = save_tokens(&future);
    assert_eq!(tokens[0], SUSPENDED_1);
    assert_eq!(tokens.len(), 1 + 4);
    assert!(tokens[1..].contains(&str("a")));
    assert!(tokens[1..].contains(&str("a8")));

    assert_eq!(poll(&mut future), Poll::Ready("a87".to_owned()));
    assert_eq!(save_tokens(&future), [RETURNED]);

    // Drop flags come first, and a value that has been moved is left out.
    let mut future = conditional("a".to_owned(), false);
    assert!(poll(&mut future).is_pending());
    assert_eq!(save_tokens(&future), [SUSPENDED_0, Flag(true), str("a"), Int(1)]);
    let mut future = conditional("a".to_owned(), true);
    assert!(poll(&mut future).is_pending());
    assert_eq!(save_tokens(&future), [SUSPENDED_0, Flag(false), Int(1)]);
}
