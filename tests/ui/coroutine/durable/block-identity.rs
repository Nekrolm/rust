// What async blocks and closures are called in a saved future. They are named after the item that
// they are in. Only if there are several of them, they get a number.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use std::pin::pin;

use durable_rt::*;

fn function(future: impl Durable<Refs = Owned>) -> String {
    let Token::Header { function, .. } = save(&mut pin!(future)).unwrap().swap_remove(0) else {
        unreachable!()
    };
    function
}

fn one() -> impl Durable<Refs = Owned> {
    // Other closures do not matter.
    let _ = || async {};
    #[durable]
    async {}
}

fn closure() -> impl Durable<Refs = Owned> {
    (#[durable]
    async || {})()
}

fn several() -> [String; 5] {
    let first = #[durable]
    async {};
    let (closure, in_closure) = (|| {
        let closure = #[durable]
        async || {};
        let block = #[durable]
        async {};
        (function(closure()), function(block))
    })();
    let named = #[durable(name = "named")]
    async {};
    let last = #[durable]
    async {};
    [function(first), closure, in_closure, function(named), function(last)]
}

struct Type<T>(T);

impl<T: Durable<Refs = Owned>> Type<T> {
    fn method<U: Durable<Refs = Owned>>(x: U) -> [String; 2] {
        let block = #[durable]
        async move { x };
        let named = #[durable(name = "generic")]
        async {};
        [function(block), function(named)]
    }
}

#[durable(name = "renamed")]
async fn in_named() -> String {
    let inner = #[durable]
    async {};
    function(inner)
}

macro_rules! block {
    ($x:expr) => {
        #[durable(name = "block")]
        async {
            yield_now().await;
            $x
        }
    };
}

fn source(future: impl Durable<Refs = Owned>) -> u128 {
    let Token::Header { source, .. } = save(&mut pin!(future)).unwrap()[0] else { unreachable!() };
    source
}

fn main() {
    assert_eq!(function(one()), "block_identity::one::{async block}");
    assert_eq!(function(closure()), "block_identity::closure::{async closure}");
    assert_eq!(
        several(),
        [
            "block_identity::several::{async block}#1",
            "block_identity::several::{async closure}",
            "block_identity::several::{async block}#2",
            "named",
            "block_identity::several::{async block}#3",
        ],
    );
    assert_eq!(
        Type::<u8>::method(1u32),
        ["block_identity::Type::<T>::method::{async block}<u8, u32>", "generic<u8, u32>"],
    );
    assert_eq!(finish(in_named()), "renamed::{async block}");

    // The hash covers the block, but not what is around it.
    let a = #[durable(name = "a")]
    async { 1u32 };
    let b = #[durable(name = "b")]
    async {
        // A comment.
        1u32
    };
    let c = #[durable(name = "c")]
    async { 2u32 };
    let a = source(a);
    assert_eq!(a, source(b));
    assert_ne!(a, source(c));

    // For macros it covers the arguments as well.
    assert_ne!(source(block!(1u32)), source(block!(2u32)));
    assert_eq!(check_round_trips(|| block!(1u32)), 1);

    let closure = #[durable(name = "d")]
    async |x: u32| x;
    let other = #[durable(name = "d")]
    async |x: u64| x;
    assert_ne!(source(closure(1)), source(other(1)));
}
