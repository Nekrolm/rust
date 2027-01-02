// A snapshot of a future would not contain what references from outside point to. Nobody would
// notice if that has changed in the meantime, so libraries can require that there are none.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn drain(queue: &mut Vec<u32>) -> u32 {
    let mut sum = 0;
    while let Some(job) = queue.pop() {
        yield_now().await;
        sum += job;
    }
    sum
}

#[durable]
async fn shared(x: &u32) -> u32 {
    yield_now().await;
    *x
}

struct Shop(u32);

impl Shop {
    #[durable]
    async fn price(&self) -> u32 {
        yield_now().await;
        self.0
    }
}

#[derive(Clone, Copy)]
struct Context<'a>(&'a u32);

#[durable]
async fn context(x: Context<'_>) -> u32 {
    yield_now().await;
    *x.0
}

// Whether the type of an argument contains references is not known from the signature alone.
type Reference<'a> = &'a u32;

#[durable]
async fn alias(x: Reference<'_>) -> u32 {
    yield_now().await;
    *x
}

// This owns everything.
#[durable]
async fn root(mut queue: Vec<u32>) -> (u32, usize) {
    let sum = drain(&mut queue).await;
    (sum + shared(&sum).await, queue.len())
}

fn functions() {
    let x = 1;
    let _ = save(&mut Box::pin(root(vec![1, 2])));

    let _ = save(&mut Box::pin(drain(&mut vec![1, 2]))); //~ ERROR type mismatch resolving
    let _ = save(&mut Box::pin(shared(&x))); //~ ERROR type mismatch resolving
    let _ = save(&mut Box::pin(Shop(1).price())); //~ ERROR type mismatch resolving
    let _ = save(&mut Box::pin(context(Context(&x)))); //~ ERROR type mismatch resolving
    let _ = save(&mut Box::pin(alias(&x))); //~ ERROR type mismatch resolving
}

fn blocks() {
    let x = 1;
    let block = #[durable]
    async { shared(&x).await };
    let _ = restore(block, Vec::new()); //~ ERROR type mismatch resolving

    let closure = #[durable]
    async |y: u32| {
        yield_now().await;
        x + y
    };
    check_round_trips(|| closure(1)); //~ ERROR type mismatch resolving
}

fn main() {}
