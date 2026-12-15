// Saving the key backup as a file. In the Android shell a WebView saves
// nothing for an `<a download>`, so the shell's document picker does it and
// reports when the bytes are written. A backup is recorded only then.

export const BACKUP_FILE_NAME = "kintrinsic-guardian-backup.txt";

/** True inside the Android shell (any version). */
export function inCarrier(): boolean {
  try {
    return window.CharterCarrier?.isCarrier?.() === true;
  } catch {
    return false;
  }
}

/** True when this shell can save a file through its document picker. */
export function canSaveBackupFile(): boolean {
  const c = window.CharterCarrier;
  return typeof c?.saveBackup === "function" && typeof c?.saveBackupState === "function";
}

export type BackupFileResult = "saved" | "cancelled" | "failed";

/**
 * Hand the text to the shell's picker and wait for its answer. Resolves
 * "saved" only when the shell says the file was written; anything else,
 * including a shell that stops answering, is not a backup.
 */
export async function saveBackupFile(
  text: string,
  opts: { pollMs?: number; timeoutMs?: number } = {},
): Promise<BackupFileResult> {
  const c = window.CharterCarrier;
  if (!c?.saveBackup || !c.saveBackupState) return "failed";
  const pollMs = opts.pollMs ?? 300;
  const deadline = Date.now() + (opts.timeoutMs ?? 10 * 60_000);
  try {
    if (c.saveBackup(text, BACKUP_FILE_NAME) !== "started") return "failed";
  } catch {
    return "failed";
  }
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, pollMs));
    let phase: unknown;
    try {
      phase = (JSON.parse(c.saveBackupState()) as { phase?: unknown }).phase;
    } catch {
      return "failed";
    }
    if (phase === "saved" || phase === "cancelled" || phase === "failed") return phase;
    if (phase !== "picking") return "failed"; // the shell lost the request
  }
  return "failed";
}
