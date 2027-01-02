// Mutable references that are in use while a future is suspended. Saving the future reads what they
// point to, so they have to be taken again afterwards. Miri finds out if they are not.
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

#[durable(pinned)]
async fn active() -> String {
    let mut text = "a".to_owned();
    let r = &mut text;
    r.push('b');
    yield_now().await;
    r.push('c');
    yield_now().await;
    text.push('d');
    text
}

// `q` is derived from `r`, which is used again later.
#[durable(pinned)]
async fn nested() -> (u32, u32) {
    let mut pair = (1, 2);
    let r = &mut pair;
    let q = &mut r.1;
    *q += 1;
    yield_now().await;
    *q += 1;
    r.0 += *q;
    let shared = &*r;
    yield_now().await;
    let sum = shared.0 + shared.1;
    r.0 += sum;
    yield_now().await;
    r.1 += 1;
    pair
}

#[durable(pinned)]
async fn push(text: &mut String, c: u32) {
    text.push('<');
    yield_now().await;
    text.push_str(&c.to_string());
    yield_now().await;
    text.push('>');
}

#[durable(pinned)]
async fn push_twice(text: &mut String) -> usize {
    push(text, 1).await;
    let inner = &mut *text;
    push(inner, 2).await;
    inner.push('!');
    yield_now().await;
    text.len()
}

#[durable(pinned)]
async fn child() -> (String, usize) {
    let mut text = "a".to_owned();
    push(&mut text, 0).await;
    let r = &mut text;
    push(r, 1).await;
    let len = push_twice(r).await;
    r.push('.');
    (text, len)
}

struct Counter {
    value: u32,
    log: Vec<String>,
}

impl Counter {
    #[durable(pinned)]
    async fn step(&mut self, by: u32) -> u32 {
        let value = &mut self.value;
        *value += by;
        yield_now().await;
        *value += by;
        self.log.push(format!("{by}"));
        yield_now().await;
        self.value
    }

    #[durable(pinned)]
    async fn run(&mut self, count: u32) -> u32 {
        let mut i = 0;
        while i < count {
            self.step(i).await;
            i += 1;
        }
        self.step(10).await + self.log.len() as u32
    }
}

// Disjoint parts of the same variable.
#[durable(pinned)]
async fn disjoint() -> (String, String) {
    let mut pair = ("a".to_owned(), "b".to_owned());
    let a = &mut pair.0;
    let b = &pair.1;
    push(a, 1).await;
    a.push_str(b);
    yield_now().await;
    a.push_str(b);
    pair
}

fn main() {
    assert_eq!(check_pinned_round_trips(active), 2);
    assert_eq!(check_pinned_round_trips(nested), 3);
    assert_eq!(check_pinned_round_trips(child), 2 + 2 + 5);
    assert_eq!(check_pinned_round_trips(disjoint), 3);

    // What is outside of the future changes, so this has to be restored by the caller.
    let new = || Counter { value: 0, log: Vec::new() };
    let mut expected = new();
    let result = finish_pinned(Box::pin(expected.run(2)).as_mut());
    for polls in 0..=6 {
        let mut counter = new();
        let mut future = Box::pin(counter.run(2));
        for _ in 0..polls {
            assert!(poll_pinned(future.as_mut()).is_pending());
            // It can be continued after it has been saved.
            save_pinned(future.as_mut()).unwrap();
        }
        let tokens = save_pinned(future.as_mut()).unwrap();
        drop(future);
        let mut future = restore_pinned(counter.run(0), tokens).unwrap();
        assert_eq!(finish_pinned(future.as_mut()), result);
        drop(future);
        assert_eq!((counter.value, &counter.log), (expected.value, &expected.log));
    }
}
