use std::process::exit;

use ci_checks::{run, Failure, USAGE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(output) => print!("{}", output),
        Err(Failure::Usage(message)) => {
            eprintln!("{}\nset-shas: error: {}", USAGE, message);
            exit(2);
        }
        Err(Failure::Error(message)) => {
            eprintln!("{}", message);
            exit(1);
        }
    }
}
