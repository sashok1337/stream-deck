#![warn(clippy::undocumented_unsafe_blocks)]

mod audio;
mod cache;
mod calendar;
mod claude;
mod claude_probe;
mod cli;
mod codex;
mod device;
mod forecast;
mod input;
mod live;
mod model;
mod notifications;
mod preview;
mod release;
mod render;
mod teams;
mod teams_native;

use input::App;

fn doctor() {
    device::diagnose();
    calendar::check();
    audio::diagnose();
    println!(
        "Claude CLI: {}",
        if claude_probe::cli().is_some() {
            "found"
        } else {
            "unavailable"
        }
    );
    teams_native::diagnose(teams::enabled());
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

const USAGE: &str = "Usage: neo --preview | --doctor | --live | --claude-usage | claude-status | calendar {list|next|doctor|authorize}";
fn main() -> anyhow::Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| anyhow::anyhow!(USAGE)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if let [group, action] = args.as_slice()
        && group == "calendar"
    {
        return calendar::diagnose(action);
    }
    if args.is_empty() && std::env::current_exe()?.ends_with("Contents/MacOS/neo") {
        return live::run();
    }
    anyhow::ensure!(args.len() == 1, USAGE);
    match args[0].as_str() {
        "--preview" => preview::export()?,
        "--doctor" => doctor(),
        "--live" => live::run()?,
        "--claude-usage" => claude::diagnose()?,
        "claude-status" => claude::helper()?,
        "--help" | "-h" => println!("{USAGE}"),
        _ => anyhow::bail!(USAGE),
    }
    Ok(())
}
