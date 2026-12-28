use clap::{Parser, Subcommand};
use pfs_core::{Catalog, protocol};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "PFS 单轮工作进程，仅处理本机已授权的来源。不会接管发布权。"
)]
struct Args {
    #[arg(long)]
    home: Option<PathBuf>,
    #[arg(long)]
    enrich: bool,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Report compiled capabilities without opening a catalog.
    Describe,
}
fn run() -> anyhow::Result<Value> {
    let args = Args::parse();
    if matches!(args.command, Some(Command::Describe)) {
        return Ok(protocol::describe(
            "pfs-worker",
            env!("CARGO_PKG_VERSION"),
            protocol::Formats::Catalog,
            &["scan", "enrich", "archive_queue", "reconcile"],
        ));
    }
    let home = args.home.ok_or_else(|| anyhow::anyhow!("HOME_REQUIRED"))?;
    let c = Catalog::open(&home)?;
    let scan = c.scan(|_| Ok(()))?;
    let enriched = if args.enrich { c.enrich()? } else { 0 };
    Ok(
        json!({"scan":scan,"enriched":enriched,"archive_queue":c.run_archive()?,"archive":c.reconcile()?}),
    )
}
fn main() {
    match run() {
        Ok(result) => println!("{result}"),
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
