# Claude accounts on a company account server

A company server holds Claude refresh credentials. Each enrolled machine receives
only access tokens. Claude-only users install `claudectl` and Claude Code; they do
not need Codex or an OpenAI account. The server is the `claudectl-server` binary in
this repository, built with `--features server`. Operators can admit individual emails with
`--allow-user` or verified members of one SSO workspace.
[Staging](account-server-runbook.md#workspace-loans) enables workspace loans
for verified `sawmills.ai` members. Named loans require the borrower's own
Claude login in the same provider organization.

## Commands

```sh
claudectl server connect https://accounts.example.com --name laptop
claudectl server accounts
claudectl server login work
claudectl server run work --claude /absolute/path/to/claude
claudectl server run work -- --resume SESSION_ID
claudectl server status work
claudectl server status work --cached
claudectl server qualify --claude /absolute/path/to/claude
claudectl server devices
claudectl server migrate --all --exclusive-owner
claudectl server migrate --abort work
claudectl server revoke MACHINE_ID
claudectl server remove work
claudectl server disconnect
```

`accounts`, `status` and `devices` print tables; add `--json` for the raw JSON.
`claudectl status` (without `server`) shows local and server accounts in one table.

<a id="personal-loans"></a>

### Account loans

A named loan approves a time-limited or revocable alias, such as `alex/work`.
The borrower explicitly links a different Claude account they already control
in the same provider organization. The server checks the organization and
account IDs verified at Claude sign-in. Matching company email domains alone
are insufficient. The borrower uses their own credentials, usage data and
provider limits. Approval grants neither a new seat nor the owner's quota.

A separate **Job file** option is for the owner's unattended jobs.

Both users must be enabled. The operator can list both emails explicitly, or
[enable lending for one verified workspace](account-server-runbook.md#workspace-loans).
Direct loans last until ended unless you set a duration.

#### Manage loans in the dashboard

Sign in to `/accounts` and choose **Lend account** under **Loans** or **Your loans**. To start with a
specific account, choose **Manage → Lend account** on its row.

1. Choose **Another login** and enter the borrower's company email or user ID.
   Ask them to sign in to this server first. For a job, choose **Job file**.
2. Choose one of your accounts and a connected issuing machine. Revoking that
   machine invalidates every loan issued through it. Keep `unlimited` or enter a
   duration such as `2h` or `30d`.
3. Choose **Review loan** and check the recipient, account, machine and duration.
   Confirm within five minutes. Creating, linking, revoking and returning loans require
   a company sign-in within the last ten minutes. If asked to sign in again,
   return to **Loans** to restart the action.
4. For another login, the recipient opens **Your loans** (or **Loans**),
   chooses an eligible login and selects **Use my login**. If none appears,
   add or renew a Claude login in the same organization. Only the recipient
   sees their login choices. A link is permanent for this loan. To change it,
   end the loan and request a new one.
5. For a job, select **Create and download file**. Save the file in a private
   directory outside source control. Browsers may give downloads wider
   permissions than the CLI accepts. Run `chmod 600 path/to/file.token` with the
   actual path, then follow [the job instructions](#lend-to-a-job-with-a-private-file).
   The file is available only once. If the download fails, check **Loans** and
   revoke the undelivered loan before creating another.

**Loans** shows the same active grants as `claudectl loans list`. Check the ID
when several loans cover the same account. Choose **Revoke** as the lender or
**Return** as the borrower and confirm. A linked alias appears in **Accounts**
with the linked login's cached usage. Automatic selection and the dashboard
capacity count include the underlying login only once.

Turning off workspace lending suspends workspace grants. Both participants
can still find each ID under **Loans** or in `claudectl loans list` and end it.
Suspended grants show as `unavailable`. They cannot issue tokens or appear in
the account catalog or workspace directory.

#### Request an account from a workspace member

When workspace loans are enabled, **Open for requests** shows only the accounts
owners choose to list. Direct lending works without listing an account.

1. The owner chooses **Manage → Open for requests** on one account. Everyone
   in the workspace sees the alias and owner's email.
2. The borrower selects **Request access**. The request is visible to the owner
   and requester. The borrower can withdraw it until approval. Each offer
   holds up to 64 requests, including replies that borrowers have yet to dismiss.
   At capacity, a new request replaces the oldest withdrawn or dismissed entry.
   If all 64 are active, a borrower must withdraw a request or dismiss a reply first.
3. The owner selects **Lend account** next to that request, chooses an issuing
   machine and duration (initially `2h`), then selects **Review loan**. Check the
   account and exact borrower before confirming **Lend account**. The owner
   can also decline the request.
4. The borrower opens **Your loans**, chooses a matching login and clicks
   **Use my login**. This makes the alias available on their enrolled machines.
   If needed, use the connection command on that page and sign in as the same user.
5. **Last request approved** stays visible after the loan ends. Check **Your
   loans** for current access. Choose **Dismiss reply** to request again.
   Closing the offer or dismissing a reply leaves existing loans in place.
   To end access, use **Revoke** or **Return** on the loan.

**Workspace loans** shows active account aliases, lender and borrower emails
(or **Job file**) and expiry to everyone in that workspace. This includes direct
loans between members. The directory gives viewers no additional account access.
A loan to an address outside the workspace stays out of the directory.

#### Lend to another user from the CLI

Connect each user once in their own environment. The owner runs

```sh
claudectl loans lend work --to teammate@example.com --for 2h
claudectl loans list
```

Use an exact company email or a company user ID from `claudectl-server users`.
The server matches email without regard to case. If several identities use the
same email, specify the ID. Each grant is bound to that identity. The command
prints the approved name. For example, if the owner is `alex@example.com`
and the recipient already has a login called `team` in that Claude organization,
the recipient runs

```sh
claudectl loans list
claudectl loans link LOAN_ID team
claudectl server accounts
claudectl status alex/work
claudectl run alex/work
claudectl use alex/work
```

Use the exact login name and ID from the list. The alias is available only
after linking. Only explicitly naming an alias selects it. If several loans
for the same alias point to the same login, it appears once. If they point
to different logins, return the conflicting loans before running the alias.
Use the underlying login for management actions. Shared service credentials
do not inherit aliases. Named loans never issue a credential file.

#### Set an expiry or end a loan

```sh
claudectl loans lend work --to teammate@example.com --for 30d
claudectl loans list --json
claudectl loans end LOAN_ID
```

Omit `--for`, use `--no-expiry`, or pass `--for unlimited` for a loan that
continues until ended. The table shows `never` and JSON reports `"expires_at": null`.
Timed loans accept a positive number of seconds, minutes, hours, days or weeks
(`90s`, `30m`, `72h`, `30d`, `2w`). There is no 24-hour cap. Existing timed loans
keep their original deadline. Loan duration does not change provider usage limits.

Either enrolled login can list and end its loans. In JSON, `borrowed: true` marks
an incoming loan. Its `login.state` is `choose`, `linked`, `conflict` or
`unavailable`. Only an active linked alias appears in the catalog.
`claudectl server loans` accepts the same commands. If a creation
response is lost, check `claudectl loans list` before retrying.

The server checks both logins, the issuing machine and the original account before
issuing tokens. Revoking the issuing machine or removing the original account
invalidates the loan. Removing the linked login disables the alias. Recreating
either account under the same name does not reconnect it. Disabling a login
blocks access while it is disabled.

**Expiry and revocation stop new issuance through the loan.** The borrower retains their own login. They cannot recall an already
issued Claude access token or terminate a running job. Stop the job separately for an
immediate cutoff.

#### Lend to a job with a private file

```sh
claudectl loans lend work --for 2h
```

Without `--to`, `lend` writes a new mode-0600 file at
`~/.claudectl/server/loans/<id>.token`. Use `--out PATH` to choose a new file in
an existing private directory. An existing file or symlink is never overwritten.
Only the file contains the credential. This loan also lasts until revoked if you
omit `--for`. Discard the file when finished.

For another machine you control, deliver the file through your secret store and set
its permissions to 0600. Use the HTTPS origin printed by `lend` and the path on that
machine. Anyone who can read the file can use the loan. Keep it outside source control
and logs.

```sh
CLAUDECTL_SERVER_URL=https://accounts.example.com \
CLAUDECTL_LOAN_FILE="$HOME/.secrets/work.token" \
  claudectl run work -- --print 'Review my changes.'
```

With both variables set, `claudectl status` and `claudectl server accounts` show only
the selected account. The job needs no saved connection. A missing, invalid, expired
or revoked credential fails closed. Unset `CLAUDECTL_SERVICE_TOKEN` first. The usual
service checks require fresh included capacity with extra usage off. The job can
read usage and obtain access tokens, including after natural token expiry. It cannot
force a refresh, manage devices or accounts, redeem resets or issue more loans.
Use a separate job environment if your home directory also holds other credentials.

### Shared credential for unattended jobs

An administrator can issue one shared machine credential for an existing enabled
company user. Find its ID with `claudectl-server users`, then run:

```sh
claudectl-server service-account issue COMPANY_USER_ID \
  --database-url DATABASE_URL --key-file KEY_FILE --allow-user COMPANY_EMAIL
```

Pass the same `--allow-user` list as `serve` (repeat the flag for more addresses).
Issuance requires both an enabled company user and an email allowed by that list,
using the same case-insensitive rule as `/v1/me`. A refusal prints no credential
and leaves the current shared credential valid.

The command prints the credential once to stdout after the write commits. Deliver
it directly to the job's secret store; do not send it to logs. The server stores
only its hash. Repeating the command rotates the single shared credential: the
old one is refused on every replica, and other enrolled machines keep working.
For file storage, use `--state STATE` instead of `--database-url` and stop the
file-mode server during administration, as its ordinary store lock requires.

Inject `CLAUDECTL_SERVICE_TOKEN` and the nonsecret `CLAUDECTL_SERVER_URL` (an HTTPS
origin) into the job. With those variables set, no `server connect`, saved profile,
machine file or human login is needed:

```sh
claudectl run -- --print 'Perform the scheduled task.'
claudectl run work -- --print 'Perform the scheduled task.'
claudectl status --json
```

The unnamed run prefers eligible accounts below 80% five-hour use, then uses
the existing weekly order. If all eligible accounts are at or above 80%, it keeps
the full eligible pool and weekly order. Its start log reports each candidate's
five-hour and weekly use and the choice reason. Both forms require current
included capacity, with extra usage explicitly off, before executing any Claude
build. Missing configuration, rejected credentials, stale usage and unavailable
capacity refuse the job; they never fall back to a human machine credential.
Service status requires a live connection, so omit `--cached`. One-shot `--print`
runs keep the existing rule: no renewal or failover replay after the child starts.

This is an ordinary machine bearer, shared by trusted jobs, with the same account
authority as that machine, including machine revocation, account removal and
`refresh-access`. The environment remains visible to Claude and its
tools; keep task code trusted and never echo the credential. This adds no pools,
leases, scopes, billing permission or automatic reset redemption.
`server disconnect` refuses in service mode so it cannot delete a human machine's
saved connection. Unset both service variables before disconnecting that machine.

The server's existing usage read requests optional limit-reset offers using the
Claude Code CLI `User-Agent` required by the provider's offer gate. When present,
`claudectl status` (including `--details` and `--json`) and the `/accounts` dashboard
show the remaining count, affected limits (including Fable weekly grants and
`gives_back_weekly` notes) and expiry. Paused offers, future starts
and offers that cannot currently be used are labeled. Empty offers are hidden;
unknown expiry is labeled, and old observations remain marked as old data. The
dashboard uses cached usage and makes no additional provider request. These are
read-only hints by default: use `/limit-reset` in Claude Code or Settings > Usage on
claude.ai to apply a reset. The browser dashboard Apply reset action is an explicit
staging opt-in (`CLAUDECTL_CENTRAL_BROWSER_RESETS=1`). It requires a recent company
sign-in, the dashboard session and form token, and the exact configured Origin. It
enables for a fresh usable offer (an exhausted window including Fable or an explicit
provider anytime grant) and keeps the provider request ID sealed in
the account record so a timeout retry reuses it. The provider call is outside the
store transaction, and the action writes an `account_reset` audit row without tokens.

Mixed server versions are unsupported during this rollout. Enable the browser action only
after every staging replica runs this release and the image rollout and replica readiness
check are complete. Do not apply a reset during the roughly one-minute rollout. Verify the
synthetic timeout replay on the new image before any live staging use.

On the first successful usage poll for each account in a server process, the
`limit_reset_offers` log records only `present` (the provider returned an offer
block), `eligible`, bounded `ineligible_reason` (such as `surface` or `cli_version`),
and `count` (remaining unexpired resets), without account or
grant identifiers. Optional offer metadata can be absent or malformed without
failing the ordinary usage read.

`connect` opens company SSO; `--no-browser` prints the URL for another browser.
`login` opens Claude sign-in, but the server exchanges the authorization code and
retains the refresh grant. `renew` performs sign-in again for an existing alias and
refuses a different Claude account or organization. If identity verification fails
after token exchange, the server retains the acquired response. The failure shows
`complete-login ID --resume`, which retries verification without exchanging the
code again. An uncertain exchange with no retained response requires a new login.

`migrate --all --exclusive-owner` moves every saved account on this machine in one run;
without `--exclusive-owner` it refuses and fences nothing. It first refuses
the whole run while any Claude process runs (with or without `--exclusive-owner`),
when the host's Claude build is not qualified, or when the server is unreachable;
then nothing is fenced. Expired inactive profiles are refreshed locally before their
fence. Inactive accounts migrate first. The host's live login migrates last, from its
Keychain grant. claudectl never deletes the live login: `security(1)` cannot delete
conditionally and Claude Code takes no lock, so a delete could erase a newer login.
After the server verifies the rotation, the live login holds a retired grant; the row
reads `migrated (log out the live login)` and the command prints the step to run:
`claude auth logout`, then `claudectl server run <alias>`. If the live login changed
since the fence, the row says so and nothing is touched. A server outage or 5xx stops the
run; other accounts continue past a per-account refusal. The summary shows one row per
account (`migrated`, `already`, `refused:…`, `unrotated`, `superseded`, `gone`,
`lost-reply`, `failed:fenced`, `not-attempted`) with the next command; the exit code is
1 unless every row is `migrated` or `already`. A rerun resumes fenced accounts through the
receipt lookup.

`migrate --abort ALIAS` first asks the server to cancel the migration ID. The server
records the cancel under the alias lock (a cancelled tombstone when nothing arrived yet),
so a delayed import with that ID is rejected (`409 migration_cancelled`). Only after the
server confirms the cancel does abort restore the local grant, into the profile only. Abort
never writes the live login, so a login made after any check is never replaced; for a live
migration the profile gets the fenced live grant, and abort prints `claudectl use <alias>`
to make it live again. `claudectl remove` refuses a profile with an open fence, so abort
always has its profile directory. Once the admission committed, the cancel is refused
(`409 migration_admitted`) and abort reports the state; for a superseded or deleted server
account it drops the fence without keeping a copy.

The company user, provider, account UUID, organization UUID, and monotonically
increasing generation are checked before replacing the session credential. Only
this Claude binary hash is built in, with synthetic evidence for the host-config launch model:

| Platform    | Claude version | SHA-256                                                            |
| ----------- | -------------- | ------------------------------------------------------------------ |
| Linux ARM64 | 2.1.280        | `92f2b4fd05d0bdcf7b9a0d4e0ecef4a1e4b368b290cd8fd07cff9a50013f45a2` |

For human machine credentials, `server run` copies the build before any server call.
Service jobs authenticate and check included capacity first. The launcher hashes
the single copy; that same copy is checked, recorded and run. A build that is not built in or qualified is
checked on first use: `server run` prints `qualifying Claude build <digest> (first use,
about 15 s)`, and only on a pass does it ask the server for a token. One check runs at a
time per machine (`~/.claudectl/server/qualify.lock`); another launch waits up to 90 s and
prints `waiting for qualification (pid N)`. One check is limited to 75 s. A failed check
is recorded in `qualify-failures.json` (same key as a pass; a damaged file refuses), and
launches of that build are refused for one hour without a new check.
`claudectl server qualify --claude PATH` always runs the check and clears a failure on a
pass. The check runs the full-launcher check `supervised_host_config` from
`experiments/settings-renewal/supervised.py` against a private snapshot of the build:
a fake API and a host login in the HOME, one Bash tool call on server token A, then a
`--resume` relaunch on server token B. The host token must never be sent and the host files
must not change. Only on a pass is the hash recorded, with the check name, in
`~/.claudectl/server/qualified-host-config-builds.json`. Builds qualified by the earlier
renewal check (in `qualified-builds.json`, before the host-config model) are not
qualified for this client: run `server qualify` again after the upgrade. Older clients keep
reading the old file, so both versions work on one machine during the upgrade. A damaged list refuses every build. It needs `python3` (and
`unshare` on Linux, Homebrew OpenSSL on macOS). Claude 2.1.280 on Linux ARM64 on the devbox
passed on 2026-10-07. The operator procedure is in [the runbook](account-server-runbook.md).

## Plain `claude` through the server (shim)

`claudectl shim install --account work` writes `~/.local/claudectl/bin/claude`
(without `--account`, the account is `amir@sawmills.ai` for now). That
small sh script runs `claudectl server run work --claude <real Claude> -- <your args>`,
so plain `claude` in a terminal, a script, or a lane uses the server account. Put the
directory first on PATH; install prints the line and never edits shell files:

```sh
claudectl shim install --account work
export PATH="$HOME/.local/claudectl/bin:$PATH"
claudectl shim status
```

- Install records the real Claude (the first `claude` on PATH that is not a shim, or
  `--claude`) as found, so the native installer's `~/.local/bin/claude` link keeps
  following updates. It records claudectl the same way. Run install again to change the
  account.
- By default, `run`, `server run` and `server qualify` skip claudectl shims on `PATH`
  and look for a native build behind the dotfiles wrapper. They refuse an explicit
  `--claude <shim>` or a shim-only `PATH` before contacting the server.
- `CLAUDECTL_SHIM=off claude ...` runs the real Claude. `-v`, `--version`, `-h`,
  `--help`, `update`, `doctor`, and `install` as the first argument also run it directly,
  without a server token.
- `server run` sets `CLAUDECTL_SERVER_RUN` in its Claude to its session directory and
  records the SHA-256 of the token it hands out there. A nested `server run` (a `claude`
  started inside that session) accepts the inherited `CLAUDE_CODE_OAUTH_TOKEN` only when
  the marker names a session under `~/.claudectl/server/sessions`, that session still
  holds its lease, and the digest matches. Any other inherited credential is refused, so
  a hand-set marker cannot pass a hand-set token. The shim passes the environment
  through unchanged on that path. Its direct branches (`CLAUDECTL_SHIM=off` and the
  token-free first arguments) drop the session's token and marker when the marker is
  set, so a direct Claude never runs on the server account.
- Install refuses an account that is not on the server, a real Claude that is a shim,
  and an existing `claude` file in the directory that it did not write. `claudectl shim
uninstall` removes only its own file.

## Session behavior

`claudectl server run <alias> -- <claude args>` keeps the host Claude config: the same
`~/.claude` (or the inherited default) with its conversations, skills, hooks, memory and
folder trust, so `--resume <session>` finds a conversation started on the host login. The
child receives only the server access token, in `CLAUDE_CODE_OAUTH_TOKEN`; credential and
routing overrides (`ANTHROPIC_API_KEY` and the like) are removed from its environment, and
the client never holds a refresh token. Existing project and managed credential overrides
are refused at startup. Explicit `--settings <JSON-or-file>` values are checked with the
same rules, then merged in argument order into the private session settings file. Objects
merge recursively, later non-hook values win, and hook arrays append to claudectl's hooks.
Claude receives exactly one `--settings`; unreadable files or invalid JSON stop the launch.
`--setting-sources` and `--bare` remain refused.

This merge checks JSON syntax, credential/routing isolation and hook-array structure; it
is not a full Claude settings-schema validator. On Claude 2.1.302, a schema error such as
`"model": 5` makes the whole merged file inactive, including the generated supervision
hooks. Token renewal and account failover then lack their hook events. Supply settings
valid for the installed Claude version and fix its startup warnings before using the
session. The valid A2A settings `crossSessionInbound: "accept"` and
`isolatePeerMachines: true` retain the hooks. No native validation subprocess is added.

The synthetic check `experiments/settings-renewal/host-config.py` (Claude 2.1.280, Linux)
shows, with a host login present in the config dir: the server token is used, the host token
is never sent, nothing calls a refresh or other POST endpoint, and the host credentials file
and the host identity in `.claude.json` stay byte-identical. It also shows that Claude does
not reload a changed token inside a running process (a `--settings` file, a host-managed
credentials file and the process environment all behave the same), while a new process with
`--resume <session>` continues the same session.

Token lifetime is therefore the session limit. A provider refresh revokes the access token
issued before it, and every `server run` of an account shares that token. The Engine returns
the current Ready, unexpired grant for ordinary acquisitions, including older callers that
omit `observe`. It no longer rotates an ordinary grant inside the former five-minute margin.
An expired grant or pending migration still follows the existing leased refresh and
verification path. Supplying the exact current `previous_revision` still forces rotation;
a stale revision returns the available unexpired successor.

A new child can start near token expiry. The session's own authentication failure starts
authentication recovery. Expiry alone follows renewal. Both require restart admission
and a usable replacement token.
Same-account renewal and authentication recovery resume the last admitted live conversation,
including a later in-app `/resume`. The original `--resume <UUID>` or `--session-id <UUID>`
does not override that current conversation. Recovery also follows a newer conversation
observed in the final hook drain while the child stops. An explicit launch UUID still makes
a failed renewal resume stop instead of creating a different session; authentication recovery also
stops on a failed resume. Resume search terms and fork sources are not bound launch IDs.
Supervisors that bind conversation IDs must verify and adopt the replacement child's live
ID; a launch UUID is not a permanent conversation binding.
This does not guarantee continuous authentication while the provider or server is unavailable.
`claudectl server refresh-access` deliberately rotates the shared grant, so existing child
snapshots can be rejected until restart is permitted. The historical `margin` rotation
metric label remains exported at zero for compatibility; explicit force, migration and
expiry retain their existing reason labels.

An ordinary renewal is eligible only within five minutes of the held token's expiry.
A new token revision alone does not request a restart or start its deadline.
The deadline clock starts in that five-minute margin. Reaching expiry does not reset
the clock or change the restart cause. Eligible renewal uses observed quiet when possible.
Until a usable successor is
obtained, the server is observed at most thirty seconds apart, including during work.
Entering authentication recovery or detecting expiry revalidates a cached successor. A fresh
authentication failure cannot use a candidate checked before that failure. Before
signaling, reobserve any candidate retained through a long workload or hold wait.
Ordinary usage-limit failover requires ten minutes of quiet. Usage-limit failover has no forced deadline.
Before their deadline, authentication recovery and renewal respect workload blockers.
Renewal also waits for quiet. Authentication recovery skips the quiet window and the
post-cron cooldown. The cooldown still applies to renewal after its deadline. Explicit production holds prevent every restart
until hold end. A missing normal exit-intent marker means no exit is pending. A known
intent publication, read or parse failure is unknown lifecycle evidence and prevents both
forced signaling and relaunch. It records one recovery failure while the uncertainty persists.

Forced restarts can discard a running turn, background task or draft input. An explicit
session exit or SIGTERM to the wrapper ends supervision. Before a replacement runs,
the wrapper registers its process group so it can receive a stop. Resumption requires
a recorded session ID. If the replacement token expires while Claude saves, the wrapper
requests the current token for the same account. It retries failed observations every
thirty seconds. There is no hourly cap on authentication recovery or eligible deadline renewals.

**Residual race:** command hooks cannot acknowledge that all input sources are closed and
every submitted prompt is safe to hand over. Hooks publish pending intent before reading
input. A prompt not yet represented by a hook, peer message, scheduled job or task
can arrive after the final sample but before SIGTERM. Sampling can also miss brief activity.
Quiet is a heuristic, not all-input closure. No prompts are collected, stored or replayed.

`server run` registers Claude hooks for `SessionStart`, `UserPromptSubmit`, `Stop`,
`StopFailure`, `SessionEnd` and the `idle_prompt` notification. They record only the event,
session ID and time in `<session dir>/events`. A separate private file keeps the current
transcript location and session ID, without copying transcript contents. Workload evidence still distinguishes running
turns, background tasks and holds, but a clear workload sample is not input-admission proof.
Interactive hc launches with incomplete HerdR hook variables use these events to report
Claude status to the foreground native terminal.
The monitor checks each session every five seconds. Ordinary deferrals warn five minutes
before expiry. Expiry follows renewal; only that session's own authentication failure
starts auth recovery. Both wait for workload admission until their configured maximum
wait. Renewal and ordinary usage-limit failover honor the post-cron cooldown. A failed hook or unreadable event
log keeps ordinary admission closed; monitoring continues so the known session can still
recover after its deadline. A missing session
ID emits one failed-recovery notice until evidence changes.

The wrapper sends SIGTERM to its owned Claude child and gives it twenty seconds to save.
If it has not exited, the wrapper sends SIGKILL, confirms descendant cleanup, then resumes
the conversation with the replacement token. Blocking hook/admission locks cannot stop a
forced restart. Installing a new CLI does not upgrade a running wrapper.

Automatic restarts use the model ID of the last main-conversation assistant turn in the
current transcript, including after an in-session `/model` switch. Synthetic error rows and
sidechain turns do not select the model. If no assistant model is available, the original
launch `--model` is retained; if neither exists, no model flag is added. The recorded model
ID takes precedence over launch aliases or variants such as `opusplan` and `[1m]`.
This applies to authentication recovery, renewal, account failover and Operator cron recovery.
If a permitted resume fails before starting its conversation, the fresh-session fallback
keeps that same selected model.

Automatic resumes omit the original positional launch prompt. The first launch and a
permitted fresh-session fallback keep it.

For a Fleet Operator, `HERDR_TAB_ID` selects the matching `operator_tab` in
`~/Code/.fleet/*/operator.md`. Only lines that start with `operator_tab:` name an owner.
Repeated values count as one owner; two different values make a populated card ambiguous.
Inline fields and quoted body references do not count. Each card's `cron_prompts` entries
(a prompt file and five schedule fields, separated by semicolons) are the source of truth,
even when the resumed session's CronList is empty. Cards without saved jobs do not
participate in discovery. When one tab
owns several populated cards, their jobs are merged: the same resolved prompt file and
schedule is restored once, with its ID recorded on every owning card. Different schedules
for the same file across cards skip recovery with a conflict reason; a single card can
still schedule one file at several times. The renewal or failover prompt names every
participating card, file and schedule, asks Claude to read
each prompt verbatim, keep matching recurring jobs and their IDs, preserve other session
jobs, create only missing jobs once, run CronList again, and update
each card's `cron_ids` and `claude_session_file`. claudectl reads that final inventory from the
resumed session transcript, matched to its tool call and recovery prompt. Once the final
CronList readback confirms every saved job is present, recovery may run the card's check
prompt once. An optional `cron_check_prompt:` field identifies a saved check prompt file,
using the same path and quoting rules as `cron_prompts`. It must match exactly one saved
file/schedule pair on that card; it never adds a job. Without that marker, the first entry
is eligible only when its filename stem is `check`, `cron-check`, or starts with
`cron-check-`. An unrecognized first job is not treated as a check. Its `check:` command's
`--name` identifies `~/.local/state/fleet/op-check-<name>.json`. The check is eligible
when its saved schedule has a fire after that file's mtime and at or before recovery.
The schedule uses the host's local clock. Free-form card cadence notes do not change it.
The prompt names the check, checkpoint, and last missed fire. It requires another mtime
read immediately before running and skips the check if the checkpoint is unavailable,
in the future, or at or after that fire. An unavailable checkpoint,
ambiguous check selection/name or invalid schedule leaves cron restoration active and names the unavailable
check evidence in the prompt. Deep dives, watches, sweeps and all other saved prompts
remain forbidden during recovery; shared checks are requested only once. After recovery,
a renewal stops; a failover
continues the previous request. Each completed recovery writes one result per session to
`~/.claudectl/server/cron-recovery.jsonl`. A complete final inventory logs
`crons intact: N jobs`, where N counts saved jobs, including any restored jobs.
Missing jobs log `missing cron: <file> (<schedule>)`.
Absent or unreadable evidence logs an explicit unverified notice.
After a correlated synchronous REPL result, a later direct CronList can verify
recovery. An asynchronous dispatch acknowledgment keeps the REPL pending. The
verifier skips virtual tool records. A transcript with dispatch acknowledgments
and virtual calls alone produces the notice
`cron recovery unverified: verifier cannot read Code Mode`.
Results stay outside the live terminal. The log contains no saved prompt contents.
Recovery preserves option values, including multi-value `--add-dir` and `--allowedTools`.
After restoring crons and any eligible check, failover continues from the conversation
history without copying the original launch prompt. Renewal stops there.
Verification matches the generated text using a digest held in memory.
Extra copies of saved jobs prevent a verified result; unrelated jobs are preserved and are
outside the saved-job count.
The transcript read is limited to 8 MiB after the previous recorded position. An ambiguous
card, an unreadable saved prompt, a malformed entry, or a recovery-arm failure prints
`cron recovery skipped: <reason>` and falls back to the ordinary resume arguments.
Recovery after this session's authentication failure omits the original task and the legacy
cron catch-up note. Its matching saved-card recovery uses the same check-only exception.
With no matching card, renewals and failovers may send their usual note if the initial
launch had no prompt and the argument shape permits it. First launches and manual resumes
do not use this recovery. Optional cron recovery
never aborts a restart. Cards with no saved crons follow the same rules. Unreadable unrelated cards produce a
discovery warning and do not stop ordinary renewal. Saved paths support absolute paths,
paths relative to the card, `~/`, `$HOME/`, and `${HOME}/`; other variables and `~user`
are refused with an explicit unsupported-path error.
If an authentication recovery cannot resume its named conversation, it reports an error
and stops. It never substitutes a new conversation. Unbound renewals and account failovers
retain the existing `No conversation found` fallback to a fresh session without the
cron-restoration prompt. That failed resume reports unverified recovery; restore its jobs
from the card in the fresh session.

This remains a best-effort workaround for Claude Code's resume behavior, with these limits:

- Arbitrary session jobs without a saved Operator card remain unverified. This recovery
  verifies only the saved definitions, schedules and final inventory, not actual fires.
- Matching listed jobs keep their IDs. Claude Code can leave a listed job silent after
  resume; keeping its definition does not prove the scheduler still fires it.
- Missed fires are not replayed. Exact jitter and missed one-shot jobs remain outside this slice.
- A missing job gets a new ID, which can shift its fire time. Claude Code delays each recurring fire by an offset it
  derives from the job ID, and a re-created job gets a new ID, so the same cron expression can
  fire at a different minute ([how late a recurring task runs](https://code.claude.com/docs/en/scheduled-tasks#how-late-a-recurring-task-runs)).
  A watchdog that looks for a silent job must use the re-created job's timing, not the old
  job's fire times.
- Recovery: run `CronList` in the tab and create a missing job again by hand. Fleet Operators
  keep their own watchdog for a silent cron.
- The defect belongs to Claude Code; an upstream report waits on the owner's decision. Remove
  the note once Claude Code fires restored jobs reliably.

Authentication recovery requires an unresolved authentication failure in that session and
preserves the same conversation and account. Expiry alone follows the renewal path;
a newer shared revision never marks another session as auth-failed. A successful Stop or
a change of conversation clears the session's failure. When the server
still holds the rejected revision, claudectl replaces that exact revision through the
existing fenced refresh. A usable successor can have a shorter lifetime than the rejected
token's recorded expiry. Authentication error details are normalized to the known
`authentication_failed` event; raw error text is never retained. A later successful Stop
clears a transient failure observed during a pending token read.

Ordinary admission checks foreground turns, background tasks, production markers, pending
hooks and explicit holds. Running turns can delay authentication recovery and renewal for up to ten minutes
from their own restart request. Only renewal also waits for quiet.
Set `CLAUDECTL_RESTART_MAX_WAIT_SECS` on the wrapper to change that maximum. Repeated
failures and new prompts do not reset it. After the deadline, ordinary workload checks
can be overridden; explicit production holds remain a veto until hold end.

Renewal, including forced renewal, and ordinary usage-limit failover also wait
at least two minutes after the current session's latest observed cron fire. Set
`CLAUDECTL_RESTART_CRON_COOLDOWN_SECS` to change this cooldown. A new fire extends it,
even past the forced-restart deadline. The gate reads `schedule_wakeup`, `loop_wakeup`
and `turnOrigin: scheduled` user-turn metadata from Claude's hook-linked transcript,
without retaining prompts. This protects observed fires; it cannot see a queued fire
that Claude has not recorded yet. Missing scheduler metadata cannot establish a fire.
Both settings accept nonnegative integer seconds (zero disables that wait); missing or
invalid values use the defaults. Skips are logged as `running_turn`, `quiet_window`,
`auth_not_failed` or `cron_cooldown`, with the latest cron time in activity diagnostics.

The task check reads live descendants' stdout/stderr: a Claude task
file under `<tmp>/claude-<uid>/.../tasks/*.output` holds admission. MCP/LSP servers and
`caffeinate` without task-output descriptors do not add a workload blocker.

A failed `rate_limit` turn can skip the ten-minute idle and observed-quiet waits and
the post-cron cooldown when current server usage shows a full overall, Fable, Opus, or
Sonnet weekly window with a future reset. The server can confirm this from its cache
before the next provider poll. The proof expires at the earliest known future reset
among the full weekly windows, or at the next poll if it comes first. This exception
belongs to the same session and failed turn. A new prompt, completed turn, or session invalidates it.
Foreground work, background tasks, production markers, pending hooks, explicit holds
and terminal-input quiet checks still block failover. Five-hour limits require an
observation at or after the failure and retain the quiet waits. The monitor rechecks weekly
proof during target-account reads and the final signal checks.

A lost login also moves a session when failover is on. All of these must hold: the held
token expired or the session reported an authentication failure, the token endpoint
answers `account_unavailable_or_login_required`, and the account list or usage confirms
that the account is not ready. The token endpoint must give that answer twice in a row;
any other answer starts the count over. A usage error of `account_unverified` never
confirms a lost login. The move skips the quiet window and post-cron
cooldown. Running turns, background tasks, production markers, pending hooks, exit intent
and explicit holds still block it, and it has no forced deadline. While blocked, a
move attempt reads neither the account list nor usage. It shares the failover
budget of three moves in one hour. Timeouts, lost
connections and other server errors keep the same-account retry. When no account has
room, `session.json` and the exit message name `login_required` and each rejected
account. The session keeps observing its account, so `claudectl renew <account>` still
recovers it. With `--no-failover`, that renewal is the only recovery. After the move, the
session continues its previous request only if that turn failed. An idle session gets the
same cron note as a renewal.

After admission opens, `restart_pending` retains expiry attention while a token read,
restart budget or account choice still prevents a restart. Gate eligibility does not clear
that alert. During the window the status reason is `quiet_window`; damaged or missing evidence is
`evidence_unknown`. No failover reservation or restart budget is consumed while blocked.
Hooks publish pending intent before reading input or waiting for either admission lock, so a waiting hook
blocks the final workload check. The signal path checks again before waiting on hook locks
and before publishing `renewal=renewing`, then samples workload once more before SIGTERM.
These locks and samples do not close all input sources. Any explicit child exit ends `server run` with
that child's exit code. A `-p`/`--print` run is never automatically restarted either.
`session.json` records the alias, account, held `expires_at`, pid and renewal state without
the token. The run's deferred status identifies warnings and blocked sessions for Operators.

### Production Holds and Deferred Restarts

Inside a server-run child, hold a production step explicitly:

```sh
claudectl hold start --reason "SAW-12345 production migration"
# Complete or abort the step, including its cleanup, before ending the hold.
claudectl hold end
```

The command uses the inherited `CLAUDECTL_SERVER_RUN` identity. One hold belongs to one run;
starting a different reason while a hold exists fails. Check the command's exit status before
starting the production step. Lane skill/runbook adoption is a separate rollout.
An explicit hold blocks every restart until it is ended, even after token expiry or an
authentication failure. When a hold blocks dead-token recovery or an overdue renewal,
claudectl writes at most one `restart_blocked_by_hold` event per ten minutes naming the
run and hold reason. Ending the hold removes that veto. Other restart checks still apply.

When the lane exports `HERDR_TAB_ID` (or `HERDR_PANE_ID`), the monitor consumes that lane's
`[starting]`/`STARTING NOW` and matching `[done]`/`DONE` markers from the optional goal file
(`LANE_GOAL_FILE` or `SAW_GOAL_FILE`) and fleet voice outboxes. Outbox markers are checked
even when no goal file is configured. A usable tab ID takes precedence; a blank or unusable
`HERDR_TAB_ID` falls back to a usable `HERDR_PANE_ID`. Lane IDs use ASCII letters,
digits, `:`, `_`, `-`, and internal `/` or `.` qualifiers; other internal punctuation or
Unicode makes an ID unusable. Supplied IDs that cannot identify a lane report unknown
evidence. A standalone session with neither ID and no goal file skips lane outboxes. An open marker defers admission even when Claude has no local task-output child. Missing or unreadable marker evidence is reported as
`evidence_unknown` and keeps admission closed. Restoring clear workload evidence starts a
new admission check. Renewal and five-hour-limit failover also start a new quiet window. It does
not provide input-admission proof. Explicit holds remain the preferred production boundary.

Marker history is tracked independently in each source. The ticket and full step label
identify a step without case distinctions; use distinct labels for different operations and repeat the full label
in DONE. Put changing timestamps before the ticket so they do not alter that identity.
Append DONE to the same file that contains START; a DONE in another file cannot prove
which start it completes.

A previously observed source that disappears stays unknown until restored. Replacing or
truncating a source while it has an open step also stays unknown across repeated samples.
Restore the trusted history and append its completion to recover automatic admission.
If that history cannot be restored, end and relaunch only after the work and cleanup finish.
The wrapper retains only source paths, lengths, hashes and open state, never the source text.

An older running wrapper cannot enforce a hold. The command checks the wrapper's recorded
gate capability and refuses the start if it is absent; installing a new CLI alone does not
upgrade a wrapper that is already running.

Holds stay in `~/.claudectl/server/holds/<run-id>.json`, outside temporary session cleanup.
A hold whose owner exits remains recorded and reports attention. Hold files never clear
by age or token expiry, and forced recovery never overrides them.
After the wrapper exits, explicitly clear its recorded hold with
`claudectl hold end --run <run-id>` after the production step and its cleanup are complete.

`claudectl status` and the inherited status line show ordinary deferral reasons.
`status --json` includes their run, stage and deferred counter. Ordinary workload deferrals
delay auth recovery until its configured deadline. Explicit holds remain until hold end; unknown SessionEnd intent
remains a lifecycle veto until it is known.

`~/.claudectl/server/restart-decisions.jsonl` retains the existing `restart_deferred`
events and adds `restart_forced`, `recovery_failed`, `restart_blocked_by_hold` and
`restart_skipped`. A changed skip reason at the same deferral stage adds a
`restart_skipped` row without increasing the deferred counter. The counter names are
`claudectl_restart_forced_total` and `claudectl_recovery_failed_total`; each actual event
adds one. Labels contain only bounded cause, reason and stage values. Run and session IDs
are log fields, as are the blocked hold's run and reason. Routed notices carry `route: voice_inbox`; claudectl sends no message itself.
After ten consecutive failures, only every tenth failure is routed. Intervening
`recovery_metric` rows keep their counter increment with a null route. A successful Stop
resets the consecutive failure count. The fleet owns journal collection and Voice routing;
these host metrics are separate from the remote account server's `/metrics` endpoint.

#### Restart Persistence Recovery

Each decision writes its journal row first and then `restart-status.json`. If either write
fails (for example `ENOSPC`), the gate fails closed: ordinary admission stays closed and the
status reports `blocked`, `evidence_unknown` and `attention_required: true` when it can be
written. Forced restarts keep their precedence. A journal append that failed is uncertain, so
it is never retried and never counted: its transition counts as recorded and
`restart_deferred_total` does not grow. While the gate is closed, each check first rewrites
the error status. Only when that write succeeds does it append one
`restart_journal_recovered` row (counter `claudectl_restart_journal_recovered_total`, label
`uncertain_event`: `restart_deferred`, `restart_skipped` or `none`). The row records
`failed_at` and `uncertain_event`. Every journal row starts on a new line, also after a short
append left a partial line. If the marker row was written but its sync failed, later checks
retry the sync on that handle only while its device and inode still match the active journal.
When the active path was replaced, the marker is appended and synced on the active file before
the latch clears. A successful row reopens the gate, and the same check publishes the live
decision. A check that only observes account evidence restores the last decision's status.
While storage stays full, the check adds no journal rows. A failed write restarts the quiet
window, so after recovery a failover needs a new full quiet window. The gate stays closed while
the session directory has no valid run identity.

Release drill. The deterministic drill runs the real binary against a synthetic server
and Claude on Linux, from the release tag:

```sh
cargo test --locked --features server --test central_renew_test restart_gate_recovers
```

Live drill on an installed wrapper (macOS or Linux). Pick a run that you can leave idle.
Making `restart-status.json` a directory makes the status write fail; `chmod` alone does not,
because claudectl restores the session directory mode to `0700`:

```sh
RUN=run-XXXXXX   # from: claudectl status --cached --json | jq -r '.sessions[].run'
DIR=~/.claudectl/server/sessions/$RUN
mv "$DIR/restart-status.json" "$DIR/restart-status.json.drill" && mkdir "$DIR/restart-status.json"
# Send one prompt to that session so the gate makes a new decision, then:
claudectl status --cached --json | jq --arg r "$RUN" '.sessions[] | select(.run == $r) | {reason, stage, attention_required}'
# expect evidence_unknown / blocked / true
rmdir "$DIR/restart-status.json" && rm "$DIR/restart-status.json.drill"
sleep 10
claudectl status --cached --json | jq --arg r "$RUN" '.sessions[] | select(.run == $r) | {reason, stage, attention_required}'
# expect the live reason with attention_required false, without restarting the wrapper
jq -cR --arg r "$RUN" 'fromjson? | select(.run == $r and .event == "restart_journal_recovered")' ~/.claudectl/server/restart-decisions.jsonl
# expect exactly one row with uncertain_event null
```

Pending failovers retain a durable `restart_deferred` row when their failure time,
reason or stage changes, even if an earlier renewal already recorded the same stage.
Repeated polls of the same decision add no row. The row and current status include an
`activity` object with `idle_since`, `limit_failed_at`, `quiet_since`, `terminal_input_at`
and `last_cron_fire_at`.
These timestamps use Unix milliseconds; unavailable values are null. The journal keeps
this evidence after the temporary run directory is removed.

Records contain no tokens, raw provider errors or prompt contents. The journal is private
and refuses symlinks. Diagnostic write failures do not prevent a forced recovery. Ordinary
admission still closes on unavailable diagnostic evidence.
Monitor records include `held_revision`, `cached_revision` and `current_revision`.
The cached value is the candidate before the latest read; current is the last observed
server revision. Deferred records store held expiry as `expires_at`; forced and failed
recovery records use `held_expires_at`. These records also include auth-failure time and
the decision's child pid. Relaunch failures retain that decision context.
Unknown revision context is null. These are log fields, never metric labels or token values.

This is not an OS sandbox. Tools inherit the access token environment and can
access files available to the same OS user. The Mac experiment's fake `security`
command and OS sandbox are **test fixtures only**. They are never installed by the
launcher. Managed policy changes during a session and native Keychain ACL behavior
remain acceptance gaps; a startup scan does not prove lifetime policy isolation.
The same holds for the host user settings and the project settings of the cwd: the child
loads them like any host Claude session, and Claude applies settings changes while it runs.
An edit made after the startup check (for example `env.ANTHROPIC_BASE_URL` or
`apiKeyHelper` in `.claude/settings.json`) can route the server token, exactly as it would
route the host login token in a normal session. Run server sessions only in folders you
trust as much as your host login.

Conversations that a `server run` before this model stored in
`~/.claudectl/server/conversations/<account_id>` are not migrated. To resume one, copy its
`<project>/<session>.jsonl` into `~/.claude/projects/<project>/`; otherwise delete the
directory.

While Claude runs, the client refreshes usage about every five minutes in a background
worker, including one-shot runs and pending recovery. Safe observing reads continue during work at most thirty seconds apart until a usable
replacement is cached; recovery and long waits require a fresh observation before use.
The monitor evaluates restart admission every five seconds. A restart still needs a usable
replacement token. Renewal requires the real five-minute expiry margin, and failover keeps
its observed-quiet policy. On server outage, the running token works until provider expiry
or rejection, and recovery errors are counted.
Revocation stops new acquisitions; it cannot revoke an access token already delivered.

`status --cached` and `statusline ACCOUNT_ID` read local files only. Native Claude
status-line fields remain available, but the wrapper does not overwrite a user's
existing status-line configuration. The server caches usage for up to five minutes,
polls at least one second apart, and shares 429 cooldowns across accounts.

## Migration

Migration is separate from `use`; local switching remains network-free.

1. Inventory **every** grant holder: saved aliases, active Keychain/file state,
   other machines, custom configs, old binaries, running sessions, jobs and backups.
2. Stop other owners and retire their copies. An uncertain inventory is not an
   exclusive-owner declaration. The current command refuses active profiles,
   shared live grants, unreadable ownership state and duplicate saved identities.
3. Run `claudectl server migrate ALIAS --exclusive-owner` only when that declaration
   is true. The access token must still be usable; the client never refreshes it.
   After admission the server refreshes once. Refresh tokens are single use, so
   the refresh makes every copy left elsewhere stale.
4. If interrupted, repeat the same command against the same server/company user.
   It retrieves the receipt before retrying admission.

The client persists a fence outside the profile, then moves credentials out of the
normal profile path before contacting the server. The server authenticates the
access token, stores the grant encrypted and returns a durable receipt. Only after
that receipt is saved does the client delete its retained refresh copy. A failed or
uncertain transfer stays fenced. Profile removal, another alias, and ordinary local
login/save cannot restore the migrated grant. Fences retain account metadata and
one-way token digests, never usable tokens after retirement.

The client cannot stop unknown old binaries or erase external backup copies. Do not
restore a copied refresh grant to undo a migration. Recover on the server through
verification or identity-pinned login renewal.

## Running the server

```sh
cargo build --release --features server --bin claudectl-server
# PostgreSQL, several replicas with an explicit user allowlist:
DATABASE_URL='postgres://migrator@db/claudectl?sslmode=require' claudectl-server migrate
DATABASE_URL='postgres://claudectl@db/claudectl?sslmode=require' claudectl-server serve \
  --key-file /keys/vault-key --listen 0.0.0.0:8787 --public-url https://claudectl.example.com \
  --sso-config /configuration/sso.json \
  --allow-user person@example.com
# One machine, file store:
claudectl-server setup --state /data/state --key-file /keys/vault-key --if-absent
claudectl-server serve --state /data/state --key-file /keys/vault-key --public-url http://127.0.0.1:8787/ --allow-user person@example.com
# Operator commands take --database-url (or DATABASE_URL) or --state, plus --key-file:
claudectl-server users --key-file /keys/vault-key
claudectl-server revoke --key-file /keys/vault-key --machine MACHINE_ID
claudectl-server audit --key-file /keys/vault-key
```

- **Storage.** PostgreSQL for several replicas, or one sealed file for one process.
  The server seals grants, offer listings and audit events with AES-256-GCM before
  storage. Request IDs, participants, timestamps and statuses are typed metadata.
  A lost vault key loses every grant.
- **Schema.** Only `migrate` changes the schema. The staging Argo CD app runs it as a PreSync
  Job with the migrator role. [Schema 4](account-server-runbook.md#upgrade-to-schema-4)
  adds verified workspace membership and offer requests. It keeps `min_reader` at 3.
  `serve` refuses a schema older than it needs, or one that needs a newer server.
- **Server upgrades and rollback.** Upgrade all replicas before issuing named
  loans. Older servers can reject entire loan lists containing `user:own:<id>`
  approvals. Before reverting a digest, block new named loans, drain or invalidate
  pending dashboard reviews, and end incompatible approvals on a compatible server.
  Check the target's schema support in the [rollback runbook](account-server-runbook.md#rollback).
- **One refresh owner.** Each account has a database lease (120 s, epoch-fenced). Only its
  holder refreshes, and every write a refresh makes checks the lease. Another replica waits
  up to 35 s for the new token and then answers 503 `refresh_in_progress`; machines retry.
  A provider response is kept before it is parsed, so a stop never forces a replay.
- **Access.** A machine needs an enrolled token and an enabled company user
  admitted by email or by verified workspace membership. If the recorded SSO issuer
  or hosted domain is missing or changes, users need a fresh verified sign-in or
  an explicit `--allow-user` entry. A fresh sign-in under a changed issuer creates
  a new subject ID: existing machines and loans stay with the prior ID, and only
  an explicit allow entry keeps that prior identity admitted.
  Manual enrollment and shared service accounts still require explicit emails.
  A network listener needs an HTTPS origin and company SSO. With
  the Google issuer, the signed `hd` claim must match `allowed_hosted_domains` (default:
  `allowed_domains`), and `email_verified` must be true. Users key on issuer and subject.
  Enrollment state lives in the store and is consumed once, so any replica can serve it.
- **Refresh.** The server refreshes when a machine reports the current revision as rejected,
  a pending migration needs rotation, or the grant has expired. Ordinary acquisitions keep
  a Ready, unexpired grant even near expiry. A fresh usage read refreshes only an expired
  token of a Ready account (that token is dead for every holder). It never refreshes an
  unexpired grant, so an idle account does not report `login_required` while its refresh
  grant is good. If that refresh fails, or its audit row cannot be stored, the read fails.
  When the provider refreshes a token but its identity check fails, token requests and usage
  reads report `account_unverified` until a later token request verifies it or it expires.
  A cached usage read never contacts the provider.
- **Revoke.** `server revoke` stops a machine, also during a refresh in progress.
  `server remove` deletes the account, its grant, and every pending login or admission for
  its alias in one step; later token requests get HTTP 410, and work that started before the
  delete cannot recreate it. Neither recalls an access token already delivered, so the
  exposure after a revoke is at most one access-token lifetime.
- **Shutdown.** On SIGTERM readiness fails, new connections stop, and in-flight refreshes
  and verifications finish and persist before the process exits (grace period 120 s).
- **Audit.** Every migrate, issue, refresh, revoke, finished login (`login`), and finished
  login renewal (`renew`) writes one line to stderr and one
  sealed row to the store: operation, machine, account digest, result, and for a refresh
  whether the provider rotated the refresh token. No line holds a token. A login retry that
  returns the kept receipt writes one more `login` or `renew` line with `reason: retry`, so a
  first line lost to an audit failure is recovered.
  When a dashboard Claude sign-in fails, stderr identifies the step as
  `dashboard_login_start` or `dashboard_login_complete`. The `reason` field
  identifies the failure, and the dashboard shows how to recover.
  Dashboard actions (`account_remove`, `machine_revoke`, `account_reset`, `loan_create`,
  `loan_link`, `loan_end`) and every Google sign-in that the
  provider answered (`dashboard_sign_in`, `enroll_sign_in`) also write one line, with the
  person as `actor` (`dashboard:<email>` or `enrollment:<email>`; a refusal names the person
  only once the email is a verified company email, as for `user_not_allowed`) and, for a refused
  sign-in, the bounded `reason` (`sso_denied`, `company_identity_required`,
  `user_not_allowed`, `user_unavailable`, or `persistence_failed` when the user row could not
  be written). A bad or expired sign-in state, another browser's callback, or a provider
  that cannot be reached (`sso_unavailable`) is not audited (metric and log only). An audit write
  failure fails the operation. Loan creation commits with its audit event.
  A return or revocation can still succeed if the primary audit insert fails.
  In that case PostgreSQL saves the sealed event alongside the cutoff and
  `claudectl-server audit` includes it in the log.
- **Metrics.** `/metrics` accepts scrapes without a bearer and exports
  `claudectl_server_failed_requests_total{reason}` and
  `claudectl_server_last_failure_timestamp_seconds{reason}`. The staging overlay in
  `deploy/k8s` alerts on both through the existing alert routing. Account and machine
  routes still require their existing authentication. Omit `--metrics-token-file`
  when starting the server. The legacy option remains accepted for compatibility
  and reads the supplied file, but does not protect `/metrics`.
  [PR #118](https://github.com/Sawmills/claudectl/pull/118) removes the old staging
  metrics-file and scrape-authorization wiring. Operator rollout and per-replica
  scrape readback remain separate gates. Existing SSM parameter deletion needs
  separate approval; this documentation change does not deploy an image or change
  network exposure.

## Validation history

The account server is in production use. The reports below record earlier
experiments and their limits; they are historical evidence, not release gates.

The executable experiments are in [experiments/settings-renewal](../experiments/settings-renewal).
They use synthetic tokens and block external networking and real credential reads.
The Linux and Mac lifecycle matrices cover proactive replacement, 401 retry,
delayed replacement, outage and recovery, missing or malformed settings, and
terminal continuity. The full launcher checks also renew access during an
eight-second Bash operation, observe the successor on the next model request,
prove the tool ran once, and check credential cleanup. Mac also covers a
late-appearing conflicting Keychain credential. Delayed replacement is a simulated
rejection; these settings tokens contain no expiry metadata, so this experiment
does not establish real OAuth lifetime.

An early live check on one inactive Team account returned a successful inference
through the access-only client. The [reduced live report](../experiments/settings-renewal/live-access-result.json)
records that result. It does not establish billing behavior, credential rotation,
or SSO deployment readiness. For current deployment and operations procedures, use
the [server runbook](account-server-runbook.md).
