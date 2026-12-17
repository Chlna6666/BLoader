//! Offline, read-only audit. Usage: cargo run --example pack_audit -- --pack <absolute path>
#[path = "../src/game/pack_audit.rs"]
mod pack_audit;

fn main() -> std::process::ExitCode {
    use std::{env, path::Path, process::ExitCode};
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() != 2 || (args[0] != "--pack" && args[0] != "--data") {
        eprintln!(
            "pack_audit (--pack <pack directory/archive> | --data <Minecraft Bedrock data root>)"
        );
        return ExitCode::from(2);
    }
    let report = pack_audit::inspect(Path::new(&args[1]), args[0] == "--data");
    for path in &report.candidates {
        println!("Review: {}", path.display());
    }
    println!(
        "content.zipe candidates={} entries={} skipped={}; not a safety verdict.",
        report.candidates.len(),
        report.entries,
        report.skipped
    );
    ExitCode::from(if !report.candidates.is_empty() {
        1
    } else if report.skipped > 0 {
        2
    } else {
        0
    })
}
