fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let code = match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => batchli::server::main(),
        ["check"] => batchli::server::report(batchli::server::check()),
        ["repair"] => batchli::server::report(batchli::server::repair()),
        ["job", folder] => batchli::job::main(std::path::Path::new(folder)),
        _ => {
            eprintln!("batchlid is the service of Batchli. It is started without arguments. Others:\n\
                 batchlid check    are the settings and the journal good? Before a restart; changes nothing\n\
                 batchlid repair   repair a damaged journal with its copy, while the service is stopped\n\
                 The commands for jobs are in: batchli help");
            2
        }
    };
    std::process::exit(code);
}
