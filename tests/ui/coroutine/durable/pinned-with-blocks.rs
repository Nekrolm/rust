// A `#[durable(pinned)]` function can await durable blocks and the futures of durable closures.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next opt
//@[next] compile-flags: -Znext-solver
//@[opt] compile-flags: -Copt-level=3
//@ run-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

#[durable(pinned)]
async fn push(list: &mut String, n: u32) {
    yield_now().await;
    list.push_str(&n.to_string());
}

#[durable(pinned)]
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

fn main() {
    let prefix = "ab".to_owned();
    assert_eq!(check_pinned_round_trips(|| outer(&prefix)), 5);
}
