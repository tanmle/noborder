// Signs a published release's installers so NoBorder's updater accepts them.
//
//   NOBORDER_UPDATE_KEY=<Ed25519 private key, PEM>  GH_TOKEN=<token>
//   node scripts/sign-release.mjs v1.2.3
//
// For each installer it uploads `<installer>.sig`: the hex Ed25519 signature of
// the file. The app checks it against UPDATE_PUBLIC_KEY in src-tauri/src/updater.rs.
import { execFileSync } from "node:child_process";
import { createPrivateKey, createPublicKey, sign } from "node:crypto";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const INSTALLERS = [".exe", ".msi", ".dmg", ".app.tar.gz"];

export function loadKey(pem) {
  if (!pem?.trim()) {
    throw new Error(
      "NOBORDER_UPDATE_KEY is not set. Without it this release is unsigned and no installed " +
        "copy of NoBorder will update to it. Add the release signing key as a repository secret."
    );
  }
  const key = createPrivateKey(pem);
  const publicHex = Buffer.from(createPublicKey(key).export({ format: "jwk" }).x, "base64url").toString("hex");
  if (publicHex !== embeddedPublicKey()) {
    throw new Error("NOBORDER_UPDATE_KEY is not the key the app trusts (UPDATE_PUBLIC_KEY in updater.rs).");
  }
  return key;
}

/** The key compiled into the app, read from the source so the two cannot drift apart. */
export function embeddedPublicKey() {
  const source = readFileSync(new URL("../src-tauri/src/updater.rs", import.meta.url), "utf8");
  const array = source.match(/const UPDATE_PUBLIC_KEY: \[u8; 32\] = \[([^\]]+)\]/);
  if (!array) throw new Error("UPDATE_PUBLIC_KEY not found in updater.rs");
  return [...array[1].matchAll(/0x([0-9a-f]{2})/g)].map((m) => m[1]).join("");
}

export function signature(file, key) {
  return sign(null, file, key).toString("hex");
}

function gh(...args) {
  return execFileSync("gh", args, { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
}

function main() {
  const tag = process.argv[2];
  if (!tag) throw new Error("Usage: node scripts/sign-release.mjs <tag>");
  const key = loadKey(process.env.NOBORDER_UPDATE_KEY);

  const assets = JSON.parse(gh("release", "view", tag, "--json", "assets")).assets.map((a) => a.name);
  const unsigned = assets.filter(
    (name) => INSTALLERS.some((ext) => name.endsWith(ext)) && !assets.includes(`${name}.sig`)
  );
  const dir = mkdtempSync(join(tmpdir(), "noborder-sign-"));
  for (const name of unsigned) {
    gh("release", "download", tag, "--pattern", name, "--dir", dir);
    const sigPath = join(dir, `${name}.sig`);
    writeFileSync(sigPath, signature(readFileSync(join(dir, name)), key));
    gh("release", "upload", tag, sigPath, "--clobber");
    console.log(`signed ${name}`);
  }
  console.log(`${unsigned.length} of ${assets.length} assets signed for ${tag}.`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (error) {
    console.error(`error: ${error.message}`);
    process.exit(1);
  }
}
