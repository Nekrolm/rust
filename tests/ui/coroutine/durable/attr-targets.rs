// `#[durable]` is only for `async fn`, wherever they are.
//@ edition: 2024

#![feature(durable_coroutines, gen_blocks, stmt_expr_attributes)]

#[durable]
async fn free() {}

struct S;

impl S {
    #[durable]
    async fn inherent(self) {}
}

trait Trait {
    #[durable]
    async fn required(self);

    #[durable]
    async fn provided(self)
    where
        Self: Sized,
    {
    }
}

impl Trait for S {
    #[durable]
    async fn required(self) {}
}

#[durable] //~ ERROR `#[durable]` can only be applied to `async fn`
fn not_async() {}

#[durable] //~ ERROR `#[durable]` can only be applied to `async fn`
gen fn generator() -> u8 {}

#[durable] //~ ERROR `#[durable]` can only be applied to `async fn`
async gen fn async_generator() -> u8 {}

#[durable] //~ ERROR the `durable` attribute cannot be used on structs
struct T;

fn main() {
    let _ = #[durable] //~ ERROR the `durable` attribute cannot be used on closures
    async {};
    let _ = #[durable] //~ ERROR the `durable` attribute cannot be used on closures
    async || {};
}
