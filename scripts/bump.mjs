import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

const BUMP_TYPES = {
  major: "major",
  ma: "major",
  minor: "minor",
  mi: "minor",
  patch: "patch",
  p: "patch",
};

function usage() {
  console.error("Usage: bump <major|ma|minor|mi|patch|p>");
  process.exit(1);
}

const arg = process.argv[2]?.toLowerCase();
const bumpType = BUMP_TYPES[arg];
if (!bumpType) {
  usage();
}

function parseVersion(version) {
  const match = version.match(/^(\d+)\.(\d+)\.(\d+)$/);
  if (!match) {
    throw new Error(`Invalid semver: ${version}`);
  }
  return {
    major: Number(match[1]),
    minor: Number(match[2]),
    patch: Number(match[3]),
  };
}

function bumpVersion(version, type) {
  const v = parseVersion(version);
  switch (type) {
    case "major":
      return `${v.major + 1}.0.0`;
    case "minor":
      return `${v.major}.${v.minor + 1}.0`;
    case "patch":
      return `${v.major}.${v.minor}.${v.patch + 1}`;
    default:
      throw new Error(`Unknown bump type: ${type}`);
  }
}

const packageVersionPattern = /((?:^|\r?\n)\[package\](?:(?!\r?\n\[)[\s\S])*?\r?\nversion\s*=\s*")([^"]+)(")/;
const lockVersionPattern = /(name = "Time-Tracker-Backend"\r?\nversion = ")([^"]+)(")/;

const cargoTomlPath = join(root, "Cargo.toml");
const cargoToml = readFileSync(cargoTomlPath, "utf8");
const packageMatch = cargoToml.match(packageVersionPattern);
if (!packageMatch) {
  throw new Error("Could not find [package] version in Cargo.toml");
}

const currentVersion = packageMatch[2];
const newVersion = bumpVersion(currentVersion, bumpType);

const nextCargoToml = cargoToml.replace(
  packageVersionPattern,
  `$1${newVersion}$3`
);
if (nextCargoToml === cargoToml) {
  throw new Error("Failed to update [package] version in Cargo.toml");
}

const cargoLockPath = join(root, "Cargo.lock");
const cargoLock = readFileSync(cargoLockPath, "utf8");
const lockMatch = cargoLock.match(lockVersionPattern);
if (!lockMatch) {
  throw new Error('Could not find Time-Tracker-Backend entry in Cargo.lock');
}
const nextCargoLock = cargoLock.replace(
  lockVersionPattern,
  `$1${newVersion}$3`
);
if (nextCargoLock === cargoLock && lockMatch[2] !== newVersion) {
  throw new Error("Failed to update Time-Tracker-Backend version in Cargo.lock");
}

writeFileSync(cargoTomlPath, nextCargoToml, "utf8");
writeFileSync(cargoLockPath, nextCargoLock, "utf8");

console.log(`Bumped Time-Tracker-Backend ${currentVersion} -> ${newVersion} (${bumpType})`);
