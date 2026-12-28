use clap::Parser;
use pfs_core::Catalog;
use serde_json::json;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "PFS 单轮工作进程，仅处理本机已授权的来源。不会接管发布权。"
)]
struct Args {
    #[arg(long)]
    home: PathBuf,
    #[arg(long)]
    enrich: bool,
}
fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let c = Catalog::open(&args.home)?;
    let scan = c.scan(|_| Ok(()))?;
    let enriched = if args.enrich { c.enrich()? } else { 0 };
    println!(
        "{}",
        json!({"scan":scan,"enriched":enriched,"archive_queue":c.run_archive()?,"archive":c.reconcile()?})
    );
    Ok(())
}
