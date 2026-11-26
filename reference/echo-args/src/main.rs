//! echo-args: the e2e fixture behind the command-template tools (docs/specs/2026-11-26-v2-exec-templates.md section 4). One static
//! binary, no shell, no /proc assumption. It prints `{"argv": [...], "stdin": "<all stdin>"}` to stdout.
//!
//! Conventions (checked on the arguments after argv0):
//!   `--exit N`   print `failing with N` to stderr and exit with code N (after the JSON line).
//!   `--orphan`   spawn a detached copy of this binary (hidden `--sleep` flag, in its own process group) that sleeps 30 s, then print and exit 0 at once. The
//!                child keeps this process's stdout and stderr, so the executor (PID 1 in the pod) must reap or kill it.
//!   `--sleep`    hidden: sleep 30 s and exit 0.
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Sleep,
    Plain { exit: Option<i32>, orphan: bool },
}

fn mode(args: &[String]) -> Mode {
    if args.first().map(String::as_str) == Some("--sleep") {
        return Mode::Sleep;
    }
    let exit = args
        .windows(2)
        .find(|w| w[0] == "--exit")
        .and_then(|w| w[1].parse::<i32>().ok());
    Mode::Plain {
        exit,
        orphan: args.iter().any(|a| a == "--orphan"),
    }
}

fn report(args: &[String], stdin: &str) -> String {
    serde_json::json!({ "argv": args, "stdin": stdin }).to_string()
}

fn main() {
    let mut all = std::env::args();
    let argv0 = all.next().unwrap_or_else(|| "/echo-args".into());
    let args: Vec<String> = all.collect();
    match mode(&args) {
        Mode::Sleep => {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        Mode::Plain { exit, orphan } => {
            let mut raw = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut raw);
            let stdin = String::from_utf8_lossy(&raw).into_owned();
            if orphan {
                // argv0 is the absolute path the executor exec'd; the image has no PATH lookup or shell.
                let spawned = Command::new(&argv0)
                    .arg("--sleep")
                    .process_group(0)
                    .stdin(Stdio::null())
                    .spawn();
                if let Err(e) = spawned {
                    eprintln!("could not spawn the orphan: {e}");
                    std::process::exit(70);
                }
            }
            println!("{}", report(&args, &stdin));
            if let Some(n) = exit {
                eprintln!("failing with {n}");
                std::process::exit(n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn report_is_a_json_object_with_argv_and_stdin() {
        let r: serde_json::Value =
            serde_json::from_str(&report(&v(&["a", "--loud"]), "in\nput")).unwrap();
        assert_eq!(
            r,
            serde_json::json!({"argv": ["a", "--loud"], "stdin": "in\nput"})
        );
    }

    #[test]
    fn plain_arguments_ask_for_nothing() {
        assert_eq!(
            mode(&v(&["x", "y"])),
            Mode::Plain {
                exit: None,
                orphan: false
            }
        );
    }

    #[test]
    fn exit_takes_the_following_number() {
        assert_eq!(
            mode(&v(&["--exit", "3"])),
            Mode::Plain {
                exit: Some(3),
                orphan: false
            }
        );
        assert_eq!(
            mode(&v(&["--exit", "x"])),
            Mode::Plain {
                exit: None,
                orphan: false
            }
        );
        assert_eq!(
            mode(&v(&["--exit"])),
            Mode::Plain {
                exit: None,
                orphan: false
            }
        );
    }

    #[test]
    fn orphan_and_sleep_are_recognised() {
        assert_eq!(
            mode(&v(&["--orphan"])),
            Mode::Plain {
                exit: None,
                orphan: true
            }
        );
        assert_eq!(mode(&v(&["--sleep"])), Mode::Sleep);
        assert_eq!(
            mode(&v(&["x", "--sleep"])),
            Mode::Plain {
                exit: None,
                orphan: false
            }
        );
    }
}
