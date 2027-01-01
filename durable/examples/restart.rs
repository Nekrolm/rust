//! A task with several steps that survives the end of its process.
//!
//! - `restart <file>` starts the task, or continues with the state from the file. It writes the state
//!   to the file at each suspension point, and removes it once the task is done.
//! - `restart <file> --exit-after <n>` exits after having written the state for the nth time.
//! - Without arguments, it runs itself with `--exit-after 1` until the task is done.

#![feature(durable_coroutines)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;
use std::{env, fs, process, thread};

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Item {
    name: String,
    price: u64,
}

fn log(message: &str) {
    println!("[process {}] {message}", process::id());
}

#[durable]
async fn fetch_price(name: String) -> Item {
    log(&format!("asking for the price of {name}"));
    durable::sleep(Duration::from_millis(50)).await;
    let price = name.len() as u64 * 10;
    log(&format!("{name} costs {price}"));
    Item { name, price }
}

#[durable]
async fn order(customer: String, mut names: Vec<String>) -> Result<String, String> {
    let mut items = Vec::new();
    while let Some(name) = names.pop() {
        // Not `items.push(fetch_price(name).await)`, which borrows `items` across the `.await`.
        let item = fetch_price(name).await;
        items.push(item);
    }

    let total: u64 = items.iter().map(|item| item.price).sum();
    if total == 0 {
        return Err(format!("nothing to order for {customer}"));
    }

    log(&format!("charging {customer} {total}"));
    durable::sleep(Duration::from_millis(50)).await;

    let names: Vec<_> = items.iter().map(|item| &*item.name).collect();
    Ok(format!("{customer} paid {total} for {}", names.join(", ")))
}

const DONE: u8 = 0;
const INTERRUPTED: u8 = 3;

fn run(file: &Path, exit_after: Option<u32>) -> Result<(), Box<dyn Error>> {
    let future = if file.exists() {
        log("continuing");
        // SAFETY: Nobody else writes to this file.
        unsafe { durable::restore_like(order, &fs::read(file)?)? }
    } else {
        log("starting");
        order("Ann".to_owned(), vec!["tea".to_owned(), "coffee".to_owned(), "cake".to_owned()])
    };

    let mut checkpoints = 0;
    let result = durable::block_on_with_checkpoints(future, |snapshot| {
        // The file must always contain a complete snapshot.
        let temporary = file.with_extension("tmp");
        fs::write(&temporary, snapshot)?;
        fs::rename(&temporary, file)?;

        checkpoints += 1;
        if exit_after == Some(checkpoints) {
            log(&format!("exiting, {} bytes saved", snapshot.len()));
            process::exit(INTERRUPTED.into());
        }
        Ok::<_, Box<dyn Error>>(())
    })??;

    log(&format!("result: {result}"));
    if file.exists() {
        fs::remove_file(file)?;
    }
    Ok(())
}

fn supervise() -> Result<(), Box<dyn Error>> {
    let file = env::temp_dir().join(format!("durable-restart-{}", process::id()));
    for processes in 1.. {
        let output =
            Command::new(env::current_exe()?).arg(&file).args(["--exit-after", "1"]).output()?;
        let stdout = String::from_utf8(output.stdout)?;
        print!("{stdout}");
        eprint!("{}", String::from_utf8(output.stderr)?);
        match output.status.code() {
            // There is no process at all for a while, but the timers go on.
            Some(code) if code == i32::from(INTERRUPTED) => {
                thread::sleep(Duration::from_millis(60))
            }
            Some(code) if code == i32::from(DONE) => {
                assert!(stdout.ends_with("result: Ann paid 130 for cake, coffee, tea\n"));
                // One for each suspension point and one to finish, plus those that had to keep waiting.
                assert!(processes >= 5);
                println!("done after {processes} processes");
                return Ok(());
            }
            _ => return Err(format!("process failed: {}", output.status).into()),
        }
    }
    unreachable!()
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match &*args.iter().map(|arg| &**arg).collect::<Vec<_>>() {
        [] => supervise(),
        [file] => run(&PathBuf::from(file), None),
        [file, "--exit-after", n] => match n.parse() {
            Ok(n) => run(&PathBuf::from(file), Some(n)),
            Err(error) => Err(error.into()),
        },
        _ => Err("usage: restart [<file> [--exit-after <n>]]".into()),
    };
    match result {
        Ok(()) => ExitCode::from(DONE),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
