use super::{Snapshot, csrf_field, date, escape};
use crate::server::dashboard::offers::{Card, Control, Role, Status};

fn form(
    action: &str,
    target: &str,
    csrf: &str,
    field: Option<(&str, &str)>,
    label: &str,
) -> String {
    let extra = field.map_or_else(String::new, |(name, value)| {
        format!(
            r#"<input type="hidden" name="{name}" value="{}">"#,
            escape(value)
        )
    });
    let class = if matches!(action, "open" | "request") {
        "primary"
    } else {
        "ghost"
    };
    format!(
        r#"<form class="action" method="post" action="/accounts/offers">{}
            <input type="hidden" name="action" value="{action}">
            <input type="hidden" name="target" value="{}">{extra}
            <button class="button small {class}" type="submit">{label}</button>
        </form>"#,
        csrf_field(csrf),
        escape(target)
    )
}

pub(super) fn manage(control: Option<Control>, account: &str, csrf: &str) -> String {
    let Some(control) = control else {
        return String::new();
    };
    let (description, action) = match control {
        Control::Open(version) => (
            "Everyone in your workspace will see your email and this account alias. Requests go to your dashboard. Opening an offer gives nobody access to your account.",
            form(
                "open",
                account,
                csrf,
                Some(("version", &version)),
                "Open for requests",
            ),
        ),
        Control::Close(id) => (
            r##"Listed in <a href="/accounts#offers">Open for requests</a>. Closing removes the offer and its requests. Existing loans are unaffected."##,
            form("close", &id, csrf, None, "Close offer"),
        ),
        Control::Unavailable => (
            "Offer status could not load. Refresh this page to try again.",
            String::new(),
        ),
    };
    format!(
        r#"<div class="action-block offer-control"><h2>Workspace offer</h2><p>{description}</p>{action}</div>"#
    )
}

fn card(offer: &Card, csrf: &str) -> String {
    let mut inbox = String::new();
    let (status, actions) = match &offer.role {
        Role::Member(None) => (
            String::new(),
            form("request", &offer.id, csrf, None, "Request access"),
        ),
        Role::Member(Some(request)) => {
            let (state, button) = match request.status {
                Status::Pending => ("Requested", "Withdraw"),
                Status::Approved => ("Last request approved", "Dismiss reply"),
                Status::Handled => ("Previously handled", "Dismiss reply"),
                Status::Declined => ("Declined", "Dismiss reply"),
            };
            (
                state.to_owned(),
                form(
                    "withdraw",
                    &offer.id,
                    csrf,
                    Some(("request", &request.id)),
                    button,
                ),
            )
        }
        Role::Owner(requests) => {
            if !requests.is_empty() {
                inbox.push_str(r#"<div class="offer-inbox"><p class="loan-hint">Choose a machine and duration, then review the loan before granting access.</p>"#);
                for (email, request) in requests {
                    inbox += &format!(
                        r#"<div class="offer-request">
                            <div class="loan-party"><strong translate="no">{}</strong><span class="loan-note">Requested {}</span></div>
                            <div class="row-actions"><a class="button small primary" href="/accounts/loans/new?offer={}&amp;request={}">Lend account</a>{}</div>
                        </div>"#,
                        escape(email),
                        date(request.created),
                        escape(&offer.id),
                        escape(&request.id),
                        form(
                            "decline",
                            &offer.id,
                            csrf,
                            Some(("request", &request.id)),
                            "Decline"
                        )
                    );
                }
                inbox.push_str("</div>");
            }
            let status = match requests.len() {
                0 => "No pending requests".into(),
                1 => "1 pending request".into(),
                n => format!("{n} pending requests"),
            };
            (
                status,
                format!(
                    r#"<details class="offer-close"><summary class="button small ghost">Close offer</summary>
                <p>Remove this offer and clear its requests?</p>{}</details>"#,
                    form("close", &offer.id, csrf, None, "Confirm close")
                ),
            )
        }
    };
    format!(
        r#"<li class="loan-row workspace-offer">
            <div class="loan-account"><span class="loan-label">Account</span><strong translate="no">{}</strong></div>
            <div class="loan-party"><span class="loan-note">Owner</span><span translate="no">{}</span></div>
            <span class="offer-status">{status}</span>
            <div class="offer-actions">{actions}</div>{inbox}
        </li>"#,
        escape(&offer.alias),
        escape(&offer.email)
    )
}

pub(super) fn section(snapshot: &Snapshot) -> String {
    if snapshot.workspace_loans.is_none() {
        return String::new();
    }
    let (count, body) = match &snapshot.offers {
        Err(()) => (
            String::new(),
            r#"<p class="loan-empty" role="alert">Offers could not load. Refresh to try again.</p>"#.into(),
        ),
        Ok(offers) => {
            let body = if offers.is_empty() {
                r#"<p class="loan-empty">No open offers. To list an account you own, choose <strong>Manage → Open for requests</strong>.</p>"#.to_owned()
            } else {
                let rows: String = offers.iter().map(|o| card(o, &snapshot.csrf)).collect();
                format!(r#"<ul class="loan-list">{rows}</ul>"#)
            };
            (format!(r#"<span class="count">{}</span>"#, offers.len()), body)
        }
    };
    format!(
        r##"<section class="section loans" id="offers" aria-labelledby="offers-title">
            <div class="section-head"><h2 id="offers-title">Open for requests {count}</h2>
                <p>Each alias uses your own Claude login and quota in the same organization. See <a href="#loans">Your loans</a> for current access.</p></div>
            <div class="panel">{body}</div>
        </section>"##
    )
}
