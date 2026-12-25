fn main() {
    std::process::exit(batchli::top::main(std::env::args().skip(1).collect()));
}
