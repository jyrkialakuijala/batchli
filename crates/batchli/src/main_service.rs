fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let code = match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => batchli::server::main(),
        ["job", folder] => batchli::job::main(std::path::Path::new(folder)),
        _ => {
            eprintln!("batchlid is the service of Batchli and takes no arguments. The commands are in: batchli help");
            2
        }
    };
    std::process::exit(code);
}
