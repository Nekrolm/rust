// A type error in a durable function with arguments does not lead to an ICE.
//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

struct Struct {
    a: u32,
    b: u32,
}

#[durable]
async fn missing_field(a: u32, name: String) -> String {
    let value = Struct { a };
    //~^ ERROR missing field `b` in initializer of `Struct`
    yield_now().await;
    name
}

fn main() {}
