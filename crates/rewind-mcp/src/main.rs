mod protocol;
mod server;
mod supervise;
mod tools;
mod validate;

fn main() {
    server::serve(std::io::stdin(), std::io::BufWriter::new(std::io::stdout()));
}
