fn main() {
    std::process::exit(batchli::client::main(std::env::args_os().skip(1).collect()));
}
