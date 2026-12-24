//! `onion-accelerator`: the binary. See the crate docs.

#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // Sampled before any thread exists: reading the umask means briefly setting it.
    let _ = *onion_accelerator::download::DOWNLOAD_MODE;
    onion_accelerator::interrupt::install();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(onion_accelerator::cli::main(&argv));
}
