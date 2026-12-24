//! Open (or create) the index named on the command line and print its schema version, or why
//! it was refused. For comparing the two programs' files.

fn main() {
    let path = std::env::args().nth(1);
    match index::Index::open(path.as_deref()).map(|ix| ix.version()) {
        Ok(Ok(version)) => println!("{version}"),
        Ok(Err(e)) => println!("{e}"),
        Err(e) => println!("{e}"),
    }
}
