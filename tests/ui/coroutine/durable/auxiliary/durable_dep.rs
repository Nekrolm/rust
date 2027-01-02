//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines, stmt_expr_attributes, unboxed_closures)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
pub async fn twice<T: Durable<Refs = Owned> + Clone>(value: T) -> (T, T) {
    let first = value.clone();
    yield_now().await;
    (first, value)
}

#[durable]
pub async fn len(text: &String) -> usize {
    yield_now().await;
    text.len()
}

pub fn block<T: Durable<Refs = Owned> + Clone>(
    value: T,
) -> impl Future<Output = (T, T)> + Durable<Refs = Owned> {
    #[durable]
    async move {
        let first = value.clone();
        yield_now().await;
        (first, value)
    }
}

pub fn closure(
    x: u32,
) -> impl AsyncFn(u32) -> u32 + Fn<(u32,), Output: Future<Output = u32> + Durable<Refs = Owned>> {
    #[durable]
    async move |y: u32| {
        yield_now().await;
        x + y
    }
}
