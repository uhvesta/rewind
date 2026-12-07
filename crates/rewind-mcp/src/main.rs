mod gradle;
mod protocol;
mod tools;
mod where_state;

use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(resp) = protocol::handle_line(&line) {
                    if let Err(err) = writeln!(writer, "{resp}").and_then(|_| writer.flush()) {
                        eprintln!("rewind-mcp write error: {err}");
                        break;
                    }
                }
            }
            Err(err) => {
                eprintln!("rewind-mcp read error: {err}");
                break;
            }
        }
    }
}
