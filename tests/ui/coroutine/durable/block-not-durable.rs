// A durable async block or closure has to be durable where it is defined, even if nothing needs it.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

struct NotDurable;

fn local() {
    let _ = #[durable]
    async { //~ ERROR the trait bound `NotDurable: Durable` is not satisfied
        let value = NotDurable;
        yield_now().await;
        drop(value);
    };
}

fn capture() {
    let value = NotDurable;
    let _ = #[durable]
    async move { //~ ERROR the trait bound `NotDurable: Durable` is not satisfied
        drop(value);
    };
}

fn capture_by_reference() {
    let value = String::new();
    let _ = #[durable]
    async { //~ ERROR the trait bound `&String: Durable` is not satisfied
        yield_now().await;
        value.len()
    };
}

fn generic<T>(x: T) {
    let _ = #[durable]
    async move { //~ ERROR the trait bound `T: Durable` is not satisfied
        yield_now().await;
        drop(x);
    };
}

fn ordinary_block() {
    let inner = async {};
    let _ = #[durable]
    async move { //~ ERROR is not satisfied
        inner.await;
    };
}

fn closure_argument() {
    let _ = #[durable]
    async |value: NotDurable| { //~ ERROR the trait bound `NotDurable: Durable` is not satisfied
        drop(value);
    };
}

fn closure_capture_by_reference() {
    let value = String::new();
    let _ = #[durable]
    async || { //~ ERROR the trait bound `&String: Durable` is not satisfied
        yield_now().await;
        value.len()
    };
}

fn main() {}
