//! Account server for company members' individually managed Claude accounts.
use anyhow::{Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use claudectl::server::{
    app::{self, StoreConfig},
    engine::Endpoints,
    store::FileStore,
    vault,
};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Parser)]
#[command(
    name = "claudectl-server",
    version,
    about = "Account server: keeps Claude refresh grants, gives machines access tokens"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// Server state: a PostgreSQL URL (env DATABASE_URL), or a file store directory.
#[derive(Args)]
struct Location {
    #[arg(long, env = "DATABASE_URL", conflicts_with = "state")]
    database_url: Option<String>,
    #[arg(long)]
    state: Option<PathBuf>,
}
impl Location {
    fn store(&self) -> Result<StoreConfig> {
        match (&self.database_url, &self.state) {
            (Some(url), None) => Ok(StoreConfig::Postgres(url.clone())),
            (None, Some(state)) => Ok(StoreConfig::File(state.clone())),
            _ => bail!("give --database-url (or DATABASE_URL) or --state"),
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Administer the shared machine credential for unattended jobs.
    ServiceAccount {
        #[command(subcommand)]
        command: ServiceAccountCommand,
    },
    /// Create a file store and, when absent, a new vault key
    Setup {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Succeed without changes when the state already exists
        #[arg(long)]
        if_absent: bool,
    },
    /// Apply the database schema (the migration job; serve never migrates)
    Migrate {
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },
    /// Check a local server's readiness without credentials
    HealthCheck {
        #[arg(long, default_value = "127.0.0.1:8787")]
        address: SocketAddr,
    },
    /// List company users, or enable or disable one by email
    Users {
        #[command(flatten)]
        location: Location,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        email: Option<String>,
        #[arg(long, conflicts_with = "disable", requires = "email")]
        enable: bool,
        #[arg(long, conflicts_with = "enable", requires = "email")]
        disable: bool,
    },
    /// Revoke a machine
    Revoke {
        #[command(flatten)]
        location: Location,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        machine: String,
    },
    /// Decrypt and print the audit log
    Audit {
        #[command(flatten)]
        location: Location,
        #[arg(long)]
        key_file: PathBuf,
    },
    /// Serve the HTTP API
    Serve {
        #[command(flatten)]
        location: Location,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// The HTTPS origin machines use
        #[arg(long)]
        public_url: String,
        /// Company OIDC settings: issuer, client_id, client_secret_file, allowed_domains
        #[arg(long)]
        sso_config: Option<PathBuf>,
        /// Explicit company email, also for manual enrollment and service accounts
        #[arg(
            long = "allow-user",
            required_unless_present = "allow_workspace_domain"
        )]
        allowed_users: Vec<String>,
        /// Also admit verified SSO members of this exact hosted domain
        #[arg(long, requires = "sso_config")]
        allow_workspace_domain: Option<String>,
        /// Let workspace members lend to each other, request access and see active loans
        #[arg(long, requires = "allow_workspace_domain")]
        show_workspace_loans: bool,
        /// File that holds the Prometheus scrape token
        #[arg(long)]
        metrics_token_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ServiceAccountCommand {
    /// Issue or rotate the shared token for an existing enabled company user.
    Issue {
        /// Company-user ID from `claudectl-server users`.
        user: String,
        #[command(flatten)]
        location: Location,
        #[arg(long)]
        key_file: PathBuf,
        /// The same allowed company emails supplied to `serve`; repeat for more.
        #[arg(long = "allow-user", required = true)]
        allowed_users: Vec<String>,
    },
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::ServiceAccount {
            command:
                ServiceAccountCommand::Issue {
                    user,
                    location,
                    key_file,
                    allowed_users,
                },
        } => {
            let store = app::open_store(&location.store()?, &key_file).await?;
            let token =
                claudectl::central::service_account::issue(&store, &user, &allowed_users).await?;
            println!("{token}");
        }
        Commands::Setup {
            state,
            key_file,
            if_absent,
        } => {
            if !(if_absent && FileStore::exists(&state)?) {
                app::setup(&state, &key_file)?;
            }
        }
        Commands::Migrate { database_url } => app::migrate(&database_url).await?,
        Commands::HealthCheck { address } => {
            ensure!(address.ip().is_loopback(), "health checks require loopback");
            let response = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(3))
                .build()?
                .get(format!("http://{address}/ready"))
                .send()
                .await?;
            ensure!(
                response.status().is_success(),
                "account server is not ready"
            );
        }
        Commands::Users {
            location,
            key_file,
            email,
            enable,
            disable,
        } => {
            let store = app::open_store(&location.store()?, &key_file).await?;
            match email {
                Some(email) if enable || disable => app::set_user(&store, &email, enable).await?,
                _ => {
                    for user in store.users().await? {
                        println!("{} {} {}", user.id, user.email, user.enabled);
                    }
                }
            }
        }
        Commands::Revoke {
            location,
            key_file,
            machine,
        } => {
            let store = app::open_store(&location.store()?, &key_file).await?;
            app::revoke(&store, &key_file, &machine).await?;
        }
        Commands::Audit { location, key_file } => {
            let store = app::open_store(&location.store()?, &key_file).await?;
            for event in claudectl::server::audit::read(&store, &key_file).await? {
                println!("{event}");
            }
        }
        Commands::Serve {
            location,
            key_file,
            listen,
            public_url,
            sso_config,
            allowed_users,
            allow_workspace_domain,
            show_workspace_loans,
            metrics_token_file,
        } => {
            claudectl::central::origin(&public_url).or_else(|_| {
                // A loopback test server may use plain HTTP.
                reqwest::Url::parse(&public_url)
                    .ok()
                    .filter(|_| listen.ip().is_loopback())
                    .ok_or_else(|| anyhow::anyhow!("public URL must be an HTTPS origin"))
            })?;
            let metrics_token_hash = metrics_token_file
                .map(|path| -> Result<String> {
                    let token = String::from_utf8(vault::private_read(&path)?)?;
                    ensure!(!token.trim().is_empty(), "metrics token is empty");
                    Ok(vault::digest(token.trim().as_bytes()))
                })
                .transpose()?;
            let sso = sso_config.map(|config| app::Sso {
                config,
                public_url: public_url.clone(),
                workspace: allow_workspace_domain.map(|domain| app::Workspace {
                    domain,
                    show_loans: show_workspace_loans,
                }),
            });
            let config = app::Config {
                store: location.store()?,
                key: key_file,
                allowed_users,
                sso,
                metrics_token_hash,
                endpoints: Endpoints::default(),
            };
            app::serve(config, listen).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_flags_require_sso_and_a_domain_and_preserve_exact_only_mode() {
        let serve = |args: &[&str]| {
            Cli::try_parse_from(
                [
                    "claudectl-server",
                    "serve",
                    "--state",
                    "state",
                    "--key-file",
                    "key",
                    "--public-url",
                    "https://accounts.example.com",
                ]
                .into_iter()
                .chain(args.iter().copied()),
            )
            .is_ok()
        };
        assert!(!serve(&[]));
        assert!(serve(&["--allow-user", "a@example.com"]));
        assert!(!serve(&["--allow-workspace-domain", "example.com"]));
        assert!(!serve(&[
            "--allow-user",
            "a@example.com",
            "--sso-config",
            "config",
            "--show-workspace-loans"
        ]));
        assert!(serve(&[
            "--sso-config",
            "config",
            "--allow-workspace-domain",
            "example.com"
        ]));
        assert!(serve(&[
            "--sso-config",
            "config",
            "--allow-workspace-domain",
            "example.com",
            "--show-workspace-loans",
            "--allow-user",
            "a@example.com"
        ]));
    }
}
