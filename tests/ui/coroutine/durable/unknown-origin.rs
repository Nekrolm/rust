// References can only be restored if it is known where they point to.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ dont-require-annotations: NOTE

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::pin::pin;

use durable_rt::*;

#[durable]
async fn swapped() -> u32 {
    let (x, y) = (1, 2);
    let mut r = &x; //~ ERROR `&u32` cannot be restored in a `#[durable]` future
    let mut q = &y; //~ ERROR `&u32` cannot be restored in a `#[durable]` future
    std::mem::swap(&mut r, &mut q);
    yield_now().await;
    *r + *q
}

#[durable]
async fn vec_element(v: Vec<u32>) -> u32 {
    let first = &v[0]; //~ ERROR `&u32` cannot be restored in a `#[durable]` future
    yield_now().await;
    *first
}

#[durable]
async fn array_element(v: [u32; 3], i: usize) -> u32 {
    let element = &v[i]; //~ ERROR `&u32` cannot be restored in a `#[durable]` future
    yield_now().await;
    *element
}

#[durable]
async fn iterator(v: Vec<u32>) -> u32 {
    let mut sum = 0;
    for x in v.iter() {
        //~^ ERROR `std::slice::Iter<'_, u32>` cannot be restored
        //~| ERROR `&u32` cannot be restored
        yield_now().await;
        sum += x;
    }
    sum
}

#[durable]
async fn optional(v: Vec<u32>) -> Option<u32> {
    let last = v.last(); //~ ERROR `Option<&u32>` cannot be restored
    yield_now().await;
    last.copied()
}

#[durable]
async fn either(flag: bool) -> u32 {
    let (x, y) = (1, 2);
    let r = if flag { &x } else { &y }; //~ ERROR `&u32` cannot be restored
    yield_now().await;
    *r
}

#[durable]
async fn behind_mut(list: &mut Vec<&'static u32>, item: &mut (&'static u32, u32)) -> u32 {
    list.clear();
    let r = item.0; //~ ERROR `&u32` cannot be restored
    item.0 = &5;
    yield_now().await;
    *r
}

#[durable]
async fn raw(x: u32) -> u32 {
    let p = &raw const x; //~ ERROR `*const u32` cannot be restored
    yield_now().await;
    unsafe { *p }
}

#[durable]
async fn by_ref(x: &u32) -> u32 {
    yield_now().await;
    *x
}

// This is not the future that is awaited here.
#[durable]
async fn pinned_future(x: u32) -> u32 {
    let future = pin!(by_ref(&x));
    //~^ ERROR `std::pin::PinMacroHelper<{async fn body of by_ref()}>` cannot be restored
    future.await
    //~^ ERROR `Pin<&mut {async fn body of by_ref()}>` cannot be restored
}

fn main() {}
