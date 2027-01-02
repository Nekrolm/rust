//@ edition: 2024

#![feature(durable_coroutines)]

#[durable(name = "name")]
async fn ok() {}

#[durable(pinned)]
async fn pinned() {}

#[durable(pinned, name = "pinned")]
async fn pinned_and_name() {}

#[durable = "name"]
//~^ ERROR malformed `durable` attribute input
async fn name_value() {}

#[durable()]
//~^ ERROR malformed `durable` attribute input
async fn no_arguments() {}

#[durable(name)]
//~^ ERROR malformed `durable` attribute input
async fn no_value() {}

#[durable(name = 1)]
//~^ ERROR malformed `durable` attribute input
async fn no_string() {}

#[durable(name = "")]
//~^ ERROR malformed `durable` attribute input
async fn empty() {}

#[durable(path = "name")]
//~^ ERROR malformed `durable` attribute input
async fn unknown() {}

#[durable(name = "a", name = "b")]
//~^ ERROR malformed `durable` attribute input
async fn twice() {}

#[durable(pinned, pinned)]
//~^ ERROR malformed `durable` attribute input
async fn pinned_twice() {}

#[durable(pinned = true)]
//~^ ERROR malformed `durable` attribute input
async fn pinned_value() {}

fn main() {}
