//@ edition: 2024

#![feature(durable_coroutines)]

#[durable(name = "name")]
async fn ok() {}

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

fn main() {}
