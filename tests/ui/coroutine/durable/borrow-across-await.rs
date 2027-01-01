// The coroutine of a durable function is movable, so it cannot hold borrows of its own locals while
// it is suspended. This does not depend on the lang trait.
//@ edition: 2024

#![feature(durable_coroutines)]

async fn other() {}

#[durable]
async fn named() {
    let value = String::new();
    let borrow = &value; //~ ERROR borrow may still be in use when `async` fn body yields
    other().await;
    drop(borrow);
}

#[durable]
async fn temporary(mut value: Vec<u8>) {
    async fn first<T>(x: T) -> T {
        x
    }
    std::mem::replace(&mut value, first(Vec::new()).await);
    //~^ ERROR borrow may still be in use when `async` fn body yields
}

#[durable]
async fn argument(value: String) {
    async fn by_ref(_: &str) {}
    by_ref(&value).await; //~ ERROR borrow may still be in use when `async` fn body yields
}

// The receiver is borrowed before the arguments are evaluated.
#[durable]
async fn receiver(mut value: String) {
    async fn suffix() -> String {
        String::new()
    }
    value.push_str(&suffix().await);
    //~^ ERROR borrow may still be in use when `async` fn body yields
    let suffix = suffix().await;
    value.push_str(&suffix);
}

// All of this is fine without the attribute.
async fn not_durable(mut value: Vec<u8>) {
    async fn by_ref(_: &[u8]) -> Vec<u8> {
        Vec::new()
    }
    let borrow = &value;
    by_ref(&value).await;
    drop(borrow);
    value.extend_from_slice(&by_ref(&[]).await);
    let _ = std::mem::replace(&mut value, by_ref(&[]).await);
}

fn main() {}

// The scrutinee is borrowed while the guard runs.
#[durable]
async fn match_guard(value: u32) -> u32 {
    match value {
    //~^ ERROR borrow may still be in use when `async` fn body yields
        0 if std::future::ready(true).await => 1,
        _ => 0,
    }
}
