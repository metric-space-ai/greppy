//! The built-in Git on its own, for the comparison with the installed one.

fn main() {
    std::process::exit(greppy_git::run(std::env::args_os().skip(1)));
}
