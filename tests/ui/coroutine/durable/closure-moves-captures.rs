// An ordinary `async move` closure returns futures that borrow from the closure. If it is durable,
// then the future takes what the closure has captured. This does not depend on the lang trait.
//@ edition: 2024

#![feature(durable_coroutines, stmt_expr_attributes)]

async fn other() {}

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
