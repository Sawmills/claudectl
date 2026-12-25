mod commands;

use clap::{Parser, Subcommand};
use clap_complete::Shell;
use claudectl::config;

#[derive(Parser)]
#[command(
    name = "claudectl",
    version,
    about = "Manage multiple Claude Code accounts"
)]
pub struct Cli {
    /// Without a command: the account status and the next step
    #[command(subcommand)]
    command: Option<Commands>,
}

const RUN_EXAMPLES: &str = "Examples:
  claudectl run                 start Claude on the account whose week resets first
  claudectl run amir2           start on amir2 (full name, email name, or a unique prefix)
  claudectl run amir2 --failover   request an account switch at a usage limit
  claudectl run -- --resume ID  pass arguments to Claude after --";

#[derive(Subcommand)]
enum Commands {
    /// Start Claude on an eligible server account (weekly reset priority if none is named)
    #[command(after_help = format!("{RUN_EXAMPLES}\n\n{}", claudectl::central::RUN_SETTINGS_HELP))]
    Run {
        /// Account to use: full name, email name (amir2), or a unique prefix
        account: Option<String>,
        /// Name an account explicitly, including a name that begins with a dash
        #[arg(
            long = "account",
            value_name = "NAME",
            require_equals = true,
            conflicts_with = "account"
        )]
        named_account: Option<String>,
        /// Claude executable to run (default: `claude` on PATH)
        #[arg(long, default_value = "claude")]
        claude: std::path::PathBuf,
        /// Request failover when the account reaches a usage limit
        #[arg(long, conflicts_with = "no_failover")]
        failover: bool,
        /// Stay on the account at a usage limit (default with a named account)
        #[arg(long)]
        no_failover: bool,
        /// Arguments for Claude, after `--`
        #[arg(last = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Add a Claude account to the account server (opens the Claude sign-in)
    #[command(
        after_help = "Example:\n  claudectl add personal\n\nFor another account under the same email, use a distinct name and choose its workspace during Claude sign-in."
    )]
    Add {
        /// Name for the new account
        name: String,
        /// Print the sign-in link instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign an account in again when its login needs attention
    Renew {
        /// Account to repair: full name, email name, or a unique prefix
        account: String,
        /// Print the sign-in link instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Remove an account from the account server
    Rm {
        /// Account to remove: full name, email name, or a unique prefix
        account: String,
        /// Remove without asking (for scripts)
        #[arg(long)]
        yes: bool,
    },
    /// Manage approved aliases for your own Claude login and private job files
    #[command(subcommand)]
    Loans(claudectl::central::loans::Command),
    /// Use Claude accounts held by a company account server
    Server {
        #[command(subcommand)]
        command: claudectl::central::Command,
    },
    /// Prevent automatic renewal/failover during a production step in this run
    #[cfg(unix)]
    Hold {
        #[command(subcommand)]
        command: claudectl::central::restart_gate::HoldCommand,
    },
    /// Make plain `claude` run through `claudectl server run` (a PATH shim)
    #[cfg(unix)]
    Shim {
        #[command(subcommand)]
        command: claudectl::central::shim::Command,
    },
    /// Show account status and what to do next
    #[command(after_help = "Example:\n  claudectl status amir2")]
    Status {
        /// Check only this saved profile
        alias: Option<String>,
        /// Use saved usage data without network requests or token refresh
        #[arg(long, conflicts_with = "refresh")]
        cached: bool,
        /// Refresh recent data, while still obeying saved cooldowns
        #[arg(long)]
        refresh: bool,
        /// Show token expiry, old usage data, and fetch diagnostics
        #[arg(long)]
        details: bool,
        /// Print a JSON document (version 1) instead of a table
        #[arg(long, conflicts_with = "details")]
        json: bool,
    },
    /// List usable limit-reset offers for local and server accounts
    Resets {
        /// Print a JSON document instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Apply one limit reset to an explicit account
    Reset {
        /// Account alias (full name or unique prefix)
        account: String,
        /// Apply without an interactive confirmation
        #[arg(long)]
        yes: bool,
        /// Show the offer and request without redeeming a reset
        #[arg(long)]
        dry_run: bool,
    },
    /// Log into a Claude account via OAuth and save it as a profile
    #[command(hide = true)]
    Login {
        /// Profile alias to save the login as
        alias: String,
    },
    /// Save the current live Claude Code login as a profile
    #[command(hide = true)]
    Save {
        /// Custom alias (defaults to email)
        alias: Option<String>,
    },
    /// Select the account for new plain `claude` launches
    Use {
        /// Server account or local profile (auto-selects an eligible account if omitted)
        alias: Option<String>,
    },
    /// Interactive fuzzy picker to switch accounts
    #[command(hide = true)]
    Switch,
    /// List saved profiles
    #[command(hide = true)]
    List,
    /// Remove a saved profile
    #[command(hide = true)]
    Remove {
        /// Profile alias to remove
        alias: String,
    },
    /// Show current active account
    #[command(hide = true)]
    Whoami,
    /// Count responses and rate-limit errors per account in claudectl claude lanes
    Rate {
        /// Count the last N minutes
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
        minutes: u32,
        /// Print a JSON document (version 1) instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Print the active account's usage in one line for a prompt; silent on any doubt
    #[command(hide = true)]
    Statusline,
    /// Set or clear a profile's display label
    #[command(hide = true)]
    Label {
        /// Profile alias to label
        alias: String,
        /// Label text (omit or leave blank to clear)
        text: Option<String>,
    },
    /// Run one command on a saved profile without switching the live login
    Exec {
        /// Saved profile to run on (never the active profile)
        #[arg(long)]
        profile: String,
        /// Refuse unless the profile's accountUuid equals this value
        #[arg(long)]
        expect_account: Option<String>,
        /// Refuse unless the resolved executable has this SHA-256
        #[arg(long)]
        expect_sha256: Option<String>,
        /// Minimum token lifetime left before the run starts (e.g. 30m, 900s)
        #[arg(long, default_value = "30m", value_parser = claudectl::exec::parse_duration)]
        min_valid: std::time::Duration,
        /// Append JSON receipt records here (default: stderr)
        #[arg(long)]
        receipt: Option<std::path::PathBuf>,
        /// Program and arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Run Claude Code in a lane; on a usage limit, resume the session on another account
    Claude {
        /// Lane name: the session state kept between accounts
        #[arg(long)]
        lane: String,
        /// Start on this saved profile (default: the unbilled account whose week resets first)
        #[arg(long)]
        account: Option<String>,
        /// Allow starting on an account that may bill credits without asking
        #[arg(long)]
        allow_billing: bool,
        /// Prompt sent when the session resumes on another account
        #[arg(long, default_value = "Continue the previous request.")]
        recovery_prompt: String,
        /// Claude Code executable
        #[arg(long, default_value = "claude")]
        claude: std::ffi::OsString,
        /// Arguments for Claude Code, after `--`
        #[arg(last = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Write a launcher script pinned to one saved profile and one executable
    #[command(hide = true)]
    Launcher {
        /// Saved profile the launcher runs on
        #[arg(long)]
        profile: String,
        /// Executable the launcher runs (for example the claude binary)
        #[arg(long)]
        claude: std::path::PathBuf,
        /// Where to write the launcher
        #[arg(long)]
        out: std::path::PathBuf,
        /// Minimum token lifetime passed to `exec`
        #[arg(long, default_value = "30m", value_parser = claudectl::exec::parse_duration)]
        min_valid: std::time::Duration,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },
}

fn main() {
    // Parse first so --help and --version work without a writable home.
    let cli = Cli::parse();

    // No command: the status, as `claudectl status` would show it.
    let command = cli.command.unwrap_or(Commands::Status {
        alias: None,
        cached: false,
        refresh: false,
        details: false,
        json: false,
    });

    // The prompt path reads one small file and never writes or waits.
    if let Commands::Statusline = command {
        commands::statusline::run();
        return;
    }

    if let Err(e) = config::ensure_dirs() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }

    use claudectl::central::Command as ServerCommand;
    let result = match command {
        Commands::Run {
            account,
            named_account,
            claude,
            failover,
            no_failover,
            args,
        } => {
            let account = named_account.or(account);
            // A named account is a choice: it stays unless failover is asked for.
            let failover = !no_failover && (failover || account.is_none());
            claudectl::central::run(account.as_deref(), claude, failover, args)
        }
        Commands::Add { name, no_browser } => claudectl::central::dispatch(ServerCommand::Login {
            alias: name,
            no_browser,
        }),
        Commands::Renew {
            account,
            no_browser,
        } => claudectl::central::dispatch(ServerCommand::Renew {
            alias: account,
            no_browser,
        }),
        Commands::Rm { account, yes } => claudectl::central::remove_confirmed(&account, yes),
        Commands::Loans(command) => claudectl::central::dispatch(ServerCommand::Loans(command)),
        Commands::Server { command } => claudectl::central::dispatch(command),
        #[cfg(unix)]
        Commands::Hold { command } => config::default_paths()
            .and_then(|paths| claudectl::central::restart_gate::hold(&paths, command)),
        #[cfg(unix)]
        Commands::Shim { command } => claudectl::central::shim::dispatch(command),
        Commands::Status {
            ref alias,
            cached,
            refresh,
            details,
            json,
        } => commands::status::run(
            alias.as_deref(),
            if cached {
                claudectl::usage_cache::FetchMode::Cached
            } else if refresh {
                claudectl::usage_cache::FetchMode::Refresh
            } else {
                claudectl::usage_cache::FetchMode::Normal
            },
            details,
            json,
        ),
        Commands::Resets { json } => commands::resets::list(json),
        Commands::Reset {
            ref account,
            yes,
            dry_run,
        } => commands::resets::reset(account, yes, dry_run),
        Commands::Login { ref alias } => commands::login::run(alias),
        Commands::Save { ref alias } => commands::save::run(alias.as_deref()),
        Commands::Use { ref alias } => commands::use_profile::run(alias.as_deref()),
        Commands::Switch => commands::switch::run(),
        Commands::List => commands::list::run(),
        Commands::Remove { ref alias } => commands::remove::run(alias),
        Commands::Whoami => commands::whoami::run(),
        Commands::Rate { minutes, json } => commands::rate::run(minutes, json),
        Commands::Statusline => unreachable!("handled before setup"),
        Commands::Label {
            ref alias,
            ref text,
        } => commands::label::run(alias, text.as_deref()),
        Commands::Exec {
            profile,
            expect_account,
            expect_sha256,
            min_valid,
            receipt,
            mut command,
        } => {
            let program = command.remove(0);
            std::process::exit(commands::exec::run(claudectl::exec::ExecRequest {
                alias: profile,
                expect_account,
                expect_sha256,
                min_valid,
                receipt,
                program,
                args: command,
                state_dir: None,
            }))
        }
        Commands::Claude {
            lane,
            account,
            allow_billing,
            recovery_prompt,
            claude,
            args,
        } => std::process::exit(commands::claude::run(commands::claude::LaunchArgs {
            lane,
            account,
            allow_billing,
            recovery_prompt,
            claude,
            args,
        })),
        Commands::Launcher {
            ref profile,
            ref claude,
            ref out,
            min_valid,
        } => commands::launcher::run(profile, claude, out, min_valid),
        Commands::Completions { shell } => commands::completions::run(shell),
    };

    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
