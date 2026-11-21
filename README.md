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

The backend release workflow packages Windows x64 and Ubuntu x64 from a
version tag matching Cargo.toml. Configure the repository's
`TAURI_SIGNING_PRIVATE_KEY` and, if applicable,
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD` with the signing key corresponding to
Time Tracker Desktop's updater public key. The first managed package version is
`v0.2.0`. Update the pinned package version in Desktop when releasing a new
managed backend version.
