use biliup_cli::agent::{AgentError, OutputFormat, emit_error};
use biliup_cli::entry;
use std::ffi::OsString;

#[tokio::main]
async fn main() {
    biliup::ensure_rustls_crypto_provider();
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let machine_requested = entry::raw_args_request_machine_output(&raw_args);

    let cli = match entry::parse(raw_args) {
        Ok(cli) => cli,
        Err(err) => {
            if err.exit_code() == 0 {
                err.exit();
            }
            if machine_requested {
                let agent_err = AgentError::invalid_argument(err.to_string());
                let _ = emit_error(&mut std::io::stdout(), OutputFormat::Json, &agent_err);
                std::process::exit(agent_err.exit_code());
            }
            err.exit();
        }
    };

    let output_format = cli.agent.output_format();
    if let Err(agent_err) = entry::run_agent(cli).await {
        match output_format {
            OutputFormat::Json | OutputFormat::Jsonl => {
                let _ = emit_error(&mut std::io::stdout(), output_format, &agent_err);
            }
            OutputFormat::Human => {
                let _ = emit_error(&mut std::io::stderr(), OutputFormat::Human, &agent_err);
            }
        }
        std::process::exit(agent_err.exit_code());
    }
}
