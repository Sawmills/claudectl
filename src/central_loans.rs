//! Loans to another enrolled login or to a job with a private credential file.
use super::{Client, Paths, private_dir, root, service_account, table};
use crate::{profile, shell};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

const ENDPOINT: &str = "/v2/anthropic/loans";
pub(crate) const PREFIX: &str = "ctl_loan_";

/// Only the recipient sees their own matching provider logins.
#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Login {
    Choose { choices: Vec<LoginChoice> },
    Linked { alias: String },
    Unavailable,
    Conflict { alias: String },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LoginChoice {
    pub alias: String,
    pub selection: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Summary {
    pub id: String,
    pub account_id: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub issued_by: String,
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub borrowed_as: Option<String>,
    #[serde(default)]
    pub borrowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Login>,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Offer an alias for use with the recipient’s own Claude login or create a job file
    #[command(
        after_help = "claudectl loans lend work --to teammate@example.com --for 2h\nclaudectl loans lend work --for 2h --out ./work.token\nEnding a loan stops new tokens. Already issued Claude tokens last until their own expiry."
    )]
    Lend {
        /// Server account alias, email name, or unique prefix
        account: String,
        /// Borrower’s enrolled email or user ID. They use their own login without a file
        #[arg(long, value_name = "USER", conflicts_with = "out")]
        to: Option<String>,
        /// Time to allow new tokens (e.g. 30m, 72h, 30d, 2w, unlimited)
        #[arg(long = "for", default_value = "unlimited", value_parser = duration)]
        duration: Lifetime,
        /// Keep the loan until revoked (the default)
        #[arg(long, conflicts_with = "duration")]
        no_expiry: bool,
        /// Write a private file (default ~/.claudectl/server/loans/LOAN_ID.token)
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Use your own Claude login in the same organization for an approved alias
    Link {
        /// Loan ID from claudectl loans list
        id: String,
        /// Exact alias of your own login on the account server
        account: String,
    },
    /// Show your incoming and outgoing loans without credentials
    List {
        /// Print loan metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Revoke or return a loan, leaving the account and other loans intact
    End {
        /// Loan ID shown by claudectl loans list
        id: String,
    },
}

#[derive(Clone, Copy)]
pub struct Lifetime(pub(crate) Option<u64>);

pub(crate) fn duration(input: &str) -> Result<Lifetime, String> {
    let input = input.trim();
    if matches!(input, "unlimited" | "never" | "forever") {
        return Ok(Lifetime(None));
    }
    let seconds = match input
        .strip_suffix('d')
        .map(|n| (n, 86_400))
        .or_else(|| input.strip_suffix('w').map(|n| (n, 604_800)))
    {
        Some((number, unit)) => number
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(unit))
            .ok_or_else(|| format!("invalid duration '{input}'"))?,
        None => crate::exec::parse_duration(input)?.as_secs(),
    };
    if deadline(seconds, super::now()).is_none() {
        return Err("supply a positive duration or use --for unlimited".into());
    }
    Ok(Lifetime(Some(seconds)))
}

/// Keep finite deadlines representable in both stores. Never turn overflow into forever.
pub(crate) fn deadline(seconds: u64, now: i64) -> Option<i64> {
    let ms = i64::try_from(seconds).ok()?.checked_mul(1_000)?;
    let expiry = now.checked_add(ms)?;
    (ms > 0 && expiry < i64::MAX).then_some(expiry)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issued {
    loan: Summary,
    token: Option<String>,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn valid_token(token: &str) -> bool {
    token.strip_prefix(PREFIX).is_some_and(|s| hex(s, 64))
}

pub(crate) fn borrowed_id(account: &str) -> Option<&str> {
    account.strip_prefix("loan-").filter(|id| hex(id, 24))
}

/// These identifiers become filenames in the status cache.
pub(super) fn valid_account_id(id: &str) -> bool {
    hex(id, 64) || borrowed_id(id).is_some()
}

/// A slash separates the lender from their alias only in a server selector.
/// Neither this string nor its components are used as local profile paths.
pub(super) fn selector(name: &str) -> Result<&str> {
    let name = name.trim();
    if let Some((lender, alias)) = name.split_once('/') {
        profile::validate_alias(lender)?;
        profile::validate_alias(alias)?;
        return Ok(name);
    }
    profile::validate_alias(name)
}

fn expiry(ms: Option<i64>) -> String {
    let Some(ms) = ms else { return "never".into() };
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| format!("{ms} ms since Unix epoch"))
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
        (404, "loan_user_unavailable") => anyhow::anyhow!(
            "recipient unavailable. Use an enabled, allowed login that has already connected to this server"
        ),
        (409, "loan_login_changed") => anyhow::anyhow!(
            "this loan or login changed. Check claudectl loans list before trying again"
        ),
        (409, "loan_user_ambiguous") => anyhow::anyhow!(
            "multiple logins match this email. Use --to with the exact user ID from claudectl-server users"
        ),
        (400, "loan_same_user") => anyhow::anyhow!(
            "this login already owns the account. Use another login or omit --to for a job file"
        ),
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

fn prepare_file(paths: &Paths, out: Option<&Path>) -> Result<tempfile::NamedTempFile> {
    let dir = match out {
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
    tempfile::NamedTempFile::new_in(dir).context("cannot create private loan file")
}

fn lend(
    paths: &Paths,
    client: &Client,
    account: &str,
    duration: Lifetime,
    to: Option<&str>,
    out: Option<PathBuf>,
) -> Result<()> {
    let account = client.owned_account(account)?;
    let file = if to.is_none() {
        Some(prepare_file(paths, out.as_deref())?)
    } else {
        None
    };
    let mut request = json!({
        "account_id": account.account_id,
        "identity": account.identity,
        "duration_seconds": duration.0,
    });
    if let Some(to) = to {
        // A pre-link server rejects this unknown field instead of issuing a legacy grant.
        request["own_login"] = json!(true);
        request["to"] = json!(to);
    }
    let Issued { loan, token } = client.post(ENDPOINT, &request).map_err(|error| {
        if error.is::<super::Unavailable>() {
            error.context(
                "could not confirm loan creation. Check claudectl loans list before retrying",
            )
        } else {
            explain(error)
        }
    })?;
    if !hex(&loan.id, 24) {
        bail!("invalid loan ID from account server. Check claudectl loans list");
    }
    let publish = || -> Result<()> {
        if loan.account_id != account.account_id
            || loan.alias != account.alias
            || loan.expires_at.is_some() != duration.0.is_some()
            || loan.expires_at.is_some_and(|at| at <= super::now())
        {
            bail!("invalid or expired loan from account server");
        }
        if let Some(recipient) = to {
            let email = loan.to.as_deref().context("missing recipient")?;
            let alias = loan
                .borrowed_as
                .as_deref()
                .context("missing borrowed name")?;
            if token.is_some()
                || (!recipient.eq_ignore_ascii_case(email)
                    && loan.to_user_id.as_deref() != Some(recipient))
                || alias.split_once('/').map(|(_, name)| name) != Some(&account.alias)
                || selector(alias).is_err()
            {
                bail!("unexpected recipient or borrowed account from server");
            }
            println!(
                "Loan {} for {} to {} expires {}",
                loan.id,
                loan.alias,
                email,
                expiry(loan.expires_at)
            );
            println!(
                "The borrower must link their own Claude login in the same organization with claudectl loans link {} <account>. Then run {}",
                loan.id,
                shell::run_command(alias)
            );
        } else {
            let token = token
                .filter(|t| valid_token(t) && loan.to.is_none())
                .context("invalid loan credential")?;
            let mut file = file.context("missing loan file")?;
            let path =
                out.unwrap_or_else(|| root(paths).join("loans").join(format!("{}.token", loan.id)));
            writeln!(file, "{token}")?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&path).map_err(|error| error.error)?;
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
        }
        Ok(())
    };
    if let Err(error) = publish() {
        return match end(client, &loan.id) {
            Ok(()) => Err(error.context("could not confirm the loan. The server ended it")),
            Err(_) => Err(error.context(format!(
                "could not confirm cancellation. Run claudectl loans end {}",
                loan.id
            ))),
        };
    }
    println!("End with claudectl loans end {}", loan.id);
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
    client.me()?;
    match command {
        Command::Lend {
            account,
            duration,
            to,
            out,
            ..
        } => lend(paths, &client, &account, duration, to.as_deref(), out),
        Command::Link { id, account } => {
            let loans: Vec<Summary> = client.get(ENDPOINT).map_err(explain)?;
            let loan = loans
                .into_iter()
                .find(|l| l.borrowed && l.id == id)
                .context("no incoming loan with that ID. Check claudectl loans list")?;
            let Some(Login::Choose { choices }) = loan.login else {
                bail!("loan already linked or unavailable. Check claudectl loans list");
            };
            let choice = choices.iter().find(|c| c.alias == account).context(
                "choose your own Claude login in the same organization. Check claudectl loans list",
            )?;
            let reply: Value = client
                .post(
                    &format!("{ENDPOINT}/link"),
                    &json!({"id":id, "selection":choice.selection}),
                )
                .map_err(explain)?;
            if reply["id"] != id {
                bail!("unexpected link receipt. Check claudectl loans list");
            }
            let alias = loan.borrowed_as.context("missing approved alias")?;
            println!(
                "Using your {account} login and its quota. Run {}",
                shell::run_command(&alias)
            );
            Ok(())
        }
        Command::List { json } => {
            let loans: Vec<Summary> = client.get(ENDPOINT).map_err(explain)?;
            if json {
                println!("{}", serde_json::to_string(&loans)?);
            } else if loans.is_empty() {
                println!("No active loans.");
            } else {
                let mut table = table(&["Loan", "Account", "From", "To", "Expires", "Your login"]);
                for loan in loans {
                    let login = match loan.login {
                        Some(Login::Linked { alias }) => alias,
                        Some(Login::Conflict { alias }) => {
                            format!("Linked to {alias}. End the conflicting loan before running")
                        }
                        Some(Login::Choose { choices }) if choices.is_empty() => {
                            "Add your own Claude login in the same organization".into()
                        }
                        Some(Login::Choose { choices }) => format!(
                            "Link with claudectl loans link {} <account> ({})",
                            loan.id,
                            choices
                                .iter()
                                .map(|c| c.alias.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        Some(Login::Unavailable) => "Unavailable. End and request again".into(),
                        None if loan.borrowed => "Server upgrade required".into(),
                        None => String::new(),
                    };
                    table.add_row(vec![
                        loan.id,
                        loan.borrowed_as.unwrap_or(loan.alias),
                        loan.from.unwrap_or(loan.issued_by),
                        loan.to.unwrap_or_else(|| "private file".into()),
                        expiry(loan.expires_at),
                        login,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_is_explicit_on_the_wire_and_overflows_are_rejected() {
        assert_eq!(duration("unlimited").unwrap().0, None);
        assert_eq!(duration("25h").unwrap().0, Some(90_000));
        assert_eq!(duration("2w").unwrap().0, Some(1_209_600));
        assert_eq!(deadline(1, i64::MAX - 1001), Some(i64::MAX - 1));
        for (seconds, now) in [(0, 0), (1, i64::MAX - 1000), (1, i64::MAX), (u64::MAX, 0)] {
            assert_eq!(deadline(seconds, now), None);
        }
        let legacy = json!({"id":"e".repeat(24), "alias":"test","issued_by":"mac",
            "account_id":"a".repeat(64), "expires_at":12345});
        let mut summary: Summary = serde_json::from_value(legacy).unwrap();
        assert_eq!(summary.expires_at, Some(12345));
        assert!(!summary.borrowed && summary.to_user_id.is_none());
        summary.expires_at = None;
        assert_eq!(
            serde_json::to_value(summary).unwrap().get("expires_at"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn qualified_names_are_server_only_and_never_cache_paths() {
        let name = "alex/reviewer@example.com";
        assert!(profile::validate_alias(name).is_err());
        assert_eq!(selector(name).unwrap(), name);
        for invalid in [
            "/work",
            "alex/",
            "../work",
            "alex/..",
            "alex/b/c",
            "alex/a\\b",
        ] {
            assert!(selector(invalid).is_err(), "{invalid}");
        }
        assert!(valid_account_id(&"0".repeat(64)));
        let handle = format!("loan-{}", "a".repeat(24));
        assert!(valid_account_id(&handle));
        for invalid in [
            "loan-",
            "loan-../work",
            &format!("{handle}/x"),
            &format!("loan-{}", "x".repeat(24)),
        ] {
            assert!(!valid_account_id(invalid), "{invalid}");
        }
    }
}
