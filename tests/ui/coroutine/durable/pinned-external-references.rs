// References among the arguments of a `#[durable(pinned)]` future are not saved. They come from the
// future that takes the place of the restored one, or from the durable future that awaits it.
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

use std::cell::Cell;

use durable_rt::*;

struct Inner {
    rate: u32,
    name: Option<String>,
}

// This is not durable, and does not have to be.
struct Shop {
    inner: Inner,
    calls: Cell<u32>,
}

impl Shop {
    #[durable(pinned)]
    async fn price(&self, count: &u32) -> u32 {
        yield_now().await;
        self.calls.set(self.calls.get() + 1);
        yield_now().await;
        self.inner.rate * *count
    }

    #[durable(pinned)]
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
    shop: &'a Shop,
    factor: u32,
}

// The context is a value that consists of references.
#[durable(pinned)]
async fn with_context(ctx: Ctx<'_>, text: &'static str) -> String {
    let shop = ctx.shop;
    let total = shop.total(vec![ctx.factor]).await;
    yield_now().await;
    format!("{text} {total} {}", ctx.factor)
}

// The type of `log(..)` does not show that it contains a reference.
#[durable(pinned)]
async fn log(text: &'static str) -> usize {
    yield_now().await;
    text.len()
}

#[durable(pinned)]
async fn hidden_reference() -> usize {
    let later = log("later");
    let first = log("a").await;
    first + later.await
}

#[durable(pinned)]
async fn by_ref(text: &String) -> usize {
    yield_now().await;
    text.len()
}

// A future that has been created, but not polled. It may also be moved before.
#[durable(pinned)]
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

#[durable(pinned)]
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

#[durable(pinned)]
async fn generic<T: Ord>(a: &T, b: &T) -> bool {
    yield_now().await;
    a < b
}

// An owned future can be an argument.
#[durable(pinned)]
async fn run<F: Future + DurableOwned>(future: F) -> F::Output {
    yield_now().await;
    future.await
}

#[durable(pinned)]
async fn in_other_crate(text: String) -> usize {
    durable_dep::len(&text).await + text.len()
}

fn main() {
    let shop = Shop {
        inner: Inner { rate: 3, name: Some("tea".to_owned()) },
        calls: Cell::new(0),
    };
    assert_eq!(check_pinned_round_trips(|| shop.price(&2)), 2);
    assert_eq!(check_pinned_round_trips(|| shop.total(vec![1, 2])), 5);
    let ctx = Ctx { shop: &shop, factor: 7 };
    assert_eq!(check_pinned_round_trips(|| with_context(ctx, "x")), 4);
    assert_eq!(check_pinned_round_trips(|| generic(&1, &2)), 1);
    assert_eq!(check_pinned_round_trips(hidden_reference), 2);
    assert_eq!(check_pinned_round_trips(|| created_early(true)), 2);
    assert_eq!(check_pinned_round_trips(|| created_early(false)), 3);
    assert_eq!(check_pinned_round_trips(|| conditionally_moved(true)), 2);
    assert_eq!(check_pinned_round_trips(|| conditionally_moved(false)), 1);
    assert_eq!(check_pinned_round_trips(|| run(created_early(false))), 4);
    assert_eq!(check_pinned_round_trips(|| run(hidden_reference())), 3);
    assert_eq!(check_pinned_round_trips(|| in_other_crate("abc".to_owned())), 1);

    // A restored future uses the references that it gets then.
    let other = Shop { inner: Inner { rate: 100, name: None }, calls: Cell::new(0) };
    let mut future = Box::pin(shop.total(vec![1, 2]));
    for _ in 0..3 {
        assert!(poll_pinned(future.as_mut()).is_pending());
    }
    let tokens = save_pinned(future.as_mut()).unwrap();
    drop(future);
    let mut future = restore_pinned(other.total(vec![]), tokens).unwrap();
    assert_eq!(finish_pinned(future.as_mut()), "203");
    assert_eq!(other.calls.get(), 1);

    // It must be the same variant of an enum, though.
    let mut future = Box::pin(shop.total(vec![]));
    assert!(poll_pinned(future.as_mut()).is_pending());
    let tokens = save_pinned(future.as_mut()).unwrap();
    assert_eq!(
        restore_pinned(other.total(vec![]), tokens).err(),
        Some(Error::ReferenceChanged("self.inner.name.Some.0".to_owned())),
    );
}
