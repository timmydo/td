# Prepare a Google Cloud project

To run these commands as an agent, see
[Run td-infra as an agent](OPERATING.md).

Use one explicit, registered [context](DESIGN.md#named-contexts) per
deployment. Keep the CLI, td-net and the browser on a trusted operator
computer. No Google SDK is needed. These instructions use a disposable
deployment within `git-forge-1`. Only the plan is offline.

## Before applying

Create the project in the console, confirm billing and enable Service
Usage and Cloud Resource Manager. Configure the Google Auth Platform
desktop client and test audience as described in [login](LOGIN.md).
A project administrator must already have permission to read the
project, inspect and enable services, administer custom roles and
service accounts, create the staging bucket and read and update IAM
policies on the project, bucket and account.

Review [rehearsal.example.json](rehearsal.example.json). Before
registering, replace the documentation SSH range, select an available
bucket name and check the region, machine, image name and size. Use
a dedicated account, bucket and namespace for each deployment.

```sh
export TD_INFRA_NET="$PWD/net/target/release/td-net"
td-infra context create forge-test /private/rehearsal.json
td-infra --context forge-test plan bootstrap operator@example.org
```

The final argument identifies the **recipient** of permission to
impersonate the deployment account. It must be a lowercase Google user
primary email. Google can resolve aliases to the primary address. Check
it carefully. It can differ from the administrator who
approves bootstrap in the browser. IAM changes are additive. Repeating
with a different recipient can grant access to both.

The plan lists the exact requested services and four project custom
roles. Their names derive from the service account ID. Scope matters.

* The deployment service account receives the Compute preflight
  permissions at **project scope**. These include creating resources,
  changing network policy and setting instance deletion protection.
  Credentials with those permissions can affect other workloads in the
  project. A namespace only separates names. Use this setup in a shared
  project only if each deployment operator can be trusted across that
  project. Review inherited access, existing grants and service agents.
* The `backup` role lets the same account create, read and attach
  [snapshot schedules](DESIGN.md#daily-disk-backups) and list snapshots,
  also at project scope: `compute.resourcePolicies.create`, `.get` and
  `.use`, `compute.disks.addResourcePolicies` and
  `compute.snapshots.list`. It cannot detach or delete a schedule, delete
  a snapshot or make a disk from one. Repeating bootstrap on a project
  set up without this role adds it and its grant only.
* The same account can get and create objects in the named staging
  bucket. Keep unrelated data out of it. Uniform bucket-level access
  and public access prevention are required. Local checks cannot rule
  out other authorized writers.
* Only the named deployment account receives a new binding for the
  human's token-generation permission. No service account keys are
  issued. The bootstrap roles do not grant deletion, access to a
  snapshot's contents, Cloudflare access or authority to edit IAM policies.

## Apply and verify

```sh
td-infra --context forge-test apply bootstrap /private/desktop.json operator@example.org
td-infra --context forge-test login /private/desktop.json
td-infra --context forge-test preflight forge
```

The first command with a client path requests administrator consent.
For repeated runs use an [operator session](LOGIN.md#reuse-administrator-sign-in)
started with `--bootstrap operator@example.org` and substitute `--session`
for the client path in the first command only.
The user token passes to individual td-net helpers in private pipes and
expires independently of any login session. Bootstrap leaves the saved
service token alone. The second command is the operator's ordinary
login. At each prompt choose the identity td-infra names: the project
administrator for bootstrap, then the agent Google account for login.
Neither the forced agent command nor a saved service token can run
bootstrap.

Bootstrap checks the active project and numeric ID. It
[enables missing services](https://docs.cloud.google.com/service-usage/docs/reference/rest/v1/services/batchEnable)
and checks the returned [operation](https://docs.cloud.google.com/service-usage/docs/reference/rest/v1/operations/get)
for completion before verifying each service reports enabled. It polls
the operation up to 120 times, then each newly enabled service up to
60 times. A failed operation stops setup before account creation.
Live runs print progress on stderr, including periodic waiting messages.
It creates the account, private
regional bucket and [custom roles](https://docs.cloud.google.com/iam/docs/reference/rest/v1/projects.roles/create)
only when absent. It verifies existing definitions and reads creations
back before granting access. After creating an account or custom role,
it retries a [missing IAM read](https://docs.cloud.google.com/iam/docs/retry-strategy)
up to eight times with up to 79 seconds of total delay. It never
repeats the creation request during that wait or repairs a conflicting
definition.
If a service account with the intended email has no deployment
description, stop and verify its ownership, keys and existing grants.
Use a fresh account when its history is uncertain.

Bootstrap checks all three policies before the first grant and reads
each again before changing it. It refuses to add an unconditional grant
for a role that has a conditional binding, even for a different email.
Grant updates request policy version 3, preserve other bindings and
conditions, and send back the policy etag. Unrecognized policy shapes,
public principals, ambiguous grants, and attempts to replace a conditional
grant with an unconditional one fail closed. See the
[project](https://docs.cloud.google.com/resource-manager/reference/rest/v1/projects/setIamPolicy),
[account](https://docs.cloud.google.com/iam/docs/reference/rest/v1/projects.serviceAccounts/setIamPolicy)
and [bucket](https://docs.cloud.google.com/storage/docs/json_api/v1/buckets/setIamPolicy)
policy methods. Keep exclusive administrative control during the run.
Resource markers are compatibility checks and can be copied by another
administrator. Check ownership before reusing any existing name.

Changes can take time to propagate and are not transactional. Stop on
error, inspect pending operations and policies, then repeat with the
same inputs. Only accept the final verified receipt and zero exit.
An operator exchange failure reports the method, resource category
and, when available, a fixed HTTP diagnostic on stderr. For a failed
project read check that the first sign-in used the administrator and
that Cloud Resource Manager is enabled. For a Service Usage failure
check that API and the administrator's service permissions. Share only
the diagnostic line. Earlier output includes a private sign-in URL
whenever td-infra printed one: with `--browser print`, or by default at
a terminal without a session bus.
A successful bootstrap does not create a VM, upload an image, confirm
quotas or prove effective permissions. Continue with the
[qualification runbook](QUALIFY.md).

For a local simulation, `td-infra exchange PROFILE bootstrap USER_EMAIL`
uses the [pipe protocol](DESIGN.md#provider-exchange) with a method,
URL and optional body, omitting the diagnostic kind. The fixture in
`tests/bootstrap.rs` drives the CLI without a provider or credentials.
Treat policy bodies as private.
