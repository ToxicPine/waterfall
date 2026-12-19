use anyhow::Result;
use clap::{ArgGroup, Parser};
use std::{path::PathBuf, process::ExitCode};
use waterfall::{auth, options::Options};

#[derive(Parser)]
#[command(
    args_conflicts_with_subcommands = true,
    version,
    about = "Waterfall for GNOME"
)]
#[command(group(ArgGroup::new("operation").args([
    "check_config", "probe", "login", "install_gnome_extension", "list_displays"
])))]
struct Cli {
    #[command(subcommand)]
    tool: Option<Tool>,
    /// Validate a TOML settings file offline and exit.
    #[arg(long, value_name = "FILE", exclusive = true)]
    check_config: Option<PathBuf>,
    /// Check desktop services, installed tools and account access.
    #[arg(long)]
    probe: bool,
    /// Sign in with ChatGPT and verify the selected account.
    #[arg(long)]
    login: bool,
    /// Install the GNOME Shell extension for this user.
    #[arg(long)]
    install_gnome_extension: bool,
    /// List active X11 outputs.
    #[arg(long)]
    list_displays: bool,
    /// Use a named account for this run.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["install_gnome_extension","list_displays"])]
    account: Option<String>,
    /// Read and write this TOML file instead of the XDG profiles.
    #[arg(long, value_name = "FILE", conflicts_with = "operation")]
    config: Option<PathBuf>,
    /// Append private protocol events to this JSONL file.
    #[arg(long, value_name = "FILE", conflicts_with = "operation")]
    trace: Option<PathBuf>,
    /// Run a separate desktop instance.
    #[arg(long, conflicts_with = "operation")]
    allow_multiple: bool,
    /// End a session after this many seconds of inactivity.
    #[arg(long, conflicts_with = "operation", value_name = "SECONDS",
          value_parser = clap::value_parser!(u32).range(1..))]
    idle_timeout: Option<u32>,
    /// Include described Hyprland Super shortcuts in session context.
    #[arg(long, conflicts_with = "operation")]
    hyprland_bindings: bool,
}

#[derive(clap::Subcommand)]
enum Tool {
    /// Connect a JSON-RPC client to the running desktop application.
    Rpc,
}
fn run_operation(cli: Cli) -> Result<()> {
    if let Some(Tool::Rpc) = cli.tool {
        return waterfall::control::bridge();
    }
    if let Some(path) = cli.check_config {
        return waterfall::config::ConfigFile::load_from_path(&path).map(drop);
    }
    if cli.list_displays {
        return waterfall::backend::list_x11_displays();
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            if cli.install_gnome_extension {
                return waterfall::backend::wayland::gnome::install_extension().await;
            }
            let accounts = auth::Accounts::load(cli.account.as_deref(), cli.login)?;
            if cli.login {
                auth::login_for(&accounts).await
            } else {
                waterfall::diagnostics::print_report(&accounts).await
            }
        })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let environment = waterfall::environment::initialize();
    if !(cli.tool.is_some()
        || cli.login
        || cli.probe
        || cli.install_gnome_extension
        || cli.list_displays
        || cli.check_config.is_some())
    {
        let mut options = Options::default();
        options.account = cli.account;
        options.config = cli.config;
        options.trace = cli.trace;
        options.allow_multiple = cli.allow_multiple;
        options.idle_timeout = cli.idle_timeout;
        options.share_shortcuts = cli.hyprland_bindings;
        // GTK owns startup notifications and redacted structured diagnostics.
        return match waterfall::desktop::run(options, environment) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    match environment.and_then(|_| run_operation(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("waterfall: {error:#}");
            ExitCode::FAILURE
        }
    }
}
