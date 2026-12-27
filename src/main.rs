use clap::{Parser, error::ErrorKind};
use rustracker::{batch::BatchError, cli::Cli, entities::StaleVersion, run};

fn main() {
    let cli = Cli::try_parse().unwrap_or_else(|err| usage_error(err));
    let json = cli.json;
    if let Err(err) = run(cli) {
        if json {
            let mut value = serde_json::json!({ "error": format!("{err:#}") });
            let mut cause = &err;
            if let Some(batch) = err.downcast_ref::<BatchError>() {
                value["step"] = batch.step.into();
                cause = &batch.source;
            }
            if let Some(stale) = cause.downcast_ref::<StaleVersion>() {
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

/// Report arguments that could not be parsed the way `--json` asks for, though it was not parsed.
fn usage_error(err: clap::Error) -> ! {
    let json = std::env::args_os()
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--json");
    let asked_for = matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    );
    if !json || asked_for {
        err.exit();
    }
    let text = err.render().to_string();
    let text = text.trim().trim_start_matches("error: ");
    eprintln!("{}", serde_json::json!({ "error": text }));
    std::process::exit(err.exit_code());
}
