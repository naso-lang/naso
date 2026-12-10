//! Naso Web Framework - Server binary
//!
//! This binary starts the Naso web server.

use clap::Parser;

#[derive(Parser)]
#[command(name = "naso-web", about = "Naso Web Server", version)]
struct Args {
    /// Host to bind to
    #[arg(short, long, default_value = "127.0.0.1")]
    host: String,

    /// Port to listen on
    #[arg(short, long, default_value = "8080")]
    port: u16,
}

fn main() {
    let args = Args::parse();
    eprintln!("Starting Naso web server on {}:{}", args.host, args.port);
    // TODO: Implement server
}
