// `#[durable]` does not restrict what can be used in an `async fn`, as long as the library with the
// lang trait is not linked.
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

#[durable]
async fn borrows(mut value: String, other: &str) -> usize {
    let borrow = &mut value;
    let short = other.trim();
    borrow.push_str(&simple(1).await.to_string());
    borrow.len() + short.len()
}

struct S;

impl S {
    #[durable]
    async fn method(self) -> Self {
        awaits(String::new(), 1).await;
        self
    }
}

fn main() {
    drop(awaits(String::new(), 0));
    drop(borrows(String::new(), ""));
    drop(S.method());
}
