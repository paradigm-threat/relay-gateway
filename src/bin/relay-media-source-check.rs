//! Audit a local candidate without updating any refs.
use anyhow::Context;
use clap::Parser;
use relay_server::git::media_source;
use std::path::PathBuf;

#[derive(Parser)]
struct Arguments {
    /// Complete local Git repository containing the candidate objects.
    repository: PathBuf,
    /// Complete object IDs for all prospective published refs. Defaults to current heads and tags.
    #[arg(long = "root")]
    roots: Vec<String>,
}

fn main() -> anyhow::Result<()> {
    let arguments = Arguments::parse();
    let roots = if arguments.roots.is_empty() {
        media_source::published_roots(&arguments.repository)?
    } else {
        arguments.roots
    };
    let usage = media_source::validate(&arguments.repository, &roots)
        .with_context(|| format!("{} admission", media_source::TEMPLATE))?;
    println!(
        "{} objects, {} / {} bytes",
        usage.objects,
        usage.bytes,
        media_source::MAX_BYTES
    );
    Ok(())
}
