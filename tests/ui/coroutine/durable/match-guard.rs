// The scrutinee of a `match` is borrowed while a guard runs, but only for borrowck. So a durable
// coroutine can be suspended in the guard.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass
//@ compile-flags: -Zvalidate-mir

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn is_even(x: u32) -> bool {
    yield_now().await;
    x % 2 == 0
}

#[durable]
async fn guards(value: u32, other: Option<String>) -> String {
    let number = match value {
        0 if is_even(value).await => 1,
        1 if is_even(value).await => 2,
        _ if is_even(value).await => 3,
        _ => 4,
    };
    match other {
        Some(_) if is_even(number).await => "even".to_owned(),
        Some(text) if number > 3 => text,
        None => "none".to_owned(),
        _ => "other".to_owned(),
    }
}

fn main() {
    for value in 0..4 {
        for other in [None, Some("a"), Some("bc")] {
            check_round_trips(|| guards(value, other.map(str::to_owned)));
        }
    }
}
