use rewind_core::Txn;
use serde_json::{Value, json};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::exit;

const USAGE: &str =
    "usage: rewind run [--allow-write <path>]... [--no-landlock] -- <command...> | diff | commit | rollback";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match try_main(&args) {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("rewind: {e}");
            exit(125)
        }
    }
}

fn try_main(args: &[&str]) -> io::Result<i32> {
    let txn = Txn::open(&std::env::current_dir()?)?;
    match args {
        ["run", rest @ ..] => {
            // ponytail: allow rules are flags until the policy file lands (RED-72, RED-194).
            let (mut rest, mut allow_write, mut landlock) = (rest, vec![], true);
            loop {
                match rest {
                    ["--allow-write", path, tail @ ..] if !path.starts_with('-') => {
                        allow_write.push(PathBuf::from(path));
                        rest = tail;
                    }
                    ["--no-landlock", tail @ ..] => {
                        landlock = false;
                        rest = tail;
                    }
                    ["--", tail @ ..] => {
                        rest = tail;
                        break;
                    }
                    // A misspelled flag must not end up in the command.
                    [flag, ..] if flag.starts_with('-') => return usage(),
                    _ => break,
                }
            }
            if rest.is_empty() {
                return usage();
            }
            if !landlock {
                eprintln!(
                    "rewind: WARNING: --no-landlock: nothing stops this command writing outside the project, \
                     and those writes can't be rolled back."
                );
            }
            let result = txn.run(&rest.join(" "), &allow_write, landlock)?;
            print(&result);
            Ok(result["exit_code"].as_i64().unwrap_or(1) as i32)
        }
        ["diff"] => txn.diff().map(|()| 0),
        ["commit"] => {
            let conflicts: Vec<String> = txn.commit()?.iter().map(|p| p.display().to_string()).collect();
            print(&json!({"committed": conflicts.is_empty(), "conflicts": conflicts}));
            Ok(if conflicts.is_empty() { 0 } else { 1 })
        }
        ["rollback"] => txn.rollback().map(|()| 0),
        _ => usage(),
    }
}

fn usage() -> io::Result<i32> {
    eprintln!("{USAGE}");
    Ok(2)
}

/// Compact JSON for agents, pretty for humans.
fn print(v: &Value) {
    if io::stdout().is_terminal() { println!("{v:#}") } else { println!("{v}") }
}
