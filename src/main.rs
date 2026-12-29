mod claude;
mod codex;
mod device;
mod input;
mod live;
mod model;
mod preview;
mod render;

use input::App;

fn doctor() {
    device::diagnose();
    for app in [App::Monitor, App::Terminal, App::Codex] {
        app.diagnose();
    }
    println!(
        "Codex CLI: {}",
        if codex::cli().is_some() {
            "found"
        } else {
            "unavailable"
        }
    );
    println!(
        "Claude cache: {}",
        if claude::read().is_ok() {
            "available"
        } else {
            "missing, invalid or expired"
        }
    );
}

const USAGE: &str = "Usage: neo --preview | --doctor | --live | claude-status";
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    anyhow::ensure!(args.len() == 1, USAGE);
    match args[0].as_str() {
        "--preview" => preview::export()?,
        "--doctor" => doctor(),
        "--live" => live::run()?,
        "claude-status" => claude::helper()?,
        "--help" | "-h" => println!("{USAGE}"),
        _ => anyhow::bail!(USAGE),
    }
    Ok(())
}
