// Async closures can be durable as well. Their futures own everything, so they never borrow from
// the closure.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ aux-build: durable_dep.rs
//@ revisions: debug release next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[debug] compile-flags: -Zvalidate-mir
//@[release] compile-flags: -Copt-level=3
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@ run-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_dep;
extern crate durable_rt;

use durable_rt::*;

/// Calls the closure by value, which results in a future of another type.
fn call_once<A, F>(closure: impl FnOnce(A) -> F, argument: A) -> F {
    closure(argument)
}

fn check_async<F: AsyncFn(u32) -> u32>(closure: F, expected: u32) {
    for _ in 0..2 {
        let mut future = std::pin::pin!(closure(1));
        let output = loop {
            if let std::task::Poll::Ready(output) =
                future.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            {
                break output;
            }
        };
        assert_eq!(output, expected);
    }
}

fn without_captures() {
    let closure = #[durable]
    async |x: u32, (a, b): (String, String)| {
        yield_now().await;
        format!("{x}{a}{b}")
    };
    let make = || closure(1, ("a".to_owned(), "b".to_owned()));
    assert_eq!(check_round_trips(make), 1);

    let mut future = Box::pin(make());
    let args = vec!["x".to_owned(), "__arg1".to_owned()];
    assert_eq!(names(&mut future), ("<start>".to_owned(), args));
    assert!(poll(&mut future).is_pending());
    let (state, mut fields) = names(&mut future);
    fields.sort();
    assert_eq!(state, "yield_now");
    assert_eq!(fields, ["<awaited>", "a", "b", "x"]);
}

// Captured values that are `Copy` are copied into each future, so the closure can be called often.
fn copied_captures() {
    let n = 5u32;
    let closure = #[durable]
    async move |x: u32| {
        yield_now().await;
        x + n
    };
    assert_eq!(check_round_trips(|| closure(1)), 1);
    assert_eq!(check_round_trips(|| call_once(closure, 1)), 1);
    check_async(closure, 6);

    // A snapshot does not depend on how the closure has been called.
    let mut future = Box::pin(closure(1));
    for polls in 0..2 {
        let tokens = save(&mut future).unwrap();
        assert_eq!(finish(restore(call_once(closure, 0), tokens).unwrap()), 6);
        let mut once = Box::pin(call_once(closure, 1));
        for _ in 0..polls {
            assert!(poll(&mut once).is_pending());
        }
        let tokens = save(&mut once).unwrap();
        assert_eq!(finish(restore(closure(0), tokens).unwrap()), 6);
        let _ = poll(&mut future);
    }
}

fn copied_generic<T: Copy + Durable<Refs = Owned> + PartialEq + std::fmt::Debug>(value: T) {
    let pair = (value, 1u32);
    let closure = #[durable]
    async move |x: u32| {
        yield_now().await;
        (pair.0, pair.1 + x)
    };
    assert_eq!(check_round_trips(|| closure(1)), 1);
    assert_eq!(check_round_trips(|| call_once(&closure, 1)), 1);
    assert_eq!(finish(call_once(closure, 1)), (value, 2));
}

// Everything else is moved, so the closure can only be called once.
fn moved_captures() {
    let text = String::from("a");
    let closure = #[durable]
    async move |x: u32| {
        yield_now().await;
        let len = text.len() as u32;
        yield_now().await;
        format!("{text}{x}{len}")
    };
    assert_eq!(check_round_trips(|| closure.clone()(1)), 2);
    let mut future = Box::pin(closure(1));
    assert!(poll(&mut future).is_pending());
    let (state, mut fields) = names(&mut future);
    fields.sort();
    assert_eq!(state, "yield_now#1");
    assert_eq!(fields, ["<awaited>", "text", "x"]);
}

// An argument and a captured variable.
fn nested() {
    let text = String::from("a");
    let closure = #[durable]
    async move |x: u32| {
        let inner = #[durable]
        async move |y: u32| {
            yield_now().await;
            x + y
        };
        // The closure itself is not durable, so it must not be needed after an `.await`.
        let (first, second) = (inner(1), inner(2));
        let first = first.await;
        let second = second.await;
        format!("{text}{first}{second}")
    };
    assert_eq!(check_round_trips(|| closure.clone()(1)), 2);
    assert_eq!(finish(closure(1)), "a23");
}

fn other_crate() {
    assert_eq!(check_round_trips(|| durable_dep::block("a".to_owned())), 1);
    let closure = durable_dep::closure(1);
    assert_eq!(check_round_trips(|| closure(2)), 1);
    assert_eq!(check_round_trips(|| call_once(&closure, 2)), 1);
    check_async(closure, 2);
}

fn main() {
    without_captures();
    copied_captures();
    copied_generic(1u8);
    moved_captures();
    nested();
    other_crate();
}
