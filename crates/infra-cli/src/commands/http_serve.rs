//! Tokio HTTP server entry point stub (`infra-cli http-serve`).

use infra_core::Error;

pub fn http_serve_cmd(args: &[String]) -> Result<(), Error> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_http_serve_usage();
        return Ok(());
    }
    Err(Error::Unsupported("not implemented yet".into()))
}

fn print_http_serve_usage() {
    eprintln!("Usage:");
    eprintln!("  infra-cli http-serve [--bind <addr:port>] [--slow-concurrency <n>] [--fast-concurrency <n>] [--perf]");
}
