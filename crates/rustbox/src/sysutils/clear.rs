//! Pure-Rust `clear` applet.

use std::ffi::OsString;
use std::io::{self, Write};

pub fn clear_main(args: Vec<OsString>) -> i32 {
    let mut skip_scrollback = false;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].to_string_lossy();
        match a.as_ref() {
            "-x" => skip_scrollback = true,
            "-T" => {
                // Accept `-T TERM` for ncurses `clear` compatibility.
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: clear [-x] [-T TERM]\nClear the terminal screen.");
                return 0;
            }
            _ => {}
        }
        i += 1;
    }

    let seq = if skip_scrollback {
        "\x1b[H\x1b[2J"
    } else {
        "\x1b[H\x1b[2J\x1b[3J"
    };
    let mut stdout = io::stdout().lock();
    if let Err(e) = stdout.write_all(seq.as_bytes()).and_then(|_| stdout.flush()) {
        eprintln!("clear: {e}");
        return 1;
    }
    0
}
