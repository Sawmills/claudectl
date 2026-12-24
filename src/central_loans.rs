//! Personal, time-limited access to one server account on the owner's other machine or job.
use super::{Client, Paths, private_dir, root, service_account, table};
use crate::shell;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

const ENDPOINT: &str = "/v2/anthropic/loans";
pub(crate) const MAX_SECONDS: u64 = 24 * 60 * 60;
pub(crate) const PREFIX: &str = "ctl_loan_";

#[derive(Serialize, Deserialize)]
pub(crate) struct Summary {
    pub id: String,
    pub account_id: String,
    pub alias: String,
    pub issued_by: String,
    pub expires_at: i64,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Issue a private credential for one of your own machines or jobs
    #[command(
        after_help = "Example: claudectl loans lend work --for 2h --out ./work.token\nEnding a loan stops new tokens. Already issued Claude tokens last until their own expiry."
    )]
    Lend {
        /// Server account alias, email name, or unique prefix
        account: String,
        /// Time to allow new tokens (1s to 24h, e.g. 30m or 2h)
        #[arg(long = "for", default_value = "1h", value_parser = duration)]
        duration: Duration,
        /// Write the credential to a new file (default ~/.claudectl/server/loans/<id>.token)
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Show your active loans without credentials
    List {
        /// Print loan metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop issuing tokens for a loan, leaving the account and other loans intact
    End {
        /// Loan ID shown by claudectl loans list
        id: String,
    },
}

fn duration(input: &str) -> Result<Duration, String> {
    let duration = crate::exec::parse_duration(input)?;
    if !(1..=MAX_SECONDS).contains(&duration.as_secs()) {
        return Err("loan duration must be between 1s and 24h".into());
    }
    Ok(duration)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issued {
    loan: Summary,
    token: String,
}

pub(super) fn valid_token(token: &str) -> bool {
    token
        .strip_prefix(PREFIX)
        .is_some_and(|secret| secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn expiry(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".into())
}

/// A pre-loans server answers with a bare 404. Keep typed errors from a server
/// that knows the route (e.g. an unknown account or an already ended loan).
fn explain(error: anyhow::Error) -> anyhow::Error {
    let Some(reply) = error.downcast_ref::<super::ServerError>() else {
        return error;
    };
    match (reply.status, reply.reason.as_str()) {
        (404, "unknown") => anyhow::anyhow!(
            "personal loans are unavailable on this server (HTTP 404). Upgrade all claudectl-server replicas before using loans"
        ),
        (404, "loan_not_found") => {
            anyhow::anyhow!("no active loan with that ID. Check claudectl loans list")
        }
        (409, "loan_account_changed") => anyhow::anyhow!(
            "the Claude account or workspace changed. Check claudectl server accounts before trying again"
        ),
        _ => error,
    }
}

fn end(client: &Client, id: &str) -> Result<()> {
    let response: Value = client
        .post(&format!("{ENDPOINT}/end"), &json!({"id":id}))
        .map_err(explain)?;
    if response["id"] != id {
        bail!("unexpected loan receipt");
    }
    Ok(())
}

fn lend(
    paths: &Paths,
    client: &Client,
    account: &str,
    duration: Duration,
    out: Option<PathBuf>,
) -> Result<()> {
    let account = client.account(account)?;
    let dir = match &out {
        Some(path) => {
            if path.symlink_metadata().is_ok() {
                bail!("loan credential destination already exists. Choose a new --out file");
            }
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_owned()
        }
        None => {
            let dir = root(paths).join("loans");
            private_dir(&dir)?;
            dir
        }
    };
    // Check the destination before issuing anything. Tempfiles are private and
    // persist_noclobber never follows or replaces an existing destination.
    let mut file =
        tempfile::NamedTempFile::new_in(&dir).context("cannot create private loan file")?;
    let Issued { loan, token } = client
        .post(
            ENDPOINT,
            &json!({
                "account_id": account.account_id,
                "identity": account.identity,
                "duration_seconds": duration.as_secs(),
            }),
        )
        .map_err(|error| {
            if error.is::<super::Unavailable>() {
                error.context(
                    "could not confirm loan creation. Check claudectl loans list before retrying",
                )
            } else {
                explain(error)
            }
        })?;
    if loan.id.len() != 24 || !loan.id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid loan ID from account server. Check claudectl loans list");
    }
    let path = out.unwrap_or_else(|| dir.join(format!("{}.token", loan.id)));
    let save = || -> Result<()> {
        if loan.account_id != account.account_id
            || loan.alias != account.alias
            || loan.expires_at <= super::now()
            || !valid_token(&token)
        {
            bail!("invalid or expired loan from account server");
        }
        writeln!(file, "{token}")?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&path).map_err(|error| error.error)?;
        Ok(())
    };
    if let Err(error) = save() {
        return match end(client, &loan.id) {
            Ok(()) => Err(error.context("could not save the loan. The server ended it")),
            Err(_) => Err(error.context(format!(
                "could not save or confirm cancellation. Run claudectl loans end {}",
                loan.id
            ))),
        };
    }
    println!(
        "Loan {} for {} expires {}",
        loan.id,
        loan.alias,
        expiry(loan.expires_at)
    );
    println!("Private credential saved to {}", path.display());
    println!(
        "CLAUDECTL_SERVER_URL={} CLAUDECTL_LOAN_FILE={} {}",
        shell::arg(&client.connection.server),
        shell::arg(&path.to_string_lossy()),
        shell::run_command(&loan.alias)
    );
    println!("End early with claudectl loans end {}", loan.id);
    println!(
        "Ending or expiring a loan stops new tokens. Issued Claude tokens keep their original expiry."
    );
    Ok(())
}

pub(super) fn execute(paths: &Paths, command: Command) -> Result<()> {
    if service_account::configured() {
        bail!(
            "manage loans from your enrolled machine without service or loan environment variables"
        );
    }
    let client = Client::load(paths)?;
    match command {
        Command::Lend {
            account,
            duration,
            out,
        } => lend(paths, &client, &account, duration, out),
        Command::List { json } => {
            let loans: Vec<Summary> = client.get(ENDPOINT).map_err(explain)?;
            if json {
                println!("{}", serde_json::to_string(&loans)?);
            } else if loans.is_empty() {
                println!("No active loans.");
            } else {
                let mut table = table(&["Loan", "Account", "Issued by", "Expires"]);
                for loan in loans {
                    table.add_row(vec![
                        loan.id,
                        loan.alias,
                        loan.issued_by,
                        expiry(loan.expires_at),
                    ]);
                }
                println!("{table}");
            }
            Ok(())
        }
        Command::End { id } => {
            end(&client, &id)?;
            println!("Loan ended. Already issued Claude tokens remain valid until they expire.");
            Ok(())
        }
    }
}
