//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
pub async fn twice<T: Durable + Clone>(value: T) -> (T, T) {
    let first = value.clone();
    yield_now().await;
    (first, value)
}
