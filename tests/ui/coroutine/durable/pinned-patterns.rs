// Various ways to create references that are alive while a `#[durable(pinned)]` future is suspended.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next opt
//@[next] compile-flags: -Znext-solver
//@[opt] compile-flags: -Copt-level=3
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::fmt::Debug;

use durable_rt::*;

static S: u32 = 7;

#[durable(pinned)]
async fn add(a: &mut u32, n: u32) {
    *a += n;
    yield_now().await;
    *a += n;
}

#[durable(pinned)]
async fn rd(a: &u32) -> bool {
    yield_now().await;
    *a > 1
}

#[durable(pinned)]
async fn guard(o: Option<u32>) -> u32 {
    match o {
        Some(x) if rd(&x).await => x,
        Some(ref y) if rd(y).await || *y == 1 => 10,
        _ => 0,
    }
}

#[durable(pinned)]
async fn tuple((a, b): (&u32, &u32)) -> u32 {
    yield_now().await;
    *a + *b
}

#[durable(pinned)]
async fn constants() -> u32 {
    let s = &S;
    let t: &[u8] = b"abc";
    let p = &[1u32, 2];
    let st = "xyz";
    yield_now().await;
    *s + t.len() as u32 + p[1] + st.len() as u32
}

#[durable(pinned)]
async fn if_let(mut o: Option<u32>) -> u32 {
    if let Some(x) = &mut o {
        add(x, 2).await;
        *x += 1;
        yield_now().await;
        *x += 1;
    }
    o.unwrap_or(0)
}

#[durable(pinned)]
async fn in_loop(n: u32) -> u32 {
    let mut v = 1;
    let mut i = 0;
    while i < 3 {
        i += 1;
        if i > n {
            break;
        }
        let r = &mut v;
        add(r, i).await;
        *r += 1;
        add(r, 1).await;
    }
    v
}

#[durable(pinned)]
async fn arrays() -> u32 {
    let mut arr = [1u32, 2, 3, 4];
    {
        let [a, .., c] = &mut arr;
        *a += 1;
        yield_now().await;
        *c += *a;
    }
    let [x, y, ..] = &arr;
    yield_now().await;
    *x + *y + arr[3]
}

#[durable(pinned)]
async fn ref_mut() -> u32 {
    let mut t = (1u32, 2u32);
    let (ref mut a, ref b) = t;
    *a += 1;
    yield_now().await;
    *a += *b;
    yield_now().await;
    *a += *b;
    t.0
}

#[durable(pinned)]
async fn reassigned() -> u32 {
    let x = 5;
    let y = 6;
    let mut r = &x;
    let q = &*r;
    r = &y;
    yield_now().await;
    *r * 10 + *q
}

#[durable(pinned)]
async fn late_init(flag: bool) -> u32 {
    let x;
    let r;
    if flag {
        x = 3;
        r = &x;
        yield_now().await;
        *r
    } else {
        yield_now().await;
        1
    }
}

#[durable(pinned)]
async fn out_of_order() -> u32 {
    let mut a = 1;
    let mut b = 2;
    let f = add(&mut a, 5);
    let g = add(&mut b, 6);
    g.await;
    yield_now().await;
    f.await;
    a * 100 + b
}

#[durable(pinned)]
async fn debug(x: &dyn Debug) -> String {
    let y = [1u8];
    let d: &dyn Debug = &y;
    yield_now().await;
    format!("{x:?}{d:?}")
}

#[durable(pinned)]
async fn trait_object() -> String {
    debug(&3).await
}

#[durable(pinned)]
async fn generic<T: Clone + Durable>(x: T) -> T {
    let r = &x;
    yield_now().await;
    let c = r.clone();
    add(&mut 3, 2).await;
    c
}

#[durable(pinned)]
async fn method_calls() -> u32 {
    let mut v = vec![1u32];
    let r = &mut v;
    r.push(2);
    let l = r.len();
    yield_now().await;
    r.push(l as u32);
    v.len() as u32
}

fn main() {
    assert_eq!(check_pinned_round_trips(|| guard(Some(5))), 1);
    assert_eq!(check_pinned_round_trips(|| guard(Some(1))), 2);
    assert_eq!(check_pinned_round_trips(|| guard(None)), 0);
    assert_eq!(check_pinned_round_trips(|| tuple((&1, &2))), 1);
    assert_eq!(check_pinned_round_trips(constants), 1);
    assert_eq!(check_pinned_round_trips(|| if_let(Some(1))), 2);
    assert_eq!(check_pinned_round_trips(|| if_let(None)), 0);
    assert_eq!(check_pinned_round_trips(|| in_loop(2)), 4);
    assert_eq!(check_pinned_round_trips(arrays), 2);
    assert_eq!(check_pinned_round_trips(ref_mut), 2);
    assert_eq!(check_pinned_round_trips(reassigned), 1);
    assert_eq!(check_pinned_round_trips(|| late_init(true)), 1);
    assert_eq!(check_pinned_round_trips(|| late_init(false)), 1);
    assert_eq!(check_pinned_round_trips(out_of_order), 3);
    assert_eq!(check_pinned_round_trips(trait_object), 1);
    assert_eq!(check_pinned_round_trips(|| generic("a".to_owned())), 2);
    assert_eq!(check_pinned_round_trips(method_calls), 1);
}
