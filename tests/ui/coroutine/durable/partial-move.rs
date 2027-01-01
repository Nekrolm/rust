// A value that is partially moved while the future is suspended cannot be saved.
//@ edition: 2024
//@ aux-build: durable_rt.rs

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

struct Pair(String, String);

unsafe impl Durable for Pair {
    fn save(&self, out: &mut dyn Sink) -> Result<(), Error> {
        self.0.save(out)?;
        self.1.save(out)
    }

    unsafe fn restore(_: *mut Self, _: &mut dyn Source) -> Result<(), Error> {
        unimplemented!()
    }
}

#[durable]
async fn partially_moved(pair: Pair) {
    //~^ ERROR cannot hold a partially moved value while it is suspended
    drop(pair.0);
    yield_now().await;
}

#[durable]
async fn maybe_partially_moved(pair: Pair, c: bool) -> String {
    //~^ ERROR cannot hold a partially moved value while it is suspended
    if c {
        drop(pair.1);
    }
    yield_now().await;
    pair.0
}

// What is left of it is still needed.
#[durable]
async fn rest_is_used(pair: (String, u32)) -> u32 {
    //~^ ERROR cannot hold a partially moved value while it is suspended
    drop(pair.0);
    yield_now().await;
    pair.1
}

// It is either intact or empty, but that is not tracked. Moving it as a whole helps.
#[durable]
async fn maybe_destructured(pair: (String, String), c: bool) {
    //~^ ERROR cannot hold a partially moved value while it is suspended
    if c {
        let (_a, _b) = pair;
    }
    yield_now().await;
}

#[durable]
async fn maybe_destructured_as_a_whole(pair: (String, String), c: bool) {
    if c {
        let (_a, _b) = { pair };
    }
    yield_now().await;
}

// Everything is moved, so this is fine.
#[durable]
async fn destructured(pair: (String, String)) -> String {
    let (a, b) = pair;
    yield_now().await;
    a + &b
}

// Moving out of it later is fine.
#[durable]
async fn moved_later(pair: Pair) -> String {
    yield_now().await;
    drop(pair.0);
    pair.1
}

fn main() {}
