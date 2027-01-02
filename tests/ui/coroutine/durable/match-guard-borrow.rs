// A guard must not change the scrutinee, even if it contains an `.await`. And bindings in a guard
// are real borrows, unlike the one of the scrutinee.
//@ edition: 2024

#![feature(durable_coroutines)]

async fn check(_: u32) -> bool {
    true
}

#[durable]
async fn assign(mut value: Option<u32>) -> u32 {
    match value {
        None if check(0).await => 0,
        Some(_)
            if {
                value = None; //~ ERROR cannot assign `value` in match guard
                check(1).await
            } =>
        {
            1
        }
        _ => 2,
    }
}

#[durable]
async fn binding(value: Option<String>) -> String {
    match value {
        Some(text) if check(0).await && text.is_empty() => text,
        //~^ ERROR borrow may still be in use when `async` fn body yields
        _ => String::new(),
    }
}

fn main() {}
