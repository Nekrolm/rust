// References among the arguments of a `#[durable]` future are not saved. They come from the durable
// future that awaits it.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ aux-build: durable_dep.rs
//@ revisions: old next opt
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[old] compile-flags: -Zvalidate-mir
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@[opt] compile-flags: -Zvalidate-mir -Copt-level=3 -Cdebuginfo=2
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_dep;
extern crate durable_rt;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use durable_rt::*;

#[derive(Clone)]
struct Inner {
    rate: u32,
    name: Option<String>,
}

#[derive(Clone)]
struct Shop {
    inner: Inner,
    calls: Rc<Cell<u32>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Shop>> = const { RefCell::new(None) };
}

// A resource that is not saved. A restored future gets the current one instead.
unsafe impl Durable for Shop {
    type Refs = Owned;

    unsafe fn save(_: *const Self, _: &mut dyn Sink) -> Result<(), Error> {
        Ok(())
    }

    unsafe fn restore(slot: *mut Self, _: &mut dyn Source) -> Result<(), Error> {
        unsafe { slot.write(CURRENT.with_borrow(|shop| shop.clone().unwrap())) };
        Ok(())
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }
}

impl Shop {
    #[durable]
    async fn price(&self, count: &u32) -> u32 {
        yield_now().await;
        self.calls.set(self.calls.get() + 1);
        yield_now().await;
        self.inner.rate * *count
    }

    #[durable]
    async fn total(&self, counts: Vec<u32>) -> String {
        let mut sum = 0;
        let mut index = 0;
        while index < counts.len() {
            let count = counts[index];
            sum += self.price(&count).await;
            index += 1;
        }
        let inner = &self.inner;
        match &inner.name {
            Some(name) => {
                yield_now().await;
                format!("{name}: {sum}")
            }
            None => sum.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    inner: &'a Inner,
    factor: u32,
}

// The context is a value that consists of references.
#[durable]
async fn with_context(ctx: Ctx<'_>, text: &'static str) -> String {
    let inner = ctx.inner;
    yield_now().await;
    let rate = &inner.rate;
    yield_now().await;
    format!("{text} {rate} {}", ctx.factor)
}

const CONTEXT: Ctx<'static> = Ctx { inner: &Inner { rate: 3, name: None }, factor: 7 };

// These own what the references above point to.
#[durable]
async fn price(shop: Shop) -> u32 {
    shop.price(&2).await
}

#[durable]
async fn total(shop: Shop, counts: Vec<u32>) -> String {
    shop.total(counts).await
}

#[durable]
async fn constant_context() -> String {
    with_context(CONTEXT, "x").await
}

#[durable]
async fn compare() -> bool {
    generic(&1, &2).await
}

// The type of `log(..)` does not show that it contains a reference.
#[durable]
async fn log(text: &'static str) -> usize {
    yield_now().await;
    text.len()
}

#[durable]
async fn hidden_reference() -> usize {
    let later = log("later");
    let first = log("a").await;
    first + later.await
}

#[durable]
async fn by_ref(text: &String) -> usize {
    yield_now().await;
    text.len()
}

// A future that has been created, but not polled. It may also be moved before.
#[durable]
async fn created_early(flag: bool) -> usize {
    let text = "abc".to_owned();
    let future = by_ref(&text);
    if flag {
        let len = future.await;
        yield_now().await;
        return len + text.len();
    }
    yield_now().await;
    let moved = future;
    yield_now().await;
    moved.await
}

#[durable]
async fn conditionally_moved(flag: bool) -> usize {
    let text = "abc".to_owned();
    let future = by_ref(&text);
    let mut len = 0;
    if flag {
        len = future.await;
    }
    yield_now().await;
    len + text.len()
}

#[durable]
async fn generic<T: Ord>(a: &T, b: &T) -> bool {
    yield_now().await;
    a < b
}

// An owned future can be an argument.
#[durable]
async fn run<F: Future + Durable<Refs = Owned>>(future: F) -> F::Output {
    yield_now().await;
    future.await
}

#[durable]
async fn in_other_crate(text: String) -> usize {
    durable_dep::len(&text).await + text.len()
}

fn main() {
    let shop = Shop {
        inner: Inner { rate: 3, name: Some("tea".to_owned()) },
        calls: Rc::new(Cell::new(0)),
    };
    CURRENT.set(Some(shop.clone()));
    assert_eq!(check_round_trips(|| price(shop.clone())), 2);
    assert_eq!(check_round_trips(|| total(shop.clone(), vec![1, 2])), 5);
    assert_eq!(check_round_trips(constant_context), 2);
    assert_eq!(check_round_trips(compare), 1);
    assert_eq!(check_round_trips(hidden_reference), 2);
    assert_eq!(check_round_trips(|| created_early(true)), 2);
    assert_eq!(check_round_trips(|| created_early(false)), 3);
    assert_eq!(check_round_trips(|| conditionally_moved(true)), 2);
    assert_eq!(check_round_trips(|| conditionally_moved(false)), 1);
    assert_eq!(check_round_trips(|| run(created_early(false))), 4);
    assert_eq!(check_round_trips(|| run(hidden_reference())), 3);
    assert_eq!(check_round_trips(|| in_other_crate("abc".to_owned())), 1);

    // A restored future uses the references that it gets then.
    let calls = Rc::new(Cell::new(0));
    let other = Shop { inner: Inner { rate: 100, name: None }, calls: calls.clone() };
    CURRENT.set(Some(other));
    let mut future = Box::pin(total(shop.clone(), vec![1, 2]));
    for _ in 0..3 {
        assert!(poll(&mut future).is_pending());
    }
    let tokens = save(&mut future).unwrap();
    assert_eq!(finish(restore(total(shop.clone(), vec![]), tokens).unwrap()), "203");
    assert_eq!(calls.get(), 1);

    // It must be the same variant of an enum, though.
    let mut future = Box::pin(total(shop.clone(), vec![]));
    assert!(poll(&mut future).is_pending());
    let tokens = save(&mut future).unwrap();
    assert_eq!(
        restore(total(shop, vec![]), tokens).err(),
        Some(Error::ReferenceChanged("self.inner.name.Some.0".to_owned())),
    );
}
