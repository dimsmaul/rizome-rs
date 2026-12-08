fn main() {
    std::process::exit(rizome::cli::run(std::env::args().skip(1).collect()));
}
