#!/usr/bin/env node

import resolvePlatform from "./platform.cjs";
import { spawn } from "node:child_process";
import { existsSync } from "fs";
import { createRequire } from "node:module";
import path from "path";
import { fileURLToPath } from "url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const require = createRequire(import.meta.url);

const { target: targetTriple, platform } = resolvePlatform();
const platformPackage = `@savfox/savfox-${platform}`;

const savfoxBinaryName = process.platform === "win32" ? "savfox.exe" : "savfox";
const localVendorRoot = path.join(__dirname, "..", "vendor");
const localBinaryPath = path.join(
  localVendorRoot,
  targetTriple,
  "savfox",
  savfoxBinaryName,
);

let vendorRoot;
try {
  const packageJsonPath = require.resolve(`${platformPackage}/package.json`);
  vendorRoot = path.join(path.dirname(packageJsonPath), "vendor");
} catch {
  if (existsSync(localBinaryPath)) {
    vendorRoot = localVendorRoot;
  } else {
    const packageManager = detectPackageManager();
    const updateCommand =
      packageManager === "bun"
        ? "bun install -g @savfox/savfox@latest"
        : "npm install -g @savfox/savfox@latest";
    throw new Error(
      `Missing optional dependency ${platformPackage}. Reinstall Savfox: ${updateCommand}`,
    );
  }
}

const archRoot = path.join(vendorRoot, targetTriple);
const binaryPath = path.join(archRoot, "savfox", savfoxBinaryName);

function getUpdatedPath(newDirs) {
  const pathSep = process.platform === "win32" ? ";" : ":";
  const existingPath = process.env.PATH || "";
  const updatedPath = [
    ...newDirs,
    ...existingPath.split(pathSep).filter(Boolean),
  ].join(pathSep);
  return updatedPath;
}

function detectPackageManager() {
  const userAgent = process.env.npm_config_user_agent || "";
  if (/\bbun\//.test(userAgent)) {
    return "bun";
  }

  const execPath = process.env.npm_execpath || "";
  if (execPath.includes("bun")) {
    return "bun";
  }

  if (
    __dirname.includes(".bun/install/global") ||
    __dirname.includes(".bun\\install\\global")
  ) {
    return "bun";
  }

  return userAgent ? "npm" : null;
}

const additionalDirs = [];
const pathDir = path.join(archRoot, "path");
if (existsSync(pathDir)) {
  additionalDirs.push(pathDir);
}
const updatedPath = getUpdatedPath(additionalDirs);

const env = { ...process.env, PATH: updatedPath };
const packageManagerEnvVar =
  detectPackageManager() === "bun"
    ? "SAVFOX_MANAGED_BY_BUN"
    : "SAVFOX_MANAGED_BY_NPM";
env[packageManagerEnvVar] = "1";

const forwardSignal = (signal) => {
  if (child.exitCode !== null || child.signalCode !== null) {
    return;
  }
  try {
    child.kill(signal);
  } catch {
    /* ignore */
  }
};

const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
for (const signal of signals) {
  process.on(signal, forwardSignal);
}

// Register handlers before the child can announce readiness on inherited stdout.
// Node dispatches signals on the event loop after spawn returns.
const child = spawn(binaryPath, process.argv.slice(2), {
  stdio: "inherit",
  env,
});

child.on("error", (err) => {
  console.error(err);
  process.exit(1);
});

const childResult = await new Promise((resolve) => {
  child.on("exit", (code, signal) => {
    if (signal) {
      resolve({ type: "signal", signal });
    } else {
      resolve({ type: "code", exitCode: code ?? 1 });
    }
  });
});

// Restore Node's default termination behavior before propagating the exit.
for (const signal of signals) {
  process.off(signal, forwardSignal);
}

if (childResult.type === "signal") {
  process.exitCode = 1;
  process.kill(process.pid, childResult.signal);
} else {
  process.exit(childResult.exitCode);
}
