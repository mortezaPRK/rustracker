use clap::Parser;
use rustracker::{cli::Cli, entities::StaleVersion, run};

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(err) = run(cli) {
        if json {
            let mut value = serde_json::json!({ "error": format!("{err:#}") });
            if let Some(stale) = err.downcast_ref::<StaleVersion>() {
                value["expected_version"] = stale.expected.into();
                value["current_version"] = stale.current.into();
            }
            eprintln!("{value}");
        } else {
            eprintln!("error: {err:#}");
        }
        std::process::exit(1);
    }
}
