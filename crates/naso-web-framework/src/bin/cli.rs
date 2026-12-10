//! Naso Web Framework - CLI binary
//!
//! This binary provides CLI commands for the Naso web framework.

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "naso-web-cli", about = "Naso Web Framework CLI", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a new Naso web project
    New {
        /// Project name
        name: String,
    },
    /// Run development server
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value = "8080")]
        port: u16,
    },
    /// Build the project
    Build,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::New { name } => {
            eprintln!("Creating new Naso web project: {}", name);
            // TODO: Implement project creation
        }
        Commands::Serve { port } => {
            eprintln!("Starting dev server on port {}", port);
            // TODO: Implement dev server
        }
        Commands::Build => {
            eprintln!("Building project");
            // TODO: Implement build
        }
    }
}
