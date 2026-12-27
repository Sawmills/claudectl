# claudectl account server: staging runbook

Staging admits verified members of the `sawmills.ai` Google Workspace and keeps
the original explicit `--allow-user` entry (SAW-12454).
The [deployment](../deploy/k8s/base/deployment.yaml) enables workspace loans.
Members can see active loan aliases, participants, job file labels and expiry.
Each owner decides which accounts to list under **Open for requests**.

See [Account loans](account-server.md#account-loans) for the dashboard and
CLI steps. For a named loan, the borrower links their own Claude login and
uses their own quota.

## Workspace loans

To check staging without creating a loan, sign in to `/accounts` with a verified
company login. Look for **Workspace loans** and **Open for requests**. An empty
offer list is normal. On an account you own, **Manage** shows **Workspace offer**.
Opening an offer publishes your email and the account alias to the workspace.

To restrict access to two people, pass `--allow-user EMAIL` once for each
person on every replica and omit both workspace flags. They can lend directly
without enabling a directory.

To allow lending throughout one workspace, upgrade every replica first and configure `serve`
consistently. Add `--allow-workspace-domain example.com --show-workspace-loans`
to the existing command with `--sso-config`, using your exact workspace domain.
Keep the existing storage, key, listener and public URL options.

- `--allow-workspace-domain` admits verified SSO users in exactly one domain.
  The SSO config must restrict both `allowed_domains` and `allowed_hosted_domains`
  to that domain. Google defaults the hosted domain list to `allowed_domains`.
  Sign-in requires a verified email and a matching signed `hd` claim. The server
  records the SSO issuer and hosted domain together. After an issuer change,
  even for the same domain, users must sign in again. Users without current
  verification need `--allow-user`, as do manual users and shared service credentials.
- `--show-workspace-loans` enables members to lend to one another, publish
  offers and request accounts. **It also exposes active loan metadata** to
  signed-in members, including account aliases, participants' emails, job file
  labels and expiry. Membership alone gives no access to another user's account.
- A workspace loan requires the same enabled workspace on every use. Turning
  the feature off suspends those grants. Both participants can still find the
  ID in `claudectl loans list` or **Loans** and end the unavailable grant.
  Suspended grants disappear from the account catalog and workspace directory.
  Re-enabling lending can restore unexpired loans. End grants explicitly for a
  permanent cutoff. Loans made between two explicitly allowed logins continue
  to require both individual permissions.
- For a named loan, each participant needs their own provider account in
  the same Claude organization. The borrower uses their own quota. Approval
  alone cannot provide a seat or access to another user's credentials.
- Verify with two company logins and a short approval. Confirm that approval
  alone adds no alias to the recipient's `claudectl server accounts`. Choose
  **Use my login** under **Your loans** and confirm that the alias and the
  borrower's own login show the same provider identity. Return the loan and
  verify that only the alias disappears. Approval writes `request_approved`
  and `loan_create` together. Linking writes `loan_link` atomically with the
  selected login. Listing, requesting, declining and closing never link a login.

## Components

| Part                            | Where                                                                                                                             |
| ------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Server image `claudectl-server` | ECR `767398060436.dkr.ecr.us-east-1.amazonaws.com/claudectl-server`, built by `.github/workflows/server-image.yml` on `main`      |
| Kubernetes manifests            | `deploy/k8s` (base + `overlays/staging`), namespace `claudectl`                                                                   |
| Argo CD application             | Sawmills/argocd-deploy `plat/ue1-staging/argocd/claudectl-application.yaml`                                                       |
| Database `claudectl`            | staging quota-manager RDS, Sawmills/infra component `rds/claudectl`                                                               |
| Database secrets                | `claudectl-postgres` (runtime), `claudectl-migrator-postgres` (schema owner), infra `eks/claudectl-db-secret`                     |
| App secrets                     | SSM `/app/claudectl/vault-key`, `/app/claudectl/oidc-client-secret`                                                               |
| Sign-in                         | Google Workspace OAuth client (Internal, Web application), redirect `https://claudectl.ue1.staging.plat.sm-svc.com/auth/callback` |
| Endpoint                        | `https://claudectl.ue1.staging.plat.sm-svc.com` (internal ALB, Twingate)                                                          |

## First deploy, in order

Each step needs the one before it. Stop at the first failure.

1. **Database.** Merge Sawmills/infra `rds/claudectl`. From the staging operator Pod (see
   the infra component README), run:

   ```shell
   atmos terraform plan rds/claudectl -s plat-ue1-staging
   atmos terraform deploy rds/claudectl -s plat-ue1-staging
   atmos terraform deploy eks/claudectl-db-secret -s plat-ue1-staging
   ```

   Check: `kubectl -n claudectl get secret claudectl-postgres claudectl-migrator-postgres`.

2. **App secrets.** Create them from stdin; never put a value on a command line:

   ```shell
   openssl rand -base64 32 | tr -d '\n' | aws ssm put-parameter --name /app/claudectl/vault-key \
     --type SecureString --value file:///dev/stdin
   ```

   The OAuth client secret goes to SSM `/app/claudectl/oidc-client-secret` (SecureString), the
   same way; staging has no Secrets Manager store. A lost vault key loses every grant; there is no recovery without it.

   `/metrics` needs no bearer or metrics-token file. [PR #118](https://github.com/Sawmills/claudectl/pull/118)
   removes the old staging manifest wiring. Its rollout and scrape readback remain separate
   operator gates; this documentation change does not authorize deleting an existing SSM parameter.

3. **Image.** The Server image workflow publishes a multi-architecture manifest on
   pushes to main and opens or updates a PR to pin its digest in
   `deploy/k8s/overlays/staging/kustomization.yaml`. Verify that the PR checks and
   main push CI for both the image commit and the current main tip have passed,
   then merge the pin manually. The run summary shows the digest, and the `server-image`
   artifact contains the complete image reference for a manual pin. Configure the Google
   client ID in `overlays/staging/sso.yaml` before the first sync.

   **Client first when the sign-in page changes.** A server image that sends a new Claude
   sign-in URL (for example the Claude Code 2.1.295 flow on `claude.com/cai/oauth/authorize`)
   needs claudectl 0.1.18 or later on every machine that logs in or renews: older clients
   refuse the new URL before the browser opens. Release the compatible client and upgrade
   the machines with `brew upgrade claudectl`. Verify `claudectl --version` before merging
   the server change that triggers the staging pin.

4. **Argo CD.** Merge the argocd-deploy application. The sync runs the PreSync migration Job
   first, then two server replicas. Check:

   ```shell
   kubectl -n claudectl get job claudectl-migrate        # Complete
   kubectl -n claudectl rollout status deploy/claudectl --timeout=120s
   kubectl -n claudectl get pods -l app.kubernetes.io/component=server \
     -o custom-columns='POD:.metadata.name,READY:.status.containerStatuses[0].ready,IMAGE:.spec.containers[0].image'
   curl -sf https://claudectl.ue1.staging.plat.sm-svc.com/ready
   ```

   Check that both server pods are ready and use the digest pinned in the
   [staging overlay](../deploy/k8s/overlays/staging/kustomization.yaml).
   The service readiness endpoint alone cannot identify the running image.

5. **Enroll a machine.** On the Mac:

   ```shell
   claudectl server connect https://claudectl.ue1.staging.plat.sm-svc.com --name mac
   claudectl server devices
   ```

   Sign in with the company Google account. The approval page must show the same code as the
   terminal.

## Pilot migration (one inactive account, never the active one)

The migration moves the refresh grant to the server. It is one-way: never restore an old
copy afterwards.

1. **Qualify the Claude build** on every machine that will run sessions:
   `claudectl server qualify`. Qualification skips claudectl shims on `PATH` and
   refuses a shim-only `PATH` or an explicit `--claude <shim>`. If the first remaining
   `claude` is a `dotfiles-with` wrapper, qualification looks for the installed build at
   `~/.local/bin/claude` and then later on `PATH`. Use `--claude /path/to/claude` to
   check a specific build. A build that does not pass is refused by `server run`.
   `server run` also checks a new build on first use (for example after a Claude Code
   update); a failed build is refused for one hour, then `server qualify` checks it again.
2. **Inventory every holder** of the pilot grant: claudectl profiles and `~/.claudectl/run-*`
   directories on each machine, the Keychain on both Macs, every `~/.claude/.credentials.json`
   copy on the devbox, the claudectl usage cache, the Claude capacity guard list, headless
   `claude -p` jobs, cron jobs, and lane panes pinned to the account. Record the result; a
   holder of unknown status stops the migration.
3. **Remove the pilot** from the capacity guard list and confirm it.
4. **HQ approves** the inventory.
5. **Migrate** on one machine: `claudectl server migrate <alias> --exclusive-owner`. The server
   refreshes once and completes only if the provider returns a new refresh token. If it
   answers `refresh_token_not_rotated`, the old copies stay valid: stop and report.
   The same holds for `migration_superseded`: a login renewal replaced the grant before it
   rotated.
6. **Retire the other copies** by digest match on every other holder.

**Do not migrate an account while `server run` sessions use it.** Between a migration
admission and its first refresh the server marks the rotation pending, and the next token
request of any session then refreshes the grant, which revokes the token every running session
holds. Stop those sessions first (SAW-12610; a non-refreshing token read is the follow-up).

After the pilot, `claudectl server migrate --all --exclusive-owner` moves every remaining
account on a machine in one run (stop every Claude session there first; the command refuses
while one runs). Read the summary table: rerun for `lost-reply` and `failed:fenced`, run
`claudectl server migrate --abort <alias>` for `superseded` or `gone`, and stop and report
for `unrotated`. A row `migrated (log out the live login)` means the live login on that
machine holds a retired grant: run `claude auth logout` there; claudectl never deletes it.

7. **Verify renewal and failover:** use isolated fixtures. A new revision must not start
   a restart deadline while the held token has more than five minutes left.
   Eligible near-expiry renewal retains quiet admission. Ordinary usage-limit failover requires
   ten continuous minutes of observed quiet. A full overall or model-specific weekly window
   with current usage and a future reset lets the failed turn skip quiet and cron cooldown.
   Failover from an account that needs a login
   skips quiet timing and the post-fire cron cooldown.
   Only a session's own authentication failure starts auth recovery. It skips quiet timing
   and the post-fire cron cooldown. Running turns can defer it up to
   `CLAUDECTL_RESTART_MAX_WAIT_SECS` (600 seconds by default). An earlier pending
   renewal keeps its deadline. Renewal and ordinary usage-limit failover honor the post-fire cron cooldown (120 seconds by default,
   `CLAUDECTL_RESTART_CRON_COOLDOWN_SECS`). Explicit holds and unknown SessionEnd intent
   veto every restart. Replacement-token observations and account selection stay unchanged.
   Exercise hooks that wait for input or a lock. Verify
   one restart per failed observation, terminal foreground, saved-card cron recovery and no
   original-task or missed-fire replay. Check warning journal/metric/status five minutes
   before expiry and blocked attention for each busy or unknown workload. Damaged/missing
   evidence stays blocked.
   Keep typing in the test terminal. Confirm that a session with a rejected grant
   can resume as soon as its workload permits. For renewal, typing defers admission
   until the deadline or ten minutes of unchanged idle and input samples.
   Do not start a test session on a shared account or force a shared account refresh.
   Quiet does not close all inputs: a late or invisible hook can still lose a prompt at
   SIGTERM. No prompt collection/replay is provided. Live acceptance
   and rollout follow the normal release and installation gates.

## Alerts

| Alert                                | First checks                                                                                                            |
| ------------------------------------ | ----------------------------------------------------------------------------------------------------------------------- |
| `ClaudectlServerUnavailable`         | `kubectl -n claudectl get pods`; pod logs; `/ready` fails while the database schema is missing or a pod drains          |
| `ClaudectlCredentialOperationFailed` | the `reason` label and the structured logs (`{"operation":...,"reason":...}`); `claudectl-server audit` for the account |

Reasons and what they mean:

- `account_unavailable_or_login_required`: a refresh failed or its outcome is uncertain. The
  server never replays an uncertain exchange. Run `claudectl server renew <alias>`.
- `account_unverified`, `usage_account_unverified`: a refresh succeeded but its identity check
  did not. Machines retry, and the next token request checks again without another refresh. If
  it lasts, check the Anthropic profile API. An expired token reports the login codes instead.
- `refresh_in_progress`: another replica holds the account's lease. Machines retry; it clears
  within 2 minutes even if that replica died.
- `usage_login_required`, `usage_failed`: usage reads failed; tokens still work. The log line
  names the `account`. A usage read refreshes an expired token itself; if that refresh fails,
  the read answers `account_unavailable_or_login_required`, and later reads answer
  `usage_login_required`. Check the audit for a `refresh` line with result `failed` before you
  run `claudectl server renew <alias>`. If the refresh audit row cannot be stored, the read
  answers `audit_unavailable`.
- `registry_unavailable`, `persistence_failed`, `audit_unavailable`: the database is unreachable
  or refused a write. Check the RDS instance and the `claudectl-postgres` secret.

## Upgrade to schema 4

Schedule a **maintenance window**. Staging uses `Recreate`, so the service is
unavailable between stopping the old pods and the new pods becoming ready.
Requests during that gap fail fast with connection errors.

1. Block new named loans and end existing named grants before upgrading.
2. Run the `claudectl-migrate` PreSync Job **before rolling serving replicas**.
   Wait for it to complete. Schema 4 adds `users.workspace` and
   `workspace_offer_requests`. The new server requires both.
3. Roll the replicas, verify `/ready` on each, and upgrade the CLI before
   enabling named loans.

The migration from v3 keeps `min_reader` at 3. If the rollout stalls, you can
roll back to v3 against the migrated schema. Follow the [rollback steps](#rollback)
before reverting the image. Keep the schema in place.

## Operations

The image has no shell; run the binary in a server pod, where `DATABASE_URL` is set:

```shell
kubectl -n claudectl exec deploy/claudectl -c server -- /claudectl-server users --key-file /keys/vault-key
kubectl -n claudectl exec deploy/claudectl -c server -- /claudectl-server revoke --key-file /keys/vault-key --machine <machine-id>
kubectl -n claudectl exec deploy/claudectl -c server -- /claudectl-server audit --key-file /keys/vault-key
```

- **Account loans.** Follow the [schema 4 upgrade](#upgrade-to-schema-4) before
  issuing loans. The enrollment store holds sealed loans and offer listings.
  Request IDs, requesters, timestamps and statuses live in a separate table.
  Earlier named grants cannot be linked or used on the new server. The
  participants can still end them. Avoid mixed versions because older replicas
  still honor earlier grants and cannot interpret the new approvals.
  For individual access, repeat `--allow-user EMAIL` on every replica and connect
  that login once before lending to it. Verify the exact identity with
  `claudectl-server users` if an email is ambiguous. The target is a company login,
  which can differ from the email used for Claude.
  Loans last until revoked by default. Test with `--for 5m` for a short rollout check.
  `loan_create`, `loan_link` and `loan_end` audit events identify the machine and loan ID.
  Changes from **Accounts → Loans** also record `dashboard:<email>` as the
  actor. For creation the machine is the owner's selected enrollment. For return
  or revocation from a browser the machine is `dashboard`. A review is sealed,
  bound to the signed-in session and valid once for five minutes across replicas.
  Preparing a new review erases the sealed contents of used and expired reviews
  (up to 64 per write in PostgreSQL). Each row keeps its key, expiry and
  consumption marker. This leaves loans and audit records intact.
  The server commits each new loan and its audit event together. If PostgreSQL
  rejects an audit insert when a loan ends, the server records the sealed event
  in the enrollment table as `loan_end_audit` in the same transaction as the
  revocation. Check `audit_unavailable` and read `claudectl-server audit` with
  this server version or later to include these events.
  Never request or log the contents of a job file. Named
  token issues record the recipient machine and loan ID. File loan issues use
  `loan-<id>` as the machine. Either enrolled login can run `claudectl loans list`
  and `claudectl loans end LOAN_ID`. End every overlapping grant for a full cutoff
  of new tokens. Already issued tokens retain their expiry.
- **Lost machine:** `claudectl server revoke <machine-id>` from another enrolled machine, or the
  operator command above. A token already issued stays valid until it expires.
- **Remove an account:** `claudectl server remove <alias>`. The grant is erased; work that
  started before the delete cannot recreate it.
- **Shutdown:** a pod drains on SIGTERM within 120 s; in-flight refreshes finish first.

## Rollback

- **Server version.** Before reverting the digest pin, check that the target
  supports the database's `min_reader`. Schema 4 allows version 3 readers.
  An older loan decoder can reject an entire loan collection when it encounters
  even one `user:own:<id>` approval. Keep a compatible server running while you
  prepare the downgrade.
  1.  Block new named loans from the CLI and dashboard, including offer approvals.
      Keep listing and ending loans available.
  2.  Stop creating dashboard reviews and wait five minutes after the last review
      for all outstanding confirmations to expire, or invalidate them.
  3.  Use the compatible server to list and end every active incompatible named
      approval, including suspended and overlapping grants. Verify none remain.
      Suspended grants stay visible to their participants as `Unavailable` and can
      still be ended by ID. If neither participant can sign in, the operator can
      recover with the pod commands above. Record the original allowlist and
      enabled states first, placing the participant's email on `--allow-user`
      when that identity is not individually allowed; restore both on every
      replica after the loans are ended, so temporary admission does not outlive
      the cleanup:

           ```shell
           kubectl -n claudectl exec deploy/claudectl -c server -- /claudectl-server users \
             --key-file /keys/vault-key --email EMAIL --enable
           kubectl -n claudectl exec deploy/claudectl -c server -- /claudectl-server audit \
             --key-file /keys/vault-key
           ```

           List identities first with `claudectl-server users`; `--enable` applies
           to every identity sharing that email, so enable the one that owns the
           machines and loans. Find the loan ID in the audit output (`loan_create`
           lines name the target), then the participant runs `claudectl loans end

      LOAN_ID` from an enrolled machine. This path also covers loans without an
      expiry.

  4.  Revert the digest pin only to a compatible reader and let Argo CD roll it out.
      If the target cannot read the schema, deploy a compatible fix instead.

- **Whole service:** delete the Argo CD application. Keep the database and the vault key: they
  hold the only refresh grants of migrated accounts.
- **A migrated account:** do not restore an old local copy. Run `claudectl server renew <alias>`,
  or sign in again with `claudectl login` and leave the server account deleted.
