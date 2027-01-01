// gate-test-durable_coroutines
//@ edition: 2024

#[durable] //~ ERROR the `durable` attribute is an experimental feature
async fn foo() {}

fn main() {}
