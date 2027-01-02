// A captured variable cannot be partially moved while the future is suspended, unless nothing is
// left of it. But its fields are usually captured one by one.
//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

fn error() {
    let pair = Some((String::new(), String::new())); //~ ERROR partially moved value
    let _ = #[durable]
    async move {
        if let Some((a, _)) = pair {
            yield_now().await;
            drop(a);
        }
    };
}

fn fields() {
    let pair = (String::new(), String::new());
    let _ = #[durable]
    async move {
        drop(pair.0);
        yield_now().await;
        drop(pair.1);
    };
}

fn main() {}
