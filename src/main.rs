use std::process::ExitCode;

/// A request nests deeply (a queued post silences its author, which posts
/// a system message), and a thread that overflows its stack takes the
/// server down with it. The default 2 MB is too close to what the deepest
/// use in a debug build; stack a thread does not touch costs nothing. Most
/// tests keep the default and so fail first.
const STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_SIZE)
        .build()
        .expect("the runtime starts")
        .block_on(discourse_rs::cli::run(Vec::new()))
}
