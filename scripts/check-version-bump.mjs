// Usage: node scripts/check-version-bump.mjs <local_sha> <remote_sha>
// Ensures every push to master bumps Cargo.toml and Cargo.lock above origin/master.
import { execFileSync } from "node:child_process";

const [localSha, remoteSha] = process.argv.slice(2);
const zero = "0000000000000000000000000000000000000000";

if (!localSha || localSha === zero) {
  process.exit(0);
}

function gitShow(ref, file) {
  return execFileSync("git", ["show", `${ref}:${file}`], { encoding: "utf8" });
}

function parsePackageVersion(toml, label) {
  const section = toml.match(/(?:^|\r?\n)\[package\]\r?\n([\s\S]*?)(?=\r?\n\[|$)/);
  const versionMatch = section?.[1].match(/^version\s*=\s*"(\d+\.\d+\.\d+)"/m);
  if (!versionMatch) {
    throw new Error(`Could not find valid [package] semver in ${label} Cargo.toml`);
  }
  return versionMatch[1];
}

function parseLockVersion(lock) {
  const match = lock.match(/name = "Time-Tracker-Backend"\r?\nversion = "([^"]+)"/);
  return match?.[1] ?? null;
}

function compareSemver(a, b) {
  const pa = a.split(".").map(Number);
  const pb = b.split(".").map(Number);
  for (let i = 0; i < 3; i++) {
    if (pa[i] !== pb[i]) return pa[i] - pb[i];
  }
  return 0;
}

const localVersion = parsePackageVersion(gitShow(localSha, "Cargo.toml"), localSha);
const lockVersion = parseLockVersion(gitShow(localSha, "Cargo.lock"));
if (lockVersion !== localVersion) {
  console.error(
    `\nPush blocked: Cargo.lock version (${lockVersion ?? "missing"}) does not match Cargo.toml (${localVersion}).`
  );
  console.error("Run .\\bump.ps1 patch (or node scripts/bump.mjs p), commit, and push again.\n");
  process.exit(1);
}

if (remoteSha && remoteSha !== zero && remoteSha !== localSha) {
  const remoteVersion = parsePackageVersion(gitShow(remoteSha, "Cargo.toml"), remoteSha);
  if (compareSemver(localVersion, remoteVersion) <= 0) {
    console.error(
      `\nPush blocked: version ${localVersion} is not greater than remote master (${remoteVersion}).`
    );
    console.error("Every push to master must bump the version so CI publishes a new signed release.");
    console.error("Run .\\bump.ps1 patch (or node scripts/bump.mjs p), commit, and push again.\n");
    process.exit(1);
  }
}

try {
  const taggedSha = execFileSync(
    "git",
    ["rev-parse", "--verify", "--quiet", `refs/tags/v${localVersion}`],
    { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }
  ).trim();
  if (taggedSha && taggedSha !== localSha) {
    console.error(
      `\nPush blocked: tag v${localVersion} already exists on ${taggedSha.slice(0, 7)} (not ${localSha.slice(0, 7)}).`
    );
    console.error("Run .\\bump.ps1 patch (or node scripts/bump.mjs p), commit, and push again.\n");
    process.exit(1);
  }
} catch {
  // Tag does not exist yet locally.
}

console.log(`Backend version check passed: v${localVersion}`);
