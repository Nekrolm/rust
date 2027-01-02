#![feature(durable_coroutines, tuple_trait, unboxed_closures)]

use std::pin::Pin;
use std::task::{Context, Poll};

use durable::{Durable, Owned, boxed, join, join_all, poll_once, restore_like, save};
use serde::{Deserialize, Serialize};

/// A future that is pending for a number of times.
#[derive(Serialize, Deserialize)]
struct Yield(u32);

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        match self.0.checked_sub(1) {
            Some(remaining) => {
                self.0 = remaining;
                Poll::Pending
            }
            None => Poll::Ready(()),
        }
    }
}

/// Saves, drops and restores the future after each poll. Returns its output and how often it was
/// suspended.
fn run_with_restarts<Args, F>(like: impl Fn<Args, Output = F> + Copy, future: F) -> (F::Output, u32)
where
    Args: std::marker::Tuple,
    F: Future + Durable<Refs = Owned>,
{
    let mut future = Box::pin(future);
    for polls in 0.. {
        let snapshot = save(future.as_mut()).unwrap();
        drop(future);
        future = unsafe { restore_like(like, &snapshot).unwrap() };
        for len in 0..snapshot.len() {
            assert!(unsafe { restore_like(like, &snapshot[..len]) }.is_err());
        }
        if let Poll::Ready(output) = poll_once(&mut future) {
            return (output, polls);
        }
    }
    unreachable!()
}

#[durable]
async fn work(name: String, steps: u32) -> String {
    let mut log = name;
    append(&mut log, steps).await;
    log
}

#[durable]
async fn append(log: &mut String, steps: u32) {
    for i in 0..steps {
        Yield(1).await;
        log.push_str(&i.to_string());
    }
}

#[durable]
async fn in_a_box(name: String) -> String {
    let result = boxed(work(name, 2)).await;
    Yield(1).await;
    result
}

#[test]
fn test_boxed() {
    assert_eq!(run_with_restarts(in_a_box, in_a_box("a".into())), ("a01".into(), 3));
}

#[durable]
async fn two(a: u32, b: u32) -> String {
    let (a, n) = join(work("a".into(), a), join(work("b".into(), b), Yield(1))).await;
    a + &n.0
}

#[test]
fn test_join() {
    assert_eq!(run_with_restarts(two, two(1, 3)), ("a0b012".into(), 3));
    assert_eq!(run_with_restarts(two, two(3, 0)), ("a012b".into(), 3));
    assert_eq!(run_with_restarts(two, two(0, 0)), ("ab".into(), 1));
}

#[durable]
async fn many(count: u32) -> Vec<String> {
    join_all((0..count).map(|i| work(format!("{i}:"), i))).await
}

#[test]
fn test_join_all() {
    assert_eq!(run_with_restarts(many, many(0)), (vec![], 0));
    let expected = ["0:", "1:0", "2:01"].map(String::from).to_vec();
    assert_eq!(run_with_restarts(many, many(3)), (expected, 2));
}

#[durable]
async fn factorial(n: u64) -> u64 {
    if n == 0 {
        Yield(1).await;
        return 1;
    }
    let rest = boxed(factorial(n - 1)).await;
    Yield(1).await;
    n * rest
}

#[test]
fn test_recursion() {
    assert_eq!(run_with_restarts(factorial, factorial(4)), (24, 5));
}
