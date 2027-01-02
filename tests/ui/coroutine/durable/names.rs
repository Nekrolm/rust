// The names of suspension points and variables. Names that are not unique contain `#` or `@`.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: debug release
//@[debug] compile-flags: -Zvalidate-mir
//@[release] compile-flags: -Copt-level=3
//@ run-pass

#![feature(durable_coroutines)]
#![allow(dropping_copy_types)]

extern crate durable_rt;

use durable_rt::*;

struct Object {
    future: Yield,
}

impl Object {
    fn method(&self) -> Yield {
        yield_now()
    }

    fn associated() -> Yield {
        yield_now()
    }
}

fn object() -> Object {
    Object { future: yield_now() }
}

#[durable]
async fn suspension_points() {
    yield_now().await;
    durable_rt::yield_now().await;
    object().method().await;
    Object::associated().await;
    let future = yield_now();
    future.await;
    object().future.await;
    { yield_now() }.await;
}

#[durable]
async fn shadowed(x: u32) -> u32 {
    let x = x + 1;
    let y = {
        let x = x * 2;
        yield_now().await;
        x
    };
    x + y
}

#[durable]
async fn patterns((a, b): (u32, u32), _: u32, _: u32, c: Option<u32>) -> u32 {
    let Some(d) = c else { return 0 };
    yield_now().await;
    a + b + d
}

#[durable]
async fn temporary() -> String {
    [String::from("a"), { yield_now().await; String::from("b") }].concat()
}

macro_rules! twice {
    ($future:expr) => {
        let value = 1u32;
        $future.await;
        $future.await;
        drop(value);
    };
}

#[durable]
async fn repeated() {
    let value = 0u32;
    twice!(yield_now());
    drop(value);
}

fn all_names<F: Future + Durable<Refs = Owned>>(future: F) -> Vec<(String, Vec<String>)> {
    let mut future = Box::pin(future);
    let mut all = Vec::new();
    loop {
        let (state, mut fields) = names(&mut future);
        fields.sort();
        all.push((state, fields));
        if poll(&mut future).is_ready() {
            return all;
        }
    }
}

fn states<F: Future + Durable<Refs = Owned>>(future: F) -> Vec<String> {
    all_names(future).into_iter().map(|(state, _)| state).collect()
}

fn main() {
    assert_eq!(
        states(suspension_points()),
        [
            "<start>",
            "yield_now#1",
            "yield_now#2",
            "method",
            "associated",
            "future#1",
            "future#2",
            "await",
        ],
    );

    let shadowed_names = all_names(shadowed(1));
    assert_eq!(shadowed_names[0].1, ["x"]);
    // The first one is the argument, which is not needed anymore.
    assert_eq!(shadowed_names[1].1, ["<awaited>", "x#2", "x#3"]);

    // Arguments that are patterns have names that depend on their position.
    let pattern_names = all_names(patterns((1, 2), 3, 5, Some(4)));
    assert_eq!(pattern_names[0].1, ["_#1", "_#2", "__arg0", "c"]);
    assert_eq!(pattern_names[1].1, ["<awaited>", "a", "b", "d"]);

    // The position in tokens from the start of the function.
    assert_eq!(all_names(temporary())[1].1, ["<awaited>", "<temp>@10..17"]);

    let repeated_names = all_names(repeated());
    assert_eq!(repeated_names[1].0, "yield_now#1");
    assert_eq!(repeated_names[2].0, "yield_now#2");
    for (_, fields) in &repeated_names[1..3] {
        assert_eq!(*fields, ["<awaited>", "value#1", "value#2"]);
    }

    assert_eq!(check_round_trips(|| shadowed(1)), 1);
    assert_eq!(check_round_trips(|| patterns((1, 2), 3, 5, Some(4))), 1);
    assert_eq!(check_round_trips(temporary), 1);
    assert_eq!(check_round_trips(repeated), 2);
    assert_eq!(check_round_trips(suspension_points), 7);
}
