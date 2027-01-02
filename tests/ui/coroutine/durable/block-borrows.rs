// What a durable async block or closure captures is a part of its movable future, so borrows of it
// must not be alive across an `.await`. This does not depend on the lang trait.
//@ edition: 2024

#![feature(durable_coroutines, stmt_expr_attributes)]

async fn other() {}

fn block(value: String) {
    let _ = #[durable]
    async move {
        let borrow = &value; //~ ERROR borrow may still be in use when `async` block yields
        other().await;
        drop(borrow);
    };
}

// An ordinary async closure would return a future that borrows from the closure. Its by-move body
// is not borrow-checked, so this must not be accepted as a borrow of something else.
fn closure(value: String, number: u32) {
    let _ = #[durable]
    async move || {
        let borrow = &value; //~ ERROR borrow may still be in use when `async` closure body yields
        other().await;
        drop(borrow);
    };
    let _ = #[durable]
    async move || {
        let borrow = &number; //~ ERROR borrow may still be in use when `async` closure body yields
        other().await;
        drop(borrow);
    };
}

// The future takes `value`, so there can only be one.
fn called_twice(value: String) {
    let closure = #[durable]
    async move || value.len();
    drop(closure());
    drop(closure()); //~ ERROR use of moved value: `closure`
}

fn requires_async_fn(value: String) {
    fn call(_: impl AsyncFn() -> usize) {}
    call(#[durable] async move || value.len());
    //~^ ERROR cannot move out of `value`, a captured variable in an `AsyncFn` closure
}

// All of this is fine without the attribute.
fn not_durable(value: String) {
    let closure = async move || {
        let borrow = &value;
        other().await;
        drop(borrow);
    };
    drop(closure());
    drop(closure());
}

fn main() {}
