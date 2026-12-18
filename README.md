# Time Tracker Backend

Private Rust/SQLite sync server for Time Tracker clients, with an admin dashboard for approving devices.

## Run

Set an admin password, then start the server:

```powershell
$env:TIME_TRACKER_ADMIN_PASSWORD = "choose-a-strong-password"
cargo run --release
```

The server listens on port `8765`; open `http://localhost:8765/admin` to manage devices. For PM2 deployment, run `cargo build --release`, then `pm2 start ecosystem.config.cjs`.

Data is stored in `server.db`. Keep the database and admin password private. See [ADMIN_SETUP.md](ADMIN_SETUP.md) for setup details.

## Install from Time Tracker Desktop

Open **Sync**, choose **Set up a sync server**, then select the network address
and port for this computer. Desktop downloads and verifies the package, starts
the backend, and opens **Manage server**. Copy the displayed address to your
other devices. Approve each device after it registers as a logger or consumer.

Managed installations use their own database and backups in the Desktop data
directory under `sync-server`. Manage the server from the Desktop that installed
it. The managed backend serves sync to the selected network interface and
restricts its admin API to the host. On Windows, use the firewall button to
allow other devices on a private network. The host must stay awake for sync.

### Publishing managed packages

The backend release workflow packages Windows x64 and Ubuntu x64 whenever a bumped commit is pushed to `master` (or when a matching `v*` version tag is pushed), and publishes a signed `latest.json` manifest alongside the binaries so managed Desktop installations can auto-update.

Before every push to `master`, bump the version with:

```powershell
.\bump.ps1 patch   # or minor / major (also: node scripts/bump.mjs p)
```

Activate the local pre-push hook once with `git config core.hooksPath .githooks` so unbumped pushes to `master` are rejected. Configure the repository's `TAURI_SIGNING_PRIVATE_KEY` and, if applicable, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` with the signing key corresponding to Time Tracker Desktop's updater public key.

## Read-only integrations

From the server's working directory, run `Time-Tracker-Backend.exe --provision-reader <credential-file>`
to create an approved Life Game reader UUID and token. The file must not exist already;
keep it outside version control and private. The integration sends `Authorization: Bearer <token>`
and `X-Device-UUID: <uuid>` on GET requests. Admin approval/revocation still controls access.

`GET /v1/reader/time-blocks?start=<unix-seconds>&end=<exclusive-unix-seconds>&after=<cursor>`
returns up to 5000 overlapping blocks plus `next_cursor`; keep paging until it is null.
Only active tracker devices contribute, excluding AI and read-only integration devices.
Manual entries use the existing paginated `GET /v1/manual/entries?after=<id>` endpoint.

`GET /v1/reader/category-totals?boundaries=<t0>,<t1>,...,<tn>[&category=<name>]...[&manual=false]`
returns seconds per top-level category for each bucket `[t_i, t_{i+1})`:
`{"buckets":[{"start":t0,"end":t1,"categories":{"MCR3U":2340}}],"synced_through":<latest block end or null>,"rules_revision":<n>}`.
Boundaries are ascending unix seconds chosen by the client (local day/week edges), 2–401 values
spanning at most 400 days. `category` is repeatable and case-insensitive; `manual` defaults to true.
Classification uses the rules synced to the server (`GET /v1/rules`), with the desktop statistics
semantics: skipped apps are dropped, the highest-priority matching rule wins, subcategories roll up,
unmatched titles count as Miscellaneous, manual entries count toward their top-level project
(or Uncategorized), overlapping samples are summed, and every sample is clipped to its bucket.
`rules_revision` is 0 until a desktop has synced its rules.
Read-only credentials are refused by every data mutation endpoint, including upload, sync/deletion,
AFK, notes, manual timer/entry and project writes. Normal tracker permissions are unchanged.
