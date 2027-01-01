// Durable functions are ordinary `async fn` apart from their future being movable, which makes it
// `Unpin`. Loops and nested awaits must not trip the check for borrows across suspension points.
//@ edition: 2024
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver
//@ check-pass

#![feature(durable_coroutines)]

use std::future::ready;

#[durable]
async fn simple(x: u32) -> u32 {
    x
}

#[durable]
async fn awaits(name: String, count: u32) -> String {
    let mut result = name;
    for _ in 0..count {
        let n = simple(count).await;
        {
            let short_borrow = &mut result;
            short_borrow.push_str(&n.to_string());
        }
        match ready(Some(n)).await {
            Some(0) => break,
            Some(_) => {
                let suffix = ready(String::new()).await;
                result.push_str(&suffix);
            }
            None => return result,
        }
    }
    result
}

struct S;

impl S {
    #[durable]
    async fn method(self) -> Self {
        awaits(String::new(), 1).await;
        self
    }
}

fn is_unpin<T: Unpin>(_: T) {}

fn main() {
    is_unpin(simple(0));
    is_unpin(awaits(String::new(), 0));
    is_unpin(S.method());
}
