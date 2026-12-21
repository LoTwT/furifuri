import fs from "fs/promises";
import process from "process";

let tempDirNonce = 0;

/** Allocates a unique isolated temporary `data_dir` path under the current `TMPDIR` / `TEMP` / `TMP`. */
export function makeTempDataDir(label: string): string {
  tempDirNonce += 1;
  const rawBase =
    process.env.TMPDIR || process.env.TEMP || process.env.TMP || "/tmp";
  const base = rawBase.replace(/[\\/]+$/, "");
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
