// A reference to a value of which other parts have been moved.
//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable(pinned)]
async fn partial(pair: (u32, String)) -> u32 {
    //~^ ERROR cannot hold a reference to a value that is partially moved
    let r = &pair.0;
    drop(pair.1);
    yield_now().await;
    *r
}

fn main() {}
