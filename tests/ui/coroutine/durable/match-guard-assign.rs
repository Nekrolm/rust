// A guard must not change the scrutinee, even if it contains an `.await`.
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

fn main() {}
