//! All values reaching these templates are display metadata and form fields.
//! In particular, the one-time file never comes through the renderer.
use super::*;
use crate::central::loans::Login;
use crate::server::enrollment;

pub(in crate::server::dashboard) fn section(snapshot: &Snapshot) -> String {
    let owned = snapshot
        .accounts
        .iter()
        .any(|a| borrowed_id(&a.id).is_none());
    let connected = snapshot
        .machines
        .iter()
        .any(|m| !m.revoked && m.id != "shared-service-account");
    let can_lend = owned && connected && snapshot.loans.is_some();
    let lend = if can_lend && !snapshot.show_login_loans {
        r#"<a class="button small" href="/accounts/loans/new">Create job file</a>"#
    } else if can_lend {
        r#"<a class="button small" href="/accounts/loans/new">Lend account</a>"#
    } else {
        ""
    };
    let (count, content) = match &snapshot.loans {
        None => (String::new(), r#"<p class="loan-empty" role="alert">Loans could not load. Refresh before creating a loan.</p>"#.into()),
        Some(loans) => {
            let mut rows = String::new();
            if !loans.is_empty() {
                rows.push_str(r#"<ul class="loan-list">"#);
                for loan in loans {
                    rows += &row(loan, &snapshot.csrf);
                }
                rows.push_str("</ul>");
            }
            let note = if !loans.is_empty() || !connected {
                ""
            } else if !owned && snapshot.show_login_loans {
                "No active loans. Use your own Claude login to link an approved alias."
            } else if !owned {
                "Add your own account to create a job file."
            } else if snapshot.workspace_loans.is_some() {
                "No active loans. Offer an alias directly or choose Manage to open it for requests."
            } else if snapshot.show_login_loans {
                "No active loans. Offer an alias to another user or create a job file."
            } else {
                "No active loans."
            };
            if !note.is_empty() {
                rows += &format!(r#"<p class="loan-empty">{note}</p>"#);
            }
            (format!(r#"<span class="count">{}</span>"#, loans.len()), rows)
        }
    };
    let connect = if connected {
        String::new()
    } else {
        let url = crate::shell::arg(&snapshot.public_url);
        let connect = command(
            "connect-command",
            &format!("claudectl server connect {url} --name laptop"),
        );
        let help = if snapshot.show_login_loans {
            "Connect your machine to run an approved alias or offer one of your own."
        } else {
            "Connect your machine to use your accounts or create a job file."
        };
        format!(
            r#"<div class="loan-empty"><p>{help} Sign in with the same email as this dashboard.</p>{connect}</div>"#
        )
    };
    let directory = workspace_section(snapshot);
    let offers = super::offers::section(snapshot);
    let title = if snapshot.workspace_loans.is_some() {
        "Your loans"
    } else {
        "Loans"
    };
    format!(
        r#"<section class="section loans" id="loans" aria-labelledby="loans-title">
        <div class="section-head"><h2 id="loans-title">{title} {count}</h2>{lend}</div>
        <div class="panel">{connect}{content}</div>
    </section>{offers}{directory}"#
    )
}

fn workspace_section(snapshot: &Snapshot) -> String {
    let Some(list) = &snapshot.workspace_loans else {
        return String::new();
    };
    let (count, content) = match list {
        Err(()) => (String::new(), r#"<p class="loan-empty" role="alert">Workspace loans could not load. Refresh to try again.</p>"#.into()),
        Ok(loans) => {
            let content = if loans.is_empty() {
                r#"<p class="loan-empty">No active workspace loans.</p>"#.to_owned()
            } else {
                let mut rows = String::from(r#"<ul class="loan-list">"#);
                for loan in loans {
                    let (kind, target) = match &loan.borrower {
                        Some(email) => ("Borrower", escape(email)),
                        None => ("Destination", "Job file".to_owned()),
                    };
                    rows += &format!(
                        r#"<li class="loan-row workspace-loan">
                            <div class="loan-account"><span class="loan-note">Account</span><strong translate="no">{}</strong></div>
                            <div class="loan-party"><span class="loan-note">Lender</span><span translate="no">{}</span></div>
                            <div class="loan-party"><span class="loan-note">{kind}</span><span translate="no">{target}</span></div>
                            <div class="loan-term"><span class="loan-note">Expiry</span><span>{}</span></div>
                        </li>"#,
                        escape(&loan.alias), escape(&loan.lender), expiry(loan.expires_at),
                    );
                }
                rows + "</ul>"
            };
            (format!(r#"<span class="count">{}</span>"#, loans.len()), content)
        }
    };
    format!(
        r#"<section class="section loans" id="workspace-loans" aria-labelledby="workspace-loans-title">
            <div class="section-head"><h2 id="workspace-loans-title">Workspace loans {count}</h2>
            <p>Visible to everyone signed in to this workspace</p></div>
            <div class="panel">{content}</div>
        </section>"#
    )
}

fn expiry(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "No expiry".into();
    };
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(at) => format!(
            r#"<time datetime="{}">{}</time>"#,
            at.to_rfc3339(),
            at.format("%b %-d, %Y · %H:%M:%S UTC")
        ),
        None => format!("Unix time {ms} ms"),
    }
}

fn link_control(login: &Login, id: &str, csrf: &str, name: &str) -> String {
    match login {
        Login::Conflict { alias } => format!(
            r#"<p class="loan-hint">Linked to <strong translate="no">{}</strong>. This alias points to more than one login. Return the loan you don’t want before running it.</p>"#, escape(alias)),
        Login::Unavailable =>
            r#"<p class="loan-hint">This approval can no longer be used. Return it and request a new one.</p>"#.into(),
        Login::Linked { alias } => format!(
            r#"<div class="loan-login"><p class="loan-hint">Uses your <strong translate="no">{}</strong> login and quota.</p>{}</div>"#,
            escape(alias), command(&format!("cmd-loan-{id}"), &crate::shell::run_command(name))),
        Login::Choose { choices } if choices.is_empty() =>
            r#"<p class="loan-hint">You need your own Claude login in the same organization. <a href="/accounts/add">Add your login</a> or renew it in Manage.</p>"#.into(),
        Login::Choose { choices } => {
            let mut options = String::new();
            for choice in choices {
                options += &format!(r#"<option value="{}">{}</option>"#,
                    escape(&choice.selection), escape(&choice.alias));
            }
            format!(
                r#"<form class="form loan-login" method="post" action="/accounts/loans/link">
                {}<input type="hidden" name="id" value="{id}">
                <label for="login-{id}">Choose your Claude login for {}</label>
                <select id="login-{id}" name="selection" required>{options}</select>
                <p class="loan-hint">This alias uses your quota. You can link it only once.</p>
                <button class="button small primary" type="submit">Use my login</button></form>"#,
                csrf_field(csrf), escape(name))
        }
    }
}

fn row(loan: &Summary, csrf: &str) -> String {
    let id = escape(&loan.id);
    let (kind, action, name, party, detail) = if loan.borrowed {
        (
            "Borrowed",
            "Return",
            loan.borrowed_as.as_deref().unwrap_or(&loan.alias),
            format!("From {}", escape(loan.from.as_deref().unwrap_or_default())),
            String::new(),
        )
    } else {
        let (kind, party) = match &loan.to {
            Some(to) => ("Lent", format!("To {}", escape(to))),
            None => ("Job file", "Private download".into()),
        };
        (
            kind,
            "Revoke",
            loan.alias.as_str(),
            party,
            format!("Via {}", escape(&loan.issued_by)),
        )
    };
    let run = loan
        .login
        .as_ref()
        .map(|login| link_control(login, &id, csrf, name))
        .unwrap_or_default();
    let recipient = if !loan.borrowed
        && let Some(user) = &loan.to_user_id
    {
        format!(
            r#"<p>User ID <code translate="no">{}</code></p>"#,
            escape(user)
        )
    } else {
        String::new()
    };
    let name = escape(name);
    format!(
        r#"<li class="loan-row" id="loan-{id}">
        <div class="loan-account"><span class="loan-label">{kind}</span><strong translate="no">{name}</strong></div>
        <div class="loan-party"><span translate="no">{party}</span><span class="loan-note" translate="no">{detail}</span></div>
        <div class="loan-term"><span class="loan-note">Expiry</span><span>{expires}</span></div>
        <details class="popover-menu confirm-menu">
            <summary class="button small" aria-label="{action} loan for {name}">{action}</summary>
            <div class="popover confirm-popover">
                <div class="popover-head">{action} the loan for {name}?</div>
                <p class="confirm-copy">This stops new tokens for this loan. Existing tokens work until they expire. Other loans stay active.</p>
                <div class="confirm-actions">
                    <button class="button small ghost" type="button" data-close-details>Cancel</button>
                    <form class="action" method="post" action="/accounts/loans/end">{csrf}
                        <input type="hidden" name="id" value="{id}">
                        <button class="button small danger" type="submit">{action} loan</button>
                    </form>
                </div>
            </div>
        </details>
        <div class="loan-extra">
            <details class="loan-id"><summary>Loan ID <code translate="no">{id}</code></summary>{recipient}<p>End from a terminal with <code translate="no">claudectl loans end {id}</code></p></details>
            {run}
        </div>
    </li>"#,
        expires = expiry(loan.expires_at),
        csrf = csrf_field(csrf),
    )
}

fn connect_first(email: &str) -> String {
    frame(
        email,
        "Connect a machine first",
        r##"<p>Use the <a href="/accounts#connect-command">machine connection command</a> on your computer. A loan ends if you revoke its issuing machine.</p>"##,
    )
}

fn terms(machines: &[String], default_duration: &str) -> String {
    let mut issuers = String::new();
    for machine in machines {
        let machine = escape(machine);
        issuers += &format!(r#"<option value="{machine}">{machine}</option>"#);
    }
    format!(
        r#"<label for="machine">Issuing machine</label>
            <select id="machine" name="machine" required aria-describedby="machine-help">{issuers}</select>
            <p id="machine-help" class="loan-hint">Revoking this machine also ends the loan.</p>
            <label for="duration">Duration</label>
            <input id="duration" name="duration" list="durations" required maxlength="32" autocomplete="off" spellcheck="false" value="{default_duration}" aria-describedby="duration-help">
            <datalist id="durations"><option value="30m"><option value="2h"><option value="1d"><option value="2w"><option value="unlimited"></datalist>
            <p id="duration-help" class="loan-hint">Enter 30m, 2h, 30d or 2w, for example. Unlimited lasts until you end it.</p>
            <button class="button primary" type="submit">Review loan</button>"#
    )
}

pub(in crate::server::dashboard) fn request_page(
    browser: &enrollment::Browser,
    reference: &crate::server::dashboard::offers::RequestRef,
    alias: &str,
    recipient: &str,
    machines: &[String],
) -> String {
    if machines.is_empty() {
        return connect_first(&browser.email);
    }
    frame(
        &browser.email,
        "Lend an account",
        &format!(
            r#"<p><strong translate="no">{}</strong> requested <strong translate="no">{}</strong>. They must link their own Claude login in the same organization. Their usage counts against their own quota.</p>
        <form class="form loan-form" method="post" action="/accounts/loans/review">
            {}<input type="hidden" name="kind" value="login">
            <input type="hidden" name="offer" value="{}">
            <input type="hidden" name="request" value="{}">
            {}
        </form>"#,
            escape(recipient),
            escape(alias),
            csrf_field(&browser.csrf),
            escape(&reference.offer),
            escape(&reference.request),
            terms(machines, "2h")
        ),
    )
}

pub(in crate::server::dashboard) fn lend_page(
    email: &str,
    csrf: &str,
    accounts: &[(String, String, bool)],
    machines: &[String],
    selected: Option<&str>,
    file: bool,
    show_login: bool,
) -> String {
    if accounts.is_empty() {
        return frame(
            email,
            "Lend an account",
            r#"<p>Add an account of your own before lending.</p><a class="button loan-link" href="/accounts/add">Add account</a>"#,
        );
    }
    if machines.is_empty() {
        return connect_first(email);
    }
    let mut options = String::new();
    if selected.is_none() && accounts.len() > 1 {
        options.push_str(r#"<option value="" selected disabled>Choose an account</option>"#);
    }
    for (value, alias, is_selected) in accounts {
        let marker = if *is_selected { " selected" } else { "" };
        options += &format!(
            r#"<option value="{}"{marker}>{}</option>"#,
            escape(value),
            escape(alias)
        );
    }
    let account = selected
        .map(|id| format!("&amp;account={}", escape(id)))
        .unwrap_or_default();
    let (kind, login_mark, file_mark, recipient) = if file || !show_login {
        (
            "file",
            "",
            r#" aria-current="page""#,
            r#"<p class="loan-hint">Download a private file for one job. Anyone who can read it can use the account.</p>"#,
        )
    } else {
        (
            "login",
            r#" aria-current="page""#,
            "",
            r#"<label for="to">Company email or user ID</label>
            <input id="to" name="to" required autocomplete="off" spellcheck="false" maxlength="320" placeholder="other@example.com" aria-describedby="to-help">
            <p id="to-help" class="loan-hint">Enter the borrower’s email or user ID. They must have signed in to this server and will use their own connected machines.</p>"#,
        )
    };
    let destination = if show_login {
        format!(
            r#"<p>Another login gets an alias that requires its own Claude login in the same organization. Only a private job file uses your credentials.</p>
        <nav class="loan-type" aria-label="Lend to">
            <a href="/accounts/loans/new?kind=login{account}"{login_mark}>Another login</a>
            <a href="/accounts/loans/new?kind=file{account}"{file_mark}>Job file</a>
        </nav>"#
        )
    } else {
        "<p>Create a private file for one job. You keep access to the account.</p>".to_owned()
    };
    frame(
        email,
        if show_login {
            "Lend an account"
        } else {
            "Create a job file"
        },
        &format!(
            r#"{destination}
        <form class="form loan-form" method="post" action="/accounts/loans/review">
            {csrf}<input type="hidden" name="kind" value="{kind}">
            {recipient}
            <label for="account">Account</label><select id="account" name="account" required>{options}</select>
            {terms}
        </form>"#,
            csrf = csrf_field(csrf),
            terms = terms(machines, "unlimited")
        ),
    )
}

pub(in crate::server::dashboard) fn review_loan(
    browser: &enrollment::Browser,
    workspace_visible: bool,
    id: &str,
    alias: &str,
    machine: &str,
    recipient: Option<(&str, &str)>,
    duration: Option<&str>,
) -> String {
    let (target, note, submit) = match recipient {
        Some((email, user)) => (
            format!(
                r#"{}<small>User ID <code>{}</code></small>"#,
                escape(email),
                escape(user)
            ),
            "The borrower must link their own Claude login in the same organization. Your credentials, usage and quota stay private. You can revoke the alias at any time.",
            "Lend account",
        ),
        None => (
            "Private job file".into(),
            "Anyone with this file can use the account. Save it in a private folder outside your repository. Run <code>chmod 600 path/to/file.token</code> with the downloaded file’s path before using it. You can download it only once.",
            "Create and download file",
        ),
    };
    let visibility = if workspace_visible {
        r#"<p class="loan-hint">Everyone signed in to the workspace can see the account alias, lender, recipient or job, and expiry. Only you can download a job file.</p>"#
    } else {
        ""
    };
    frame(
        &browser.email,
        "Review loan",
        &format!(
            r##"
        <dl class="loan-review">
            <dt>Account</dt><dd translate="no">{alias}</dd>
            <dt>Recipient</dt><dd translate="no">{target}</dd>
            <dt>Machine</dt><dd translate="no">{machine}</dd>
            <dt>Duration</dt><dd>{duration}</dd>
        </dl>
        <p>{note}</p>
        {visibility}
        <p class="loan-hint">Ending a loan stops new tokens. Existing tokens work until they expire.</p>
        <form class="form loan-form" method="post" action="/accounts/loans/create"{download}>
            {csrf}<input type="hidden" name="id" value="{id}">
            <button class="button primary" type="submit">{submit}</button>
            {download_status}
        </form>
        <a class="back-link loan-link" href="/accounts#loans">View active loans</a>"##,
            alias = escape(alias),
            download = if recipient.is_none() {
                " data-loan-download"
            } else {
                ""
            },
            download_status = if recipient.is_none() {
                r#"<p role="status" hidden>Check your downloads. If the file is missing, check active loans and revoke this loan before trying again.</p>"#
            } else {
                ""
            },
            machine = escape(machine),
            duration = duration.map(escape).unwrap_or_else(|| "No expiry".into()),
            csrf = csrf_field(&browser.csrf),
            id = escape(id)
        ),
    )
}
