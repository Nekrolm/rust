// Async blocks and async closures cannot be `#[durable(pinned)]`.
//@ edition: 2024

#![feature(durable_coroutines, stmt_expr_attributes)]

fn main() {
    #[durable(pinned)] //~ ERROR can only be applied to an `async fn`
    async {};
    #[durable(pinned)] //~ ERROR can only be applied to an `async fn`
    async || {};
}
