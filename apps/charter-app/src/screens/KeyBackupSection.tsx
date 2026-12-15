import { useState } from "react";
import { shortNpub } from "../domain/npub";
import { Banner, Button } from "../components/ui";
import { useCharter } from "../store/store";
import { guardianPubkeyHex } from "../signer/guardianKey";
import { markKeyBackedUp } from "../signer/backupStatus";
import { BACKUP_FILE_NAME, canSaveBackupFile, inCarrier, saveBackupFile } from "../carrier/backupFile";

/**
 * Back up (and restore) the guardian key. This is the ONE piece of recovery a
 * family can't do without: the guardian secret lives only in this browser, so
 * a lost phone would orphan every paired device. The backup is passphrase-
 * encrypted; restoring the same key on a new device revives every pairing with
 * no re-pairing (the devices pinned the guardian PUBKEY, which is unchanged).
 */
export default function KeyBackupSection({ busy }: { busy: boolean }) {
  const { restoreGuardianKey } = useCharter();
  const [mode, setMode] = useState<null | "backup" | "restore">(null);
  const [pass, setPass] = useState("");
  const [pass2, setPass2] = useState("");
  const [blob, setBlob] = useState("");
  const [restoreBlob, setRestoreBlob] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [ok, setOk] = useState<string | null>(null);
  const [working, setWorking] = useState(false);
  // What became of the last copy or save, and whether a browser download is
  // waiting for the guardian to say the file really saved.
  const [savedNote, setSavedNote] = useState<string | null>(null);
  const [askSaved, setAskSaved] = useState(false);

  function reset() {
    setMode(null);
    setPass("");
    setPass2("");
    setBlob("");
    setRestoreBlob("");
    setError(null);
    setOk(null);
    setSavedNote(null);
    setAskSaved(false);
  }

  async function makeBackup() {
    setError(null);
    if (pass.length < 8) {
      setError("Use a passphrase of at least 8 characters.");
      return;
    }
    if (pass !== pass2) {
      setError("The two passphrases don't match.");
      return;
    }
    setWorking(true);
    try {
      const { encryptGuardianBackup } = await import("../signer/keyBackup");
      const { loadOrCreateGuardianKey } = await import("../signer/guardianKey");
      const { exportPersistedState } = await import("../store/store");
      setBlob(await encryptGuardianBackup(loadOrCreateGuardianKey(), exportPersistedState(), pass));
    } catch (e) {
      setError(e instanceof Error ? e.message : "Couldn't make a backup.");
    } finally {
      setWorking(false);
    }
  }

  // A backup only counts once it has really left the screen: a copy the
  // clipboard took, a file the shell wrote, or a download the guardian says
  // saved. Making the blob alone is not enough (the parent may close the page).
  function noteExported() {
    try {
      markKeyBackedUp(guardianPubkeyHex());
    } catch {
      // No readable key: nothing to record.
    }
  }

  async function copyBackup() {
    setError(null);
    setSavedNote(null);
    try {
      if (!navigator.clipboard?.writeText) throw new Error("no clipboard");
      await navigator.clipboard.writeText(blob);
    } catch {
      setError("Couldn't copy it here. Select the text above and copy it yourself, or save it as a file.");
      return;
    }
    noteExported();
    setSavedNote("Copied. Paste it somewhere safe, such as a password manager.");
  }

  async function downloadBackup() {
    setError(null);
    setSavedNote(null);
    if (inCarrier()) {
      const result = await saveBackupFile(blob);
      if (result === "saved") {
        noteExported();
        setSavedNote("Saved.");
      } else if (result === "failed") {
        setError("The file was not saved. Try again, or copy the text instead.");
      }
      return;
    }
    // A browser never says whether the download finished, so ask.
    const file = new Blob([blob], { type: "text/plain" });
    const url = URL.createObjectURL(file);
    const a = document.createElement("a");
    a.href = url;
    a.download = BACKUP_FILE_NAME;
    a.click();
    URL.revokeObjectURL(url);
    setAskSaved(true);
  }

  function confirmSaved() {
    setAskSaved(false);
    noteExported();
    setSavedNote("Saved.");
  }

  // The Android shell saves nothing for a plain download; an older shell with
  // no file picker gets no Download button at all.
  const canDownload = !inCarrier() || canSaveBackupFile();

  async function doRestore() {
    setError(null);
    setWorking(true);
    try {
      const { decryptGuardianBackup } = await import("../signer/keyBackup");
      const backup = await decryptGuardianBackup(restoreBlob, pass);
      // The v2 blob carries the household: it is staged and checked before
      // the key switches, and nothing changes if either does not land.
      const pk = await restoreGuardianKey(backup.secret, backup.stateJson ?? undefined);
      // They hold a backup of exactly this key — no reminder needed.
      markKeyBackedUp(pk);
      if (backup.stateJson) {
        setOk(`Restored guardian ${shortNpub(pk)} and your family — reloading.`);
        setTimeout(() => window.location.reload(), 1500);
      } else {
        setOk(`Restored guardian ${shortNpub(pk)}. Your paired devices are back.`);
      }
      setRestoreBlob("");
      setPass("");
    } catch (e) {
      setError(e instanceof Error ? e.message : "Couldn't restore that backup.");
    } finally {
      setWorking(false);
    }
  }

  if (mode === null) {
    return (
      <div className="stack" style={{ marginTop: 16 }}>
        <div style={{ fontWeight: 600 }}>Back up your guardian key</div>
        <p className="card-sub" style={{ marginTop: 2 }}>
          Your key and family setup live only on this device. One backup
          carries both — restore it on a new phone or in the Kintrinsic app and
          everything comes back: children, devices, rules, no re-pairing.
        </p>
        <div className="row-between" style={{ gap: 8 }}>
          <Button variant="secondary" block disabled={busy} onClick={() => setMode("backup")}>
            Back up key
          </Button>
          <Button variant="ghost" block disabled={busy} onClick={() => setMode("restore")}>
            Restore from backup
          </Button>
        </div>
      </div>
    );
  }

  if (mode === "backup") {
    return (
      <div className="stack" style={{ marginTop: 16 }}>
        <div style={{ fontWeight: 600 }}>Back up your guardian key</div>
        {!blob ? (
          <>
            <p className="card-sub" style={{ marginTop: 2 }}>
              Choose a passphrase. You'll need it to restore — we can't recover
              it for you, so keep it somewhere safe.
            </p>
            <input
              className="input"
              type="password"
              placeholder="Passphrase (8+ characters)"
              aria-label="Backup passphrase"
              value={pass}
              onChange={(e) => setPass(e.target.value)}
            />
            <input
              className="input"
              type="password"
              placeholder="Repeat passphrase"
              aria-label="Repeat backup passphrase"
              value={pass2}
              onChange={(e) => setPass2(e.target.value)}
            />
            {error && <Banner tone="warn">{error}</Banner>}
            <Button block disabled={working} onClick={makeBackup}>
              {working ? "Encrypting…" : "Create backup"}
            </Button>
            <Button variant="ghost" block onClick={reset}>
              Cancel
            </Button>
          </>
        ) : (
          <>
            <Banner tone="ok">
              Encrypted. Save this somewhere safe — a password manager, or the
              downloaded file. Anyone with it AND your passphrase can act as the
              guardian.
            </Banner>
            <code
              data-backup-blob
              style={{ wordBreak: "break-all", fontSize: 11, opacity: 0.85 }}
            >
              {blob}
            </code>
            <div className="row-between" style={{ gap: 8 }}>
              <Button
                variant="secondary"
                block
                onClick={() => void copyBackup()}
              >
                Copy
              </Button>
              {canDownload && (
                <Button variant="secondary" block onClick={() => void downloadBackup()}>
                  Download .txt
                </Button>
              )}
            </div>
            {askSaved && (
              <div className="stack" style={{ gap: 8 }}>
                <p className="card-sub" style={{ margin: 0 }}>
                  Did the file save? Check your downloads before you say yes.
                </p>
                <Button variant="secondary" block onClick={confirmSaved}>
                  Yes, the file is saved
                </Button>
              </div>
            )}
            {savedNote && (
              <p className="card-sub" style={{ margin: 0 }} aria-live="polite">
                {savedNote}
              </p>
            )}
            {error && <Banner tone="warn">{error}</Banner>}
            <Button variant="ghost" block onClick={reset}>
              Done
            </Button>
          </>
        )}
      </div>
    );
  }

  // restore
  return (
    <div className="stack" style={{ marginTop: 16 }}>
      <div style={{ fontWeight: 600 }}>Restore your guardian key</div>
      {ok ? (
        <>
          <Banner tone="ok">{ok}</Banner>
          <Button variant="ghost" block onClick={reset}>
            Done
          </Button>
        </>
      ) : (
        <>
          <p className="card-sub" style={{ marginTop: 2 }}>
            Paste your backup and its passphrase. This replaces the key on this
            phone with the backed-up one.
          </p>
          <textarea
            className="input"
            rows={3}
            placeholder="CHARTER-KEYBAK.…"
            aria-label="Backup blob"
            style={{ fontFamily: "monospace", fontSize: 11 }}
            value={restoreBlob}
            onChange={(e) => setRestoreBlob(e.target.value)}
          />
          <input
            className="input"
            type="password"
            placeholder="Passphrase"
            aria-label="Restore passphrase"
            value={pass}
            onChange={(e) => setPass(e.target.value)}
          />
          {error && <Banner tone="warn">{error}</Banner>}
          <Button
            block
            disabled={working || !restoreBlob.trim() || !pass}
            onClick={doRestore}
          >
            {working ? "Restoring…" : "Restore key"}
          </Button>
          <Button variant="ghost" block onClick={reset}>
            Cancel
          </Button>
        </>
      )}
    </div>
  );
}
