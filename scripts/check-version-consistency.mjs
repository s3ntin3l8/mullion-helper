import fs from "node:fs";

function json(path) {
  return JSON.parse(fs.readFileSync(path, "utf8"));
}

function tomlVersion(path, packageName) {
  const source = fs.readFileSync(path, "utf8");
  const packageBlock = packageName
    ? source.match(new RegExp(`\\[\\[package\\]\\]\\nname = "${packageName}"[\\s\\S]*?(?=\\n\\[\\[|$)`))?.[0]
    : source.match(/\[package\][\s\S]*?(?=\n\[|$)/)?.[0];
  const version = packageBlock?.match(/^version = "([^"]+)"$/m)?.[1];
  if (!version) throw new Error(`Could not read ${packageName ?? "package"} version from ${path}`);
  return version;
}

function cargoLockPackageIndex(path, packageName) {
  const packages = fs.readFileSync(path, "utf8").match(/\[\[package\]\][\s\S]*?(?=\n\[\[|$)/g) ?? [];
  const index = packages.findIndex((entry) => entry.includes(`\nname = "${packageName}"\n`));
  if (index < 0) throw new Error(`Could not find ${packageName} in ${path}`);
  return index;
}

const packageJson = json("package.json");
const packageLock = json("package-lock.json");
const tauriConfig = json("src-tauri/tauri.conf.json");
const manifest = json(".release-please-manifest.json");
const releaseConfig = json("release-please-config.json");
const cargoLockIndex = cargoLockPackageIndex("src-tauri/Cargo.lock", "mullion-helper");
const cargoLockUpdater = releaseConfig.packages?.["."]?.["extra-files"]?.find(
  (file) => file.path === "src-tauri/Cargo.lock",
);
const expectedCargoLockPath = `$.package[${cargoLockIndex}].version`;
if (cargoLockUpdater?.jsonpath !== expectedCargoLockPath) {
  throw new Error(
    `Cargo.lock release updater must target mullion-helper at ${expectedCargoLockPath}; ` +
      `found ${cargoLockUpdater?.jsonpath ?? "no updater"}`,
  );
}
const versions = new Map([
  ["package.json", packageJson.version],
  ["package-lock.json", packageLock.version],
  ["package-lock.json root package", packageLock.packages?.[""]?.version],
  ["src-tauri/tauri.conf.json", tauriConfig.version],
  ["src-tauri/Cargo.toml", tomlVersion("src-tauri/Cargo.toml")],
  ["src-tauri/Cargo.lock", tomlVersion("src-tauri/Cargo.lock", "mullion-helper")],
  [".release-please-manifest.json", manifest["."]],
]);
const expected = packageJson.version;
const mismatches = [...versions].filter(([, version]) => version !== expected);
if (mismatches.length > 0) {
  const detail = [...versions].map(([name, version]) => `${name}=${version ?? "missing"}`).join(", ");
  throw new Error(`Release versions are inconsistent: ${detail}`);
}
console.log(`Release versions agree at ${expected}.`);

// `tauri build` refuses to run when an @tauri-apps/* npm package and its Rust
// crate differ in major.minor ("Found version mismatched Tauri packages"). PR
// CI only runs `cargo build`, so without this check a grouped dependency bump
// (e.g. @tauri-apps/api 2.13 while the tauri crate is still 2.12) passes CI and
// first fails in the release job, after the release is already published.
const TAURI_PAIRS = [["@tauri-apps/api", "tauri"]];
// Only the app's own declared plugins: a hoisted transitive @tauri-apps/plugin-*
// would otherwise be paired with a crate the app may never use.
for (const name of Object.keys({ ...packageJson.dependencies, ...packageJson.devDependencies })) {
  const plugin = name.match(/^@tauri-apps\/plugin-(.+)$/)?.[1];
  if (plugin) TAURI_PAIRS.push([name, `tauri-plugin-${plugin}`]);
}
const majorMinor = (version) => version?.split(".").slice(0, 2).join(".");
const tauriMismatches = [];
for (const [npmName, crateName] of TAURI_PAIRS) {
  const npmVersion = packageLock.packages?.[`node_modules/${npmName}`]?.version;
  let crateVersion;
  try {
    crateVersion = tomlVersion("src-tauri/Cargo.lock", crateName);
  } catch {
    continue; // JS-only package with no Rust counterpart in this app
  }
  if (npmVersion && majorMinor(npmVersion) !== majorMinor(crateVersion)) {
    tauriMismatches.push(`${npmName} ${npmVersion} vs ${crateName} ${crateVersion}`);
  }
}
if (tauriMismatches.length > 0) {
  throw new Error(
    `Tauri npm packages and Rust crates must share major.minor (tauri build refuses otherwise): ` +
      tauriMismatches.join("; "),
  );
}
console.log(`Tauri npm packages match their crates (${TAURI_PAIRS.length} checked).`);
