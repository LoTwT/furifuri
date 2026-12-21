import fs from "fs/promises";
import os from "os";
import process from "process";

let tempDirNonce = 0;

function resolveEnvCaseInsensitive(keys: readonly string[]): string | undefined {
  const env = process.env;
  if (!env) {
    return undefined;
  }
  for (const target of keys) {
    const direct = env[target];
    if (typeof direct === "string" && direct.trim().length > 0) {
      return direct.trim();
    }
  }
  const lowerEntries = Object.entries(env).map(
    ([k, v]) => [k.toLowerCase(), v] as const,
  );
  for (const target of keys) {
    const lower = target.toLowerCase();
    const match = lowerEntries.find(
      ([k, v]) => k === lower && typeof v === "string" && v.trim().length > 0,
    );
    if (match && typeof match[1] === "string") {
      return match[1].trim();
    }
  }
  return undefined;
}

function resolveTempBaseDir(): string {
  // NSH 0.10.0 `os` only exposes `platform`/`arch`/`homedir`/`EOL`; guard `tmpdir` defensively
  // so newer runtimes exposing `os.tmpdir()` are preferred automatically.
  const maybeTmpdir = (os as { tmpdir?: () => string }).tmpdir;
  if (typeof maybeTmpdir === "function") {
    try {
      const dir = maybeTmpdir();
      if (typeof dir === "string" && dir.trim().length > 0) {
        return dir.trim();
      }
    } catch {
      // Fall through to env / fallback resolution.
    }
  }

  const fromEnv = resolveEnvCaseInsensitive(["TMPDIR", "TEMP", "TMP"]);
  if (fromEnv) {
    return fromEnv;
  }

  if (process.platform === "windows") {
    const localAppData = resolveEnvCaseInsensitive(["LOCALAPPDATA"]);
    if (localAppData) {
      return `${localAppData.replace(/[\\/]+$/, "")}\\Temp`;
    }
  }

  // NSH 0.10.0 QuickJS sandboxes `process.env` when `capabilities.process.env` is unset.
  // Native `configureTestMockRuntime` remaps POSIX `/tmp/...` under `std::env::temp_dir()`
  // and normalizes with `std::path::absolute` on Windows.
  return "/tmp";
}

/** Allocates a unique isolated temporary `data_dir` path under the current temp directory. */
export function makeTempDataDir(label: string): string {
  tempDirNonce += 1;
  const base = resolveTempBaseDir().replace(/[\\/]+$/, "");
  const sep = base.includes("\\") ? "\\" : "/";
  const stamp = `${Date.now()}-${Math.floor(Math.random() * 1e6)}-${tempDirNonce}`;
  return `${base}${sep}furifuri-test-${label}-${stamp}`;
}

/** Recursively removes a temporary test directory (best-effort, ignores missing paths). */
export async function removeDirRecursive(target: string): Promise<void> {
  try {
    const entries = await fs.readdir(target, { withFileTypes: true });
    const sep = target.includes("\\") ? "\\" : "/";
    for (const entry of entries) {
      const fullPath = `${target}${sep}${entry.name}`;
      if (entry.isDirectory()) {
        await removeDirRecursive(fullPath);
      } else {
        await fs.unlink(fullPath);
      }
    }
    await fs.rmdir(target);
  } catch {
    // Ignore when directory was never created or already removed.
  }
}
