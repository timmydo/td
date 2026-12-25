# Google Cloud operator login

This is the forge's sign-in. The Azure one is in
[Mail server on Azure](MAIL.md#sign-in).

To run these commands as an agent, see
[Run td-infra as an agent](OPERATING.md).

Run login on a trusted computer with a browser that can reach the
operator process's local network namespace. Keep the client file,
terminal output and browser history private. An agent running td-infra
over SSH sees that output as the operator does
([trade-off](OPERATING.md#the-trust-trade-off)), so keep its transcript
private too. Do not run td-infra in an agent workspace or capture a
sign-in URL in a chat or build transcript.
On a td desktop the sign-in page goes to Firefox through the desktop
portal and the URL is not printed; `--browser print`, or the default at
a terminal without a session bus, prints it instead
([handoff](OPERATING.md#the-sign-in-handoff)).

## Set up the project

For a fresh context, use [project bootstrap](BOOTSTRAP.md) for steps 1
and 2 after creating the client in step 3. For manual setup follow
all three steps.

1. In Google Cloud Console, choose the project recorded in the
   context. Enable the IAM Service Account Credentials API.
   Create a dedicated service account for this deployment with
   the [required deployment permissions](DESIGN.md#fresh-deployment-checks).
   Keep production and rehearsal identities separate.
2. Grant the human operator permission to
   [impersonate that account](https://docs.cloud.google.com/iam/docs/create-short-lived-credentials-direct).
   The required permission is `iam.serviceAccounts.getAccessToken`.
   If using Service Account Token Creator, grant that role on the
   individual service account. It includes additional signing powers.
3. In Google Auth Platform, configure consent and audience, including
   your test user when appropriate. Authorize the
   `https://www.googleapis.com/auth/cloud-platform` scope. Create a
   [Desktop app client](https://developers.google.com/identity/protocols/oauth2/native-app)
   in this project. Download the JSON to a private directory outside
   source, submissions and build environments. Use a regular file
   owned by the operator with mode 0600, one link and at most 16 KiB.
   Keep its path and the helper installation under operator control.
   No service account key file is needed.

## Reuse administrator sign-in

For a rehearsal, start a foreground session on the trusted operator
computer. Keep its terminal or SSH session open. Select the project
administrator.

```sh
td-infra --context forge-test operator-session /private/desktop-client.json
```

After the ready receipt, separate commands on the same computer can use
this session. Review the inventory and confirm its resource IDs and
generation against the creation records before using the digest.

```sh
td-infra --context forge-test operator-status
td-infra --context forge-test inventory forge --session
td-infra --context forge-test apply forge teardown --session INVENTORY_SHA256
td-infra --context forge-test operator-logout
```

To include [bootstrap](BOOTSTRAP.md), review its plan first. Add
`--bootstrap USER_EMAIL` when starting the session. This authorizes
bootstrap requests for that one principal. Only this form can start a
session on a production context. Cleanup remains rehearsal-only.

The foreground process keeps the user access token in memory and
uses the helper selected at sign-in. It accepts commands for at most
45 minutes from the exchange, including time spent idle. Google can
reject access earlier. Requests never extend the session. Use
`operator-status` to check local time remaining. Each Google call checks
the deadline. An in-flight request may finish after expiry. After a
disconnect, failure or expiry inspect provider state before retrying.
No command automatically reopens Google consent or retries a write.

The context and socket directory must remain private and stable.
Trust every process running as the operator, including other logins
under that UID. They can request any enabled action. Keep deployments
and untrusted code in different accounts. An agent operating td-infra
over an ordinary login is one such process, trusted by the operator's
choice, and does no untrusted build or submission work in this account
([trade-off](OPERATING.md#the-trust-trade-off)). The server and helper
use ordinary process memory. Clearing secrets on exit is best effort.
Logout ends local use after the current command. It cannot revoke a
token at Google. Closing the foreground process also ends reuse. A
crash can leave a socket entry that the next session replaces.
The deployment login and logout below are independent.

## Log in

Choose the context naming that project and service account. Use the
matching trusted td-net executable. For a source checkout, for example,

```sh
TD_INFRA_NET="$PWD/net/target/release/td-net" td-infra --context forge-test login /private/desktop-client.json
```

td-infra hands the sign-in page to Firefox on this computer and prints
the account to choose ([handoff](OPERATING.md#the-sign-in-handoff)).
With `--browser print` after the context it prints the URL instead; open
it in the system browser on this computer. Check the application and
select the agent Google account. The cloud-platform consent
can grant a user token broad access within that user's IAM permissions.
Prefer a dedicated operator identity with only the needed impersonation
rights. Check the terminal for the final outcome. Receiving a browser
callback alone does not mean impersonation succeeded.

The desktop client file must contain an `installed` object with matching
`project_id`, `client_id` and `client_secret`. All Google endpoints are
fixed by the programs. The CLI selects an ephemeral port on IPv4
loopback and requests a code with [PKCE S256](https://www.rfc-editor.org/rfc/rfc7636)
and a separate random state. The listener accepts at most 32 connections
over five minutes, each with a three-second request deadline and a 16 KiB
header limit. It requires a matching host, port and state. A denied
request ends the attempt. Retry with a fresh login after any failure.

The CLI sends the code and verifier to [td-net](../net/INFRA.md), then
uses the user token once to request a
[one-hour service account token](https://docs.cloud.google.com/iam/docs/reference/credentials/rest/v1/projects.serviceAccounts/generateAccessToken).
Each helper gets its input on stdin, an empty environment and 100 seconds
for reply and exit. Keep the computer's clock synchronized. The reported
lifetime must be within five minutes of one hour. Only the impersonated
token is returned to the credential store. The login requests online
access and keeps no refresh credential. Temporary memory cleanup is best
effort. Login and logout require an explicit context and exclusive
access to it. Login replaces its private `gcp.token` atomically after
successful impersonation. The CLI refuses Google token files with
future timestamps or at least 55 minutes since the last write.
An expired file remains private on disk until logout or replacement.
Repeat login to renew access. The local age check cannot extend the
provider's expiry. A separate Cloudflare token is unaffected.

```sh
td-infra --context forge-test logout
```

Logout clears the local credential. A copy used elsewhere can remain
valid until it expires.
