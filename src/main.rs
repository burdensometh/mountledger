use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader};

use mountledger::Ledger;

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let mut ledger = Ledger::new();
    if args.first().map(String::as_str) == Some("run") {
        let path = args.get(1).ok_or("usage: mountledger run SCRIPT")?;
        let reader = BufReader::new(File::open(path)?);
        execute_lines(&mut ledger, reader)
    } else {
        let stdin = io::stdin();
        execute_lines(&mut ledger, stdin.lock())
    }
}

fn execute_lines<R: BufRead>(ledger: &mut Ledger, reader: R) -> Result<(), Box<dyn std::error::Error>> {
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        match ledger.execute(&line) {
            Ok(output) => {
                for value in output.lines {
                    println!("{} {}", output.kind, value);
                }
            }
            Err(error) => return Err(format!("line {}: {}: {}", index + 1, line, error).into()),
        }
    }
    Ok(())
}

