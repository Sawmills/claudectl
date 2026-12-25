//! All values reaching these templates are display metadata and form fields.
//! In particular, the one-time file never comes through the renderer.
use super::*;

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
    let lend = if can_lend {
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
            let note = if !owned {
                "Add your own account to start lending."
            } else if !connected {
                "Connect a machine with <code>claudectl server connect</code> to lend an account."
            } else if loans.is_empty() {
                "No active loans. Lend one account to another login you control or to a job."
            } else {
                ""
            };
            if !note.is_empty() {
                rows += &format!(r#"<p class="loan-empty">{note}</p>"#);
            }
            (format!(r#"<span class="count">{}</span>"#, loans.len()), rows)
        }
    };
    format!(
        r#"<section class="section loans" id="loans" aria-labelledby="loans-title">
        <div class="section-head"><h2 id="loans-title">Loans {count}</h2>{lend}</div>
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
    let run = if loan.borrowed {
        command(&format!("cmd-loan-{id}"), &crate::shell::run_command(name))
    } else {
        String::new()
    };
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

pub(in crate::server::dashboard) fn lend_page(
    email: &str,
    csrf: &str,
    accounts: &[(String, String, bool)],
    machines: &[String],
    selected: Option<&str>,
    file: bool,
) -> String {
    if accounts.is_empty() {
        return frame(
            email,
            "Lend an account",
            r#"<p>Add an account of your own before lending.</p><a class="button loan-link" href="/accounts/add">Add account</a>"#,
        );
    }
    if machines.is_empty() {
        return frame(
            email,
            "Connect a machine first",
            r#"<p>Run <code>claudectl server connect</code> on a machine you control. A loan ends if you revoke its issuing machine.</p>"#,
        );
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
    let mut issuers = String::new();
    for machine in machines {
        let machine = escape(machine);
        issuers += &format!(r#"<option value="{machine}">{machine}</option>"#);
    }
    let account = selected
        .map(|id| format!("&amp;account={}", escape(id)))
        .unwrap_or_default();
    let (kind, login_mark, file_mark, recipient) = if file {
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
            <p id="to-help" class="loan-hint">Use another enabled login you control on this server. It will use its own connected machines.</p>"#,
        )
    };
    frame(
        email,
        "Lend an account",
        &format!(
            r#"
        <p>You keep access. The borrower can run Claude and read usage for this account.</p>
        <nav class="loan-type" aria-label="Lend to">
            <a href="/accounts/loans/new?kind=login{account}"{login_mark}>Another login</a>
            <a href="/accounts/loans/new?kind=file{account}"{file_mark}>Job file</a>
        </nav>
        <form class="form loan-form" method="post" action="/accounts/loans/review">
            {csrf}<input type="hidden" name="kind" value="{kind}">
            {recipient}
            <label for="account">Account</label><select id="account" name="account" required>{options}</select>
            <label for="machine">Issuing machine</label>
            <select id="machine" name="machine" required aria-describedby="machine-help">{issuers}</select>
            <p id="machine-help" class="loan-hint">Revoking this machine also ends the loan.</p>
            <label for="duration">Duration</label>
            <input id="duration" name="duration" list="durations" required maxlength="32" autocomplete="off" spellcheck="false" value="unlimited" aria-describedby="duration-help">
            <datalist id="durations"><option value="30m"><option value="2h"><option value="1d"><option value="2w"><option value="unlimited"></datalist>
            <p id="duration-help" class="loan-hint">Enter 30m, 2h, 30d or 2w, for example. Unlimited lasts until you end it.</p>
            <button class="button primary" type="submit">Review loan</button>
        </form>"#,
            csrf = csrf_field(csrf)
        ),
    )
}

pub(in crate::server::dashboard) fn review_loan(
    email: &str,
    csrf: &str,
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
            "This login can run Claude and read this account’s usage. You can revoke the loan at any time.",
            "Lend account",
        ),
        None => (
            "Private job file".into(),
            "Anyone with this file can use the account. Save it in a private folder outside your repository. Run <code>chmod 600 path/to/file.token</code> with the downloaded file’s path before using it. You can download it only once.",
            "Create and download file",
        ),
    };
    frame(
        email,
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
            csrf = csrf_field(csrf),
            id = escape(id)
        ),
    )
}
