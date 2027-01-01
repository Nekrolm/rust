// `.await` pins the awaited future inside of the coroutine. So if a durable coroutine awaits
// a future that is not `Unpin`, then it must not be `Unpin` either, although it is movable.
//@ edition: 2024
//@ revisions: old next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[next] compile-flags: -Znext-solver

#![feature(durable_coroutines)]

async fn self_referential() {
    let x = 0;
    let y = &x;
    std::future::ready(()).await;
    let _ = *y;
}

#[durable]
async fn durable() {
    self_referential().await;
}

async fn not_durable() {}

fn is_unpin<T: Unpin>(_: T) {}

fn main() {
    is_unpin(durable()); //~ ERROR cannot be unpinned
    is_unpin(not_durable()); //~ ERROR cannot be unpinned
}
