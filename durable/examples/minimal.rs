#![feature(durable_coroutines)]

use std::time::Duration;

#[durable]
async fn greet(name: String) -> String {
    println!("going to sleep");
    durable::sleep(Duration::from_secs(1)).await;
    format!("Hello, {name}!")
}

fn main() -> Result<(), durable::Error> {
    // Run until the first `.await`.
    let mut task = Box::pin(greet("Dmitry".to_owned()));
    assert!(durable::poll_once(&mut task).is_pending());

    // The suspended function becomes bytes.
    let bytes = durable::save(task.as_mut())?;
    drop(task);
    println!("saved {} bytes", bytes.len());

    // Continue from there, maybe in another process.
    let task = unsafe { durable::restore_like(greet, &bytes)? };
    println!("{}", durable::block_on(task));
    Ok(())
}
