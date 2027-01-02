// A `#[durable]` future can hold references to its own variables while it is suspended.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: old next opt
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[old] compile-flags: -Zvalidate-mir
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@[opt] compile-flags: -Zvalidate-mir -Copt-level=3 -Cdebuginfo=2
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn number(x: u32) -> u32 {
    yield_now().await;
    x
}

// The receiver is borrowed before the argument is evaluated.
#[durable]
async fn receiver() -> Vec<u32> {
    let mut v = vec![1];
    v.push(number(2).await);
    v.push(number(3).await);
    v
}

struct Pair {
    a: String,
    b: (u32, Box<[u32; 2]>),
}

unsafe impl Durable for Pair {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut dyn Sink) -> Result<(), Error> {
        unsafe {
            Durable::save(&raw const (*this).a, out)?;
            Durable::save(&raw const (*this).b.0, out)?;
            Durable::save(&raw const *(*this).b.1, out)
        }
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            slot.write(Pair {
                a: restore_value(src)?,
                b: (restore_value(src)?, Box::new(restore_value(src)?)),
            });
        }
        Ok(())
    }
}

#[durable]
async fn projections(a: String) -> String {
    let pair = Pair { a, b: (1, Box::new([2, 3])) };
    let first = &pair.a;
    let [_, second] = &*pair.b.1;
    let whole = &pair;
    yield_now().await;
    let text = &first[..];
    let result = format!("{text} {second} {}", whole.b.0);
    yield_now().await;
    result + first
}

#[durable]
async fn enums(value: Option<Result<String, u32>>) -> String {
    match &value {
        Some(Ok(text)) => {
            yield_now().await;
            text.clone()
        }
        Some(Err(code)) => {
            let code = number(*code).await + *code;
            code.to_string()
        }
        None => String::new(),
    }
}

// The place is the one at the time of the borrow.
#[durable]
async fn reassigned() -> (u32, u32) {
    let mut a = 1;
    let mut b = 2;
    let mut r = &mut a;
    let q = &mut *r;
    r = &mut b;
    yield_now().await;
    *q += 10;
    *r += 20;
    yield_now().await;
    (a, b)
}

#[durable]
async fn reference_to_reference() -> u32 {
    let x = 5;
    let r = &x;
    let rr = &r;
    yield_now().await;
    **rr
}

#[durable]
async fn constants(short: bool) -> String {
    static TABLE: [u32; 3] = [1, 2, 3];
    let prefix = if short { "a" } else { "b" }.to_owned();
    let text = "text";
    let slice: &[u32] = &[4, 5];
    let table = &TABLE;
    yield_now().await;
    format!("{prefix} {text} {slice:?} {table:?}")
}

#[durable]
async fn coercions() -> String {
    let array = [1, 2, 3];
    let slice: &[u32] = &array;
    let debug: &dyn std::fmt::Debug = &array;
    yield_now().await;
    format!("{} {debug:?}", slice.len())
}

// `text` is not needed anymore, so it does not matter that it was borrowed.
#[durable]
async fn dead_borrow() -> usize {
    struct NotDurable(&'static str);

    let text = NotDurable("text");
    let len = (&text).0.len();
    yield_now().await;
    len
}

#[durable]
async fn conditional(flag: bool) -> String {
    let text = "a".to_owned();
    let other = "b".to_owned();
    if flag {
        drop(other);
    }
    let r = &text;
    yield_now().await;
    r.clone()
}

#[durable]
async fn in_loop(count: u32) -> Vec<u32> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < count {
        let r = &i;
        result.push(number(*r).await + *r);
        i += 1;
    }
    result
}

#[durable]
async fn generic<T: Durable<Refs = Owned> + Clone>(value: T) -> (T, T) {
    let pair = (value.clone(), value);
    let r = &pair.1;
    yield_now().await;
    let second = r.clone();
    (pair.0, second)
}

fn main() {
    assert_eq!(check_round_trips(receiver), 2);
    assert_eq!(check_round_trips(|| projections("a".to_owned())), 2);
    for value in [Some(Ok("a".to_owned())), Some(Err(4))] {
        assert_eq!(check_round_trips(|| enums(value.clone())), 1);
    }
    assert_eq!(check_round_trips(|| enums(None)), 0);
    assert_eq!(check_round_trips(reassigned), 2);
    assert_eq!(check_round_trips(reference_to_reference), 1);
    assert_eq!(check_round_trips(|| constants(true)), 1);
    assert_eq!(check_round_trips(coercions), 1);
    assert_eq!(check_round_trips(dead_borrow), 1);
    assert_eq!(check_round_trips(|| conditional(false)), 1);
    assert_eq!(check_round_trips(|| conditional(true)), 1);
    assert_eq!(check_round_trips(|| in_loop(3)), 3);
    assert_eq!(check_round_trips(|| generic("a".to_owned())), 1);
}
